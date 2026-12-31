// SPDX-License-Identifier: BSD-3-Clause

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use fole::{
    authorization::{
        AuthorizationDecision, CredentialInvalidator, LeaseAuthorizationController, LeaseClock,
        RuntimeAuthorizationController,
    },
    capabilities::IsolationProfile,
    lifecycle::VmState,
    manager::{
        AuthorizationEnforcementError, AuthorizedStartError, HypervisorError, HypervisorManager,
        VmBackend,
    },
    reservation::ResourceLedger,
    VmConfig,
};

#[derive(Default)]
struct Backend {
    active: bool,
    fail_immediate_stop: bool,
    fail_start: bool,
    start_calls: Vec<u64>,
    events: Rc<RefCell<Vec<&'static str>>>,
}

impl VmBackend for Backend {
    fn start(
        &mut self,
        vm_id: u64,
        _config: VmConfig,
        _profile: IsolationProfile,
        _storage: &[fole::storage::StorageAttachment],
        _networks: &[fole::network::NetworkAttachment],
        _devices: &[fole::device::DeviceAssignment],
    ) -> Result<(), String> {
        self.start_calls.push(vm_id);
        if self.fail_start {
            return Err("backend could not launch".into());
        }
        self.active = true;
        Ok(())
    }

    fn stop(&mut self, _vm_id: u64) -> Result<(), String> {
        self.events.borrow_mut().push("stop-gracefully");
        self.active = false;
        Ok(())
    }

    fn stop_immediately(&mut self, _vm_id: u64) -> Result<(), String> {
        self.events.borrow_mut().push("stop-immediately");
        if self.fail_immediate_stop {
            return Err("backend could not confirm shutdown".into());
        }
        self.active = false;
        Ok(())
    }

    fn check_running(&mut self, _vm_id: u64) -> Result<bool, String> {
        Ok(self.active)
    }
}

struct Invalidator {
    events: Rc<RefCell<Vec<&'static str>>>,
    fail: bool,
}

struct FixedController(Result<AuthorizationDecision, String>);

impl RuntimeAuthorizationController for FixedController {
    fn decision(&mut self, _vm_id: u64) -> Result<AuthorizationDecision, String> {
        self.0.clone()
    }
}

impl CredentialInvalidator for Invalidator {
    fn invalidate(&mut self, _vm_id: u64) -> Result<(), String> {
        self.events.borrow_mut().push("invalidate");
        if self.fail {
            Err("credential service unavailable".into())
        } else {
            Ok(())
        }
    }
}

fn manager() -> (HypervisorManager<Backend>, Rc<RefCell<Vec<&'static str>>>) {
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut manager = stopped_manager(Backend {
        events: Rc::clone(&events),
        ..Backend::default()
    });
    manager.start(17).unwrap();
    (manager, events)
}

/// A manager with VM 17 registered but never started.
fn stopped_manager(backend: Backend) -> HypervisorManager<Backend> {
    let mut manager = HypervisorManager::new(
        backend,
        ResourceLedger::new(VmConfig {
            vcpus: 4,
            memory_mib: 4096,
        }),
    );
    manager
        .register(
            17,
            VmConfig {
                vcpus: 2,
                memory_mib: 2048,
            },
        )
        .unwrap();
    manager
}

#[test]
fn expired_lease_stops_the_vm_without_invalidating_credentials() {
    let (mut manager, events) = manager();
    let mut invalidator = Invalidator {
        events: Rc::clone(&events),
        fail: false,
    };

    manager
        .apply_authorization_decision(17, AuthorizationDecision::Expired, &mut invalidator)
        .unwrap();

    assert_eq!(&*events.borrow(), &["stop-immediately"]);
    assert_eq!(manager.resources().available().vcpus, 4);
}

#[test]
fn revocation_invalidates_credentials_before_stopping_the_vm() {
    let (mut manager, events) = manager();
    let mut invalidator = Invalidator {
        events: Rc::clone(&events),
        fail: false,
    };

    manager
        .apply_authorization_decision(17, AuthorizationDecision::Revoked, &mut invalidator)
        .unwrap();

    assert_eq!(&*events.borrow(), &["invalidate", "stop-immediately"]);
    assert_eq!(manager.resources().available().vcpus, 4);
}

