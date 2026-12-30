// SPDX-License-Identifier: BSD-3-Clause

use std::{cell::RefCell, rc::Rc};

use fole::{
    capabilities::IsolationProfile,
    manager::{HypervisorError, HypervisorManager, VmBackend},
    persistence::{ManagerSnapshot, ManagerStore, StoreError},
    reservation::ResourceLedger,
    storage::{StorageAccess, StorageAttachment, StorageRole},
    VmConfig,
};

#[derive(Clone, Default)]
struct MemoryStore {
    snapshot: Rc<RefCell<Option<ManagerSnapshot>>>,
    fail_save: Rc<RefCell<bool>>,
}

impl ManagerStore for MemoryStore {
    fn load(&mut self) -> Result<Option<ManagerSnapshot>, StoreError> {
        Ok(self.snapshot.borrow().clone())
    }

    fn save(&mut self, snapshot: &ManagerSnapshot) -> Result<(), StoreError> {
        if *self.fail_save.borrow() {
            return Err(StoreError::Io("injected save failure".into()));
        }
        *self.snapshot.borrow_mut() = Some(snapshot.clone());
        Ok(())
    }
}

#[derive(Default)]
struct Backend {
    active: bool,
    started_with: Vec<StorageAttachment>,
}

impl VmBackend for Backend {
    fn validate_storage(&self, _vm_id: u64, _storage: &[StorageAttachment]) -> Result<(), String> {
        Ok(())
    }

    fn start(
        &mut self,
        _vm_id: u64,
        _config: VmConfig,
        _profile: IsolationProfile,
        storage: &[StorageAttachment],
        _networks: &[fole::network::NetworkAttachment],
        _devices: &[fole::device::DeviceAssignment],
    ) -> Result<(), String> {
        self.active = true;
        self.started_with = storage.to_vec();
        Ok(())
    }

    fn stop(&mut self, _vm_id: u64) -> Result<(), String> {
        self.active = false;
        Ok(())
    }

    fn stop_immediately(&mut self, _vm_id: u64) -> Result<(), String> {
        self.active = false;
        Ok(())
    }

    fn check_running(&mut self, _vm_id: u64) -> Result<bool, String> {
        Ok(self.active)
    }
}

fn attachment(volume_id: u64, device_id: &str, role: StorageRole) -> StorageAttachment {
    StorageAttachment {
        volume_id,
        device_id: device_id.into(),
        role,
        access: StorageAccess::ReadWrite,
    }
}

fn manager(store: MemoryStore) -> HypervisorManager<Backend> {
    let mut manager = HypervisorManager::with_store(
        Backend::default(),
        ResourceLedger::new(VmConfig {
            vcpus: 4,
            memory_mib: 4096,
        }),
        Box::new(store),
    )
    .unwrap();
    if manager.state(7).is_none() {
        manager
            .register(
                7,
                VmConfig {
                    vcpus: 2,
                    memory_mib: 2048,
                },
            )
            .unwrap();
    }
    manager
}

#[test]
fn storage_attachments_persist_and_are_passed_to_backend_at_start() {
    let store = MemoryStore::default();
    let saved = Rc::clone(&store.snapshot);
    let mut manager = manager(store);
    let boot = attachment(70, "boot0", StorageRole::Boot);
    let data = attachment(71, "data0", StorageRole::Data);

    manager.attach_storage(7, boot.clone()).unwrap();
    manager.attach_storage(7, data.clone()).unwrap();
    assert_eq!(
        manager.storage_attachments(7),
        Some(&[boot.clone(), data.clone()][..])
    );
    assert_eq!(
        saved.borrow().as_ref().unwrap().vms[0].storage_attachments,
        vec![boot.clone(), data.clone()]
    );

    manager.start(7).unwrap();

    assert_eq!(manager.backend().started_with, vec![boot, data]);
}

#[test]
fn storage_cannot_be_attached_or_detached_while_vm_is_running() {
    let mut manager = manager(MemoryStore::default());
    manager
        .attach_storage(7, attachment(70, "boot0", StorageRole::Boot))
        .unwrap();
    manager.start(7).unwrap();

    assert!(matches!(
        manager.attach_storage(7, attachment(71, "data0", StorageRole::Data)),
        Err(HypervisorError::StorageBusy { .. })
    ));
    assert!(matches!(
        manager.detach_storage(7, 70),
        Err(HypervisorError::StorageBusy { .. })
    ));
}

#[test]
fn detaching_unknown_volume_is_reported_without_changing_attachments() {
    let mut manager = manager(MemoryStore::default());
    let boot = attachment(70, "boot0", StorageRole::Boot);
    manager.attach_storage(7, boot.clone()).unwrap();

    assert_eq!(
        manager.detach_storage(7, 999),
        Err(HypervisorError::UnknownStorageVolume {
            vm_id: 7,
            volume_id: 999,
        })
    );
    assert_eq!(manager.storage_attachments(7), Some(&[boot][..]));
}

