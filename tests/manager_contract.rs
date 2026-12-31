// SPDX-License-Identifier: BSD-3-Clause

use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    rc::Rc,
};

use fole::{
    manager::{HypervisorError, HypervisorManager, VmBackend},
    reservation::ResourceLedger,
    VmConfig,
};

#[derive(Default)]
struct FakeBackend {
    started: Vec<u64>,
    started_profiles: Vec<fole::capabilities::IsolationProfile>,
    stopped: Vec<u64>,
    capabilities: fole::capabilities::SecurityCapabilities,
    fail_start: Rc<Cell<bool>>,
    fail_stop: Rc<Cell<bool>>,
    fail_immediate_stop: Rc<Cell<bool>>,
    fail_check: Rc<Cell<bool>>,
    fail_start_after_launch: Rc<Cell<bool>>,
    refuse_start_if_live: Rc<Cell<bool>>,
    active: Rc<RefCell<BTreeSet<u64>>>,
}

impl VmBackend for FakeBackend {
    fn validate_profile(
        &self,
        profile: fole::capabilities::IsolationProfile,
    ) -> Result<(), String> {
        fole::capabilities::validate_isolation_profile(profile, self.capabilities)
            .map_err(|error| error.to_string())
    }

    fn start(
        &mut self,
        vm_id: u64,
        _config: VmConfig,
        profile: fole::capabilities::IsolationProfile,
        _storage: &[fole::storage::StorageAttachment],
        _networks: &[fole::network::NetworkAttachment],
        _devices: &[fole::device::DeviceAssignment],
    ) -> Result<(), String> {
        self.started.push(vm_id);
        self.started_profiles.push(profile);
        if self.fail_start.get() {
            if self.fail_start_after_launch.get() {
                self.active.borrow_mut().insert(vm_id);
            }
            Err("start failed".into())
        } else {
            self.active.borrow_mut().insert(vm_id);
            Ok(())
        }
    }

    fn start_outcome(
        &mut self,
        vm_id: u64,
        config: VmConfig,
        profile: fole::capabilities::IsolationProfile,
        storage: &[fole::storage::StorageAttachment],
        networks: &[fole::network::NetworkAttachment],
        devices: &[fole::device::DeviceAssignment],
    ) -> Result<(), fole::manager::BackendStartError> {
        if self.refuse_start_if_live.get() && self.active.borrow().contains(&vm_id) {
            return Err(fole::manager::BackendStartError::Refused(
                "QEMU is already running".into(),
            ));
        }
        self.start(vm_id, config, profile, storage, networks, devices)
            .map_err(fole::manager::BackendStartError::MayHaveStarted)
    }

    fn stop(&mut self, vm_id: u64) -> Result<(), String> {
        self.stopped.push(vm_id);
        if self.fail_stop.get() {
            Err("stop failed".into())
        } else {
            self.active.borrow_mut().remove(&vm_id);
            Ok(())
        }
    }

    fn stop_immediately(&mut self, vm_id: u64) -> Result<(), String> {
        if self.fail_immediate_stop.get() {
            Err("immediate stop failed".into())
        } else {
            self.active.borrow_mut().remove(&vm_id);
            Ok(())
        }
    }

    fn check_running(&mut self, vm_id: u64) -> Result<bool, String> {
        if self.fail_check.get() {
            Err("status query failed".into())
        } else {
            Ok(self.active.borrow().contains(&vm_id))
        }
    }
}

fn config(vcpus: u32, memory_mib: u64) -> VmConfig {
    VmConfig { vcpus, memory_mib }
}

fn manager(backend: FakeBackend) -> HypervisorManager<FakeBackend> {
    HypervisorManager::new(backend, ResourceLedger::new(config(8, 8192)))
}

#[test]
fn starts_registered_vm_and_reserves_capacity() {
    let mut manager = manager(FakeBackend::default());
    manager.register(7, config(2, 2048)).unwrap();
    manager.start(7).unwrap();
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Running));
    assert_eq!(manager.resources().available(), config(6, 6144));
    assert_eq!(manager.backend().started, vec![7]);
}

#[test]
fn start_failure_marks_vm_failed_and_releases_resources() {
    let backend = FakeBackend::default();
    backend.fail_start.set(true);
    let mut manager = manager(backend);
    manager.register(7, config(2, 2048)).unwrap();
    assert_eq!(
        manager.start(7),
        Err(HypervisorError::Backend("start failed".into()))
    );
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Failed));
    assert_eq!(manager.resources().available(), config(8, 8192));
}

