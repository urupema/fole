// SPDX-License-Identifier: BSD-3-Clause

use std::{cell::RefCell, rc::Rc};

use fole::{
    authorization::{AuthorizationDecision, CredentialInvalidator, RuntimeAuthorizationController},
    capabilities::IsolationProfile,
    manager::{AuthorizationEnforcementError, HypervisorManager, VmBackend},
    reservation::ResourceLedger,
    VmConfig,
};

#[derive(Default)]
struct Backend {
    active: bool,
    fail_immediate_stop: bool,
    events: Rc<RefCell<Vec<&'static str>>>,
}

impl VmBackend for Backend {
    fn start(
        &mut self,
        _vm_id: u64,
        _config: VmConfig,
        _profile: IsolationProfile,
        _storage: &[fole::storage::StorageAttachment],
        _networks: &[fole::network::NetworkAttachment],
        _devices: &[fole::device::DeviceAssignment],
    ) -> Result<(), String> {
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
    let backend = Backend {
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
    (manager, events)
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
