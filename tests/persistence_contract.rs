// SPDX-License-Identifier: BSD-3-Clause

use std::{cell::RefCell, path::PathBuf, rc::Rc};

use fole::{
    capabilities::IsolationProfile,
    file_store::FileManagerStore,
    lifecycle::VmState,
    manager::{HypervisorError, HypervisorManager, VmBackend},
    persistence::{ManagerSnapshot, ManagerStore, StoreError, VmSnapshot},
    reservation::ResourceLedger,
    storage::{StorageAccess, StorageAttachment, StorageRole},
    VmConfig,
};

#[derive(Clone, Default)]
struct SharedStore {
    snapshot: Rc<RefCell<Option<ManagerSnapshot>>>,
    fail_save: Rc<RefCell<bool>>,
}

impl ManagerStore for SharedStore {
    fn load(&mut self) -> Result<Option<ManagerSnapshot>, StoreError> {
        Ok(self.snapshot.borrow().clone())
    }

    fn save(&mut self, snapshot: &ManagerSnapshot) -> Result<(), StoreError> {
        if *self.fail_save.borrow() {
            return Err(StoreError::Io("injected write failure".into()));
        }
        *self.snapshot.borrow_mut() = Some(snapshot.clone());
        Ok(())
    }
}

#[derive(Default)]
struct FakeBackend {
    active: std::collections::BTreeSet<u64>,
    started: Vec<u64>,
    fail_immediate_stop: bool,
}

impl VmBackend for FakeBackend {
    fn validate_storage(
        &self,
        _vm_id: u64,
        storage: &[fole::storage::StorageAttachment],
    ) -> Result<(), String> {
        if storage.is_empty() {
            Ok(())
        } else {
            Err("storage assignment unsupported".into())
        }
    }

    fn validate_devices(
        &self,
        _vm_id: u64,
        devices: &[fole::device::DeviceAssignment],
    ) -> Result<(), String> {
        if devices.is_empty() {
            Ok(())
        } else {
            Err("device assignment unsupported".into())
        }
    }

    fn start(
        &mut self,
        vm_id: u64,
        _config: VmConfig,
        _profile: IsolationProfile,
        _storage: &[fole::storage::StorageAttachment],
        _networks: &[fole::network::NetworkAttachment],
        _devices: &[fole::device::DeviceAssignment],
    ) -> Result<(), String> {
        self.started.push(vm_id);
        self.active.insert(vm_id);
        Ok(())
    }

    fn stop(&mut self, vm_id: u64) -> Result<(), String> {
        self.active.remove(&vm_id);
        Ok(())
    }

    fn stop_immediately(&mut self, vm_id: u64) -> Result<(), String> {
        if self.fail_immediate_stop {
            Err("immediate stop failed".into())
        } else {
            self.active.remove(&vm_id);
            Ok(())
        }
    }

    fn check_running(&mut self, vm_id: u64) -> Result<bool, String> {
        Ok(self.active.contains(&vm_id))
    }
}

fn vm_config(vcpus: u32, memory_mib: u64) -> VmConfig {
    VmConfig { vcpus, memory_mib }
}

fn test_directory(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("fole-store-{label}-{}", std::process::id()))
}

#[test]
fn manager_snapshot_rejects_one_device_configured_for_multiple_vms() {
    let snapshot = ManagerSnapshot {
        vms: vec![
            VmSnapshot {
                vm_id: 1,
                config: vm_config(1, 512),
                profile: IsolationProfile::Standard,
                state: VmState::Stopped,
                storage_attachments: Vec::new(),
                network_attachments: Vec::new(),
                device_assignments: vec![fole::device::DeviceAssignment {
                    device_id: "gpu0".into(),
                    guest_device_id: "display0".into(),
                }],
            },
            VmSnapshot {
                vm_id: 2,
                config: vm_config(1, 512),
                profile: IsolationProfile::Standard,
                state: VmState::Stopped,
                storage_attachments: Vec::new(),
                network_attachments: Vec::new(),
                device_assignments: vec![fole::device::DeviceAssignment {
                    device_id: "gpu0".into(),
                    guest_device_id: "display1".into(),
                }],
            },
        ],
    };

    assert!(matches!(
        snapshot.validate(),
        Err(StoreError::InvalidFormat { .. })
    ));
}