#[test]
fn start_error_with_live_backend_keeps_resources_reserved_and_requires_stop() {
    let backend = FakeBackend::default();
    backend.fail_start.set(true);
    backend.fail_start_after_launch.set(true);
    backend.fail_immediate_stop.set(true);
    let mut manager = manager(backend);
    manager.register(7, config(2, 2048)).unwrap();

    assert_eq!(
        manager.start(7),
        Err(HypervisorError::Backend(
            "start failed; immediate stop failed: immediate stop failed".into()
        ))
    );

    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Stopping));
    assert_eq!(manager.resources().available(), config(6, 6144));
    assert!(manager.backend().active.borrow().contains(&7));
}

#[test]
fn start_error_with_unknown_liveness_still_attempts_immediate_stop() {
    let backend = FakeBackend::default();
    backend.fail_start.set(true);
    backend.fail_start_after_launch.set(true);
    backend.fail_check.set(true);
    let mut manager = manager(backend);
    manager.register(7, config(2, 2048)).unwrap();

    assert!(
        matches!(manager.start(7), Err(HypervisorError::Backend(message))
        if message.contains("liveness check failed: status query failed"))
    );

    assert!(!manager.backend().active.borrow().contains(&7));
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Failed));
    assert_eq!(manager.resources().available(), config(8, 8192));
}

#[test]
fn refused_start_never_stops_a_guest_that_was_already_running() {
    let backend = FakeBackend::default();
    backend.active.borrow_mut().insert(7);
    backend.refuse_start_if_live.set(true);
    let mut manager = manager(backend);
    manager.register(7, config(2, 2048)).unwrap();

    assert_eq!(
        manager.start(7),
        Err(HypervisorError::Backend("QEMU is already running".into()))
    );
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Stopped));
    assert_eq!(manager.resources().available(), config(8, 8192));
    assert!(manager.backend().active.borrow().contains(&7));
    assert!(manager.backend().stopped.is_empty());
}

#[test]
fn stop_success_releases_resources() {
    let mut manager = manager(FakeBackend::default());
    manager.register(7, config(2, 2048)).unwrap();
    manager.start(7).unwrap();
    manager.stop(7).unwrap();
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Stopped));
    assert_eq!(manager.resources().available(), config(8, 8192));
    assert_eq!(manager.backend().stopped, vec![7]);
}

#[test]
fn stop_failure_keeps_vm_stopping_and_retains_reservation() {
    let backend = FakeBackend::default();
    backend.fail_stop.set(true);
    let mut manager = manager(backend);
    manager.register(7, config(2, 2048)).unwrap();
    manager.start(7).unwrap();
    assert_eq!(
        manager.stop(7),
        Err(HypervisorError::Backend("stop failed".into()))
    );
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Stopping));
    assert_eq!(manager.resources().available(), config(6, 6144));
}

#[test]
fn failed_stop_can_be_retried_and_releases_capacity_after_success() {
    let backend = FakeBackend::default();
    backend.fail_stop.set(true);
    let mut manager = manager(backend);
    manager.register(7, config(2, 2048)).unwrap();
    manager.start(7).unwrap();
    assert!(manager.stop(7).is_err());
    manager.backend().fail_stop.set(false);
    manager.stop(7).unwrap();
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Stopped));
    assert_eq!(manager.resources().available(), config(8, 8192));
}

#[test]
fn reconcile_detects_backend_exit_and_releases_resources() {
    let backend = FakeBackend::default();
    let active = Rc::clone(&backend.active);
    let mut manager = manager(backend);
    manager.register(7, config(2, 2048)).unwrap();
    manager.start(7).unwrap();
    active.borrow_mut().remove(&7); // Simulate an external QEMU exit.

    assert_eq!(manager.reconcile(7), Ok(fole::lifecycle::VmState::Failed));
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Failed));
    assert_eq!(manager.resources().available(), config(8, 8192));
}

#[test]
fn reconcile_completes_a_stop_after_backend_exit() {
    let backend = FakeBackend::default();
    let active = Rc::clone(&backend.active);
    let mut manager = manager(backend);
    manager.register(7, config(2, 2048)).unwrap();
    manager.start(7).unwrap();
    manager.backend().fail_stop.set(true);
    assert!(manager.stop(7).is_err());
    active.borrow_mut().remove(&7); // Backend exits during a stop retry window.

    assert_eq!(manager.reconcile(7), Ok(fole::lifecycle::VmState::Stopped));
    assert_eq!(manager.resources().available(), config(8, 8192));
}

