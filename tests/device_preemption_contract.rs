// SPDX-License-Identifier: BSD-3-Clause

use std::time::{Duration, Instant};

use fole::device::{
    CheckpointOutcome, DeviceAssignment, DeviceAssignmentError, DeviceAssignmentLedger,
    DeviceDescriptor, DeviceHealth, HostDemand, HostDemandId, PreemptionAction, PreemptionError,
    MAX_CHECKPOINT_GRACE,
};

const VM: u64 = 10;
const OTHER_VM: u64 = 11;
const TICK: Duration = Duration::from_nanos(1);

fn assignment(device_id: &str) -> DeviceAssignment {
    DeviceAssignment {
        device_id: device_id.into(),
        guest_device_id: format!("guest-{device_id}"),
    }
}

/// `gpu0` belongs to `VM`, `gpu1` to `OTHER_VM`, and `gpu2` is unassigned.
fn ledger() -> DeviceAssignmentLedger {
    let inventory = ["gpu0", "gpu1", "gpu2"]
        .map(|device_id| DeviceDescriptor {
            device_id: device_id.into(),
            health: DeviceHealth::Ready,
        })
        .to_vec();
    let mut ledger = DeviceAssignmentLedger::new(inventory).unwrap();
    ledger.assign(VM, vec![assignment("gpu0")]).unwrap();
    ledger.assign(OTHER_VM, vec![assignment("gpu1")]).unwrap();
    ledger
}

fn demand(ledger: &mut DeviceAssignmentLedger, device_id: &str, now: Instant) -> HostDemand {
    ledger
        .demand_for_host(device_id, MAX_CHECKPOINT_GRACE, now)
        .unwrap()
}

#[test]
fn maximum_grace_is_five_seconds() {
    assert_eq!(MAX_CHECKPOINT_GRACE, Duration::from_secs(5));
}

#[test]
fn five_second_grace_requires_a_stop_exactly_at_the_deadline() {
    let mut ledger = ledger();
    let start = Instant::now();
    let demand = ledger
        .demand_for_host("gpu0", Duration::from_secs(5), start)
        .unwrap();

    assert_eq!(demand.vm_id, VM);
    assert_eq!(demand.deadline, start + Duration::from_secs(5));
    for now in [start, demand.deadline - TICK] {
        assert_eq!(
            ledger.poll_host_demand("gpu0", now),
            Ok(PreemptionAction::AwaitCheckpoint {
                deadline: demand.deadline
            })
        );
    }
    assert_eq!(
        ledger.poll_host_demand("gpu0", demand.deadline),
        Ok(PreemptionAction::StopGuest { vm_id: VM })
    );
}

#[test]
fn zero_grace_requires_an_immediate_stop() {
    let mut ledger = ledger();
    let now = Instant::now();
    ledger.demand_for_host("gpu0", Duration::ZERO, now).unwrap();

    assert_eq!(
        ledger.poll_host_demand("gpu0", now),
        Ok(PreemptionAction::StopGuest { vm_id: VM })
    );
    assert!(!ledger.is_host_ready("gpu0"));
}

#[test]
fn grace_over_five_seconds_is_rejected_without_recording_a_demand() {
    let mut ledger = ledger();
    let now = Instant::now();
    let grace = Duration::from_secs(5) + TICK;

    assert_eq!(
        ledger.demand_for_host("gpu0", grace, now),
        Err(PreemptionError::GraceTooLong(grace))
    );
    assert_eq!(
        ledger.poll_host_demand("gpu0", now),
        Err(PreemptionError::NoActiveDemand("gpu0".into()))
    );
}

#[test]
fn demand_requires_a_known_device_owned_by_a_guest() {
    let mut ledger = ledger();
    let now = Instant::now();

    assert_eq!(
        ledger.demand_for_host("missing", Duration::ZERO, now),
        Err(PreemptionError::UnknownDevice("missing".into()))
    );
    assert_eq!(
        ledger.demand_for_host("gpu2", Duration::ZERO, now),
        Err(PreemptionError::DeviceNotAssigned("gpu2".into()))
    );
    assert!(!ledger.is_host_ready("gpu2"));
}

