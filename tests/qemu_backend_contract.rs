// SPDX-License-Identifier: BSD-3-Clause

use std::path::PathBuf;

use fole::capabilities::IsolationProfile;
use fole::device::DeviceAssignment;
use fole::network::NetworkAttachment;
use fole::qemu::{
    build_arguments, build_arguments_for_attachments, DiskFormat, QemuAccelerator, QemuDiskConfig,
    QemuLaunchConfig, QemuNetworkBackend, QemuNetworkConfig,
};
use fole::storage::{StorageAccess, StorageAttachment, StorageRole};
use fole::VmConfig;

fn storage_attachment(
    volume_id: u64,
    device_id: impl Into<String>,
    role: StorageRole,
    access: StorageAccess,
) -> StorageAttachment {
    StorageAttachment {
        volume_id,
        device_id: device_id.into(),
        role,
        access,
    }
}

#[test]
fn builds_headless_qemu_arguments_with_explicit_machine_and_resources() {
    let mut launch = QemuLaunchConfig {
        executable: PathBuf::from("/usr/bin/qemu-system-x86_64"),
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![QemuDiskConfig {
            id: "disk0".into(),
            image: PathBuf::from("/var/lib/vms/guest.qcow2"),
            format: DiskFormat::Qcow2,
            read_only: false,
        }],
        networks: vec![],
    };
    let args = build_arguments(
        &launch,
        VmConfig {
            vcpus: 4,
            memory_mib: 8192,
        },
        "/run/fole/vm-7/qmp.sock",
    )
    .unwrap();
    let args: Vec<_> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    assert!(args.windows(2).any(|pair| pair == ["-machine", "q35"]));
    assert!(args.windows(2).any(|pair| pair == ["-smp", "4"]));
    assert!(args.windows(2).any(|pair| pair == ["-m", "8192M"]));
    assert!(args.windows(2).any(|pair| pair == ["-accel", "tcg"]));
    assert!(args
        .iter()
        .any(|arg| arg.contains("driver=qcow2,node-name=disk0-disk,file=disk0-file")));
    assert!(args
        .iter()
        .any(|arg| arg.contains("/var/lib/vms/guest.qcow2")));
    assert!(args
        .iter()
        .any(|arg| arg.starts_with("unix:/run/fole/vm-7/qmp.sock")));
    assert!(args.iter().any(|arg| arg == "-display"));

    launch.accelerator = QemuAccelerator::Kvm;
    let kvm_args = build_arguments(
        &launch,
        VmConfig {
            vcpus: 4,
            memory_mib: 8192,
        },
        "/run/fole/vm-7/qmp.sock",
    )
    .unwrap();
    assert!(kvm_args.windows(2).any(|pair| pair == ["-accel", "kvm"]));
}

#[test]
fn builds_multiple_disks_and_user_or_tap_network_devices() {
    let launch = QemuLaunchConfig {
        executable: PathBuf::from("qemu-system-x86_64"),
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![
            QemuDiskConfig {
                id: "boot".into(),
                image: PathBuf::from("/var/lib/vms/boot.qcow2"),
                format: DiskFormat::Qcow2,
                read_only: false,
            },
            QemuDiskConfig {
                id: "data".into(),
                image: PathBuf::from("/var/lib/vms/data.raw"),
                format: DiskFormat::Raw,
                read_only: true,
            },
        ],
        networks: vec![
            QemuNetworkConfig {
                network_id: 7,
                id: "nat0".into(),
                model: "virtio-net-pci".into(),
                backend: QemuNetworkBackend::User,
            },
            QemuNetworkConfig {
                network_id: 7,
                id: "bridge0".into(),
                model: "virtio-net-pci".into(),
                backend: QemuNetworkBackend::Tap {
                    interface: "tap0".into(),
                    vhost: true,
                },
            },
        ],
    };

    let args = build_arguments(
        &launch,
        VmConfig {
            vcpus: 2,
            memory_mib: 2048,
        },
        "/tmp/qmp.sock",
    )
    .unwrap();
    let args: Vec<_> = args
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();

    assert!(args.iter().any(|arg| arg.contains("node-name=boot-file")));
    assert!(args.iter().any(|arg| arg.contains("node-name=data-file")));
    assert!(args
        .iter()
        .any(|arg| arg.contains("node-name=data-disk,file=data-file,read-only=on")));
    assert!(args.iter().any(|arg| arg == "user,id=nat0"));
    assert!(args.iter().any(|arg| {
        arg == "tap,id=bridge0,ifname=tap0,script=/dev/null,downscript=/dev/null,vhost=on"
    }));
    assert!(args
        .iter()
        .any(|arg| arg == "virtio-net-pci,netdev=bridge0,id=bridge0"));
}

