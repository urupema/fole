// SPDX-License-Identifier: BSD-3-Clause

//! Recovery of persisted active VMs gated by runtime authorization.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use fole::{
    authorization::{
        AuthorizationDecision, CredentialInvalidator, LeaseAuthorizationController,
        RuntimeAuthorizationController,
    },
    capabilities::IsolationProfile,
    device::{DeviceAssignment, DeviceAssignmentLedger},
    device_policy::DeviceProfile,
    lifecycle::VmState,
    manager::{
        AuthorizedRecovery, AuthorizedRecoveryError, AuthorizedRecoveryFailure, HypervisorError,
        HypervisorManager, VmBackend,
    },
    persistence::{ManagerSnapshot, ManagerStore, StoreError, VmSnapshot},
    reservation::{ReservationError, ResourceLedger},
    VmConfig,
};

type Events = Rc<RefCell<Vec<String>>>;

const VM_CONFIG: VmConfig = VmConfig {
    vcpus: 1,
    memory_mib: 512,
};

fn capacity(vms: u32) -> VmConfig {
    VmConfig {
        vcpus: vms,
        memory_mib: 512 * u64::from(vms),
    }
}

#[derive(Clone, Default)]
struct Store {
    snapshot: Rc<RefCell<Option<ManagerSnapshot>>>,
    fail_save: bool,
}

impl Store {
    fn with_vms(vms: &[(u64, VmState)]) -> Self {
        let vms = vms
            .iter()
            .map(|&(vm_id, state)| VmSnapshot {
                vm_id,
                config: VM_CONFIG,
                profile: IsolationProfile::Standard,
                state,
                storage_attachments: Vec::new(),
                network_attachments: Vec::new(),
                device_assignments: Vec::new(),
                device_profile: DeviceProfile::Headless,
            })
            .collect();
        Self {
            snapshot: Rc::new(RefCell::new(Some(ManagerSnapshot { vms }))),
            fail_save: false,
        }
    }

    fn state(&self, vm_id: u64) -> VmState {
        let snapshot = self.snapshot.borrow();
        let vms = &snapshot.as_ref().unwrap().vms;
        vms.iter().find(|vm| vm.vm_id == vm_id).unwrap().state
    }
}

impl ManagerStore for Store {
    fn load(&mut self) -> Result<Option<ManagerSnapshot>, StoreError> {
        Ok(self.snapshot.borrow().clone())
    }

    fn save(&mut self, snapshot: &ManagerSnapshot) -> Result<(), StoreError> {
        if self.fail_save {
            return Err(StoreError::Io("injected write failure".into()));
        }
        *self.snapshot.borrow_mut() = Some(snapshot.clone());
        Ok(())
    }
}

#[derive(Default)]
struct Backend {
    active: BTreeSet<u64>,
    unknown_liveness: BTreeSet<u64>,
    fail_stop: BTreeSet<u64>,
    events: Events,
}

impl Backend {
    fn running(vm_ids: &[u64]) -> Self {
        Self {
            active: vm_ids.iter().copied().collect(),
            ..Self::default()
        }
    }
}

impl VmBackend for Backend {
    fn validate_devices(
        &self,
        _vm_id: u64,
        _assignments: &[DeviceAssignment],
    ) -> Result<(), String> {
        Ok(())
    }

    fn start(
        &mut self,
        _vm_id: u64,
        _config: VmConfig,
        _profile: IsolationProfile,
        _storage: &[fole::storage::StorageAttachment],
        _networks: &[fole::network::NetworkAttachment],
        _devices: &[DeviceAssignment],
    ) -> Result<(), String> {
        panic!("recovery must not start a VM");
    }

    fn stop(&mut self, _vm_id: u64) -> Result<(), String> {
        panic!("recovery must not allow a guest grace period");
    }

    fn stop_immediately(&mut self, vm_id: u64) -> Result<(), String> {
        self.events.borrow_mut().push(format!("stop {vm_id}"));
        if self.fail_stop.contains(&vm_id) {
            return Err("stop unconfirmed".into());
        }
        self.active.remove(&vm_id);
        Ok(())
    }

    fn check_running(&mut self, vm_id: u64) -> Result<bool, String> {
        if self.unknown_liveness.contains(&vm_id) {
            return Err("liveness unknown".into());
        }
        Ok(self.active.contains(&vm_id))
    }
}

/// Answers with a fixed result per VM and panics for a VM it does not expect.
struct Controller(BTreeMap<u64, Result<AuthorizationDecision, String>>);