#[test]
fn repeated_demand_returns_the_original_and_never_extends_the_deadline() {
    let mut ledger = ledger();
    let start = Instant::now();
    let original = ledger
        .demand_for_host("gpu0", Duration::from_secs(2), start)
        .unwrap();

    assert_eq!(
        demand(&mut ledger, "gpu0", start + Duration::from_secs(1)),
        original
    );
    assert_eq!(
        ledger.poll_host_demand("gpu0", original.deadline),
        Ok(PreemptionAction::StopGuest { vm_id: VM })
    );
    assert_eq!(demand(&mut ledger, "gpu0", original.deadline), original);
    assert_eq!(
        ledger.poll_host_demand("gpu0", original.deadline),
        Ok(PreemptionAction::AwaitQuiescence)
    );
}

#[test]
fn stop_is_issued_once_and_time_alone_never_makes_the_host_ready() {
    let mut ledger = ledger();
    let demand = demand(&mut ledger, "gpu0", Instant::now());
    ledger.poll_host_demand("gpu0", demand.deadline).unwrap();

    // An earlier sample must not reopen the checkpoint window either.
    for now in [
        demand.deadline - TICK,
        demand.deadline,
        demand.deadline + Duration::from_secs(3600),
    ] {
        assert_eq!(
            ledger.poll_host_demand("gpu0", now),
            Ok(PreemptionAction::AwaitQuiescence)
        );
        assert!(!ledger.is_host_ready("gpu0"));
    }
}

#[test]
fn confirmation_after_the_stop_makes_the_host_ready() {
    let mut ledger = ledger();
    let demand = demand(&mut ledger, "gpu0", Instant::now());
    ledger.poll_host_demand("gpu0", demand.deadline).unwrap();

    // The second confirmation is an idempotent retry.
    for _ in 0..2 {
        ledger.confirm_quiesced("gpu0", VM, demand.id).unwrap();
        assert!(ledger.is_host_ready("gpu0"));
    }
    assert_eq!(
        ledger.poll_host_demand("gpu0", demand.deadline),
        Ok(PreemptionAction::HostReady)
    );
}

#[test]
fn confirmation_during_grace_makes_the_host_ready_without_a_stop() {
    let mut ledger = ledger();
    let demand = demand(&mut ledger, "gpu0", Instant::now());
    ledger.confirm_quiesced("gpu0", VM, demand.id).unwrap();

    assert_eq!(
        ledger.poll_host_demand("gpu0", demand.deadline),
        Ok(PreemptionAction::HostReady)
    );
}

#[test]
fn confirmation_for_the_wrong_vm_or_device_grants_nothing() {
    let mut ledger = ledger();
    let now = Instant::now();
    let gpu0 = demand(&mut ledger, "gpu0", now);

    assert_eq!(
        ledger.confirm_quiesced("gpu0", OTHER_VM, gpu0.id),
        Err(PreemptionError::ConfirmationMismatch("gpu0".into()))
    );
    assert_eq!(
        ledger.confirm_quiesced("gpu1", VM, gpu0.id),
        Err(PreemptionError::NoActiveDemand("gpu1".into()))
    );

    // Even when both devices are demanded, one demand cannot confirm the other.
    demand(&mut ledger, "gpu1", now);
    assert_eq!(
        ledger.confirm_quiesced("gpu1", OTHER_VM, gpu0.id),
        Err(PreemptionError::ConfirmationMismatch("gpu1".into()))
    );
    assert!(!ledger.is_host_ready("gpu0"));
    assert!(!ledger.is_host_ready("gpu1"));
}