#[test]
fn revocation_checks_a_failed_vm_before_treating_it_as_inactive() {
    let (mut manager, events) = manager();
    manager.backend_mut().active = false;
    assert_eq!(manager.reconcile(17), Ok(VmState::Failed));
    manager.backend_mut().active = true;
    let mut invalidator = Invalidator {
        events: Rc::clone(&events),
        fail: false,
    };

    manager
        .apply_authorization_decision(17, AuthorizationDecision::Revoked, &mut invalidator)
        .unwrap();

    assert_eq!(&*events.borrow(), &["invalidate", "stop-immediately"]);
    assert!(!manager.backend().active);
    assert_eq!(manager.state(17), Some(VmState::Stopped));
}

#[test]
fn revocation_still_attempts_vm_stop_when_credential_invalidation_fails() {
    let (mut manager, events) = manager();
    let mut invalidator = Invalidator {
        events: Rc::clone(&events),
        fail: true,
    };

    assert_eq!(
        manager.apply_authorization_decision(17, AuthorizationDecision::Revoked, &mut invalidator,),
        Err(AuthorizationEnforcementError {
            authorization_check: None,
            credential_invalidation: Some("credential service unavailable".into()),
            vm_shutdown: None,
        })
    );
    assert_eq!(&*events.borrow(), &["invalidate", "stop-immediately"]);
    assert_eq!(manager.resources().available().vcpus, 4);
}

#[test]
fn valid_authorization_leaves_the_vm_running() {
    let (mut manager, events) = manager();
    let mut invalidator = Invalidator {
        events: Rc::clone(&events),
        fail: false,
    };

    let mut controller = FixedController(Ok(AuthorizationDecision::Valid));
    manager
        .reconcile_authorization(17, &mut controller, &mut invalidator)
        .unwrap();

    assert!(events.borrow().is_empty());
    assert_eq!(manager.resources().available().vcpus, 2);
}

#[test]
fn controller_error_stops_the_vm_when_authorization_state_is_unknown() {
    let (mut manager, events) = manager();
    let mut invalidator = Invalidator {
        events: Rc::clone(&events),
        fail: false,
    };
    let mut controller = FixedController(Err("controller unavailable".into()));

    assert_eq!(
        manager.reconcile_authorization(17, &mut controller, &mut invalidator),
        Err(AuthorizationEnforcementError {
            authorization_check: Some("controller unavailable".into()),
            credential_invalidation: None,
            vm_shutdown: None,
        })
    );
    assert_eq!(&*events.borrow(), &["stop-immediately"]);
    assert_eq!(manager.resources().available().vcpus, 4);
}

#[test]
fn controller_error_and_failed_shutdown_keep_resources_reserved() {
    let events = Rc::new(RefCell::new(Vec::new()));
    let backend = Backend {
        active: true,
        fail_immediate_stop: true,
        events: Rc::clone(&events),
        ..Backend::default()
    };
    let mut manager = HypervisorManager::new(
        backend,
        ResourceLedger::new(VmConfig {
            vcpus: 4,
            memory_mib: 4096,
        }),
    );
    manager
        .register(
            17,
            VmConfig {
                vcpus: 2,
                memory_mib: 2048,
            },
        )
        .unwrap();
    manager.start(17).unwrap();
    let mut invalidator = Invalidator {
        events: Rc::clone(&events),
        fail: false,
    };
    let mut controller = FixedController(Err("controller unavailable".into()));

    assert_eq!(
        manager.reconcile_authorization(17, &mut controller, &mut invalidator),
        Err(AuthorizationEnforcementError {
            authorization_check: Some("controller unavailable".into()),
            credential_invalidation: None,
            vm_shutdown: Some(fole::manager::HypervisorError::Backend(
                "backend could not confirm shutdown".into()
            )),
        })
    );
    assert_eq!(&*events.borrow(), &["stop-immediately"]);
    assert_eq!(manager.resources().available().vcpus, 2);
}

