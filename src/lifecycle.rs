// SPDX-License-Identifier: BSD-3-Clause

/// Observable lifecycle state of a managed virtual machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Failed,
}

/// Event reported by a caller or hypervisor backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmEvent {
    StartRequested,
    Started,
    StopRequested,
    Stopped,
    Failed,
    /// The owner cleared a failure after confirming that the VM is inactive.
    ResetRequested,
}

/// A lifecycle event is invalid for the current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleError {
    InvalidTransition { state: VmState, event: VmEvent },
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidTransition { state, event } => {
                write!(
                    formatter,
                    "event {event:?} is invalid while VM is {state:?}"
                )
            }
        }
    }
}

impl std::error::Error for LifecycleError {}

/// Applies one lifecycle event and returns the next state.
///
/// Backend I/O is outside this pure state transition. Callers should update
/// their managed state only after the backend reports the corresponding event.
pub fn transition(state: VmState, event: VmEvent) -> Result<VmState, LifecycleError> {
    match (state, event) {
        (VmState::Stopped, VmEvent::StartRequested) => Ok(VmState::Starting),
        (VmState::Starting, VmEvent::Started) => Ok(VmState::Running),
        (VmState::Starting, VmEvent::StopRequested) => Ok(VmState::Stopping),
        (VmState::Running, VmEvent::StopRequested) => Ok(VmState::Stopping),
        // A failed state can be stale after a backend error or state recovery.
        // The manager must confirm liveness before treating it as inactive.
        (VmState::Failed, VmEvent::StopRequested) => Ok(VmState::Stopping),
        (VmState::Stopping, VmEvent::Stopped) => Ok(VmState::Stopped),
        (VmState::Failed, VmEvent::ResetRequested) => Ok(VmState::Stopped),
        (VmState::Starting | VmState::Running | VmState::Stopping, VmEvent::Failed) => {
            Ok(VmState::Failed)
        }
        _ => Err(LifecycleError::InvalidTransition { state, event }),
    }
}
