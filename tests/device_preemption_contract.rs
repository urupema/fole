// SPDX-License-Identifier: BSD-3-Clause

use std::time::{Duration, Instant};

use fole::device::{
    DeviceAssignment, DeviceAssignmentError, DeviceAssignmentLedger, DeviceDescriptor,
    DeviceHealth, HostDemand, PreemptionAction, PreemptionError, MAX_CHECKPOINT_GRACE,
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
