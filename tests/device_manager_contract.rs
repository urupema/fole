// SPDX-License-Identifier: BSD-3-Clause

use std::{cell::RefCell, rc::Rc};

use fole::{
    capabilities::IsolationProfile,
    device::{DeviceAssignment, DeviceAssignmentError},
    device_policy::DeviceProfile,
    lifecycle::VmState,
    manager::{HypervisorError, HypervisorManager, VmBackend},
    network::NetworkAttachment,
    persistence::{ManagerSnapshot, ManagerStore, StoreError},
    reservation::ResourceLedger,
    storage::StorageAttachment,
    VmConfig,
};

#[derive(Clone, Default)]
struct TestStore {
    fail_save: Rc<RefCell<bool>>,
}

impl ManagerStore for TestStore {
    fn load(&mut self) -> Result<Option<ManagerSnapshot>, StoreError> {
        Ok(None)
    }

    fn save(&mut self, _snapshot: &ManagerSnapshot) -> Result<(), StoreError> {
        if *self.fail_save.borrow() {
            Err(StoreError::Io("injected write failure".into()))
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
struct Backend {
    active: bool,
    supports_devices: bool,
    started_devices: Vec<DeviceAssignment>,
    starts: usize,
}

impl VmBackend for Backend {
    fn validate_devices(&self, _vm_id: u64, devices: &[DeviceAssignment]) -> Result<(), String> {
        if devices.is_empty() || self.supports_devices {
            Ok(())
        } else {
            Err("device assignment unsupported".into())
        }
    }

    fn start(
        &mut self,
        _vm_id: u64,
        _config: VmConfig,
        _profile: IsolationProfile,
        _storage: &[StorageAttachment],
        _networks: &[NetworkAttachment],
        devices: &[DeviceAssignment],
    ) -> Result<(), String> {
        self.active = true;
        self.starts += 1;
        self.started_devices = devices.to_vec();
        Ok(())
    }

    fn stop(&mut self, _vm_id: u64) -> Result<(), String> {
        self.active = false;
        Ok(())
    }

    fn stop_immediately(&mut self, vm_id: u64) -> Result<(), String> {
        self.stop(vm_id)
    }

    fn check_running(&mut self, _vm_id: u64) -> Result<bool, String> {
        Ok(self.active)
    }
}

fn manager(backend: Backend) -> HypervisorManager<Backend> {
    let mut manager = HypervisorManager::new(
        backend,
        ResourceLedger::new(VmConfig {
            vcpus: 2,
            memory_mib: 1024,
        }),
    );
    manager
        .register(
            12,
            VmConfig {
                vcpus: 1,
                memory_mib: 512,
            },
        )
        .unwrap();
    manager
        .register(
            13,
            VmConfig {
                vcpus: 1,
                memory_mib: 512,
            },
        )
        .unwrap();
    for vm_id in [12, 13] {
        manager
            .set_device_profile(vm_id, DeviceProfile::OwnerDesktop)
            .unwrap();
    }
    manager
}

fn assignment(device_id: &str, guest_device_id: &str) -> DeviceAssignment {
    DeviceAssignment {
        device_id: device_id.into(),
        guest_device_id: guest_device_id.into(),
    }
}

#[test]
fn configured_device_assignments_are_passed_to_a_supporting_backend() {
    let mut manager = manager(Backend {
        supports_devices: true,
        ..Backend::default()
    });
    manager
        .set_device_assignments(12, vec![assignment("gpu0", "display0")])
        .unwrap();
    assert!(matches!(
        manager.set_device_assignments(12, vec![assignment("gpu1", "bad:id")]),
        Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::InvalidDeviceId(_)
        ))
    ));
    manager.start(12).unwrap();

    assert_eq!(manager.backend().starts, 1);
    assert_eq!(
        manager.backend().started_devices,
        vec![assignment("gpu0", "display0")]
    );
}

#[test]
fn unsupported_device_assignment_fails_before_resource_reservation_or_start() {
    let mut manager = manager(Backend::default());
    manager
        .set_device_assignments(12, vec![assignment("gpu0", "display0")])
        .unwrap();

    assert!(matches!(
        manager.start(12),
        Err(HypervisorError::DeviceBackend(_))
    ));
    assert_eq!(manager.state(12), Some(VmState::Stopped));
    assert_eq!(manager.resources().available().vcpus, 2);
    assert_eq!(manager.backend().starts, 0);
}

#[test]
fn device_assignment_change_is_stopped_only_and_validated() {
    let mut manager = manager(Backend {
        supports_devices: true,
        ..Backend::default()
    });
    manager
        .set_device_assignments(12, vec![assignment("gpu0", "display0")])
        .unwrap();
    manager.start(12).unwrap();

    assert!(matches!(
        manager.attach_device(12, assignment("gpu1", "display1")),
        Err(HypervisorError::DeviceBusy {
            state: VmState::Running,
            ..
        })
    ));
    assert_eq!(
        manager.device_assignments(12),
        Some(&[assignment("gpu0", "display0")][..])
    );
}

#[test]
fn one_inventory_device_cannot_be_configured_for_two_vms() {
    let mut manager = manager(Backend {
        supports_devices: true,
        ..Backend::default()
    });
    manager
        .set_device_assignments(12, vec![assignment("gpu0", "display0")])
        .unwrap();

    assert_eq!(
        manager.set_device_assignments(13, vec![assignment("gpu0", "display1")]),
        Err(HypervisorError::DeviceAlreadyConfigured {
            device_id: "gpu0".into(),
            owner_vm_id: 12,
        })
    );
}

#[test]
fn persistence_failure_rolls_back_device_assignment_change() {
    let store = TestStore::default();
    let fail_save = Rc::clone(&store.fail_save);
    let mut manager = HypervisorManager::with_store(
        Backend {
            supports_devices: true,
            ..Backend::default()
        },
        ResourceLedger::new(VmConfig {
            vcpus: 2,
            memory_mib: 1024,
        }),
        Box::new(store),
    )
    .unwrap();
    manager
        .register(
            12,
            VmConfig {
                vcpus: 1,
                memory_mib: 512,
            },
        )
        .unwrap();
    manager
        .set_device_profile(12, DeviceProfile::OwnerDesktop)
        .unwrap();
    manager
        .set_device_assignments(12, vec![assignment("gpu0", "display0")])
        .unwrap();
    *fail_save.borrow_mut() = true;

    assert!(matches!(
        manager.set_device_assignments(12, vec![assignment("gpu1", "display1")]),
        Err(HypervisorError::Store(_))
    ));
    assert_eq!(
        manager.device_assignments(12),
        Some(&[assignment("gpu0", "display0")][..])
    );
}

#[test]
fn attaching_a_duplicate_identity_to_one_vm_is_rejected_without_changing_assignments() {
    let mut manager = manager(Backend::default());
    manager
        .attach_device(12, assignment("gpu0", "display0"))
        .unwrap();

    assert_eq!(
        manager.attach_device(12, assignment("gpu0", "display1")),
        Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::DuplicateDevice("gpu0".into())
        ))
    );
    assert_eq!(
        manager.attach_device(12, assignment("gpu1", "display0")),
        Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::DuplicateGuestDevice("display0".into())
        ))
    );
    assert_eq!(
        manager.device_assignments(12),
        Some(&[assignment("gpu0", "display0")][..])
    );
}