fn snapshot_with_one_volume_in_two_vms(state: VmState) -> ManagerSnapshot {
    ManagerSnapshot {
        vms: [1, 2]
            .map(|vm_id| VmSnapshot {
                vm_id,
                config: vm_config(1, 512),
                profile: IsolationProfile::Standard,
                state,
                storage_attachments: vec![StorageAttachment {
                    volume_id: 70,
                    device_id: format!("data{vm_id}"),
                    role: StorageRole::Data,
                    access: StorageAccess::ReadOnly,
                }],
                network_attachments: Vec::new(),
                device_assignments: Vec::new(),
            })
            .into(),
    }
}

#[test]
fn manager_snapshot_rejects_one_volume_configured_for_multiple_vms() {
    assert!(matches!(
        snapshot_with_one_volume_in_two_vms(VmState::Stopped).validate(),
        Err(StoreError::InvalidFormat { line: 3, .. })
    ));
}

#[test]
fn file_store_refuses_to_load_or_save_one_volume_configured_for_multiple_vms() {
    let directory = test_directory("shared-volume");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("manager.state");
    // Version 3 introduced storage attachments, so legacy state is covered too.
    let contents = b"fole-manager-state-v3\n\
        vm\t1\t1\t512\tstandard\tstopped\t70:data1:data:ro\n\
        vm\t2\t1\t512\tstandard\tstopped\t70:data2:data:ro\n";
    std::fs::write(&path, contents).unwrap();
    let mut store = FileManagerStore::new(path.clone());

    let loaded = store.load();
    let saved = store.save(&snapshot_with_one_volume_in_two_vms(VmState::Stopped));
    let remaining = std::fs::read(&path).unwrap();
    std::fs::remove_dir_all(directory).unwrap();

    assert!(
        matches!(loaded, Err(StoreError::InvalidFormat { line: 3, .. })),
        "{loaded:?}"
    );
    assert!(
        matches!(saved, Err(StoreError::InvalidFormat { .. })),
        "{saved:?}"
    );
    assert_eq!(remaining, contents);
}

#[test]
fn manager_recovery_rejects_one_volume_in_two_vms_before_contacting_the_backend() {
    struct UntouchableBackend;

    impl VmBackend for UntouchableBackend {
        fn start(
            &mut self,
            _vm_id: u64,
            _config: VmConfig,
            _profile: IsolationProfile,
            _storage: &[StorageAttachment],
            _networks: &[fole::network::NetworkAttachment],
            _devices: &[fole::device::DeviceAssignment],
        ) -> Result<(), String> {
            panic!("recovery started a VM from inconsistent state");
        }

        fn stop(&mut self, _vm_id: u64) -> Result<(), String> {
            panic!("recovery stopped a VM from inconsistent state");
        }

        fn stop_immediately(&mut self, _vm_id: u64) -> Result<(), String> {
            panic!("recovery stopped a VM from inconsistent state");
        }

        fn check_running(&mut self, _vm_id: u64) -> Result<bool, String> {
            panic!("recovery queried a VM from inconsistent state");
        }
    }

    // `SharedStore` does not validate, so the manager must do it.
    let store = SharedStore::default();
    let stored = Rc::clone(&store.snapshot);
    let snapshot = snapshot_with_one_volume_in_two_vms(VmState::Running);
    *stored.borrow_mut() = Some(snapshot.clone());

    let recovered = HypervisorManager::with_store(
        UntouchableBackend,
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store),
    );

    assert!(matches!(recovered, Err(HypervisorError::Store(_))));
    assert_eq!(*stored.borrow(), Some(snapshot));
}

#[test]
fn immediate_stop_attempts_backend_when_persisting_stop_intent_fails() {
    let store = SharedStore::default();
    let fail_save = Rc::clone(&store.fail_save);
    let mut manager = HypervisorManager::with_store(
        FakeBackend::default(),
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store),
    )
    .unwrap();
    manager.register(17, vm_config(2, 2048)).unwrap();
    manager.start(17).unwrap();
    *fail_save.borrow_mut() = true;

    let result = manager.stop_immediately(17);

    assert!(matches!(result, Err(HypervisorError::Store(_))));
    assert!(!manager.backend().active.contains(&17));
}