impl Controller {
    fn new<const N: usize>(decisions: [(u64, Result<AuthorizationDecision, &str>); N]) -> Self {
        Self(
            decisions
                .into_iter()
                .map(|(vm_id, decision)| (vm_id, decision.map_err(String::from)))
                .collect(),
        )
    }
}

impl RuntimeAuthorizationController for Controller {
    fn decision(&mut self, vm_id: u64) -> Result<AuthorizationDecision, String> {
        self.0[&vm_id].clone()
    }
}

#[derive(Default)]
struct Invalidator {
    events: Events,
    fail: bool,
}

impl CredentialInvalidator for Invalidator {
    fn invalidate(&mut self, vm_id: u64) -> Result<(), String> {
        self.events.borrow_mut().push(format!("invalidate {vm_id}"));
        if self.fail {
            Err("credential store unavailable".into())
        } else {
            Ok(())
        }
    }
}

/// Recovers with capacity for four VMs and an invalidator sharing the event log.
fn recover(
    backend: Backend,
    store: &Store,
    controller: &mut dyn RuntimeAuthorizationController,
    fail_invalidation: bool,
) -> AuthorizedRecovery<Backend> {
    let mut invalidator = Invalidator {
        events: Rc::clone(&backend.events),
        fail: fail_invalidation,
    };
    HypervisorManager::with_store_and_authorization(
        backend,
        ResourceLedger::new(capacity(4)),
        Box::new(store.clone()),
        None,
        controller,
        &mut invalidator,
    )
    .unwrap_or_else(|error| panic!("{error}"))
}

fn events(manager: &HypervisorManager<Backend>) -> Vec<String> {
    manager.backend().events.borrow().clone()
}

#[test]
fn valid_authorization_keeps_live_vms_as_ordinary_recovery_does() {
    let store = Store::with_vms(&[
        (1, VmState::Starting),
        (2, VmState::Running),
        (3, VmState::Stopping),
    ]);
    let mut controller =
        Controller::new([1, 2, 3].map(|id| (id, Ok(AuthorizationDecision::Valid))));

    let recovery = recover(Backend::running(&[1, 2, 3]), &store, &mut controller, false);

    assert!(recovery.failures.is_empty());
    assert_eq!(recovery.manager.state(1), Some(VmState::Running));
    assert_eq!(recovery.manager.state(2), Some(VmState::Running));
    assert_eq!(recovery.manager.state(3), Some(VmState::Stopping));
    assert_eq!(recovery.manager.resources().available(), capacity(1));
    assert!(events(&recovery.manager).is_empty());
    assert_eq!(store.state(1), VmState::Running);
}

#[test]
fn missing_lease_stops_every_persisted_active_state_before_returning() {
    let store = Store::with_vms(&[
        (1, VmState::Starting),
        (2, VmState::Running),
        (3, VmState::Stopping),
    ]);

    let recovery = recover(
        Backend::running(&[1, 2, 3]),
        &store,
        &mut LeaseAuthorizationController::default(),
        false,
    );

    assert!(recovery.failures.is_empty());
    assert!(recovery.manager.backend().active.is_empty());
    assert_eq!(events(&recovery.manager), ["stop 1", "stop 2", "stop 3"]);
    for vm_id in [1, 2, 3] {
        assert_eq!(recovery.manager.state(vm_id), Some(VmState::Stopped));
        assert_eq!(store.state(vm_id), VmState::Stopped);
    }
    assert_eq!(recovery.manager.resources().available(), capacity(4));
}

#[test]
fn only_the_vm_holding_a_lease_survives_recovery() {
    let store = Store::with_vms(&[(1, VmState::Running), (2, VmState::Running)]);
    let mut controller = LeaseAuthorizationController::default();
    controller.grant_for(2, Duration::from_secs(60)).unwrap();

    let recovery = recover(Backend::running(&[1, 2]), &store, &mut controller, false);

    assert_eq!(recovery.manager.state(1), Some(VmState::Stopped));
    assert_eq!(recovery.manager.state(2), Some(VmState::Running));
    assert_eq!(recovery.manager.backend().active, BTreeSet::from([2]));
    assert_eq!(recovery.manager.resources().available(), capacity(3));
}

