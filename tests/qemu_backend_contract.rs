// SPDX-License-Identifier: BSD-3-Clause

use std::path::PathBuf;

use fole::capabilities::IsolationProfile;
use fole::device::DeviceAssignment;
use fole::network::NetworkAttachment;
use fole::qemu::{
    build_arguments, build_arguments_for_attachments, DiskFormat, QemuAccelerator, QemuDiskConfig,
    QemuEvdevInputConfig, QemuFirmwareConfig, QemuLaunchConfig, QemuNetworkBackend,
    QemuNetworkConfig,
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
    assert!(args
        .iter()
        .any(|arg| arg == "tap,id=bridge0,ifname=tap0,script=no,downscript=no,vhost=on"));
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
    for path in ["/tmp/a,b.sock", "path=/tmp/qmp.sock"] {
        assert_eq!(
            build_arguments(
                &launch,
                VmConfig {
                    vcpus: 1,
                    memory_mib: 1024
                },
                path
            ),
            Err(fole::qemu::QemuConfigError::InvalidQmpPath),
            "{path:?}"
        );
    }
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

/// Writes a launcher that runs `FOLE_QEMU_BINARY` with the backend's arguments
/// and a second QMP monitor, because the backend occupies the only one it adds.
/// Returns the launcher and the monitor socket.
#[cfg(unix)]
fn qemu_with_second_monitor(directory: &std::path::Path) -> (PathBuf, PathBuf) {
    let launcher = directory.join("qemu");
    // Written by another process, so no parallel test can inherit a writable
    // descriptor and make the launch fail with ETXTBSY.
    let status = std::process::Command::new("sh")
        .args([
            "-c",
            r#"printf '%s\n' '#!/bin/sh' 'exec "$FOLE_QEMU_BINARY" "$@" -qmp "unix:$0.qmp,server=on,wait=off"' > "$1" && chmod +x "$1""#,
            "sh",
        ])
        .arg(&launcher)
        .status()
        .unwrap();
    assert!(status.success());
    (launcher, directory.join("qemu.qmp"))
}

/// Returns QEMU's one-line reply to `query-block`.
#[cfg(unix)]
fn query_block(monitor: &std::path::Path) -> std::io::Result<String> {
    use std::io::{BufRead, BufReader, Write};

    let mut stream = std::os::unix::net::UnixStream::connect(monitor)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    stream.write_all(
        b"{\"execute\":\"qmp_capabilities\"}\n{\"execute\":\"query-block\",\"id\":\"fole-block\"}\n",
    )?;
    // The greeting, the first reply, and any events do not carry this ID.
    BufReader::new(stream)
        .lines()
        .find(|line| {
            line.as_ref()
                .map_or(true, |line| line.contains("\"fole-block\""))
        })
        .unwrap_or_else(|| Err(std::io::ErrorKind::UnexpectedEof.into()))
}

#[test]
#[cfg(unix)]
fn qemu_backend_starts_and_stops_a_vm_with_uefi_firmware() {
    let (Some(_), Some(code), Some(vars_template)) = (
        std::env::var_os("FOLE_QEMU_BINARY"),
        std::env::var_os("FOLE_QEMU_FIRMWARE_CODE"),
        std::env::var_os("FOLE_QEMU_FIRMWARE_VARS"),
    ) else {
        return;
    };
    let directory = std::env::temp_dir().join(format!("fole-qemu-uefi-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let vars = directory.join("guest-vars.fd");
    std::fs::copy(vars_template, &vars).unwrap();
    let code = PathBuf::from(code);
    let (executable, monitor) = qemu_with_second_monitor(&directory);

    let mut backend = fole::qemu::QemuBackend::new(directory.join("runtime"))
        .with_shutdown_timeout(std::time::Duration::from_millis(100));
    backend
        .configure_vm(
            89,
            QemuLaunchConfig {
                executable,
                machine: "q35".into(),
                cpu: "max".into(),
                accelerator: QemuAccelerator::Tcg,
                disks: vec![],
                networks: vec![],
            },
        )
        .unwrap();
    backend
        .set_firmware(
            89,
            Some(QemuFirmwareConfig {
                code: code.clone(),
                vars: vars.clone(),
            }),
        )
        .unwrap();

    let mut manager = fole::manager::HypervisorManager::new(
        backend,
        fole::reservation::ResourceLedger::new(VmConfig {
            vcpus: 1,
            memory_mib: 128,
        }),
    );
    manager
        .register(
            89,
            VmConfig {
                vcpus: 1,
                memory_mib: 64,
            },
        )
        .unwrap();
    manager.start(89).unwrap();
    assert!(manager.backend_mut().is_running(89).unwrap());
    // Checked after the stop, so that a failure does not leave QEMU running.
    let blocks = query_block(&monitor);
    manager.stop(89).unwrap();
    assert!(!manager.backend_mut().is_running(89).unwrap());
    std::fs::remove_dir_all(directory).unwrap();

    // `qdev` names the device that uses a drive. A drive that QEMU only opened
    // has none. QEMU lists each drive with `device` as its first member.
    let blocks = blocks.unwrap();
    let drives: Vec<_> = blocks.split("{\"device\": ").skip(1).collect();
    assert_eq!(drives.len(), 2, "expected two pflash drives: {blocks}");
    for (unit, (path, read_only)) in [(code, true), (vars, false)].into_iter().enumerate() {
        for member in [
            format!("\"qdev\": \"/machine/system.flash{unit}\""),
            format!("\"file\": \"{}\"", path.display()),
            format!("\"ro\": {read_only}"),
        ] {
            assert!(
                drives[unit].contains(&member),
                "pflash unit {unit} lacks {member}: {blocks}"
            );
        }
    }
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

    let mut second_backend = fole::qemu::QemuBackend::new(runtime.clone())
        .with_shutdown_timeout(std::time::Duration::from_millis(100));
    second_backend.configure_vm(71, launch).unwrap();
    let mut second_manager = fole::manager::HypervisorManager::with_store(
        second_backend,
        fole::reservation::ResourceLedger::new(VmConfig {
            vcpus: 2,
            memory_mib: 256,
        }),
        Box::new(fole::file_store::FileManagerStore::new(state_path.clone())),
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
    assert_eq!(second_manager.resources().available().memory_mib, 256);
    second_manager.start(71).unwrap();
    second_manager.stop_immediately(71).unwrap();
    drop(second_manager);
    std::fs::remove_dir_all(directory).unwrap();
}

/// The process record sits beside the QMP socket, so saved manager state is the
/// same with and without it.
#[cfg(target_os = "linux")]
#[test]
fn real_qemu_that_exits_while_no_manager_runs_is_recovered_from_its_process_record() {
    use fole::{lifecycle::VmState, manager::HypervisorManager};
    use std::io::Write;

    if std::env::var_os("FOLE_QEMU_BINARY").is_none() {
        return;
    }
    let directory = std::env::temp_dir().join(format!("fole-qemu-gone-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let (executable, monitor) = qemu_with_second_monitor(&directory);
    let state = directory.join("manager.state");
    let record = directory.join("runtime/vm-92/process");
    let config = VmConfig {
        vcpus: 1,
        memory_mib: 64,
    };
    let restore = || {
        let mut backend = fole::qemu::QemuBackend::new(directory.join("runtime"));
        backend
            .configure_vm(
                92,
                QemuLaunchConfig {
                    executable: executable.clone(),
                    machine: "q35".into(),
                    cpu: "max".into(),
                    accelerator: QemuAccelerator::Tcg,
                    disks: vec![],
                    networks: vec![],
                },
            )
            .unwrap();
        HypervisorManager::with_store(
            backend,
            fole::reservation::ResourceLedger::new(config),
            Box::new(fole::file_store::FileManagerStore::new(state.clone())),
        )
    };
    let mut manager = restore().unwrap();
    manager.register(92, config).unwrap();
    manager.start(92).unwrap();
    drop(manager);

    let mut stream = std::os::unix::net::UnixStream::connect(&monitor).unwrap();
    stream
        .write_all(b"{\"execute\":\"qmp_capabilities\"}\n{\"execute\":\"quit\"}\n")
        .unwrap();
    // The monitor closes when QEMU exits.
    let _ = std::io::copy(&mut stream, &mut std::io::sink());

    let saved_state = std::fs::read(&state).unwrap();
    let evidence = std::fs::read(&record).unwrap();
    std::fs::remove_file(&record).unwrap();
    assert!(restore().is_err(), "nothing shows that the process exited");
    assert_eq!(std::fs::read(&state).unwrap(), saved_state);

    std::fs::write(&record, evidence).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut manager = loop {
        match restore() {
            Ok(manager) => break manager,
            Err(error) => assert!(std::time::Instant::now() < deadline, "{error}"),
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(manager.state(92), Some(VmState::Failed));
    assert_eq!(manager.resources().available(), config);
    assert_eq!(manager.reset_failed(92), Ok(()));
    manager.start(92).unwrap();
    manager.stop_immediately(92).unwrap();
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
fn qemu_backend_refuses_one_physical_function_configured_for_two_vms() {
    use fole::qemu::{QemuVfioFunctionConfig, QemuVfioGroupConfig};

    let mut backend = fole::qemu::QemuBackend::new(PathBuf::from("/tmp/fole-qemu-vfio-owner"));
    let launch = |name: &str| QemuLaunchConfig {
        executable: PathBuf::from("qemu-system-x86_64"),
        machine: "q35".into(),
        cpu: name.into(),
        accelerator: QemuAccelerator::Kvm,
        disks: Vec::new(),
        networks: Vec::new(),
    };
    let groups = |inventory_id: &str, guest_id: &str| {
        vec![QemuVfioGroupConfig {
            device_id: inventory_id.into(),
            id: guest_id.into(),
            functions: vec![QemuVfioFunctionConfig {
                bdf: "ffff:ff:1f.7".into(),
                vendor_id: 0x1234,
                device_id: 0x5678,
            }],
        }]
    };

    backend
        .configure_vm_with_vfio_groups(94, launch("host"), groups("gpu-a", "gpu0"))
        .unwrap();
    let result = backend.configure_vm_with_vfio_groups(95, launch("host"), groups("gpu-b", "gpu1"));

    assert!(matches!(
        result,
        Err(
            fole::qemu::QemuBackendError::VfioFunctionAlreadyConfigured {
                owner_vm_id: 94,
                ..
            }
        )
    ));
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

#[cfg(unix)]
#[test]
fn rejects_hard_linked_writable_images_attached_to_two_vms_under_distinct_ids() {
    use fole::manager::HypervisorManager;
    use fole::qemu::QemuBackend;
    use fole::reservation::ResourceLedger;

    let resources = VmConfig {
        vcpus: 1,
        memory_mib: 128,
    };
    let root = std::env::temp_dir().join(format!(
        "fole-storage-alias-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
    let first_image = root.join("first.raw");
    let alias_image = root.join("alias.raw");
    std::fs::write(&first_image, b"shared backing").unwrap();
    std::fs::hard_link(&first_image, &alias_image).unwrap();

    let mut backend = QemuBackend::new(root.join("runtime"));
    for (vm_id, image) in [(7, first_image), (8, alias_image)] {
        backend
            .configure_vm(
                vm_id,
                QemuLaunchConfig {
                    executable: PathBuf::from("qemu-system-x86_64"),
                    machine: "q35".into(),
                    cpu: "max".into(),
                    accelerator: QemuAccelerator::Tcg,
                    disks: vec![QemuDiskConfig {
                        id: "disk0".into(),
                        image,
                        format: DiskFormat::Raw,
                        read_only: false,
                    }],
                    networks: vec![],
                },
            )
            .unwrap();
    }
    let mut manager = HypervisorManager::new(
        backend,
        ResourceLedger::new(VmConfig {
            vcpus: 2,
            memory_mib: 256,
        }),
    );

    for (vm_id, volume_id) in [(7, 70), (8, 80)] {
        manager.register(vm_id, resources).unwrap();
        let attachment = storage_attachment(
            volume_id,
            "disk0",
            StorageRole::Boot,
            StorageAccess::ReadWrite,
        );
        let result = manager.attach_storage(vm_id, attachment);
        if vm_id == 7 {
            assert_eq!(result, Ok(()));
        } else {
            // This must be rejected before the second VM's metadata is persisted.
            assert!(result.is_err(), "aliased writable storage was accepted");
            assert!(manager.storage_attachments(vm_id).unwrap().is_empty());
        }
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_unconfigured_stopped_vm_does_not_block_another_vms_storage_validation() {
    let mut backend = fole::qemu::QemuBackend::new(PathBuf::from("/run/fole-storage-plan"));
    backend
        .configure_vm(
            101,
            QemuLaunchConfig {
                executable: PathBuf::from("qemu-system-x86_64"),
                machine: "q35".into(),
                cpu: "max".into(),
                accelerator: QemuAccelerator::Tcg,
                disks: vec![QemuDiskConfig {
                    id: "owner-boot".into(),
                    image: PathBuf::from("/var/lib/fole/owner.raw"),
                    format: DiskFormat::Raw,
                    read_only: false,
                }],
                networks: vec![],
            },
        )
        .unwrap();

    let result = fole::manager::VmBackend::validate_storage_configuration(
        &backend,
        &[
            (
                101,
                vec![storage_attachment(
                    1,
                    "owner-boot",
                    StorageRole::Boot,
                    StorageAccess::ReadWrite,
                )],
            ),
            (
                202,
                vec![storage_attachment(
                    2,
                    "talos-boot",
                    StorageRole::Boot,
                    StorageAccess::ReadWrite,
                )],
            ),
        ],
    );

    assert_eq!(result, Ok(()));
}

#[cfg(unix)]
#[test]
fn rejects_path_and_inherited_descriptor_aliases_across_vms() {
    use std::{fs::OpenOptions, os::fd::AsRawFd};

    use fole::manager::HypervisorManager;
    use fole::qemu::{QemuBackend, QemuInheritedDiskConfig, QemuInheritedDiskKind};
    use fole::reservation::ResourceLedger;

    let root = std::env::temp_dir().join(format!(
        "fole-storage-fd-alias-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
    let image = root.join("shared.raw");
    std::fs::write(&image, b"shared backing").unwrap();
    let inherited_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&image)
        .unwrap();

    let resources = VmConfig {
        vcpus: 1,
        memory_mib: 128,
    };
    let mut backend = QemuBackend::new(root.join("runtime"));
    for vm_id in [7, 8] {
        backend
            .configure_vm(
                vm_id,
                QemuLaunchConfig {
                    executable: PathBuf::from("qemu-system-x86_64"),
                    machine: "q35".into(),
                    cpu: "max".into(),
                    accelerator: QemuAccelerator::Tcg,
                    disks: if vm_id == 7 {
                        vec![QemuDiskConfig {
                            id: "disk0".into(),
                            image: image.clone(),
                            format: DiskFormat::Raw,
                            read_only: false,
                        }]
                    } else {
                        vec![]
                    },
                    networks: vec![],
                },
            )
            .unwrap();
    }
    backend
        .set_inherited_disks(
            8,
            vec![QemuInheritedDiskConfig {
                fd: inherited_file.as_raw_fd(),
                volume_id: 80,
                device_id: "disk0".into(),
                role: StorageRole::Boot,
                access: StorageAccess::ReadWrite,
                kind: QemuInheritedDiskKind::RegularFile,
            }],
        )
        .unwrap();
    let mut manager = HypervisorManager::new(
        backend,
        ResourceLedger::new(VmConfig {
            vcpus: 2,
            memory_mib: 256,
        }),
    );
    for (vm_id, volume_id) in [(7, 70), (8, 80)] {
        manager.register(vm_id, resources).unwrap();
        let result = manager.attach_storage(
            vm_id,
            storage_attachment(
                volume_id,
                "disk0",
                StorageRole::Boot,
                StorageAccess::ReadWrite,
            ),
        );
        assert_eq!(result.is_ok(), vm_id == 7);
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn rejects_read_only_storage_identity_assigned_to_two_vms() {
    use fole::manager::HypervisorManager;
    use fole::qemu::QemuBackend;
    use fole::reservation::ResourceLedger;

    let root = std::env::temp_dir().join(format!(
        "fole-readonly-storage-alias-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
    let image = root.join("shared.raw");
    std::fs::write(&image, b"shared backing").unwrap();

    let resources = VmConfig {
        vcpus: 1,
        memory_mib: 128,
    };
    let mut backend = QemuBackend::new(root.join("runtime"));
    for vm_id in [7, 8] {
        backend
            .configure_vm(
                vm_id,
                QemuLaunchConfig {
                    executable: PathBuf::from("qemu-system-x86_64"),
                    machine: "q35".into(),
                    cpu: "max".into(),
                    accelerator: QemuAccelerator::Tcg,
                    disks: vec![QemuDiskConfig {
                        id: "disk0".into(),
                        image: image.clone(),
                        format: DiskFormat::Raw,
                        read_only: true,
                    }],
                    networks: vec![],
                },
            )
            .unwrap();
    }
    let mut manager = HypervisorManager::new(
        backend,
        ResourceLedger::new(VmConfig {
            vcpus: 2,
            memory_mib: 256,
        }),
    );
    for (vm_id, volume_id) in [(7, 70), (8, 80)] {
        manager.register(vm_id, resources).unwrap();
        let result = manager.attach_storage(
            vm_id,
            storage_attachment(
                volume_id,
                "disk0",
                StorageRole::Data,
                StorageAccess::ReadOnly,
            ),
        );
        assert_eq!(result.is_ok(), vm_id == 7);
    }
    assert!(manager.storage_attachments(8).unwrap().is_empty());
    std::fs::remove_dir_all(&root).unwrap();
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

#[cfg(unix)]
enum PeerAction {
    Reply,
    HangUp,
    ReplyThenExit,
}

/// Serves scripted QMP sessions on the VM socket. The path keeps listening after
/// a hang-up, like a live QEMU, until `ReplyThenExit` closes the listener. The
/// listener closes before the reply, so the client cannot race a reconnect.
#[cfg(unix)]
fn scripted_qmp_peer(
    name: &str,
    vm_id: u64,
    mut respond: impl FnMut(usize, &str) -> PeerAction + Send + 'static,
) -> (PathBuf, PathBuf) {
    use std::io::{BufRead, BufReader, Write};

    let runtime = std::env::temp_dir().join(format!("fole-{name}-{}", std::process::id()));
    let directory = runtime.join(format!("vm-{vm_id}"));
    std::fs::create_dir_all(&directory).unwrap();
    let socket = directory.join("qmp.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for session in 0.. {
            let (mut stream, _) = listener.accept().unwrap();
            if stream.write_all(b"{\"QMP\": {}}\r\n").is_err() {
                continue;
            }
            for request in BufReader::new(stream.try_clone().unwrap()).lines() {
                let Ok(request) = request else { break };
                let action = if ["qmp_capabilities", "query-name"]
                    .iter()
                    .any(|command| request.contains(command))
                {
                    PeerAction::Reply
                } else {
                    respond(session, &request)
                };
                if matches!(action, PeerAction::HangUp) {
                    break;
                }
                let id = request
                    .rsplit_once("\"id\":\"")
                    .and_then(|(_, rest)| rest.split('"').next())
                    .unwrap();
                let reply = format!("{{\"return\": {{}}, \"id\": \"{id}\"}}\r\n");
                if matches!(action, PeerAction::ReplyThenExit) {
                    drop(listener);
                    let _ = stream.write_all(reply.as_bytes());
                    return;
                }
                if stream.write_all(reply.as_bytes()).is_err() {
                    break;
                }
            }
        }
    });
    (runtime, socket)
}

#[cfg(unix)]
fn assert_liveness_unknown(backend: &mut fole::qemu::QemuBackend, vm_id: u64) {
    use fole::manager::VmBackend;

    let unknown = fole::qemu::QemuBackendError::LivenessUnknown { vm_id };
    assert_eq!(backend.is_running(vm_id), Err(unknown.clone()));
    assert_eq!(backend.check_running(vm_id), Err(unknown.to_string()));
    assert_eq!(backend.stop(vm_id), Err(unknown.to_string()));
    assert_eq!(backend.stop_immediately(vm_id), Err(unknown.to_string()));
}

#[cfg(unix)]
fn start_minimal_vm(
    backend: &mut fole::qemu::QemuBackend,
    vm_id: u64,
    executable: &str,
) -> Result<(), String> {
    backend
        .configure_vm(
            vm_id,
            QemuLaunchConfig {
                executable: PathBuf::from(executable),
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
    fole::manager::VmBackend::start(
        backend,
        vm_id,
        VmConfig {
            vcpus: 1,
            memory_mib: 64,
        },
        IsolationProfile::Standard,
        &[storage_attachment(
            1,
            "disk0",
            StorageRole::Boot,
            StorageAccess::ReadWrite,
        )],
        &[],
        &[],
    )
}

#[cfg(unix)]
#[test]
fn reattached_vm_stays_running_when_only_its_qmp_session_is_lost() {
    let (runtime, socket) = scripted_qmp_peer("qmp-session-lost", 74, |session, _| {
        if session == 0 {
            PeerAction::HangUp
        } else {
            PeerAction::Reply
        }
    });
    let mut backend = fole::qemu::QemuBackend::new(runtime.clone());

    assert_eq!(backend.is_running(74), Ok(true), "reattach");
    assert_eq!(backend.is_running(74), Ok(true), "session lost");
    assert_eq!(backend.is_running(74), Ok(true), "session replaced");
    assert!(socket.exists(), "the live VM must stay reachable");
    std::fs::remove_dir_all(runtime).unwrap();
}

#[cfg(unix)]
#[test]
fn qemu_reports_an_existing_process_as_a_refused_start() {
    let (runtime, socket) =
        scripted_qmp_peer("qmp-start-already-running", 89, |_, _| PeerAction::Reply);
    let mut backend = fole::qemu::QemuBackend::new(runtime.clone());
    backend
        .configure_vm(
            89,
            QemuLaunchConfig {
                executable: PathBuf::from("qemu-system-x86_64"),
                machine: "q35".into(),
                cpu: "max".into(),
                accelerator: QemuAccelerator::Tcg,
                disks: vec![],
                networks: vec![],
            },
        )
        .unwrap();

    let error = fole::manager::VmBackend::start_outcome(
        &mut backend,
        89,
        VmConfig {
            vcpus: 1,
            memory_mib: 512,
        },
        IsolationProfile::Standard,
        &[],
        &[],
        &[],
    )
    .unwrap_err();

    assert!(matches!(
        error,
        fole::manager::BackendStartError::Refused(message)
            if message.contains("AlreadyRunning")
    ));
    assert_eq!(backend.is_running(89), Ok(true));
    assert!(socket.exists());
    std::fs::remove_dir_all(runtime).unwrap();
}

#[cfg(unix)]
#[test]
fn firmware_of_a_running_vm_cannot_change() {
    let (runtime, _) = scripted_qmp_peer("qmp-firmware", 90, |_, _| PeerAction::Reply);
    let mut backend = fole::qemu::QemuBackend::new(runtime.clone());
    backend
        .configure_vm(
            90,
            QemuLaunchConfig {
                executable: PathBuf::from("qemu-system-x86_64"),
                machine: "q35".into(),
                cpu: "max".into(),
                accelerator: QemuAccelerator::Tcg,
                disks: vec![],
                networks: vec![],
            },
        )
        .unwrap();
    assert_eq!(backend.is_running(90), Ok(true));
    let firmware = QemuFirmwareConfig {
        code: "/fw/CODE.fd".into(),
        vars: "/vm/VARS.fd".into(),
    };
    for setting in [Some(firmware), None] {
        assert_eq!(
            backend.set_firmware(90, setting),
            Err(fole::qemu::QemuBackendError::AlreadyRunning { vm_id: 90 })
        );
    }
    std::fs::remove_dir_all(runtime).unwrap();
}

#[cfg(unix)]
#[test]
fn inputs_of_a_running_vm_cannot_change() {
    let (runtime, _) = scripted_qmp_peer("qmp-inputs", 91, |_, _| PeerAction::Reply);
    let mut backend = fole::qemu::QemuBackend::new(runtime.clone());
    backend
        .configure_vm(
            91,
            QemuLaunchConfig {
                executable: PathBuf::from("qemu-system-x86_64"),
                machine: "q35".into(),
                cpu: "max".into(),
                accelerator: QemuAccelerator::Tcg,
                disks: vec![],
                networks: vec![],
            },
        )
        .unwrap();
    assert_eq!(backend.is_running(91), Ok(true));
    let keyboard = QemuEvdevInputConfig {
        id: "kbd0".into(),
        path: "/dev/input/event3".into(),
        grab_all: true,
    };
    for inputs in [vec![keyboard], vec![]] {
        assert_eq!(
            backend.set_inputs(91, inputs),
            Err(fole::qemu::QemuBackendError::AlreadyRunning { vm_id: 91 })
        );
    }
    std::fs::remove_dir_all(runtime).unwrap();
}

#[cfg(unix)]
#[test]
fn immediate_stop_is_not_confirmed_by_a_lost_qmp_session() {
    let (runtime, socket) = scripted_qmp_peer("qmp-stop-unconfirmed", 75, |_, request| {
        if request.contains("\"quit\"") {
            PeerAction::Reply
        } else {
            PeerAction::HangUp
        }
    });
    let mut backend = fole::qemu::QemuBackend::new(runtime.clone());

    assert!(fole::manager::VmBackend::stop_immediately(&mut backend, 75).is_err());
    assert!(socket.exists(), "the live VM must stay reachable");
    std::fs::remove_dir_all(runtime).unwrap();
}

#[cfg(unix)]
#[test]
fn detached_stop_is_not_confirmed_when_the_qmp_socket_closes() {
    use fole::manager::VmBackend;

    let unknown = |vm_id| Err(fole::qemu::QemuBackendError::LivenessUnknown { vm_id }.to_string());
    for (vm_id, name, last_command) in [
        (76, "qmp-closed-by-quit", "\"quit\""),
        (77, "qmp-closed-by-powerdown", "\"system_powerdown\""),
    ] {
        let (runtime, socket) = scripted_qmp_peer(name, vm_id, move |_, request| {
            if request.contains(last_command) {
                PeerAction::ReplyThenExit
            } else {
                PeerAction::Reply
            }
        });
        let mut backend = fole::qemu::QemuBackend::new(runtime.clone());

        let stopped = if last_command.contains("quit") {
            backend.stop_immediately(vm_id)
        } else {
            backend.stop(vm_id)
        };
        assert_eq!(stopped, unknown(vm_id), "{name}");
        assert_liveness_unknown(&mut backend, vm_id);
        assert!(socket.exists(), "unconfirmed exits keep their socket");

        std::fs::remove_file(&socket).unwrap();
        assert_liveness_unknown(&mut backend, vm_id);
        assert_eq!(
            start_minimal_vm(&mut backend, vm_id, "/fole-test/must-not-launch"),
            unknown(vm_id)
        );
        std::fs::remove_dir_all(runtime).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn new_backend_does_not_treat_a_refused_socket_as_an_exit() {
    let runtime = std::env::temp_dir().join(format!("fole-qmp-refused-{}", std::process::id()));
    let socket = runtime.join("vm-78").join("qmp.sock");
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    // A child forked by a parallel test can hold the listener until it execs.
    while std::os::unix::net::UnixStream::connect(&socket).is_ok() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let mut backend = fole::qemu::QemuBackend::new(runtime.clone());

    assert_liveness_unknown(&mut backend, 78);
    assert_eq!(
        start_minimal_vm(&mut backend, 78, "/fole-test/must-not-launch"),
        Err(fole::qemu::QemuBackendError::LivenessUnknown { vm_id: 78 }.to_string())
    );
    assert!(socket.exists(), "unconfirmed exits keep their socket");
    std::fs::remove_dir_all(runtime).unwrap();
}

#[cfg(unix)]
#[test]
fn new_backend_does_not_treat_a_missing_socket_as_an_exit() {
    let runtime = std::env::temp_dir().join(format!("fole-qmp-missing-{}", std::process::id()));
    let mut backend = fole::qemu::QemuBackend::new(runtime);

    assert_liveness_unknown(&mut backend, 79);
}

#[cfg(unix)]
#[test]
fn reaped_child_is_a_confirmed_exit() {
    use fole::manager::VmBackend;

    let runtime = std::env::temp_dir().join(format!("fole-qmp-reaped-{}", std::process::id()));
    let mut backend = fole::qemu::QemuBackend::new(runtime.clone());

    // `false` exits at once, so the backend reaps its own child.
    let error = start_minimal_vm(&mut backend, 80, "false").unwrap_err();
    assert!(error.contains("exited before QMP"), "{error}");
    assert_eq!(backend.is_running(80), Ok(false));
    assert_eq!(backend.stop(80), Ok(()));
    assert_eq!(backend.stop_immediately(80), Ok(()));
    std::fs::remove_dir_all(runtime).unwrap();
}

#[cfg(unix)]
#[test]
fn spawn_error_proves_that_this_backend_did_not_launch_the_vm() {
    use fole::manager::VmBackend;

    let runtime = std::env::temp_dir().join(format!("fole-qmp-spawn-error-{}", std::process::id()));
    let mut backend = fole::qemu::QemuBackend::new(runtime);
    let _error = start_minimal_vm(&mut backend, 82, "/fole-test/missing-qemu").unwrap_err();

    assert_eq!(backend.check_running(82), Ok(false));
}

/// QEMU can exit right after binding its QMP socket, before the backend sees it.
/// The leftover must not block a retry.
#[cfg(unix)]
#[test]
fn failed_real_qemu_launch_does_not_leave_a_blocking_socket() {
    let Some(executable) = std::env::var_os("FOLE_QEMU_BINARY") else {
        return;
    };
    let runtime = std::env::temp_dir().join(format!("fole-qmp-early-{}", std::process::id()));
    // `start_minimal_vm` uses a disk image path that must not exist here.
    assert!(!std::path::Path::new("/tmp/guest.raw").exists());
    for vm_id in 81..86 {
        let mut backend = fole::qemu::QemuBackend::new(runtime.clone());
        let error =
            start_minimal_vm(&mut backend, vm_id, executable.to_str().unwrap()).unwrap_err();
        assert!(error.contains("exited before QMP"), "{error}");
        let socket = runtime.join(format!("vm-{vm_id}")).join("qmp.sock");
        assert!(!socket.exists(), "the dead child's socket must be removed");
    }
    std::fs::remove_dir_all(runtime).unwrap();
}

/// A new backend confirms the exit of a failed VM from its process record. Without
/// the record, a missing QMP socket does not prove that the process exited.
#[cfg(unix)]
#[test]
fn failed_vm_recovery_keeps_unknown_vm_stopping_without_failing_manager() {
    use fole::{lifecycle::VmState, manager::HypervisorManager};

    let directory = std::env::temp_dir().join(format!("fole-qemu-reset-{}", std::process::id()));
    let state = directory.join("manager.state");
    let restore = || {
        let mut backend = fole::qemu::QemuBackend::new(directory.join("runtime"));
        backend
            .configure_vm(
                90,
                QemuLaunchConfig {
                    // Exits at once, so the backend reaps its own child.
                    executable: "false".into(),
                    machine: "q35".into(),
                    cpu: "max".into(),
                    accelerator: QemuAccelerator::Tcg,
                    disks: vec![],
                    networks: vec![],
                },
            )
            .unwrap();
        let resources = VmConfig {
            vcpus: 1,
            memory_mib: 64,
        };
        HypervisorManager::with_store(
            backend,
            fole::reservation::ResourceLedger::new(resources),
            Box::new(fole::file_store::FileManagerStore::new(state.clone())),
        )
    };

    let mut manager = restore().unwrap();
    let config = VmConfig {
        vcpus: 1,
        memory_mib: 64,
    };
    manager.register(90, config).unwrap();
    assert!(manager.start(90).is_err());
    assert_eq!(manager.state(90), Some(VmState::Failed));
    assert_eq!(manager.reset_failed(90), Ok(()));
    assert_eq!(manager.state(90), Some(VmState::Stopped));
    assert!(manager.start(90).is_err());
    drop(manager);

    #[cfg(target_os = "linux")]
    {
        let recovered = restore().unwrap();
        assert_eq!(recovered.state(90), Some(VmState::Failed));
        assert_eq!(recovered.resources().available(), config);
        drop(recovered);
        std::fs::remove_file(directory.join("runtime/vm-90/process")).unwrap();
    }
    let recovered = restore().unwrap();
    assert_eq!(recovered.state(90), Some(VmState::Stopping));
    assert_eq!(
        recovered.resources().available(),
        VmConfig {
            vcpus: 0,
            memory_mib: 0,
        },
        "the possibly-live VM keeps its reservation"
    );
    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
#[test]
fn real_qemu_that_exits_on_its_own_can_be_reset_and_started_again() {
    use fole::{lifecycle::VmState, manager::HypervisorManager};
    use std::io::Write;

    if std::env::var_os("FOLE_QEMU_BINARY").is_none() {
        return;
    }
    let directory = std::env::temp_dir().join(format!("fole-qemu-exit-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let (executable, monitor) = qemu_with_second_monitor(&directory);
    let mut backend = fole::qemu::QemuBackend::new(directory.join("runtime"));
    backend
        .configure_vm(
            91,
            QemuLaunchConfig {
                executable,
                machine: "q35".into(),
                cpu: "max".into(),
                accelerator: QemuAccelerator::Tcg,
                disks: vec![],
                networks: vec![],
            },
        )
        .unwrap();
    let config = VmConfig {
        vcpus: 1,
        memory_mib: 64,
    };
    let mut manager =
        HypervisorManager::new(backend, fole::reservation::ResourceLedger::new(config));
    manager.register(91, config).unwrap();
    manager.start(91).unwrap();

    // Ends QEMU without the manager, as a guest power-off would.
    let mut stream = std::os::unix::net::UnixStream::connect(&monitor).unwrap();
    stream
        .write_all(b"{\"execute\":\"qmp_capabilities\"}\n{\"execute\":\"quit\"}\n")
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while manager.reconcile(91) != Ok(VmState::Failed) {
        assert!(std::time::Instant::now() < deadline, "QEMU did not exit");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let reset = manager.reset_failed(91);
    let restarted = manager.start(91);
    let stopped = manager.stop_immediately(91);
    std::fs::remove_dir_all(directory).unwrap();
    assert_eq!(reset, Ok(()));
    assert_eq!(restarted, Ok(()));
    assert_eq!(stopped, Ok(()));
}

/// Disk image with a boot sector for q35 with SeaBIOS. The first boot suspends to RAM. The wakeup has
/// no resume vector, so the firmware boots it again, and it then powers off when the
/// ACPI power button is pressed. A press before that is lost.
#[cfg(unix)]
fn suspending_guest() -> Vec<u8> {
    let mut sector = vec![
        0xfa, // cli
        0xb0, 0x70, 0xe6, 0x70, 0xe4, 0x71, // al = CMOS byte 0x70, kept over wakeup
        0x3c, 0x5a, 0x74, 0x0e, // if al == 0x5a, skip to the second boot
        0xb0, 0x5a, 0xe6, 0x71, // CMOS byte 0x70 = 0x5a
        0xba, 0x04, 0x06, 0xb8, 0x00, 0x24, 0xef, // PM1 control = sleep in S3
        0xf4, 0xeb, 0xfd, // halt
        0xba, 0x02, 0x06, 0xb8, 0x00, 0x01, 0xef, // PM1 enable = power button
        0xba, 0x00, 0x06, // wait for the power button in PM1 status
        0xed, 0xf6, 0xc4, 0x01, 0x74, 0xfa, //
        0xba, 0x04, 0x06, 0xb8, 0x00, 0x20, 0xef, // PM1 control = power off
        0xf4, 0xeb, 0xfd, // halt
    ];
    sector.resize(510, 0);
    sector.extend([0x55, 0xaa]);
    // SeaBIOS hangs on a virtio disk of a single sector.
    sector.resize(1024 * 1024, 0);
    sector
}

#[cfg(unix)]
#[test]
fn real_suspended_guest_is_woken_and_powers_itself_off() {
    use fole::manager::VmBackend;
    use std::io::{BufRead, BufReader, Write};
    use std::time::{Duration, Instant};

    if std::env::var_os("FOLE_QEMU_BINARY").is_none() {
        return;
    }
    let directory = std::env::temp_dir().join(format!("fole-qemu-s3-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let image = directory.join("guest.raw");
    std::fs::write(&image, suspending_guest()).unwrap();
    let (executable, monitor) = qemu_with_second_monitor(&directory);
    let mut backend = fole::qemu::QemuBackend::new(directory.join("runtime"))
        .with_shutdown_timeout(Duration::from_secs(15));
    let config = QemuLaunchConfig {
        executable,
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![QemuDiskConfig {
            id: "disk0".into(),
            image,
            format: DiskFormat::Raw,
            read_only: false,
        }],
        networks: vec![],
    };
    backend.configure_vm(92, config).unwrap();
    let resources = VmConfig {
        vcpus: 1,
        memory_mib: 64,
    };
    let boot = storage_attachment(1, "disk0", StorageRole::Boot, StorageAccess::ReadWrite);
    backend
        .start(92, resources, IsolationProfile::Standard, &[boot], &[], &[])
        .unwrap();

    let mut stream = std::os::unix::net::UnixStream::connect(&monitor).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
    stream
        .write_all(b"{\"execute\":\"qmp_capabilities\"}\n")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let suspended = loop {
        stream
            .write_all(b"{\"execute\":\"query-status\"}\n")
            .unwrap();
        let status = lines.find(|line| line.as_ref().map_or(true, |line| line.contains("status")));
        if status.unwrap().unwrap().contains("\"suspended\"") {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let stopped = if suspended {
        backend.stop(92)
    } else {
        backend.stop_immediately(92)
    };

    // QEMU has exited, so this ends with everything that it reported.
    let events: Vec<String> = lines.map_while(Result::ok).collect();
    std::fs::remove_dir_all(directory).unwrap();
    assert!(suspended, "the guest never suspended");
    assert_eq!(stopped, Ok(()));
    let reported = |text: &str| events.iter().any(|event| event.contains(text));
    assert!(reported("\"WAKEUP\""), "{events:#?}");
    assert!(reported("\"guest-shutdown\""), "{events:#?}");
    assert!(!reported("\"host-qmp-quit\""), "{events:#?}");
}