struct PerVmController {
    checked: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
}

impl RuntimeAuthorizationController for PerVmController {
    fn decision(&mut self, vm_id: u64) -> Result<AuthorizationDecision, String> {
        self.checked.lock().unwrap().push(vm_id);
        if vm_id == 17 {
            Err("lease state unavailable".into())
        } else {
            Ok(AuthorizationDecision::Valid)
        }
    }
}

#[test]
fn batch_reconciliation_checks_every_vm_and_reports_failures_by_identity() {
    let (mut manager, events) = manager();
    manager
        .register(
            18,
            VmConfig {
                vcpus: 2,
                memory_mib: 2048,
            },
        )
        .unwrap();
    manager.start(18).unwrap();
    let checked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut controller = PerVmController {
        checked: std::sync::Arc::clone(&checked),
    };
    let mut invalidator = Invalidator {
        events: Rc::clone(&events),
        fail: false,
    };

    let error = manager
        .reconcile_all_authorization(&mut controller, &mut invalidator)
        .unwrap_err();

    assert_eq!(&*checked.lock().unwrap(), &[17, 18]);
    assert_eq!(error.failures.len(), 1);
    assert_eq!(
        error
            .failures
            .get(&17)
            .unwrap()
            .authorization_check
            .as_deref(),
        Some("lease state unavailable")
    );
    assert_eq!(&*events.borrow(), &["stop-immediately"]);
    assert_eq!(manager.resources().available().vcpus, 2);
}

#[derive(Clone)]
struct ManualClock(Arc<Mutex<Instant>>);

impl LeaseClock for ManualClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}

/// Requests an authorized start of VM 17 and checks that a refusal had no effect.
fn assert_start_refused(
    controller: &mut dyn RuntimeAuthorizationController,
    expected: AuthorizedStartError,
) {
    let mut manager = stopped_manager(Backend::default());

    let result = manager.start_authorized(17, controller);

    assert!(
        manager.backend().start_calls.is_empty(),
        "backend start was called without a valid authorization"
    );
    assert_eq!(result, Err(expected));
    assert_eq!(manager.state(17), Some(VmState::Stopped));
    assert_eq!(manager.resources().available().vcpus, 4);
}

#[test]
fn authorized_start_refuses_a_missing_lease() {
    assert_start_refused(
        &mut LeaseAuthorizationController::default(),
        AuthorizedStartError::Denied(AuthorizationDecision::Expired),
    );
}

#[test]
fn authorized_start_refuses_an_expired_lease() {
    let now = Arc::new(Mutex::new(Instant::now()));
    let mut controller = LeaseAuthorizationController::with_clock(ManualClock(Arc::clone(&now)));
    controller.grant_for(17, Duration::from_secs(10)).unwrap();
    *now.lock().unwrap() += Duration::from_secs(10);

    assert_start_refused(
        &mut controller,
        AuthorizedStartError::Denied(AuthorizationDecision::Expired),
    );
}

#[test]
fn authorized_start_refuses_a_revoked_lease() {
    let mut controller = LeaseAuthorizationController::default();
    controller.grant_for(17, Duration::from_secs(60)).unwrap();
    controller.revoke(17);

    assert_start_refused(
        &mut controller,
        AuthorizedStartError::Denied(AuthorizationDecision::Revoked),
    );
}

#[test]
fn authorized_start_refuses_when_the_controller_fails() {
    assert_start_refused(
        &mut FixedController(Err("controller unavailable".into())),
        AuthorizedStartError::Controller("controller unavailable".into()),
    );
}

#[test]
fn authorized_start_launches_only_the_vm_holding_a_valid_lease() {
    let mut manager = stopped_manager(Backend::default());
    manager
        .register(
            18,
            VmConfig {
                vcpus: 2,
                memory_mib: 2048,
            },
        )
        .unwrap();
    let mut controller = LeaseAuthorizationController::default();
    controller.grant_for(18, Duration::from_secs(60)).unwrap();

    assert_eq!(
        manager.start_authorized(17, &mut controller),
        Err(AuthorizedStartError::Denied(AuthorizationDecision::Expired))
    );
    assert_eq!(manager.start_authorized(18, &mut controller), Ok(()));

    assert_eq!(manager.backend().start_calls, [18]);
    assert_eq!(manager.state(17), Some(VmState::Stopped));
    assert_eq!(manager.state(18), Some(VmState::Running));
}

