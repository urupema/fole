// SPDX-License-Identifier: BSD-3-Clause

use std::{path::PathBuf, time::Duration};

use fole::{
    file_store::FileManagerStore,
    lifecycle::VmState,
    manager::HypervisorManager,
    qemu::{DiskFormat, QemuAccelerator, QemuBackend, QemuDiskConfig, QemuLaunchConfig},
    reservation::ResourceLedger,
    storage::{StorageAccess, StorageAttachment, StorageRole},
    VmConfig,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let request = VmConfig {
        vcpus: 2,
        memory_mib: 4096,
    };
    let mut backend = QemuBackend::new(PathBuf::from("/run/example-vms"))
        .with_shutdown_timeout(Duration::from_secs(20));
    backend.configure_vm(
        1,
        QemuLaunchConfig {
            executable: PathBuf::from("qemu-system-x86_64"),
            machine: "q35".into(),
            cpu: "host".into(),
            accelerator: QemuAccelerator::Kvm,
            disks: vec![QemuDiskConfig {
                id: "boot".into(),
                image: PathBuf::from("/var/lib/example-vms/guest.qcow2"),
                format: DiskFormat::Qcow2,
                read_only: false,
            }],
            networks: vec![],
        },
    )?;

    let mut manager = HypervisorManager::with_store(
        backend,
        ResourceLedger::new(VmConfig {
            vcpus: 8,
            memory_mib: 16384,
        }),
        Box::new(FileManagerStore::new(PathBuf::from(
            "/var/lib/example-vms/manager.state",
        ))),
    )?;
    if manager.state(1).is_none() {
        manager.register(1, request)?;
    }
    if manager.state(1) == Some(VmState::Stopped) {
        if manager
            .storage_attachments(1)
            .unwrap_or_default()
            .is_empty()
        {
            manager.attach_storage(
                1,
                StorageAttachment {
                    volume_id: 1,
                    device_id: "boot".into(),
                    role: StorageRole::Boot,
                    access: StorageAccess::ReadWrite,
                },
            )?;
        }
        manager.start(1)?;
    }
    Ok(())
}