#[test]
fn rejects_duplicate_disk_and_network_device_ids() {
    let launch = QemuLaunchConfig {
        executable: PathBuf::from("qemu-system-x86_64"),
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![QemuDiskConfig {
            id: "shared".into(),
            image: PathBuf::from("/tmp/boot.raw"),
            format: DiskFormat::Raw,
            read_only: false,
        }],
        networks: vec![QemuNetworkConfig {
            network_id: 7,
            id: "shared".into(),
            model: "virtio-net-pci".into(),
            backend: QemuNetworkBackend::User,
        }],
    };

    assert_eq!(
        build_arguments(
            &launch,
            VmConfig {
                vcpus: 1,
                memory_mib: 1024,
            },
            "/tmp/qmp.sock",
        ),
        Err(fole::qemu::QemuConfigError::DuplicateDeviceId(
            "shared".into()
        ))
    );
}

#[test]
fn rejects_invalid_tap_interface_names() {
    let launch = QemuLaunchConfig {
        executable: PathBuf::from("qemu-system-x86_64"),
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: Vec::new(),
        networks: vec![QemuNetworkConfig {
            network_id: 7,
            id: "net0".into(),
            model: "virtio-net-pci".into(),
            backend: QemuNetworkBackend::Tap {
                interface: "invalid,option".into(),
                vhost: false,
            },
        }],
    };

    assert_eq!(
        build_arguments(
            &launch,
            VmConfig {
                vcpus: 1,
                memory_mib: 1024,
            },
            "/tmp/qmp.sock",
        ),
        Err(fole::qemu::QemuConfigError::InvalidTapInterface)
    );
}

#[test]
fn qemu_option_escapes_commas_in_disk_paths() {
    let launch = QemuLaunchConfig {
        executable: PathBuf::from("qemu-system-x86_64"),
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![QemuDiskConfig {
            id: "disk0".into(),
            image: PathBuf::from("/var/lib/vms/a,b.qcow2"),
            format: DiskFormat::Raw,
            read_only: false,
        }],
        networks: vec![],
    };
    let args = build_arguments(
        &launch,
        VmConfig {
            vcpus: 1,
            memory_mib: 1024,
        },
        "/tmp/qmp.sock",
    )
    .unwrap();
    let args: Vec<_> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    assert!(args
        .iter()
        .any(|arg| arg.contains("filename=/var/lib/vms/a,,b.qcow2")));
}

#[test]
fn rejects_non_utf8_disk_paths() {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let launch = QemuLaunchConfig {
            executable: PathBuf::from("qemu-system-x86_64"),
            machine: "q35".into(),
            cpu: "max".into(),
            accelerator: QemuAccelerator::Tcg,
            disks: vec![QemuDiskConfig {
                id: "disk0".into(),
                image: PathBuf::from(std::ffi::OsString::from_vec(vec![b'/', 0xff])),
                format: DiskFormat::Raw,
                read_only: false,
            }],
            networks: vec![],
        };
        assert!(build_arguments(
            &launch,
            VmConfig {
                vcpus: 1,
                memory_mib: 1024
            },
            "/tmp/qmp.sock"
        )
        .is_err());
    }
}

#[test]
fn rejects_invalid_machine_names_and_qmp_paths() {
    let mut launch = QemuLaunchConfig {
        executable: PathBuf::from("qemu-system-x86_64"),
        machine: "q35,accel=tcg".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![QemuDiskConfig {
            id: "disk0".into(),
            image: PathBuf::from("/tmp/disk.img"),
            format: DiskFormat::Raw,
            read_only: false,
        }],
        networks: vec![],
    };
    assert_eq!(
        build_arguments(
            &launch,
            VmConfig {
                vcpus: 1,
                memory_mib: 1024
            },
            "/tmp/qmp.sock"
        ),
        Err(fole::qemu::QemuConfigError::InvalidMachine)
    );

    launch.machine = "q35".into();
    assert_eq!(
        build_arguments(
            &launch,
            VmConfig {
                vcpus: 1,
                memory_mib: 1024
            },
            "/tmp/a,b.sock"
        ),
        Err(fole::qemu::QemuConfigError::InvalidQmpPath)
    );
}