#[test]
fn immediate_stop_reports_both_failures_and_keeps_vm_reserved_for_retry() {
    let store = SharedStore::default();
    let fail_save = Rc::clone(&store.fail_save);
    let mut manager = HypervisorManager::with_store(
        FakeBackend {
            fail_immediate_stop: true,
            ..FakeBackend::default()
        },
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store),
    )
    .unwrap();
    manager.register(17, vm_config(2, 2048)).unwrap();
    manager.start(17).unwrap();
    *fail_save.borrow_mut() = true;

    let result = manager.stop_immediately(17);

    assert!(matches!(
        result,
        Err(HypervisorError::Backend(message))
            if message.contains("immediate stop failed")
                && message.contains("injected write failure")
    ));
    assert!(manager.backend().active.contains(&17));
    assert_eq!(manager.state(17), Some(VmState::Stopping));
}

#[test]
fn file_store_round_trips_a_versioned_manager_snapshot() {
    let directory = test_directory("round-trip");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("manager.state");
    let mut store = FileManagerStore::new(path.clone());
    let snapshot = ManagerSnapshot {
        vms: vec![
            VmSnapshot {
                vm_id: 7,
                config: vm_config(2, 2048),
                profile: IsolationProfile::Standard,
                state: VmState::Running,
                storage_attachments: vec![
                    StorageAttachment {
                        volume_id: 70,
                        device_id: "boot0".into(),
                        role: StorageRole::Boot,
                        access: StorageAccess::ReadWrite,
                    },
                    StorageAttachment {
                        volume_id: 71,
                        device_id: "data0".into(),
                        role: StorageRole::Data,
                        access: StorageAccess::ReadOnly,
                    },
                ],
                network_attachments: vec![fole::network::NetworkAttachment {
                    network_id: 700,
                    device_id: "net0".into(),
                }],
                device_assignments: vec![fole::device::DeviceAssignment {
                    device_id: "gpu0".into(),
                    guest_device_id: "display0".into(),
                }],
            },
            VmSnapshot {
                vm_id: 8,
                config: vm_config(1, 1024),
                profile: IsolationProfile::Confidential,
                state: VmState::Stopped,
                storage_attachments: Vec::new(),
                network_attachments: Vec::new(),
                device_assignments: Vec::new(),
            },
        ],
    };

    store.save(&snapshot).unwrap();
    assert_eq!(store.load().unwrap(), Some(snapshot));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn file_store_reports_missing_state_and_rejects_corrupt_state() {
    let directory = test_directory("corrupt");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("manager.state");
    let mut store = FileManagerStore::new(path.clone());
    assert_eq!(store.load().unwrap(), None);

    std::fs::write(&path, b"fole-manager-state-v1\nvm\t7\t2\t2048\tunknown\n").unwrap();
    assert!(matches!(
        store.load(),
        Err(StoreError::InvalidFormat { .. })
    ));
    std::fs::write(&path, b"fole-manager-state-v6\n").unwrap();
    assert!(matches!(
        store.load(),
        Err(StoreError::UnsupportedVersion(_))
    ));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn file_store_reads_legacy_v1_records_as_standard_profile() {
    let directory = test_directory("legacy-v1");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("manager.state");
    std::fs::write(&path, b"fole-manager-state-v1\nvm\t7\t2\t2048\trunning\n").unwrap();
    let mut store = FileManagerStore::new(path.clone());

    let snapshot = store.load().unwrap().unwrap();
    assert_eq!(snapshot.vms[0].profile, IsolationProfile::Standard);
    store.save(&snapshot).unwrap();
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .starts_with("fole-manager-state-v5\n"));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn file_store_reads_legacy_v2_records_without_storage_attachments() {
    let directory = test_directory("legacy-v2");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("manager.state");
    std::fs::write(
        &path,
        b"fole-manager-state-v2\nvm\t7\t2\t2048\tstandard\trunning\n",
    )
    .unwrap();
    let mut store = FileManagerStore::new(path.clone());

    let snapshot = store.load().unwrap().unwrap();
    assert!(snapshot.vms[0].storage_attachments.is_empty());
    store.save(&snapshot).unwrap();
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .starts_with("fole-manager-state-v5\n"));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn file_store_reads_legacy_v3_records_without_network_attachments() {
    let directory = test_directory("legacy-v3");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("manager.state");
    std::fs::write(
        &path,
        b"fole-manager-state-v3\nvm\t7\t2\t2048\tstandard\trunning\t\n",
    )
    .unwrap();
    let mut store = FileManagerStore::new(path.clone());

    let snapshot = store.load().unwrap().unwrap();
    assert!(snapshot.vms[0].storage_attachments.is_empty());
    assert!(snapshot.vms[0].network_attachments.is_empty());
    store.save(&snapshot).unwrap();
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .starts_with("fole-manager-state-v5\n"));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn file_store_reads_legacy_v4_records_without_device_assignments() {
    let directory = test_directory("legacy-v4");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("manager.state");
    std::fs::write(
        &path,
        b"fole-manager-state-v4\nvm\t7\t2\t2048\tstandard\trunning\t\t\n",
    )
    .unwrap();
    let mut store = FileManagerStore::new(path.clone());

    let snapshot = store.load().unwrap().unwrap();
    assert!(snapshot.vms[0].device_assignments.is_empty());
    store.save(&snapshot).unwrap();
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .starts_with("fole-manager-state-v5\n"));
    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
#[test]
fn file_store_rejects_symlink_state_paths() {
    let directory = test_directory("symlink");
    std::fs::create_dir_all(&directory).unwrap();
    let target = directory.join("target.state");
    let link = directory.join("manager.state");
    std::fs::write(&target, b"do not modify").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut store = FileManagerStore::new(link);

    assert!(matches!(store.load(), Err(StoreError::Io(_))));
    assert!(matches!(
        store.save(&ManagerSnapshot::default()),
        Err(StoreError::Io(_))
    ));
    assert_eq!(std::fs::read(target).unwrap(), b"do not modify");
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn file_store_supports_a_relative_filename_in_the_current_directory() {
    let path = PathBuf::from(format!(".fole-relative-store-{}.state", std::process::id()));
    let mut store = FileManagerStore::new(path.clone());
    let snapshot = ManagerSnapshot::default();

    store.save(&snapshot).unwrap();
    assert_eq!(store.load().unwrap(), Some(snapshot));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn manager_persists_registration_and_lifecycle_changes() {
    let store = SharedStore::default();
    let stored = Rc::clone(&store.snapshot);
    let mut manager = HypervisorManager::with_store(
        FakeBackend::default(),
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store),
    )
    .unwrap();
    manager.register(7, vm_config(2, 2048)).unwrap();
    manager.start(7).unwrap();
    assert_eq!(manager.state(7), Some(VmState::Running));
    assert_eq!(
        stored.borrow().as_ref().unwrap().vms[0].state,
        VmState::Running
    );
    manager.stop(7).unwrap();
    assert_eq!(
        stored.borrow().as_ref().unwrap().vms[0].state,
        VmState::Stopped
    );
}

#[test]
fn manager_recovers_running_vm_only_after_backend_confirms_it() {
    let store = SharedStore::default();
    *store.snapshot.borrow_mut() = Some(ManagerSnapshot {
        vms: vec![VmSnapshot {
            vm_id: 7,
            config: vm_config(2, 2048),
            profile: IsolationProfile::Standard,
            state: VmState::Running,
            storage_attachments: Vec::new(),
            network_attachments: Vec::new(),
            device_assignments: Vec::new(),
        }],
    });
    let mut backend = FakeBackend::default();
    backend.active.insert(7);

    let manager = HypervisorManager::with_store(
        backend,
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store),
    )
    .unwrap();

    assert_eq!(manager.state(7), Some(VmState::Running));
    assert_eq!(manager.resources().available(), vm_config(2, 2048));
}

#[test]
fn manager_stops_persisted_vm_when_network_support_is_missing() {
    let store = SharedStore::default();
    *store.snapshot.borrow_mut() = Some(ManagerSnapshot {
        vms: vec![VmSnapshot {
            vm_id: 7,
            config: vm_config(2, 2048),
            profile: IsolationProfile::Standard,
            state: VmState::Running,
            storage_attachments: Vec::new(),
            network_attachments: vec![fole::network::NetworkAttachment {
                network_id: 70,
                device_id: "net0".into(),
            }],
            device_assignments: Vec::new(),
        }],
    });
    let mut backend = FakeBackend::default();
    backend.active.insert(7);

    let manager = HypervisorManager::with_store(
        backend,
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store),
    )
    .unwrap();

    assert_eq!(manager.state(7), Some(VmState::Failed));
    assert!(!manager.backend().active.contains(&7));
}

#[test]
fn manager_stops_persisted_vm_when_storage_support_is_missing() {
    let store = SharedStore::default();
    *store.snapshot.borrow_mut() = Some(ManagerSnapshot {
        vms: vec![VmSnapshot {
            vm_id: 7,
            config: vm_config(2, 2048),
            profile: IsolationProfile::Standard,
            state: VmState::Running,
            storage_attachments: vec![StorageAttachment {
                volume_id: 70,
                device_id: "boot0".into(),
                role: StorageRole::Boot,
                access: StorageAccess::ReadWrite,
            }],
            network_attachments: Vec::new(),
            device_assignments: Vec::new(),
        }],
    });
    let mut backend = FakeBackend::default();
    backend.active.insert(7);

    let manager = HypervisorManager::with_store(
        backend,
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store),
    )
    .unwrap();

    assert_eq!(manager.state(7), Some(VmState::Failed));
    assert!(!manager.backend().active.contains(&7));
    assert_eq!(manager.resources().available(), vm_config(4, 4096));
}