#[test]
fn reconcile_query_failure_preserves_state_and_reservation() {
    let backend = FakeBackend::default();
    let fail_check = Rc::clone(&backend.fail_check);
    let mut manager = manager(backend);
    manager.register(7, config(2, 2048)).unwrap();
    manager.start(7).unwrap();
    fail_check.set(true);

    assert_eq!(
        manager.reconcile(7),
        Err(HypervisorError::Backend("status query failed".into()))
    );
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Running));
    assert_eq!(manager.resources().available(), config(6, 6144));
}

#[test]
fn admission_rejection_leaves_vm_stopped_without_reserving_or_starting_backend() {
    struct DenyAdmission;

    impl fole::manager::VmAdmissionPolicy for DenyAdmission {
        fn admit(
            &mut self,
            _vm_id: u64,
            _config: VmConfig,
            _profile: fole::capabilities::IsolationProfile,
        ) -> Result<(), String> {
            Err("admission denied".into())
        }
    }

    struct RecordingStore(Rc<Cell<usize>>);

    impl fole::persistence::ManagerStore for RecordingStore {
        fn load(
            &mut self,
        ) -> Result<Option<fole::persistence::ManagerSnapshot>, fole::persistence::StoreError>
        {
            Ok(None)
        }

        fn save(
            &mut self,
            _snapshot: &fole::persistence::ManagerSnapshot,
        ) -> Result<(), fole::persistence::StoreError> {
            self.0.set(self.0.get() + 1);
            Ok(())
        }
    }

    let saves = Rc::new(Cell::new(0));
    let mut manager = HypervisorManager::with_store(
        FakeBackend::default(),
        ResourceLedger::new(config(8, 8192)),
        Box::new(RecordingStore(Rc::clone(&saves))),
    )
    .unwrap();
    manager.set_admission_policy(Some(Box::new(DenyAdmission)));
    manager.register(7, config(2, 2048)).unwrap();
    let saved_after_registration = saves.get();

    assert_eq!(
        manager.start(7),
        Err(HypervisorError::Admission("admission denied".into()))
    );
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Stopped));
    assert_eq!(manager.resources().available(), config(8, 8192));
    assert!(manager.backend().started.is_empty());
    assert_eq!(saves.get(), saved_after_registration);
}

#[test]
fn unsupported_confidential_profile_is_rejected_before_backend_start() {
    let mut manager = manager(FakeBackend::default());
    manager
        .register_with_profile(
            8,
            config(2, 2048),
            fole::capabilities::IsolationProfile::Confidential,
        )
        .unwrap();

    assert!(matches!(
        manager.start(8),
        Err(HypervisorError::SecurityProfile(_))
    ));
    assert_eq!(manager.state(8), Some(fole::lifecycle::VmState::Stopped));
    assert_eq!(manager.resources().available(), config(8, 8192));
    assert!(manager.backend().started.is_empty());
}

#[test]
fn supported_confidential_profile_reaches_the_backend() {
    let backend = FakeBackend {
        capabilities: fole::capabilities::SecurityCapabilities {
            memory_encryption: Some(fole::capabilities::MemoryEncryption::AmdSevSnp),
            tpm: Some(fole::capabilities::TpmVersion::V2_0),
            tpm_backing: Some(fole::capabilities::TpmBacking::Hardware),
        },
        ..FakeBackend::default()
    };
    let mut manager = manager(backend);
    manager
        .register_with_profile(
            9,
            config(2, 2048),
            fole::capabilities::IsolationProfile::Confidential,
        )
        .unwrap();

    manager.start(9).unwrap();

    assert_eq!(
        manager.profile(9),
        Some(fole::capabilities::IsolationProfile::Confidential)
    );
    assert_eq!(
        manager.backend().started_profiles,
        vec![fole::capabilities::IsolationProfile::Confidential]
    );
}

#[test]
fn failed_immediate_stop_keeps_vm_stopping_and_resources_reserved() {
    let backend = FakeBackend::default();
    backend.fail_immediate_stop.set(true);
    let mut manager = manager(backend);
    manager.register(7, config(2, 2048)).unwrap();
    manager.start(7).unwrap();

    assert_eq!(
        manager.stop_immediately(7),
        Err(HypervisorError::Backend("immediate stop failed".into()))
    );
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Stopping));
    assert_eq!(manager.resources().available(), config(6, 6144));
}

