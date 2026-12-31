// SPDX-License-Identifier: BSD-3-Clause

use fole::lifecycle::{transition, LifecycleError, VmEvent, VmState};

#[test]
fn start_requires_stopped_then_moves_to_running() {
    assert_eq!(
        transition(VmState::Stopped, VmEvent::StartRequested),
        Ok(VmState::Starting)
    );
    assert_eq!(
        transition(VmState::Starting, VmEvent::Started),
        Ok(VmState::Running)
    );
}

#[test]
fn running_vm_stops_through_stopping_state() {
    assert_eq!(
        transition(VmState::Running, VmEvent::StopRequested),
        Ok(VmState::Stopping)
    );
    assert_eq!(
        transition(VmState::Stopping, VmEvent::Stopped),
        Ok(VmState::Stopped)
    );
}

#[test]
fn rejects_starting_a_running_vm() {
    assert_eq!(
        transition(VmState::Running, VmEvent::StartRequested),
        Err(LifecycleError::InvalidTransition {
            state: VmState::Running,
            event: VmEvent::StartRequested
        })
    );
}

#[test]
fn failure_can_be_recorded_during_start_or_run() {
    assert_eq!(
        transition(VmState::Starting, VmEvent::Failed),
        Ok(VmState::Failed)
    );
    assert_eq!(
        transition(VmState::Running, VmEvent::Failed),
        Ok(VmState::Failed)
    );
}

#[test]
fn failed_vm_cannot_restart_without_reset() {
    assert_eq!(
        transition(VmState::Failed, VmEvent::StartRequested),
        Err(LifecycleError::InvalidTransition {
            state: VmState::Failed,
            event: VmEvent::StartRequested
        })
    );
}

#[test]
fn failed_live_or_uncertain_vm_can_enter_stopping() {
    assert_eq!(
        transition(VmState::Failed, VmEvent::StopRequested),
        Ok(VmState::Stopping)
    );
}

#[test]
fn reset_makes_a_failed_vm_startable_again() {
    let stopped = transition(VmState::Failed, VmEvent::ResetRequested);
    assert_eq!(stopped, Ok(VmState::Stopped));
    assert_eq!(
        transition(VmState::Stopped, VmEvent::StartRequested),
        Ok(VmState::Starting)
    );
}

#[test]
fn reset_is_rejected_unless_the_vm_failed() {
    for state in [
        VmState::Stopped,
        VmState::Starting,
        VmState::Running,
        VmState::Stopping,
    ] {
        assert_eq!(
            transition(state, VmEvent::ResetRequested),
            Err(LifecycleError::InvalidTransition {
                state,
                event: VmEvent::ResetRequested
            })
        );
    }
}