#[test]
fn manager_stops_persisted_vm_when_device_support_is_missing() {
    let store = SharedStore::default();
    *store.snapshot.borrow_mut() = Some(ManagerSnapshot {
        vms: vec![VmSnapshot {
            vm_id: 7,
            config: vm_config(2, 2048),
            profile: IsolationProfile::Standard,
            state: VmState::Running,
            storage_attachments: Vec::new(),
            network_attachments: Vec::new(),
            device_assignments: vec![fole::device::DeviceAssignment {
                device_id: "gpu0".into(),
                guest_device_id: "display0".into(),
            }],
        }],
    });
    let mut backend = FakeBackend::default();
    backend.active.insert(7);

    let manager = HypervisorManager::with_store(
        backend,
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store),
    )
    .unwrap();

    assert_eq!(manager.state(7), Some(VmState::Failed));
    assert!(!manager.backend().active.contains(&7));
    assert_eq!(manager.resources().available(), vm_config(4, 4096));
}

#[test]
fn manager_stops_a_persisted_confidential_vm_if_backend_support_is_missing() {
    let store = SharedStore::default();
    *store.snapshot.borrow_mut() = Some(ManagerSnapshot {
        vms: vec![VmSnapshot {
            vm_id: 7,
            config: vm_config(2, 2048),
            profile: IsolationProfile::Confidential,
            state: VmState::Running,
            storage_attachments: Vec::new(),
            network_attachments: Vec::new(),
            device_assignments: Vec::new(),
        }],
    });
    let mut backend = FakeBackend::default();
    backend.active.insert(7);

    let manager = HypervisorManager::with_store(
        backend,
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store.clone()),
    )
    .unwrap();

    assert_eq!(manager.state(7), Some(VmState::Failed));
    assert!(!manager.backend().active.contains(&7));
    assert_eq!(manager.resources().available(), vm_config(4, 4096));
    assert_eq!(
        store.snapshot.borrow().as_ref().unwrap().vms[0].state,
        VmState::Failed
    );
}