#[test]
fn late_confirmation_of_a_cancelled_demand_cannot_satisfy_a_new_one() {
    let mut ledger = ledger();
    let now = Instant::now();
    let cancelled = demand(&mut ledger, "gpu0", now);
    ledger.cancel_host_demand("gpu0", now).unwrap();
    demand(&mut ledger, "gpu0", now);

    assert_eq!(
        ledger.confirm_quiesced("gpu0", VM, cancelled.id),
        Err(PreemptionError::ConfirmationMismatch("gpu0".into()))
    );
    assert!(!ledger.is_host_ready("gpu0"));
}

#[test]
fn cancellation_before_the_deadline_leaves_the_guest_assigned() {
    let mut ledger = ledger();
    let demand = demand(&mut ledger, "gpu0", Instant::now());
    let before_deadline = demand.deadline - TICK;
    ledger.cancel_host_demand("gpu0", before_deadline).unwrap();

    assert_eq!(ledger.owner("gpu0"), Some(VM));
    assert!(!ledger.is_host_ready("gpu0"));
    let none = PreemptionError::NoActiveDemand("gpu0".into());
    assert_eq!(
        ledger.poll_host_demand("gpu0", demand.deadline),
        Err(none.clone())
    );
    assert_eq!(
        ledger.cancel_host_demand("gpu0", before_deadline),
        Err(none)
    );
}

#[test]
fn cancellation_is_refused_from_the_deadline_even_before_a_poll() {
    let mut ledger = ledger();
    let demand = demand(&mut ledger, "gpu0", Instant::now());

    assert_eq!(
        ledger.cancel_host_demand("gpu0", demand.deadline),
        Err(PreemptionError::CancellationClosed("gpu0".into()))
    );
    assert_eq!(
        ledger.poll_host_demand("gpu0", demand.deadline),
        Ok(PreemptionAction::StopGuest { vm_id: VM })
    );
}

#[test]
fn cancellation_is_refused_after_stop_or_host_ready_even_with_an_earlier_sample() {
    let mut ledger = ledger();
    let start = Instant::now();
    let gpu0 = demand(&mut ledger, "gpu0", start);
    let gpu1 = demand(&mut ledger, "gpu1", start);
    ledger.poll_host_demand("gpu0", gpu0.deadline).unwrap();
    ledger.confirm_quiesced("gpu1", OTHER_VM, gpu1.id).unwrap();

    for device_id in ["gpu0", "gpu1"] {
        assert_eq!(
            ledger.cancel_host_demand(device_id, start),
            Err(PreemptionError::CancellationClosed(device_id.into()))
        );
    }
}

#[test]
fn demands_on_different_devices_are_independent() {
    let mut ledger = ledger();
    let start = Instant::now();
    let gpu0 = demand(&mut ledger, "gpu0", start);
    assert_eq!(
        ledger.poll_host_demand("gpu1", start),
        Err(PreemptionError::NoActiveDemand("gpu1".into()))
    );

    let gpu1 = demand(&mut ledger, "gpu1", start + Duration::from_secs(3));
    assert_eq!(
        ledger.poll_host_demand("gpu0", gpu0.deadline),
        Ok(PreemptionAction::StopGuest { vm_id: VM })
    );
    ledger.confirm_quiesced("gpu0", VM, gpu0.id).unwrap();

    assert!(ledger.is_host_ready("gpu0"));
    assert!(!ledger.is_host_ready("gpu1"));
    assert_eq!(
        ledger.poll_host_demand("gpu1", gpu0.deadline),
        Ok(PreemptionAction::AwaitCheckpoint {
            deadline: gpu1.deadline
        })
    );
    ledger.cancel_host_demand("gpu1", gpu0.deadline).unwrap();
    assert!(ledger.is_host_ready("gpu0"));
    assert_eq!(ledger.owner("gpu1"), Some(OTHER_VM));
}

