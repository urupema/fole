// SPDX-License-Identifier: BSD-3-Clause

use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use fole::authorization::{
    AuthorizationDecision, LeaseAuthorizationController, LeaseClock, RuntimeAuthorizationController,
};

#[derive(Debug, Clone)]
struct TestClock(Arc<Mutex<Instant>>);

impl TestClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn advance(&self, duration: std::time::Duration) {
        let mut now = self.0.lock().unwrap();
        *now += duration;
    }
}

impl LeaseClock for TestClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}

#[test]
fn missing_lease_is_expired_by_default() {
    let mut controller = LeaseAuthorizationController::with_clock(TestClock::new());

    assert_eq!(
        controller.decision(7).unwrap(),
        AuthorizationDecision::Expired
    );
}

#[test]
fn lease_remains_valid_until_its_monotonic_deadline() {
    let clock = TestClock::new();
    let mut controller = LeaseAuthorizationController::with_clock(clock);
    controller
        .grant_for(7, std::time::Duration::from_secs(30))
        .unwrap();

    assert_eq!(
        controller.decision(7).unwrap(),
        AuthorizationDecision::Valid
    );
}

#[test]
fn lease_expires_at_its_deadline_even_without_a_remote_decision() {
    let clock = TestClock::new();
    let mut controller = LeaseAuthorizationController::with_clock(clock.clone());
    controller
        .grant_for(7, std::time::Duration::from_secs(30))
        .unwrap();
    clock.advance(std::time::Duration::from_secs(30));
    assert_eq!(
        controller.decision(7).unwrap(),
        AuthorizationDecision::Expired
    );
}

#[test]
fn explicit_revocation_remains_revoked_until_a_new_lease_is_granted() {
    let mut controller = LeaseAuthorizationController::with_clock(TestClock::new());
    controller
        .grant_for(7, std::time::Duration::from_secs(30))
        .unwrap();
    controller.revoke(7);

    assert_eq!(
        controller.decision(7).unwrap(),
        AuthorizationDecision::Revoked
    );
    controller
        .grant_for(7, std::time::Duration::from_secs(30))
        .unwrap();
    assert_eq!(
        controller.decision(7).unwrap(),
        AuthorizationDecision::Valid
    );
}

#[test]
fn zero_length_lease_is_rejected() {
    let mut controller = LeaseAuthorizationController::default();

    assert!(controller.grant_for(7, std::time::Duration::ZERO).is_err());
    assert_eq!(
        controller.decision(7).unwrap(),
        AuthorizationDecision::Expired
    );
}

#[test]
fn unrepresentable_lease_deadline_is_rejected_without_installing_a_lease() {
    let mut controller = LeaseAuthorizationController::default();

    assert_eq!(
        controller.grant_for(7, std::time::Duration::MAX),
        Err(fole::authorization::LeaseError::DeadlineOutOfRange)
    );
    assert_eq!(
        controller.decision(7).unwrap(),
        AuthorizationDecision::Expired
    );
}