#[test]
fn rejects_zero_resource_values_before_building_arguments() {
    let launch = QemuLaunchConfig {
        executable: PathBuf::from("qemu-system-x86_64"),
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![QemuDiskConfig {
            id: "disk0".into(),
            image: PathBuf::from("/tmp/disk.img"),
            format: DiskFormat::Raw,
            read_only: false,
        }],
        networks: vec![],
    };
    assert_eq!(
        build_arguments(
            &launch,
            VmConfig {
                vcpus: 0,
                memory_mib: 1024
            },
            "/tmp/qmp.sock"
        ),
        Err(fole::qemu::QemuConfigError::InvalidResources(
            fole::VmConfigError::ZeroVcpus
        ))
    );
}

#[test]
fn qemu_backend_registers_unique_vm_launch_configs() {
    let directory = std::env::temp_dir().join(format!("fole-qemu-test-{}", std::process::id()));
    let mut backend = fole::qemu::QemuBackend::new(directory);
    let launch = QemuLaunchConfig {
        executable: PathBuf::from("/usr/bin/qemu-system-x86_64"),
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![QemuDiskConfig {
            id: "disk0".into(),
            image: PathBuf::from("/tmp/disk.raw"),
            format: DiskFormat::Raw,
            read_only: false,
        }],
        networks: vec![],
    };
    backend.configure_vm(3, launch.clone()).unwrap();
    assert_eq!(
        backend.configure_vm(3, launch),
        Err(fole::qemu::QemuBackendError::DuplicateVm { vm_id: 3 })
    );
}