#[test]
fn released_device_stays_reserved_for_the_host_until_host_use_ends() {
    let mut ledger = ledger();
    let demand = demand(&mut ledger, "gpu0", Instant::now());
    ledger.release(VM).unwrap();
    let reserved = Err(DeviceAssignmentError::ReservedForHost("gpu0".into()));

    // Releasing ownership neither confirms quiescence nor frees the device.
    assert!(!ledger.is_host_ready("gpu0"));
    assert_eq!(ledger.assign(12, vec![assignment("gpu0")]), reserved);
    assert_eq!(
        ledger.end_host_use("gpu0"),
        Err(PreemptionError::HostNotReady("gpu0".into()))
    );

    ledger.confirm_quiesced("gpu0", VM, demand.id).unwrap();
    assert_eq!(ledger.assign(12, vec![assignment("gpu0")]), reserved);

    ledger.end_host_use("gpu0").unwrap();
    assert!(!ledger.is_host_ready("gpu0"));
    ledger.assign(12, vec![assignment("gpu0")]).unwrap();
    assert_eq!(ledger.owner("gpu0"), Some(12));
}

const OUTCOMES: [CheckpointOutcome; 2] = [CheckpointOutcome::Saved, CheckpointOutcome::Refused];

#[test]
fn checkpoint_report_ends_the_grace_and_makes_the_stop_due_once() {
    for outcome in OUTCOMES {
        let mut ledger = ledger();
        let start = Instant::now();
        let demand = demand(&mut ledger, "gpu0", start);
        assert_eq!(ledger.checkpoint_outcome("gpu0"), None);

        ledger
            .report_checkpoint("gpu0", VM, demand.id, outcome, start)
            .unwrap();

        assert_eq!(
            ledger.poll_host_demand("gpu0", start),
            Ok(PreemptionAction::StopGuest { vm_id: VM })
        );
        assert_eq!(
            ledger.poll_host_demand("gpu0", start),
            Ok(PreemptionAction::AwaitQuiescence)
        );
        assert_eq!(ledger.checkpoint_outcome("gpu0"), Some(outcome));
    }
}

#[test]
fn checkpoint_report_neither_makes_the_host_ready_nor_frees_the_device() {
    for outcome in OUTCOMES {
        let mut ledger = ledger();
        let start = Instant::now();
        let demand = demand(&mut ledger, "gpu0", start);
        ledger
            .report_checkpoint("gpu0", VM, demand.id, outcome, start)
            .unwrap();

        assert!(!ledger.is_host_ready("gpu0"));
        assert_eq!(ledger.owner("gpu0"), Some(VM));
        ledger.release(VM).unwrap();
        assert_eq!(
            ledger.assign(VM, vec![assignment("gpu0")]),
            Err(DeviceAssignmentError::ReservedForHost("gpu0".into()))
        );
    }
}

#[test]
fn checkpoint_report_is_accepted_only_before_the_deadline() {
    let mut ledger = ledger();
    let demand = demand(&mut ledger, "gpu0", Instant::now());

    assert_eq!(
        ledger.report_checkpoint(
            "gpu0",
            VM,
            demand.id,
            CheckpointOutcome::Saved,
            demand.deadline
        ),
        Err(PreemptionError::CheckpointClosed("gpu0".into()))
    );
    assert_eq!(ledger.checkpoint_outcome("gpu0"), None);

    ledger
        .report_checkpoint(
            "gpu0",
            VM,
            demand.id,
            CheckpointOutcome::Saved,
            demand.deadline - TICK,
        )
        .unwrap();
}

#[test]
fn first_checkpoint_report_is_final() {
    let mut ledger = ledger();
    let start = Instant::now();
    let demand = demand(&mut ledger, "gpu0", start);
    ledger
        .report_checkpoint("gpu0", VM, demand.id, CheckpointOutcome::Refused, start)
        .unwrap();

    assert_eq!(
        ledger.report_checkpoint("gpu0", VM, demand.id, CheckpointOutcome::Saved, start),
        Err(PreemptionError::CheckpointClosed("gpu0".into()))
    );
    assert_eq!(
        ledger.checkpoint_outcome("gpu0"),
        Some(CheckpointOutcome::Refused)
    );
    assert_eq!(
        ledger.cancel_host_demand("gpu0", start),
        Err(PreemptionError::CancellationClosed("gpu0".into()))
    );
}

