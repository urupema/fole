// SPDX-License-Identifier: BSD-3-Clause

use fole::{
    capabilities::IsolationProfile,
    device::{DeviceAssignment, DeviceAssignmentError},
    lifecycle::VmState,
    manager::{HypervisorError, HypervisorManager, VmBackend},
    network::NetworkAttachment,
    reservation::ResourceLedger,
    storage::StorageAttachment,
    VmConfig,
};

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