#[test]
fn manager_marks_unconfirmed_persisted_vm_failed_and_releases_resources() {
    let store = SharedStore::default();
    *store.snapshot.borrow_mut() = Some(ManagerSnapshot {
        vms: vec![VmSnapshot {
            vm_id: 7,
            config: vm_config(2, 2048),
            profile: IsolationProfile::Standard,
            state: VmState::Running,
            storage_attachments: Vec::new(),
            network_attachments: Vec::new(),
            device_assignments: Vec::new(),
        }],
    });

    let manager = HypervisorManager::with_store(
        FakeBackend::default(),
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store.clone()),
    )
    .unwrap();

    assert_eq!(manager.state(7), Some(VmState::Failed));
    assert_eq!(manager.resources().available(), vm_config(4, 4096));
    assert_eq!(
        store.snapshot.borrow().as_ref().unwrap().vms[0].state,
        VmState::Failed
    );
}

#[test]
fn manager_recovers_in_flight_lifecycle_intents_against_backend_state() {
    let store = SharedStore::default();
    *store.snapshot.borrow_mut() = Some(ManagerSnapshot {
        vms: vec![
            VmSnapshot {
                vm_id: 7,
                config: vm_config(1, 512),
                profile: IsolationProfile::Standard,
                state: VmState::Starting,
                storage_attachments: Vec::new(),
                network_attachments: Vec::new(),
                device_assignments: Vec::new(),
            },
            VmSnapshot {
                vm_id: 8,
                config: vm_config(1, 512),
                profile: IsolationProfile::Standard,
                state: VmState::Stopping,
                storage_attachments: Vec::new(),
                network_attachments: Vec::new(),
                device_assignments: Vec::new(),
            },
            VmSnapshot {
                vm_id: 9,
                config: vm_config(1, 512),
                profile: IsolationProfile::Standard,
                state: VmState::Stopping,
                storage_attachments: Vec::new(),
                network_attachments: Vec::new(),
                device_assignments: Vec::new(),
            },
        ],
    });
    let mut backend = FakeBackend::default();
    backend.active.extend([7, 8]);

    let manager = HypervisorManager::with_store(
        backend,
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store.clone()),
    )
    .unwrap();

    assert_eq!(manager.state(7), Some(VmState::Running));
    assert_eq!(manager.state(8), Some(VmState::Stopping));
    assert_eq!(manager.state(9), Some(VmState::Stopped));
    assert_eq!(manager.resources().available(), vm_config(2, 3072));
    let saved = store.snapshot.borrow();
    let normalized = saved.as_ref().unwrap();
    assert_eq!(normalized.vms[0].state, VmState::Running);
    assert_eq!(normalized.vms[1].state, VmState::Stopping);
    assert_eq!(normalized.vms[2].state, VmState::Stopped);
}