#[test]
fn checkpoint_report_must_match_the_current_demand() {
    let mut ledger = ledger();
    let start = Instant::now();
    let report = |ledger: &mut DeviceAssignmentLedger, device_id: &str, vm_id, demand_id| {
        ledger.report_checkpoint(device_id, vm_id, demand_id, CheckpointOutcome::Saved, start)
    };
    let stale = demand(&mut ledger, "gpu0", start);
    ledger.cancel_host_demand("gpu0", start).unwrap();
    assert_eq!(
        report(&mut ledger, "gpu0", VM, stale.id),
        Err(PreemptionError::NoActiveDemand("gpu0".into()))
    );
    let current = demand(&mut ledger, "gpu0", start);
    let other = demand(&mut ledger, "gpu1", start);

    for (vm_id, demand_id) in [(VM, stale.id), (VM, other.id), (OTHER_VM, current.id)] {
        assert_eq!(
            report(&mut ledger, "gpu0", vm_id, demand_id),
            Err(PreemptionError::ConfirmationMismatch("gpu0".into()))
        );
    }

    assert_eq!(
        ledger.poll_host_demand("gpu0", start),
        Ok(PreemptionAction::AwaitCheckpoint {
            deadline: current.deadline
        })
    );
    assert_eq!(ledger.checkpoint_outcome("gpu0"), None);
}

#[test]
fn checkpoint_report_cannot_revoke_a_confirmed_host_grant() {
    let mut ledger = ledger();
    let start = Instant::now();
    let demand = demand(&mut ledger, "gpu0", start);
    ledger.confirm_quiesced("gpu0", VM, demand.id).unwrap();

    assert_eq!(
        ledger.report_checkpoint("gpu0", VM, demand.id, CheckpointOutcome::Saved, start),
        Err(PreemptionError::CheckpointClosed("gpu0".into()))
    );
    assert!(ledger.is_host_ready("gpu0"));
}

/// The owner's desktop needs `gpu2` while no VM holds it. Without a reservation, a
/// training VM could claim it in the middle of the session.
#[test]
fn idle_device_reserved_for_the_host_cannot_be_assigned_until_host_use_ends() {
    let mut ledger = ledger();
    let reserved = Err(DeviceAssignmentError::ReservedForHost("gpu2".into()));

    let id = ledger.reserve_idle_for_host("gpu2").unwrap();
    assert_eq!(ledger.assign(12, vec![assignment("gpu2")]), reserved);
    assert_eq!(
        ledger.end_host_use("gpu2"),
        Err(PreemptionError::HostNotReady("gpu2".into()))
    );

    ledger.confirm_idle_quiesced("gpu2", id).unwrap();
    assert!(ledger.is_host_ready("gpu2"));
    assert_eq!(ledger.assign(12, vec![assignment("gpu2")]), reserved);

    ledger.end_host_use("gpu2").unwrap();
    assert!(!ledger.is_host_ready("gpu2"));
    ledger.assign(12, vec![assignment("gpu2")]).unwrap();
    assert_eq!(ledger.owner("gpu2"), Some(12));
}

#[test]
fn idle_reservation_awaits_the_adapter_and_never_asks_for_a_stop() {
    let mut ledger = ledger();
    let start = Instant::now();
    let id = ledger.reserve_idle_for_host("gpu2").unwrap();

    // Having had no owner is not evidence of quiescence, however long it lasts.
    for now in [start, start + Duration::from_secs(3600)] {
        assert_eq!(
            ledger.poll_host_demand("gpu2", now),
            Ok(PreemptionAction::AwaitQuiescence)
        );
        assert!(!ledger.is_host_ready("gpu2"));
    }

    ledger.confirm_idle_quiesced("gpu2", id).unwrap();
    assert_eq!(
        ledger.poll_host_demand("gpu2", start),
        Ok(PreemptionAction::HostReady)
    );
}