#[test]
fn authorized_start_reports_backend_failure_as_a_start_error() {
    let mut manager = stopped_manager(Backend {
        fail_start: true,
        ..Backend::default()
    });

    assert_eq!(
        manager.start_authorized(17, &mut FixedController(Ok(AuthorizationDecision::Valid))),
        Err(AuthorizedStartError::Start(HypervisorError::Backend(
            "backend could not launch".into()
        )))
    );
    assert_eq!(manager.backend().start_calls, [17]);
    assert_eq!(manager.state(17), Some(VmState::Failed));
    assert_eq!(manager.resources().available().vcpus, 4);
}

#[test]
fn authorized_start_reports_manager_rejection_as_a_start_error() {
    let mut manager = stopped_manager(Backend::default());

    assert_eq!(
        manager.start_authorized(99, &mut FixedController(Ok(AuthorizationDecision::Valid))),
        Err(AuthorizedStartError::Start(HypervisorError::UnknownVm {
            vm_id: 99
        }))
    );
    assert!(manager.backend().start_calls.is_empty());
}

#[test]
fn refused_authorized_start_does_not_stop_a_running_vm() {
    let (mut manager, events) = manager();

    assert_eq!(
        manager.start_authorized(17, &mut FixedController(Ok(AuthorizationDecision::Revoked))),
        Err(AuthorizedStartError::Denied(AuthorizationDecision::Revoked))
    );
    assert!(events.borrow().is_empty());
    assert_eq!(manager.state(17), Some(VmState::Running));
}

#[test]
fn reset_does_not_authorize_the_next_start() {
    let (mut manager, _) = manager();
    manager.backend_mut().active = false;
    assert_eq!(manager.reconcile(17), Ok(VmState::Failed));
    let mut controller = LeaseAuthorizationController::default();
    controller.grant_for(17, Duration::from_secs(60)).unwrap();
    controller.revoke(17);

    manager.reset_failed(17).unwrap();

    assert_eq!(
        manager.start_authorized(17, &mut controller),
        Err(AuthorizedStartError::Denied(AuthorizationDecision::Revoked))
    );
    assert_eq!(
        manager.start_authorized(17, &mut LeaseAuthorizationController::default()),
        Err(AuthorizedStartError::Denied(AuthorizationDecision::Expired))
    );
    assert_eq!(
        manager.start_authorized(17, &mut FixedController(Err("unavailable".into()))),
        Err(AuthorizedStartError::Controller("unavailable".into()))
    );
    assert_eq!(manager.backend().start_calls, [17], "only the first start");
    assert_eq!(manager.state(17), Some(VmState::Stopped));

    controller.grant_for(17, Duration::from_secs(60)).unwrap();
    assert_eq!(manager.start_authorized(17, &mut controller), Ok(()));
    assert_eq!(manager.state(17), Some(VmState::Running));
}

#[test]
fn revocation_still_stops_a_vm_restarted_after_reset() {
    let (mut manager, events) = manager();
    manager.backend_mut().active = false;
    assert_eq!(manager.reconcile(17), Ok(VmState::Failed));
    manager.reset_failed(17).unwrap();
    let mut controller = LeaseAuthorizationController::default();
    controller.grant_for(17, Duration::from_secs(60)).unwrap();
    manager.start_authorized(17, &mut controller).unwrap();
    controller.revoke(17);
    let mut invalidator = Invalidator {
        events: Rc::clone(&events),
        fail: false,
    };

    manager
        .reconcile_authorization(17, &mut controller, &mut invalidator)
        .unwrap();

    assert_eq!(*events.borrow(), ["invalidate", "stop-immediately"]);
    assert_eq!(manager.state(17), Some(VmState::Stopped));
}