/// A manager whose VM 7 ran and then exited without a stop request.
fn manager_with_exited_vm() -> HypervisorManager<FakeBackend> {
    let backend = FakeBackend::default();
    let active = Rc::clone(&backend.active);
    let mut manager = manager(backend);
    manager.register(7, config(2, 2048)).unwrap();
    manager.start(7).unwrap();
    active.borrow_mut().remove(&7);
    assert_eq!(manager.reconcile(7), Ok(fole::lifecycle::VmState::Failed));
    manager
}

#[test]
fn reset_lets_an_exited_vm_start_again() {
    let mut manager = manager_with_exited_vm();
    assert!(matches!(
        manager.start(7),
        Err(HypervisorError::Lifecycle(_))
    ));

    assert_eq!(manager.reset_failed(7), Ok(()));

    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Stopped));
    assert_eq!(manager.resources().available(), config(8, 8192));
    assert_eq!(manager.backend().started, vec![7], "reset must not start");
    manager.start(7).unwrap();
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Running));
    assert_eq!(manager.resources().available(), config(6, 6144));
}

#[test]
fn reset_lets_a_vm_retry_after_a_failed_start() {
    let backend = FakeBackend::default();
    backend.fail_start.set(true);
    let mut manager = manager(backend);
    manager.register(7, config(2, 2048)).unwrap();
    assert!(manager.start(7).is_err());
    manager.backend().fail_start.set(false);

    assert_eq!(manager.reset_failed(7), Ok(()));

    assert_eq!(manager.start(7), Ok(()));
}

#[test]
fn reset_is_refused_while_the_backend_reports_the_vm_running() {
    let mut manager = manager_with_exited_vm();
    manager.register(8, config(1, 1024)).unwrap();
    manager.start(8).unwrap();
    manager.backend().active.borrow_mut().insert(7);

    assert_eq!(
        manager.reset_failed(7),
        Err(HypervisorError::StillRunning { vm_id: 7 })
    );

    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Failed));
    assert_eq!(manager.resources().available(), config(7, 7168));
    assert!(manager.backend().active.borrow().contains(&7));
    assert!(manager.backend().stopped.is_empty());
}

#[test]
fn reset_is_refused_when_the_backend_cannot_confirm_the_exit() {
    let mut manager = manager_with_exited_vm();
    manager.backend().fail_check.set(true);

    assert_eq!(
        manager.reset_failed(7),
        Err(HypervisorError::Backend("status query failed".into()))
    );
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Failed));

    manager.backend().fail_check.set(false);
    assert_eq!(manager.reset_failed(7), Ok(()));
}

#[test]
fn reset_rejects_vms_that_did_not_fail_before_asking_the_backend() {
    use fole::lifecycle::{LifecycleError, VmEvent, VmState};

    let mut manager = manager(FakeBackend::default());
    // Any backend query would surface as a `Backend` error instead.
    manager.backend().fail_check.set(true);
    let rejected = |state| {
        Err(HypervisorError::Lifecycle(
            LifecycleError::InvalidTransition {
                state,
                event: VmEvent::ResetRequested,
            },
        ))
    };

    assert_eq!(
        manager.reset_failed(7),
        Err(HypervisorError::UnknownVm { vm_id: 7 })
    );
    manager.register(7, config(2, 2048)).unwrap();
    assert_eq!(manager.reset_failed(7), rejected(VmState::Stopped));
    manager.start(7).unwrap();
    assert_eq!(manager.reset_failed(7), rejected(VmState::Running));
    manager.backend().fail_stop.set(true);
    assert!(manager.stop(7).is_err());
    assert_eq!(manager.reset_failed(7), rejected(VmState::Stopping));
    assert_eq!(manager.resources().available(), config(6, 6144));
}

#[test]
fn admission_policy_still_gates_a_start_after_reset() {
    struct Reject;

    impl fole::manager::VmAdmissionPolicy for Reject {
        fn admit(
            &mut self,
            _vm_id: u64,
            _config: VmConfig,
            _profile: fole::capabilities::IsolationProfile,
        ) -> Result<(), String> {
            Err("not admitted".into())
        }
    }

    let mut manager = manager_with_exited_vm();
    manager.set_admission_policy(Some(Box::new(Reject)));
    manager.reset_failed(7).unwrap();

    assert_eq!(
        manager.start(7),
        Err(HypervisorError::Admission("not admitted".into()))
    );
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Stopped));
    assert_eq!(manager.backend().started, vec![7]);
}