#[test]
fn revocation_invalidates_credentials_before_the_stop() {
    let store = Store::with_vms(&[(1, VmState::Running)]);
    let mut controller = Controller::new([(1, Ok(AuthorizationDecision::Revoked))]);

    let recovery = recover(Backend::running(&[1]), &store, &mut controller, false);

    assert!(recovery.failures.is_empty());
    assert_eq!(events(&recovery.manager), ["invalidate 1", "stop 1"]);
    assert_eq!(recovery.manager.state(1), Some(VmState::Stopped));
}

#[test]
fn failed_invalidation_is_reported_and_does_not_prevent_the_stop() {
    let store = Store::with_vms(&[(1, VmState::Running)]);
    let mut controller = Controller::new([(1, Ok(AuthorizationDecision::Revoked))]);

    let recovery = recover(Backend::running(&[1]), &store, &mut controller, true);

    assert_eq!(
        recovery.failures,
        BTreeMap::from([(
            1,
            AuthorizedRecoveryFailure {
                credential_invalidation: Some("credential store unavailable".into()),
                ..Default::default()
            }
        )])
    );
    assert!(recovery.manager.backend().active.is_empty());
    assert_eq!(recovery.manager.state(1), Some(VmState::Stopped));
    assert_eq!(recovery.manager.resources().available(), capacity(4));
}

#[test]
fn revocation_invalidates_credentials_of_a_vm_that_already_exited() {
    let store = Store::with_vms(&[(1, VmState::Running), (2, VmState::Stopping)]);
    let mut controller = Controller::new([1, 2].map(|id| (id, Ok(AuthorizationDecision::Revoked))));

    let recovery = recover(Backend::default(), &store, &mut controller, false);

    assert_eq!(events(&recovery.manager), ["invalidate 1", "invalidate 2"]);
    assert_eq!(recovery.manager.state(1), Some(VmState::Failed));
    assert_eq!(recovery.manager.state(2), Some(VmState::Stopped));
    assert_eq!(recovery.manager.resources().available(), capacity(4));
}

#[test]
fn revocation_checks_a_persisted_failed_vm_and_stops_it_if_it_is_live() {
    let store = Store::with_vms(&[(1, VmState::Failed)]);
    let mut controller = Controller::new([(1, Ok(AuthorizationDecision::Revoked))]);

    let recovery = recover(Backend::running(&[1]), &store, &mut controller, false);

    assert_eq!(events(&recovery.manager), ["invalidate 1", "stop 1"]);
    assert!(recovery.manager.backend().active.is_empty());
    assert_eq!(recovery.manager.state(1), Some(VmState::Stopped));
    assert_eq!(store.state(1), VmState::Stopped);
}

#[test]
fn controller_failure_stops_the_vm_and_later_vms_are_still_checked() {
    let store = Store::with_vms(&[(1, VmState::Running), (2, VmState::Running)]);
    let mut controller = Controller::new([
        (1, Err("controller unavailable")),
        (2, Ok(AuthorizationDecision::Expired)),
    ]);

    let recovery = recover(Backend::running(&[1, 2]), &store, &mut controller, false);

    assert_eq!(
        recovery.failures,
        BTreeMap::from([(
            1,
            AuthorizedRecoveryFailure {
                authorization_check: Some("controller unavailable".into()),
                ..Default::default()
            }
        )])
    );
    assert_eq!(events(&recovery.manager), ["stop 1", "stop 2"]);
    assert_eq!(recovery.manager.state(1), Some(VmState::Stopped));
    assert_eq!(recovery.manager.state(2), Some(VmState::Stopped));
}

#[test]
fn unconfirmed_stop_stays_reserved_and_can_be_retried_through_the_manager() {
    let store = Store::with_vms(&[(1, VmState::Running)]);
    let mut backend = Backend::running(&[1]);
    backend.fail_stop.insert(1);
    let mut controller = LeaseAuthorizationController::default();

    let AuthorizedRecovery {
        mut manager,
        failures,
    } = recover(backend, &store, &mut controller, false);

    assert_eq!(
        failures,
        BTreeMap::from([(
            1,
            AuthorizedRecoveryFailure {
                vm_shutdown: Some("stop unconfirmed".into()),
                ..Default::default()
            }
        )])
    );
    assert_eq!(manager.state(1), Some(VmState::Stopping));
    assert_eq!(store.state(1), VmState::Stopping);
    assert_eq!(manager.resources().available(), capacity(3));

    manager.backend_mut().fail_stop.clear();
    assert_eq!(
        manager.reconcile_authorization(1, &mut controller, &mut Invalidator::default()),
        Ok(())
    );
    assert!(manager.backend().active.is_empty());
    assert_eq!(manager.state(1), Some(VmState::Stopped));
    assert_eq!(manager.resources().available(), capacity(4));
}