#[test]
fn qemu_backend_rejects_non_socket_qmp_paths_without_removing_them() {
    let directory =
        std::env::temp_dir().join(format!("fole-qemu-invalid-socket-{}", std::process::id()));
    let vm_directory = directory.join("vm-72");
    std::fs::create_dir_all(&vm_directory).unwrap();
    let path = vm_directory.join("qmp.sock");
    std::fs::write(&path, b"preserve this file").unwrap();
    let mut backend = fole::qemu::QemuBackend::new(directory.clone());

    assert!(matches!(
        backend.is_running(72),
        Err(fole::qemu::QemuBackendError::InvalidRuntimePath(_))
    ));
    assert_eq!(std::fs::read(&path).unwrap(), b"preserve this file");
    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
#[test]
fn qemu_backend_rejects_symlink_runtime_directories() {
    let directory =
        std::env::temp_dir().join(format!("fole-qemu-runtime-link-{}", std::process::id()));
    let target = directory.join("target");
    let runtime = directory.join("runtime-link");
    std::fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, &runtime).unwrap();
    let mut backend = fole::qemu::QemuBackend::new(runtime);
    backend
        .configure_vm(
            73,
            QemuLaunchConfig {
                executable: PathBuf::from("qemu-system-x86_64"),
                machine: "q35".into(),
                cpu: "max".into(),
                accelerator: QemuAccelerator::Tcg,
                disks: vec![QemuDiskConfig {
                    id: "disk0".into(),
                    image: PathBuf::from("/tmp/guest.raw"),
                    format: DiskFormat::Raw,
                    read_only: false,
                }],
                networks: vec![],
            },
        )
        .unwrap();

    assert!(fole::manager::VmBackend::start(
        &mut backend,
        73,
        VmConfig {
            vcpus: 1,
            memory_mib: 64
        },
        IsolationProfile::Standard,
        &[storage_attachment(
            730,
            "disk0",
            StorageRole::Boot,
            StorageAccess::ReadWrite,
        )],
        &[],
        &[],
    )
    .is_err());
    assert_eq!(std::fs::read_dir(target).unwrap().count(), 0);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn qemu_backend_starts_and_immediately_stops_a_real_headless_vm_when_configured() {
    let executable = match std::env::var_os("FOLE_QEMU_BINARY") {
        Some(path) => PathBuf::from(path),
        None => return,
    };
    let directory =
        std::env::temp_dir().join(format!("fole-qemu-integration-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let disk = directory.join("guest.raw");
    let data_disk = directory.join("data.raw");
    std::fs::write(&disk, vec![0u8; 1024 * 1024]).unwrap();
    std::fs::write(&data_disk, vec![0u8; 1024 * 1024]).unwrap();

    let mut backend = fole::qemu::QemuBackend::new(directory.join("runtime"))
        .with_shutdown_timeout(std::time::Duration::from_millis(100));
    backend
        .configure_vm(
            44,
            QemuLaunchConfig {
                executable,
                machine: "q35".into(),
                cpu: "max".into(),
                accelerator: QemuAccelerator::Tcg,
                disks: vec![
                    QemuDiskConfig {
                        id: "disk0".into(),
                        image: disk,
                        format: DiskFormat::Raw,
                        read_only: false,
                    },
                    QemuDiskConfig {
                        id: "data0".into(),
                        image: data_disk,
                        format: DiskFormat::Raw,
                        read_only: true,
                    },
                ],
                networks: vec![QemuNetworkConfig {
                    network_id: 7,
                    id: "user0".into(),
                    model: "virtio-net-pci".into(),
                    backend: QemuNetworkBackend::User,
                }],
            },
        )
        .unwrap();
    let mut manager = fole::manager::HypervisorManager::new(
        backend,
        fole::reservation::ResourceLedger::new(VmConfig {
            vcpus: 2,
            memory_mib: 512,
        }),
    );
    manager
        .register(
            44,
            VmConfig {
                vcpus: 1,
                memory_mib: 64,
            },
        )
        .unwrap();
    manager
        .set_storage_attachments(
            44,
            vec![
                storage_attachment(440, "disk0", StorageRole::Boot, StorageAccess::ReadWrite),
                storage_attachment(441, "data0", StorageRole::Data, StorageAccess::ReadOnly),
            ],
        )
        .unwrap();
    manager
        .set_network_attachments(
            44,
            vec![fole::network::NetworkAttachment {
                network_id: 7,
                device_id: "user0".into(),
            }],
        )
        .unwrap();
    manager.start(44).unwrap();
    assert!(manager.backend_mut().is_running(44).unwrap());
    manager.stop_immediately(44).unwrap();
    assert!(!manager.backend_mut().is_running(44).unwrap());

    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn qemu_backend_runs_two_vms_with_independent_qmp_sockets() {
    let executable = match std::env::var_os("FOLE_QEMU_BINARY") {
        Some(path) => PathBuf::from(path),
        None => return,
    };
    let directory = std::env::temp_dir().join(format!("fole-qemu-multi-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let first_disk = directory.join("first.raw");
    let second_disk = directory.join("second.raw");
    std::fs::write(&first_disk, vec![0u8; 1024 * 1024]).unwrap();
    std::fs::write(&second_disk, vec![0u8; 1024 * 1024]).unwrap();

    let mut backend = fole::qemu::QemuBackend::new(directory.join("runtime"))
        .with_shutdown_timeout(std::time::Duration::from_millis(100));
    for (vm_id, disk_image) in [(51, first_disk), (52, second_disk)] {
        backend
            .configure_vm(
                vm_id,
                QemuLaunchConfig {
                    executable: executable.clone(),
                    machine: "q35".into(),
                    cpu: "max".into(),
                    accelerator: QemuAccelerator::Tcg,
                    disks: vec![QemuDiskConfig {
                        id: format!("disk-{vm_id}"),
                        image: disk_image,
                        format: DiskFormat::Raw,
                        read_only: false,
                    }],
                    networks: vec![],
                },
            )
            .unwrap();
    }

    let mut manager = fole::manager::HypervisorManager::new(
        backend,
        fole::reservation::ResourceLedger::new(VmConfig {
            vcpus: 4,
            memory_mib: 256,
        }),
    );
    manager
        .register(
            51,
            VmConfig {
                vcpus: 1,
                memory_mib: 64,
            },
        )
        .unwrap();
    manager
        .register(
            52,
            VmConfig {
                vcpus: 1,
                memory_mib: 64,
            },
        )
        .unwrap();
    manager
        .set_storage_attachments(
            51,
            vec![storage_attachment(
                510,
                "disk-51",
                StorageRole::Boot,
                StorageAccess::ReadWrite,
            )],
        )
        .unwrap();
    manager
        .set_storage_attachments(
            52,
            vec![storage_attachment(
                520,
                "disk-52",
                StorageRole::Boot,
                StorageAccess::ReadWrite,
            )],
        )
        .unwrap();
    manager.start(51).unwrap();
    manager.start(52).unwrap();
    assert!(manager.backend_mut().is_running(51).unwrap());
    assert!(manager.backend_mut().is_running(52).unwrap());
    assert_ne!(
        directory.join("runtime/vm-51/qmp.sock"),
        directory.join("runtime/vm-52/qmp.sock")
    );

    manager.stop(51).unwrap();
    assert!(!manager.backend_mut().is_running(51).unwrap());
    assert!(manager.backend_mut().is_running(52).unwrap());
    manager.stop(52).unwrap();
    assert!(!manager.backend_mut().is_running(52).unwrap());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn qemu_backend_reconnects_to_a_vm_after_manager_restart() {
    let executable = match std::env::var_os("FOLE_QEMU_BINARY") {
        Some(path) => PathBuf::from(path),
        None => return,
    };
    let directory = std::env::temp_dir().join(format!("fole-qemu-restart-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let disk = directory.join("guest.raw");
    std::fs::write(&disk, vec![0u8; 1024 * 1024]).unwrap();
    let runtime = directory.join("runtime");
    let state_path = directory.join("manager.state");
    let launch = QemuLaunchConfig {
        executable: executable.clone(),
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![QemuDiskConfig {
            id: "disk0".into(),
            image: disk.clone(),
            format: DiskFormat::Raw,
            read_only: false,
        }],
        networks: vec![],
    };
    let request = VmConfig {
        vcpus: 1,
        memory_mib: 64,
    };

    let mut first_backend = fole::qemu::QemuBackend::new(runtime.clone())
        .with_shutdown_timeout(std::time::Duration::from_millis(100));
    first_backend.configure_vm(71, launch.clone()).unwrap();
    let mut first_manager = fole::manager::HypervisorManager::with_store(
        first_backend,
        fole::reservation::ResourceLedger::new(VmConfig {
            vcpus: 2,
            memory_mib: 256,
        }),
        Box::new(fole::file_store::FileManagerStore::new(state_path.clone())),
    )
    .unwrap();
    first_manager.register(71, request).unwrap();
    first_manager
        .attach_storage(
            71,
            storage_attachment(710, "disk0", StorageRole::Boot, StorageAccess::ReadWrite),
        )
        .unwrap();
    first_manager.start(71).unwrap();
    drop(first_manager);

    let mut second_backend = fole::qemu::QemuBackend::new(runtime)
        .with_shutdown_timeout(std::time::Duration::from_millis(100));
    second_backend.configure_vm(71, launch).unwrap();
    let mut second_manager = fole::manager::HypervisorManager::with_store(
        second_backend,
        fole::reservation::ResourceLedger::new(VmConfig {
            vcpus: 2,
            memory_mib: 256,
        }),
        Box::new(fole::file_store::FileManagerStore::new(state_path)),
    )
    .unwrap();
    assert_eq!(
        second_manager.state(71),
        Some(fole::lifecycle::VmState::Running)
    );
    second_manager.stop(71).unwrap();
    assert_eq!(
        second_manager.state(71),
        Some(fole::lifecycle::VmState::Stopped)
    );
    drop(second_manager);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn qemu_backend_rejects_device_assignment_before_launch() {
    use fole::manager::VmBackend;

    let mut backend = fole::qemu::QemuBackend::new(PathBuf::from("/tmp/fole-qemu-device-test"));
    backend
        .configure_vm(
            91,
            QemuLaunchConfig {
                executable: PathBuf::from("qemu-system-x86_64"),
                machine: "q35".into(),
                cpu: "max".into(),
                accelerator: QemuAccelerator::Tcg,
                disks: Vec::new(),
                networks: Vec::new(),
            },
        )
        .unwrap();
    let devices = [DeviceAssignment {
        device_id: "gpu0".into(),
        guest_device_id: "display0".into(),
    }];

    let error = backend.validate_devices(91, &devices).unwrap_err();

    assert!(error.contains("QEMU device assignment is not configured"));
}

#[test]
fn qemu_backend_runs_kvm_when_host_access_is_available() {
    let executable = match std::env::var_os("FOLE_QEMU_BINARY") {
        Some(path) => PathBuf::from(path),
        None => return,
    };
    if std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_err()
    {
        eprintln!("Skipping KVM integration because /dev/kvm is unavailable");
        return;
    }

    let directory = std::env::temp_dir().join(format!("fole-qemu-kvm-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let disk = directory.join("guest.raw");
    std::fs::write(&disk, vec![0u8; 1024 * 1024]).unwrap();
    let mut backend = fole::qemu::QemuBackend::new(directory.join("runtime"))
        .with_shutdown_timeout(std::time::Duration::from_millis(100));
    backend
        .configure_vm(
            81,
            QemuLaunchConfig {
                executable,
                machine: "q35".into(),
                cpu: "host".into(),
                accelerator: QemuAccelerator::Kvm,
                disks: vec![QemuDiskConfig {
                    id: "disk0".into(),
                    image: disk,
                    format: DiskFormat::Raw,
                    read_only: false,
                }],
                networks: vec![],
            },
        )
        .unwrap();
    let mut manager = fole::manager::HypervisorManager::new(
        backend,
        fole::reservation::ResourceLedger::new(VmConfig {
            vcpus: 2,
            memory_mib: 256,
        }),
    );
    manager
        .register(
            81,
            VmConfig {
                vcpus: 1,
                memory_mib: 64,
            },
        )
        .unwrap();
    manager
        .attach_storage(
            81,
            storage_attachment(810, "disk0", StorageRole::Boot, StorageAccess::ReadWrite),
        )
        .unwrap();
    manager.start(81).unwrap();
    manager.stop(81).unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn storage_boot_role_maps_to_qemu_bootindex_and_access_must_match() {
    use fole::qemu::build_arguments_for_storage;

    let launch = QemuLaunchConfig {
        executable: PathBuf::from("qemu-system-x86_64"),
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![QemuDiskConfig {
            id: "boot0".into(),
            image: PathBuf::from("/tmp/boot.img"),
            format: DiskFormat::Raw,
            read_only: true,
        }],
        networks: vec![],
    };
    let storage = [storage_attachment(
        90,
        "boot0",
        StorageRole::Boot,
        StorageAccess::ReadOnly,
    )];

    let arguments = build_arguments_for_storage(
        &launch,
        VmConfig {
            vcpus: 1,
            memory_mib: 64,
        },
        "/tmp/fole-qmp.sock",
        &storage,
    )
    .unwrap();
    let joined = arguments
        .iter()
        .map(|argument| argument.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(joined.contains("virtio-blk-pci,drive=boot0-disk,id=boot0,bootindex=1"));

    let mismatched = [storage_attachment(
        90,
        "boot0",
        StorageRole::Boot,
        StorageAccess::ReadWrite,
    )];
    assert!(matches!(
        build_arguments_for_storage(
            &launch,
            VmConfig {
                vcpus: 1,
                memory_mib: 64,
            },
            "/tmp/fole-qmp.sock",
            &mismatched,
        ),
        Err(fole::qemu::QemuConfigError::StorageAccessMismatch(_))
    ));
}

#[test]
fn qemu_network_binding_requires_matching_consumer_network_and_device_ids() {
    let launch = QemuLaunchConfig {
        executable: PathBuf::from("qemu-system-x86_64"),
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![],
        networks: vec![QemuNetworkConfig {
            network_id: 73,
            id: "net0".into(),
            model: "virtio-net-pci".into(),
            backend: QemuNetworkBackend::User,
        }],
    };
    let networks = [NetworkAttachment {
        network_id: 73,
        device_id: "net0".into(),
    }];

    assert!(build_arguments_for_attachments(
        &launch,
        VmConfig {
            vcpus: 1,
            memory_mib: 64,
        },
        "/tmp/fole-qmp.sock",
        &[],
        &networks,
    )
    .is_ok());

    let mismatched_network = [NetworkAttachment {
        network_id: 74,
        device_id: "net0".into(),
    }];
    assert!(matches!(
        build_arguments_for_attachments(
            &launch,
            VmConfig {
                vcpus: 1,
                memory_mib: 64,
            },
            "/tmp/fole-qmp.sock",
            &[],
            &mismatched_network,
        ),
        Err(fole::qemu::QemuConfigError::NetworkDeviceMismatch)
    ));
}