#[test]
fn idle_reservation_requires_a_known_device_that_no_vm_holds() {
    let mut ledger = ledger();

    assert_eq!(
        ledger.reserve_idle_for_host("missing"),
        Err(PreemptionError::UnknownDevice("missing".into()))
    );
    assert_eq!(
        ledger.reserve_idle_for_host("gpu0"),
        Err(PreemptionError::DeviceAssigned {
            device_id: "gpu0".into(),
            vm_id: VM,
        })
    );
    // The refusal left the owner's device free of any demand.
    assert_eq!(
        ledger.poll_host_demand("gpu0", Instant::now()),
        Err(PreemptionError::NoActiveDemand("gpu0".into()))
    );
}

#[test]
fn idle_reservation_and_preemption_never_replace_each_other() {
    let mut ledger = ledger();
    let start = Instant::now();
    let preemption = demand(&mut ledger, "gpu0", start);
    ledger.release(VM).unwrap();
    let id = ledger.reserve_idle_for_host("gpu2").unwrap();

    assert_eq!(
        ledger.reserve_idle_for_host("gpu0"),
        Err(PreemptionError::AlreadyDemanded("gpu0".into()))
    );
    assert_eq!(
        ledger.demand_for_host("gpu2", Duration::ZERO, start),
        Err(PreemptionError::AlreadyDemanded("gpu2".into()))
    );

    ledger.confirm_quiesced("gpu0", VM, preemption.id).unwrap();
    ledger.confirm_idle_quiesced("gpu2", id).unwrap();
}

#[test]
fn repeated_idle_reservation_keeps_its_identity_and_progress() {
    let mut ledger = ledger();
    let id = ledger.reserve_idle_for_host("gpu2").unwrap();
    assert_eq!(ledger.reserve_idle_for_host("gpu2"), Ok(id));

    ledger.confirm_idle_quiesced("gpu2", id).unwrap();
    assert_eq!(ledger.reserve_idle_for_host("gpu2"), Ok(id));
    assert!(ledger.is_host_ready("gpu2"));
}

#[test]
fn idle_confirmation_must_match_the_current_reservation() {
    let mut ledger = ledger();
    let stale = ledger.reserve_idle_for_host("gpu2").unwrap();
    ledger.confirm_idle_quiesced("gpu2", stale).unwrap();
    ledger.end_host_use("gpu2").unwrap();
    assert_eq!(
        ledger.confirm_idle_quiesced("gpu2", stale),
        Err(PreemptionError::NoActiveDemand("gpu2".into()))
    );
    let current = ledger.reserve_idle_for_host("gpu2").unwrap();
    let preemption = demand(&mut ledger, "gpu0", Instant::now());
    let mismatch = |device_id: &str| Err(PreemptionError::ConfirmationMismatch(device_id.into()));

    assert_eq!(
        ledger.confirm_idle_quiesced("gpu2", stale),
        mismatch("gpu2")
    );
    // A confirmation about a VM says nothing about an idle device, and the reverse.
    assert_eq!(
        ledger.confirm_quiesced("gpu2", VM, current),
        mismatch("gpu2")
    );
    assert_eq!(
        ledger.confirm_idle_quiesced("gpu0", preemption.id),
        mismatch("gpu0")
    );
    assert!(!ledger.is_host_ready("gpu2"));
    assert!(!ledger.is_host_ready("gpu0"));
}

