// SPDX-License-Identifier: BSD-3-Clause

//! Runtime authorization decisions and credential invalidation contracts.

/// Current authorization state reported by a consumer's lease controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizationDecision {
    /// The VM's current authorization lease remains valid.
    Valid,
    /// The last valid lease reached its expiry time.
    Expired,
    /// An explicit revocation was received.
    Revoked,
}

/// Consumer-owned source of runtime authorization decisions.
///
/// Implementations retain lease expiry state and decide whether an existing
/// lease remains valid while remote services are unavailable. Fole does not
/// prescribe transport, time source, or persistence for that state.
pub trait RuntimeAuthorizationController: Send {
    /// Returns the current decision for one VM identity.
    fn decision(&mut self, vm_id: u64) -> Result<AuthorizationDecision, String>;
}

/// Consumer-owned operation that makes VM credentials unusable.
pub trait CredentialInvalidator {
    /// Invalidates credentials associated with one VM identity.
    fn invalidate(&mut self, vm_id: u64) -> Result<(), String>;
}

/// Monotonic time source used to evaluate local authorization leases.
pub trait LeaseClock: Send {
    /// Returns the current monotonic instant.
    fn now(&self) -> std::time::Instant;
}

/// Host monotonic clock implementation.
#[derive(Debug, Default)]
pub struct SystemLeaseClock;

impl LeaseClock for SystemLeaseClock {
    fn now(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
}

#[derive(Debug, Clone, Copy)]
enum LeaseRecord {
    Granted { expires_at: std::time::Instant },
    Revoked,
}

/// Error returned when a lease cannot be represented safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseError {
    /// Authorization must have a positive lifetime.
    ZeroDuration,
    /// The requested duration exceeds the clock's representable range.
    DeadlineOutOfRange,
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ZeroDuration => {
                formatter.write_str("authorization lease duration must be positive")
            }
            Self::DeadlineOutOfRange => {
                formatter.write_str("authorization lease deadline is out of range")
            }
        }
    }
}

impl std::error::Error for LeaseError {}

/// In-process lease controller that remains valid during outages only until
/// the last locally installed lease expires.
///
/// A missing lease is expired. Records are intentionally not persisted, so a
/// process restart requires a consumer to validate and install a fresh lease.
/// The consumer is responsible for authenticating lease grants before calling
/// [`grant_for`](Self::grant_for).
pub struct LeaseAuthorizationController<C = SystemLeaseClock> {
    clock: C,
    leases: std::collections::BTreeMap<u64, LeaseRecord>,
}

impl Default for LeaseAuthorizationController<SystemLeaseClock> {
    fn default() -> Self {
        Self {
            clock: SystemLeaseClock,
            leases: std::collections::BTreeMap::new(),
        }
    }
}

impl<C: LeaseClock> LeaseAuthorizationController<C> {
    /// Creates an empty controller with an injected monotonic clock.
    pub fn with_clock(clock: C) -> Self {
        Self {
            clock,
            leases: std::collections::BTreeMap::new(),
        }
    }

    /// Installs or renews a previously authenticated lease for a positive duration.
    pub fn grant_for(
        &mut self,
        vm_id: u64,
        duration: std::time::Duration,
    ) -> Result<(), LeaseError> {
        if duration.is_zero() {
            return Err(LeaseError::ZeroDuration);
        }
        let expires_at = self
            .clock
            .now()
            .checked_add(duration)
            .ok_or(LeaseError::DeadlineOutOfRange)?;
        self.leases
            .insert(vm_id, LeaseRecord::Granted { expires_at });
        Ok(())
    }

    /// Marks a VM lease revoked until a new authenticated lease is installed.
    pub fn revoke(&mut self, vm_id: u64) {
        self.leases.insert(vm_id, LeaseRecord::Revoked);
    }
}

impl<C: LeaseClock> RuntimeAuthorizationController for LeaseAuthorizationController<C> {
    fn decision(&mut self, vm_id: u64) -> Result<AuthorizationDecision, String> {
        Ok(match self.leases.get(&vm_id) {
            Some(LeaseRecord::Granted { expires_at }) if self.clock.now() < *expires_at => {
                AuthorizationDecision::Valid
            }
            Some(LeaseRecord::Revoked) => AuthorizationDecision::Revoked,
            None | Some(LeaseRecord::Granted { .. }) => AuthorizationDecision::Expired,
        })
    }
}