#[test]
fn persistence_failure_rolls_back_storage_attachment_change() {
    let store = MemoryStore::default();
    let fail_save = Rc::clone(&store.fail_save);
    let mut manager = manager(store);
    let boot = attachment(70, "boot0", StorageRole::Boot);
    manager.attach_storage(7, boot.clone()).unwrap();
    *fail_save.borrow_mut() = true;

    assert!(matches!(
        manager.attach_storage(7, attachment(71, "data0", StorageRole::Data)),
        Err(HypervisorError::Store(_))
    ));
    assert_eq!(manager.storage_attachments(7), Some(&[boot][..]));
}

#[test]
fn successful_detach_persists_the_remaining_storage_set() {
    let store = MemoryStore::default();
    let saved = Rc::clone(&store.snapshot);
    let mut manager = manager(store);
    let boot = attachment(70, "boot0", StorageRole::Boot);
    let data = attachment(71, "data0", StorageRole::Data);
    manager
        .set_storage_attachments(7, vec![boot.clone(), data])
        .unwrap();

    manager.detach_storage(7, 71).unwrap();

    assert_eq!(manager.storage_attachments(7), Some(&[boot.clone()][..]));
    assert_eq!(
        saved.borrow().as_ref().unwrap().vms[0].storage_attachments,
        vec![boot]
    );
}

fn register_second_vm(manager: &mut HypervisorManager<Backend>) {
    manager
        .register(
            8,
            VmConfig {
                vcpus: 1,
                memory_mib: 1024,
            },
        )
        .unwrap();
}

#[test]
fn one_volume_cannot_be_assigned_to_different_vms() {
    let store = MemoryStore::default();
    let saved = Rc::clone(&store.snapshot);
    let mut manager = manager(store);
    register_second_vm(&mut manager);
    let mut owned = attachment(70, "data0", StorageRole::Data);
    owned.access = StorageAccess::ReadOnly;
    manager.attach_storage(7, owned.clone()).unwrap();
    let kept = attachment(80, "boot0", StorageRole::Boot);
    manager.attach_storage(8, kept.clone()).unwrap();
    let before = saved.borrow().clone();

    // A different guest device ID and read-only access do not permit sharing.
    let mut shared = attachment(70, "data1", StorageRole::Data);
    shared.access = StorageAccess::ReadOnly;
    let attached = manager.attach_storage(8, shared.clone());
    assert!(attached.is_err(), "volume 70 was assigned to VMs 7 and 8");
    let replaced = manager.set_storage_attachments(8, vec![shared]);
    assert!(replaced.is_err(), "volume 70 was assigned to VMs 7 and 8");

    assert_eq!(manager.storage_attachments(7), Some(&[owned][..]));
    assert_eq!(manager.storage_attachments(8), Some(&[kept][..]));
    assert_eq!(*saved.borrow(), before);
}

#[test]
fn a_vm_can_update_its_own_volume_and_release_it_to_another_vm() {
    let mut manager = manager(MemoryStore::default());
    register_second_vm(&mut manager);
    let volume = attachment(70, "data0", StorageRole::Data);
    manager.attach_storage(7, volume.clone()).unwrap();

    let mut read_only = volume.clone();
    read_only.access = StorageAccess::ReadOnly;
    let updated = vec![read_only, attachment(71, "data1", StorageRole::Data)];
    manager.set_storage_attachments(7, updated.clone()).unwrap();
    assert_eq!(manager.storage_attachments(7), Some(&updated[..]));

    manager.detach_storage(7, 70).unwrap();
    manager.attach_storage(8, volume.clone()).unwrap();
    assert_eq!(manager.storage_attachments(8), Some(&[volume][..]));
}

#[derive(Default)]
struct NoStorageBackend {
    started: bool,
}

impl VmBackend for NoStorageBackend {
    fn start(
        &mut self,
        _vm_id: u64,
        _config: VmConfig,
        _profile: IsolationProfile,
        _storage: &[StorageAttachment],
        _networks: &[fole::network::NetworkAttachment],
        _devices: &[fole::device::DeviceAssignment],
    ) -> Result<(), String> {
        self.started = true;
        Ok(())
    }

    fn stop(&mut self, _vm_id: u64) -> Result<(), String> {
        self.started = false;
        Ok(())
    }

    fn stop_immediately(&mut self, _vm_id: u64) -> Result<(), String> {
        self.started = false;
        Ok(())
    }

    fn check_running(&mut self, _vm_id: u64) -> Result<bool, String> {
        Ok(self.started)
    }
}

#[test]
fn backend_without_storage_support_rejects_start_before_reserving_or_launching() {
    let mut manager = HypervisorManager::new(
        NoStorageBackend::default(),
        ResourceLedger::new(VmConfig {
            vcpus: 4,
            memory_mib: 4096,
        }),
    );
    manager
        .register(
            7,
            VmConfig {
                vcpus: 2,
                memory_mib: 2048,
            },
        )
        .unwrap();
    manager
        .attach_storage(7, attachment(70, "boot0", StorageRole::Boot))
        .unwrap();

    assert!(matches!(
        manager.start(7),
        Err(HypervisorError::StorageBackend(_))
    ));
    assert_eq!(manager.state(7), Some(fole::lifecycle::VmState::Stopped));
    assert!(!manager.backend().started);
    assert_eq!(manager.resources().available().vcpus, 4);
}