/// An adapter may already be preparing the device, so only its confirmation and the
/// end of host use free it.
#[test]
fn idle_reservation_has_no_checkpoint_window_to_cancel_or_report() {
    let mut ledger = ledger();
    let now = Instant::now();
    let id = ledger.reserve_idle_for_host("gpu2").unwrap();

    assert_eq!(
        ledger.cancel_host_demand("gpu2", now),
        Err(PreemptionError::CancellationClosed("gpu2".into()))
    );
    assert_eq!(
        ledger.report_checkpoint("gpu2", VM, id, CheckpointOutcome::Saved, now),
        Err(PreemptionError::ConfirmationMismatch("gpu2".into()))
    );
    assert_eq!(ledger.checkpoint_outcome("gpu2"), None);
}

/// Third party in the takeover tests: owns nothing until it takes over from the host.
const DESKTOP_VM: u64 = 12;

/// Holds `gpu0`, preempted from `VM` and released by it, and the idle `gpu2` for the
/// host. Only `gpu0` is confirmed as host-ready.
fn hold_gpu0_ready_and_gpu2_unconfirmed(
    ledger: &mut DeviceAssignmentLedger,
) -> (HostDemandId, HostDemandId) {
    let gpu0 = demand(ledger, "gpu0", Instant::now()).id;
    ledger.confirm_quiesced("gpu0", VM, gpu0).unwrap();
    ledger.release(VM).unwrap();
    let gpu2 = ledger.reserve_idle_for_host("gpu2").unwrap();
    (gpu0, gpu2)
}

#[test]
fn takeover_moves_every_confirmed_device_from_the_host_to_the_vm() {
    let mut ledger = ledger();
    let (gpu0, gpu2) = hold_gpu0_ready_and_gpu2_unconfirmed(&mut ledger);
    ledger.confirm_idle_quiesced("gpu2", gpu2).unwrap();
    let requested = vec![assignment("gpu0"), assignment("gpu2")];

    ledger
        .assign_from_host(DESKTOP_VM, requested.clone(), &[gpu0, gpu2])
        .unwrap();

    assert_eq!(
        ledger.assignments_for(DESKTOP_VM),
        Some(requested.as_slice())
    );
    for device_id in ["gpu0", "gpu2"] {
        assert_eq!(ledger.owner(device_id), Some(DESKTOP_VM));
        assert_eq!(
            ledger.poll_host_demand(device_id, Instant::now()),
            Err(PreemptionError::NoActiveDemand(device_id.into()))
        );
    }
}

#[test]
fn takeover_with_an_unconfirmed_device_leaves_every_hold_unchanged() {
    for order in [["gpu0", "gpu2"], ["gpu2", "gpu0"]] {
        let mut ledger = ledger();
        let (gpu0, gpu2) = hold_gpu0_ready_and_gpu2_unconfirmed(&mut ledger);
        let requested = order.map(assignment).to_vec();

        assert_eq!(
            ledger.assign_from_host(DESKTOP_VM, requested.clone(), &[gpu0, gpu2]),
            Err(DeviceAssignmentError::ReservedForHost("gpu2".into()))
        );

        assert_eq!(ledger.assignments_for(DESKTOP_VM), None);
        assert_eq!(ledger.owner("gpu0"), None);
        assert_eq!(ledger.owner("gpu2"), None);
        assert!(ledger.is_host_ready("gpu0"));
        assert_eq!(
            ledger.poll_host_demand("gpu2", Instant::now()),
            Ok(PreemptionAction::AwaitQuiescence)
        );
        // The original identities still name both holds.
        ledger.confirm_idle_quiesced("gpu2", gpu2).unwrap();
        ledger
            .assign_from_host(DESKTOP_VM, requested, &[gpu0, gpu2])
            .unwrap();
    }
}