#[test]
fn unknown_liveness_stops_even_an_authorized_vm_and_later_vms_are_still_checked() {
    let store = Store::with_vms(&[
        (1, VmState::Running),
        (2, VmState::Running),
        (3, VmState::Running),
    ]);
    let mut backend = Backend::running(&[1, 2, 3]);
    backend.unknown_liveness.extend([1, 2]);
    backend.fail_stop.insert(2);
    let mut controller = Controller::new([
        (1, Ok(AuthorizationDecision::Valid)),
        (2, Ok(AuthorizationDecision::Valid)),
        (3, Ok(AuthorizationDecision::Expired)),
    ]);

    let recovery = recover(backend, &store, &mut controller, false);

    assert_eq!(
        recovery.failures,
        BTreeMap::from([
            (
                1,
                AuthorizedRecoveryFailure {
                    liveness_check: Some("liveness unknown".into()),
                    ..Default::default()
                }
            ),
            (
                2,
                AuthorizedRecoveryFailure {
                    liveness_check: Some("liveness unknown".into()),
                    vm_shutdown: Some("stop unconfirmed".into()),
                    ..Default::default()
                }
            ),
        ])
    );
    assert_eq!(recovery.manager.state(1), Some(VmState::Failed));
    assert_eq!(recovery.manager.state(2), Some(VmState::Stopping));
    assert_eq!(recovery.manager.state(3), Some(VmState::Stopped));
    assert_eq!(recovery.manager.resources().available(), capacity(3));
}

#[test]
fn stopped_records_do_not_consult_the_controller() {
    let store = Store::with_vms(&[(1, VmState::Stopped)]);

    let recovery = recover(Backend::default(), &store, &mut Controller::new([]), false);

    assert!(recovery.failures.is_empty());
    assert_eq!(recovery.manager.state(1), Some(VmState::Stopped));
}

#[test]
fn missing_capacity_is_reported_only_after_every_unauthorized_vm_was_stopped() {
    let store = Store::with_vms(&[
        (1, VmState::Running),
        (2, VmState::Running),
        (3, VmState::Running),
    ]);
    let before = store.snapshot.borrow().clone();
    let backend = Backend::running(&[1, 2, 3]);
    let events = Rc::clone(&backend.events);
    let mut controller = Controller::new([
        (1, Ok(AuthorizationDecision::Valid)),
        (2, Ok(AuthorizationDecision::Valid)),
        (3, Ok(AuthorizationDecision::Revoked)),
    ]);

    let result = HypervisorManager::with_store_and_authorization(
        backend,
        ResourceLedger::new(capacity(1)),
        Box::new(store.clone()),
        None,
        &mut controller,
        &mut Invalidator {
            events: Rc::clone(&events),
            fail: true,
        },
    );

    assert_eq!(
        result.err(),
        Some(AuthorizedRecoveryError {
            error: HypervisorError::Reservation(ReservationError::InsufficientVcpus {
                requested: 1,
                available: 0,
            }),
            failures: BTreeMap::from([(
                3,
                AuthorizedRecoveryFailure {
                    credential_invalidation: Some("credential store unavailable".into()),
                    ..Default::default()
                }
            )]),
        })
    );
    assert_eq!(*events.borrow(), ["invalidate 3", "stop 3"]);
    // Still active in the store, so the next attempt checks every VM again.
    assert_eq!(*store.snapshot.borrow(), before);
}

#[test]
fn failed_state_write_is_reported_after_the_stop_with_other_failures() {
    let mut store = Store::with_vms(&[(1, VmState::Running)]);
    store.fail_save = true;
    let backend = Backend::running(&[1]);
    let events = Rc::clone(&backend.events);

    let error = HypervisorManager::with_store_and_authorization(
        backend,
        ResourceLedger::new(capacity(1)),
        Box::new(store),
        None,
        &mut Controller::new([(1, Err("controller unavailable"))]),
        &mut Invalidator::default(),
    )
    .err()
    .unwrap();

    assert!(matches!(error.error, HypervisorError::Store(_)));
    assert_eq!(
        error.failures[&1].authorization_check.as_deref(),
        Some("controller unavailable")
    );
    assert_eq!(*events.borrow(), ["stop 1"]);
}