#[test]
fn persistence_failure_before_start_keeps_vm_stopped_and_does_not_launch() {
    let store = SharedStore::default();
    let fail_save = Rc::clone(&store.fail_save);
    let mut manager = HypervisorManager::with_store(
        FakeBackend::default(),
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store),
    )
    .unwrap();
    manager.register(7, vm_config(2, 2048)).unwrap();
    *fail_save.borrow_mut() = true;

    assert_eq!(
        manager.start(7),
        Err(HypervisorError::Store(
            "manager state I/O failed: injected write failure".into()
        ))
    );
    assert_eq!(manager.state(7), Some(VmState::Stopped));
    assert_eq!(manager.resources().available(), vm_config(4, 4096));
    assert!(manager.backend().started.is_empty());
}

#[test]
fn unsupported_confidential_recovery_retains_control_and_retries_failed_stop() {
    let store = SharedStore::default();
    *store.snapshot.borrow_mut() = Some(ManagerSnapshot {
        vms: vec![VmSnapshot {
            vm_id: 7,
            config: vm_config(2, 2048),
            profile: IsolationProfile::Confidential,
            state: VmState::Running,
            storage_attachments: Vec::new(),
            network_attachments: Vec::new(),
            device_assignments: Vec::new(),
        }],
    });
    let mut backend = FakeBackend {
        fail_immediate_stop: true,
        ..FakeBackend::default()
    };
    backend.active.insert(7);

    let mut manager = HypervisorManager::with_store(
        backend,
        ResourceLedger::new(vm_config(4, 4096)),
        Box::new(store),
    )
    .unwrap();

    assert_eq!(manager.state(7), Some(VmState::Stopping));
    assert_eq!(manager.resources().available(), vm_config(2, 2048));
    manager.backend_mut().fail_immediate_stop = false;
    assert_eq!(manager.reconcile(7), Ok(VmState::Failed));
    assert_eq!(manager.resources().available(), vm_config(4, 4096));
}