#[test]
fn takeover_with_a_faulted_device_leaves_every_hold_unchanged() {
    for order in [["gpu0", "gpu2"], ["gpu2", "gpu0"]] {
        let mut ledger = ledger();
        let (gpu0, gpu2) = hold_gpu0_ready_and_gpu2_unconfirmed(&mut ledger);
        ledger.confirm_idle_quiesced("gpu2", gpu2).unwrap();
        ledger.set_health("gpu2", DeviceHealth::Faulted).unwrap();
        let requested = order.map(assignment).to_vec();

        assert_eq!(
            ledger.assign_from_host(DESKTOP_VM, requested.clone(), &[gpu0, gpu2]),
            Err(DeviceAssignmentError::DeviceNotReady {
                device_id: "gpu2".into(),
                health: DeviceHealth::Faulted,
            })
        );

        assert_eq!(ledger.assignments_for(DESKTOP_VM), None);
        for device_id in ["gpu0", "gpu2"] {
            assert_eq!(ledger.owner(device_id), None);
            assert!(ledger.is_host_ready(device_id));
        }
        // The original identities still name both holds.
        ledger.set_health("gpu2", DeviceHealth::Ready).unwrap();
        ledger
            .assign_from_host(DESKTOP_VM, requested, &[gpu0, gpu2])
            .unwrap();
    }
}

#[test]
fn takeover_with_an_ended_demand_cannot_consume_a_newer_hold() {
    let mut ledger = ledger();
    let ended = ledger.reserve_idle_for_host("gpu2").unwrap();
    ledger.confirm_idle_quiesced("gpu2", ended).unwrap();
    ledger.end_host_use("gpu2").unwrap();
    let current = ledger.reserve_idle_for_host("gpu2").unwrap();
    ledger.confirm_idle_quiesced("gpu2", current).unwrap();

    assert_eq!(
        ledger.assign_from_host(DESKTOP_VM, vec![assignment("gpu2")], &[ended]),
        Err(DeviceAssignmentError::ReservedForHost("gpu2".into()))
    );
    assert_eq!(ledger.owner("gpu2"), None);
    assert!(ledger.is_host_ready("gpu2"));

    ledger
        .assign_from_host(DESKTOP_VM, vec![assignment("gpu2")], &[current])
        .unwrap();
}

#[test]
fn takeover_with_a_cancelled_demand_cannot_consume_a_newer_hold() {
    let mut ledger = ledger();
    let now = Instant::now();
    let cancelled = demand(&mut ledger, "gpu0", now).id;
    ledger.cancel_host_demand("gpu0", now).unwrap();
    let current = demand(&mut ledger, "gpu0", now).id;
    ledger.confirm_quiesced("gpu0", VM, current).unwrap();
    ledger.release(VM).unwrap();

    assert_eq!(
        ledger.assign_from_host(DESKTOP_VM, vec![assignment("gpu0")], &[cancelled]),
        Err(DeviceAssignmentError::ReservedForHost("gpu0".into()))
    );
    assert_eq!(ledger.owner("gpu0"), None);
    assert!(ledger.is_host_ready("gpu0"));

    ledger
        .assign_from_host(DESKTOP_VM, vec![assignment("gpu0")], &[current])
        .unwrap();
}

#[test]
fn takeover_requires_the_previous_vm_to_release_first() {
    let mut ledger = ledger();
    let id = demand(&mut ledger, "gpu0", Instant::now()).id;
    ledger.confirm_quiesced("gpu0", VM, id).unwrap();

    assert_eq!(
        ledger.assign_from_host(DESKTOP_VM, vec![assignment("gpu0")], &[id]),
        Err(DeviceAssignmentError::AlreadyAssigned {
            device_id: "gpu0".into(),
            vm_id: VM,
        })
    );
    assert_eq!(ledger.owner("gpu0"), Some(VM));
    assert_eq!(ledger.assignments_for(DESKTOP_VM), None);
    assert!(ledger.is_host_ready("gpu0"));

    ledger.release(VM).unwrap();
    ledger
        .assign_from_host(DESKTOP_VM, vec![assignment("gpu0")], &[id])
        .unwrap();
    assert_eq!(ledger.owner("gpu0"), Some(DESKTOP_VM));
}
