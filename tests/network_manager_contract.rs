// SPDX-License-Identifier: BSD-3-Clause

use fole::{
    capabilities::IsolationProfile,
    lifecycle::VmState,
    manager::{HypervisorError, HypervisorManager, VmBackend},
    network::NetworkAttachment,
    persistence::{ManagerSnapshot, ManagerStore, StoreError},
    reservation::ResourceLedger,
    storage::StorageAttachment,
    VmConfig,
};

#[derive(Default)]
struct Backend {
    configured: Vec<NetworkAttachment>,
    active: bool,
    starts: usize,
    supports_networks: bool,
}

struct FailingStore {
    successful_saves_left: usize,
}

impl ManagerStore for FailingStore {
    fn load(&mut self) -> Result<Option<ManagerSnapshot>, StoreError> {
        Ok(None)
    }

    fn save(&mut self, _snapshot: &ManagerSnapshot) -> Result<(), StoreError> {
        if self.successful_saves_left == 0 {
            return Err(StoreError::Io("injected write failure".into()));
        }
        self.successful_saves_left -= 1;
        Ok(())
    }
}

impl VmBackend for Backend {
    fn validate_network(
        &self,
        _vm_id: u64,
        attachments: &[NetworkAttachment],
    ) -> Result<(), String> {
        if attachments.is_empty() || self.supports_networks {
            Ok(())
        } else {
            Err("network attachments are unsupported".into())
        }
    }

    fn start(
        &mut self,
        _vm_id: u64,
        _config: VmConfig,
        _profile: IsolationProfile,
        _storage: &[StorageAttachment],
        networks: &[NetworkAttachment],
        _devices: &[fole::device::DeviceAssignment],
    ) -> Result<(), String> {
        self.starts += 1;
        self.configured = networks.to_vec();
        self.active = true;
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
            9,
            VmConfig {
                vcpus: 1,
                memory_mib: 512,
            },
        )
        .unwrap();
    manager
}

fn attachment(network_id: u64, device_id: &str) -> NetworkAttachment {
    NetworkAttachment {
        network_id,
        device_id: device_id.into(),
    }
}

#[test]
fn network_metadata_is_passed_to_the_backend_at_start() {
    let mut manager = manager(Backend {
        supports_networks: true,
        ..Backend::default()
    });
    manager
        .set_network_attachments(9, vec![attachment(42, "net0"), attachment(42, "net1")])
        .unwrap();

    manager.start(9).unwrap();

    assert_eq!(manager.backend().starts, 1);
    assert_eq!(
        manager.backend().configured,
        vec![attachment(42, "net0"), attachment(42, "net1")]
    );
}

#[test]
fn unsupported_network_configuration_fails_before_reservation_or_launch() {
    let mut manager = manager(Backend::default());
    manager.attach_network(9, attachment(42, "net0")).unwrap();

    assert!(matches!(
        manager.start(9),
        Err(HypervisorError::NetworkBackend(_))
    ));
    assert_eq!(manager.state(9), Some(VmState::Stopped));
    assert_eq!(manager.backend().starts, 0);
    assert_eq!(manager.resources().available().vcpus, 2);
}

#[test]
fn network_configuration_cannot_change_while_vm_is_running() {
    let mut manager = manager(Backend {
        supports_networks: true,
        ..Backend::default()
    });
    manager.attach_network(9, attachment(42, "net0")).unwrap();
    manager.start(9).unwrap();

    assert!(matches!(
        manager.attach_network(9, attachment(42, "net1")),
        Err(HypervisorError::NetworkBusy {
            state: VmState::Running,
            ..
        })
    ));
    assert_eq!(
        manager.network_attachments(9),
        Some(&[attachment(42, "net0")][..])
    );
}

#[test]
fn detach_removes_one_interface_even_when_network_identity_is_shared() {
    let mut manager = manager(Backend::default());
    manager
        .set_network_attachments(9, vec![attachment(42, "net0"), attachment(42, "net1")])
        .unwrap();

    manager.detach_network(9, "net0").unwrap();

    assert_eq!(
        manager.network_attachments(9),
        Some(&[attachment(42, "net1")][..])
    );
}

#[test]
fn persistence_failure_rolls_back_network_attachment_change() {
    let mut manager = HypervisorManager::with_store(
        Backend::default(),
        ResourceLedger::new(VmConfig {
            vcpus: 2,
            memory_mib: 1024,
        }),
        Box::new(FailingStore {
            successful_saves_left: 1,
        }),
    )
    .unwrap();
    manager
        .register(
            9,
            VmConfig {
                vcpus: 1,
                memory_mib: 512,
            },
        )
        .unwrap();
    assert!(matches!(
        manager.attach_network(9, attachment(42, "net0")),
        Err(HypervisorError::Store(_))
    ));
    assert_eq!(manager.network_attachments(9), Some(&[][..]));
}