#[test]
fn valid_authorization_does_not_override_the_device_ledger() {
    let store = Store::with_vms(&[(1, VmState::Running)]);
    store.snapshot.borrow_mut().as_mut().unwrap().vms[0].device_assignments =
        vec![DeviceAssignment {
            device_id: "gpu0".into(),
            guest_device_id: "display0".into(),
        }];

    let recovery = HypervisorManager::with_store_and_authorization(
        Backend::running(&[1]),
        ResourceLedger::new(capacity(1)),
        Box::new(store),
        // An empty ledger does not grant gpu0 to any VM.
        Some(Arc::new(Mutex::new(DeviceAssignmentLedger::default()))),
        &mut Controller::new([(1, Ok(AuthorizationDecision::Valid))]),
        &mut Invalidator::default(),
    )
    .unwrap_or_else(|error| panic!("{error}"));

    assert!(recovery.failures.is_empty());
    assert_eq!(events(&recovery.manager), ["stop 1"]);
    assert_eq!(recovery.manager.state(1), Some(VmState::Failed));
}

#[test]
fn empty_store_yields_an_empty_manager() {
    let recovery = recover(
        Backend::default(),
        &Store::default(),
        &mut Controller::new([]),
        false,
    );

    assert!(recovery.failures.is_empty());
    assert_eq!(recovery.manager.resources().available(), capacity(4));
}

#[cfg(target_os = "linux")]
#[test]
fn restart_without_a_lease_terminates_a_real_qemu_and_confirms_its_exit() {
    restart_without_a_lease("recorded", true);
}

#[cfg(unix)]
#[test]
fn restart_without_a_lease_keeps_a_real_qemu_reserved_when_its_exit_has_no_evidence() {
    restart_without_a_lease("unrecorded", false);
}

#[cfg(unix)]
fn restart_without_a_lease(name: &str, recorded: bool) {
    use fole::{
        file_store::FileManagerStore,
        qemu::{QemuAccelerator, QemuBackend, QemuLaunchConfig},
    };
    use std::{os::unix::net::UnixStream, path::PathBuf, time::Instant};

    let Some(executable) = std::env::var_os("FOLE_QEMU_BINARY").map(PathBuf::from) else {
        return;
    };
    let directory = std::env::temp_dir().join(format!(
        "fole-authorized-recovery-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let runtime = directory.join("runtime");
    let state_path = directory.join("manager.state");
    let mut backend = QemuBackend::new(runtime.clone());
    backend
        .configure_vm(
            81,
            QemuLaunchConfig {
                executable,
                machine: "q35".into(),
                cpu: "max".into(),
                accelerator: QemuAccelerator::Tcg,
                disks: Vec::new(),
                networks: Vec::new(),
            },
        )
        .unwrap();
    let mut manager = HypervisorManager::with_store(
        backend,
        ResourceLedger::new(capacity(2)),
        Box::new(FileManagerStore::new(state_path.clone())),
    )
    .unwrap();
    manager.register(81, VM_CONFIG).unwrap();
    manager.start(81).unwrap();
    drop(manager);
    if !recorded {
        let _ = std::fs::remove_file(runtime.join("vm-81/process"));
    }
    let socket = runtime.join("vm-81/qmp.sock");
    assert!(UnixStream::connect(&socket).is_ok());

    // The second pass meets a process that is already gone.
    for _ in 0..2 {
        let recovery = HypervisorManager::with_store_and_authorization(
            QemuBackend::new(runtime.clone()),
            ResourceLedger::new(capacity(2)),
            Box::new(FileManagerStore::new(state_path.clone())),
            None,
            &mut LeaseAuthorizationController::default(),
            &mut Invalidator::default(),
        )
        .unwrap_or_else(|error| panic!("{error}"));

        if recorded {
            assert!(recovery.failures.is_empty());
            assert_eq!(recovery.manager.state(81), Some(VmState::Stopped));
            assert_eq!(recovery.manager.resources().available(), capacity(2));
        } else {
            // Without positive evidence, a detached exit is never assumed.
            assert!(recovery.failures[&81].vm_shutdown.is_some());
            assert_eq!(recovery.manager.state(81), Some(VmState::Stopping));
            assert_eq!(recovery.manager.resources().available(), capacity(1));
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(&socket).is_ok() {
            assert!(Instant::now() < deadline, "QEMU still accepts connections");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    std::fs::remove_dir_all(directory).unwrap();
}
