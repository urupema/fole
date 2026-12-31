// SPDX-License-Identifier: BSD-3-Clause

//! Inherited disk descriptors: argument construction, launch checks, and a real
//! guest that reads and writes through them.
#![cfg(unix)]

use std::path::PathBuf;

use fole::network::NetworkAttachment;
use fole::qemu::{
    build_arguments_for_bindings, DiskFormat, QemuAccelerator, QemuBackend, QemuBackendError,
    QemuBindings, QemuConfigError, QemuDiskConfig, QemuEvdevInputConfig, QemuInheritedDiskConfig,
    QemuInheritedDiskKind, QemuLaunchConfig, QemuNetworkBackend, QemuNetworkConfig,
};
use fole::storage::{StorageAccess, StorageAttachment, StorageAttachmentError, StorageRole};
use fole::VmConfig;

const RESOURCES: VmConfig = VmConfig {
    vcpus: 1,
    memory_mib: 64,
};

fn launch() -> QemuLaunchConfig {
    QemuLaunchConfig {
        executable: PathBuf::from("qemu-system-x86_64"),
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![],
        networks: vec![],
    }
}

fn disk(
    fd: i32,
    volume_id: u64,
    device_id: &str,
    role: StorageRole,
    access: StorageAccess,
) -> QemuInheritedDiskConfig {
    QemuInheritedDiskConfig {
        fd,
        volume_id,
        device_id: device_id.into(),
        role,
        access,
        kind: QemuInheritedDiskKind::BlockDevice,
    }
}

/// A read-only boot disk and a writable data disk at both volume ID extremes.
fn boot_and_data() -> Vec<QemuInheritedDiskConfig> {
    vec![
        disk(5, 0, "root", StorageRole::Boot, StorageAccess::ReadOnly),
        disk(
            6,
            u64::MAX,
            "data",
            StorageRole::Data,
            StorageAccess::ReadWrite,
        ),
    ]
}

fn attachments(disks: &[QemuInheritedDiskConfig]) -> Vec<StorageAttachment> {
    disks
        .iter()
        .map(|disk| StorageAttachment {
            volume_id: disk.volume_id,
            device_id: disk.device_id.clone(),
            role: disk.role,
            access: disk.access,
        })
        .collect()
}

fn build(
    launch: &QemuLaunchConfig,
    inherited_disks: &[QemuInheritedDiskConfig],
    storage: &[StorageAttachment],
) -> Result<Vec<String>, QemuConfigError> {
    let arguments = build_arguments_for_bindings(
        launch,
        RESOURCES,
        "/tmp/qmp.sock",
        &QemuBindings {
            storage,
            inherited_disks,
            ..QemuBindings::default()
        },
    )?;
    Ok(arguments
        .into_iter()
        .map(|argument| argument.into_string().unwrap())
        .collect())
}

/// Builds with attachments that match the disks exactly.
fn build_matching(disks: &[QemuInheritedDiskConfig]) -> Result<Vec<String>, QemuConfigError> {
    build(&launch(), disks, &attachments(disks))
}

fn values<'a>(arguments: &'a [String], option: &str) -> Vec<&'a str> {
    arguments
        .windows(2)
        .filter(|pair| pair[0] == option)
        .map(|pair| pair[1].as_str())
        .collect()
}

#[test]
fn passes_each_descriptor_through_its_own_fdset() {
    let arguments = build_matching(&boot_and_data()).unwrap();

    assert_eq!(values(&arguments, "-add-fd"), ["fd=5,set=5", "fd=6,set=6"]);
    // A read-only descriptor needs read-only on the protocol node too, because
    // QEMU otherwise asks the fdset for a writable descriptor.
    assert_eq!(
        values(&arguments, "-blockdev"),
        [
            "driver=host_device,node-name=fole-fd5-file,filename=/dev/fdset/5,read-only=on",
            "driver=raw,node-name=fole-fd5-disk,file=fole-fd5-file,read-only=on",
            "driver=host_device,node-name=fole-fd6-file,filename=/dev/fdset/6,read-only=off",
            "driver=raw,node-name=fole-fd6-disk,file=fole-fd6-file,read-only=off",
        ]
    );
    assert_eq!(
        values(&arguments, "-device"),
        [
            "virtio-blk-pci,drive=fole-fd5-disk,id=root,bootindex=1",
            "virtio-blk-pci,drive=fole-fd6-disk,id=data",
        ]
    );
}

#[test]
fn regular_files_use_the_file_driver() {
    let mut disks = boot_and_data();
    disks[1].kind = QemuInheritedDiskKind::RegularFile;
    let arguments = build_matching(&disks).unwrap();
    assert_eq!(
        values(&arguments, "-blockdev")[2],
        "driver=file,node-name=fole-fd6-file,filename=/dev/fdset/6,read-only=off"
    );
}

#[test]
fn path_disks_and_inherited_disks_can_be_combined() {
    let mut launch = launch();
    launch.disks.push(QemuDiskConfig {
        id: "scratch".into(),
        image: PathBuf::from("/tmp/scratch.raw"),
        format: DiskFormat::Raw,
        read_only: false,
    });
    let disks = boot_and_data();
    let mut storage = attachments(&disks);
    storage.push(StorageAttachment {
        volume_id: 7,
        device_id: "scratch".into(),
        role: StorageRole::Data,
        access: StorageAccess::ReadWrite,
    });
    let arguments = build(&launch, &disks, &storage).unwrap();
    assert_eq!(values(&arguments, "-device").len(), 3);

    launch.disks[0].id = "root".into();
    storage.pop();
    assert_eq!(
        build(&launch, &disks, &storage),
        Err(QemuConfigError::StorageDeviceMismatch)
    );
    // Equal counts must not hide an attachment that no disk serves.
    storage.push(StorageAttachment {
        volume_id: 7,
        device_id: "missing".into(),
        role: StorageRole::Data,
        access: StorageAccess::ReadWrite,
    });
    assert_eq!(
        build(&launch, &disks, &storage),
        Err(QemuConfigError::StorageDeviceMismatch)
    );
}

#[test]
fn rejects_standard_stream_and_negative_descriptors() {
    for fd in [i32::MIN, -1, 0, 1, 2] {
        let mut disks = boot_and_data();
        disks[1].fd = fd;
        assert_eq!(
            build_matching(&disks),
            Err(QemuConfigError::InvalidInheritedFd(fd))
        );
    }
    let mut disks = boot_and_data();
    disks[1].fd = 3;
    assert!(build_matching(&disks).is_ok());
}

#[test]
fn rejects_duplicate_descriptors_volumes_and_devices() {
    let mut disks = boot_and_data();
    disks[1].fd = 5;
    assert_eq!(
        build_matching(&disks),
        Err(QemuConfigError::DuplicateInheritedFd(5))
    );

    // Matching metadata is supplied, so only the disk list can be at fault.
    let storage = attachments(&boot_and_data());
    let mut disks = boot_and_data();
    disks[1].volume_id = 0;
    assert_eq!(
        build(&launch(), &disks, &storage),
        Err(QemuConfigError::InvalidStorageAttachments(
            StorageAttachmentError::DuplicateVolume(0)
        ))
    );

    let mut disks = boot_and_data();
    disks[1].device_id = "root".into();
    assert_eq!(
        build(&launch(), &disks, &storage),
        Err(QemuConfigError::InvalidStorageAttachments(
            StorageAttachmentError::DuplicateDevice("root".into())
        ))
    );
}

#[test]
fn rejects_device_ids_that_qemu_would_misread_or_refuse() {
    for id in ["", "a,b=c", "a b", "é", "0root", "-root", ".root", "_root"] {
        let mut disks = boot_and_data();
        disks[0].device_id = id.into();
        assert!(
            matches!(
                build_matching(&disks),
                Err(QemuConfigError::InvalidDeviceId(_)
                    | QemuConfigError::InvalidStorageAttachments(
                        StorageAttachmentError::InvalidDeviceId(_)
                    ))
            ),
            "{id:?} was accepted"
        );
    }
}

#[test]
fn long_device_ids_do_not_exceed_the_qemu_node_name_limit() {
    let mut disks = boot_and_data();
    disks[0].fd = i32::MAX;
    disks[0].device_id = "a".repeat(100);
    let arguments = build_matching(&disks).unwrap();
    let nodes = values(&arguments, "-blockdev");
    assert_eq!(nodes.len(), 4);
    for node in nodes {
        let name = node
            .split(',')
            .find_map(|option| option.strip_prefix("node-name="))
            .unwrap();
        assert!(name.len() <= 31, "{name}");
    }
}

#[test]
fn rejects_an_inherited_disk_that_shares_an_id_with_a_network_device() {
    let mut launch = launch();
    launch.networks.push(QemuNetworkConfig {
        network_id: 1,
        id: "data".into(),
        model: "virtio-net-pci".into(),
        backend: QemuNetworkBackend::User,
    });
    let disks = boot_and_data();
    let result = build_arguments_for_bindings(
        &launch,
        RESOURCES,
        "/tmp/qmp.sock",
        &QemuBindings {
            storage: &attachments(&disks),
            networks: &[NetworkAttachment {
                network_id: 1,
                device_id: "data".into(),
            }],
            inherited_disks: &disks,
            ..QemuBindings::default()
        },
    );
    assert_eq!(
        result,
        Err(QemuConfigError::DuplicateDeviceId("data".into()))
    );
}

#[test]
fn every_binding_field_must_match_the_persisted_attachment() {
    let disks = boot_and_data();

    let mut storage = attachments(&disks);
    storage[1].volume_id = u64::MAX - 1;
    assert_eq!(
        build(&launch(), &disks, &storage),
        Err(QemuConfigError::StorageVolumeMismatch("data".into()))
    );

    let mut storage = attachments(&disks);
    storage[0].role = StorageRole::Data;
    assert_eq!(
        build(&launch(), &disks, &storage),
        Err(QemuConfigError::StorageRoleMismatch("root".into()))
    );

    let mut storage = attachments(&disks);
    storage[0].access = StorageAccess::ReadWrite;
    assert_eq!(
        build(&launch(), &disks, &storage),
        Err(QemuConfigError::StorageAccessMismatch("root".into()))
    );

    let mut storage = attachments(&disks);
    storage[1].device_id = "other".into();
    assert_eq!(
        build(&launch(), &disks, &storage),
        Err(QemuConfigError::StorageDeviceMismatch)
    );

    for (configured, persisted) in [(2, 1), (1, 2), (0, 2), (2, 0)] {
        assert_eq!(
            build(
                &launch(),
                &disks[..configured],
                &attachments(&disks)[..persisted]
            ),
            Err(QemuConfigError::StorageDeviceMismatch)
        );
    }
}

#[test]
fn backend_validates_bindings_without_needing_open_descriptors() {
    use fole::manager::VmBackend;

    // Recovery validates metadata for a running guest after the launcher and its
    // descriptors may be gone, so closed descriptors must not fail here.
    let mut backend = QemuBackend::new(std::env::temp_dir().join("fole-inherited-unused"));
    let disks = vec![disk(
        i32::MAX,
        0,
        "root",
        StorageRole::Boot,
        StorageAccess::ReadOnly,
    )];
    assert_eq!(
        backend.set_inherited_disks(1, disks.clone()),
        Err(QemuBackendError::UnknownVm { vm_id: 1 })
    );
    backend.configure_vm(1, launch()).unwrap();
    let mut invalid = disks.clone();
    invalid[0].fd = 1;
    assert_eq!(
        backend.set_inherited_disks(1, invalid),
        Err(QemuBackendError::Config(
            QemuConfigError::InvalidInheritedFd(1)
        ))
    );
    backend.set_inherited_disks(1, disks.clone()).unwrap();
    assert_eq!(backend.validate_storage(1, &attachments(&disks)), Ok(()));
    assert!(backend.validate_storage(1, &[]).is_err());
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use fole::capabilities::IsolationProfile;
    use fole::manager::{HypervisorManager, VmBackend};
    use fole::qemu::{parse_inherited_disk_map, verify_inherited_disks};
    use fole::reservation::ResourceLedger;
    use std::os::fd::AsRawFd;
    use std::path::Path;
    use std::process::{Command, Stdio};

    const CHILD_MARKER: &str = "FOLE_TEST_INHERITED_DIRECTORY";
    const DISK_SIZE: usize = 1024 * 1024;

    /// Runs `test` again in a child process that a launcher gave open descriptors:
    /// 5 reads `boot`, 6 reads and writes `data`, 7 duplicates 6, 8 reads and
    /// writes `boot`. Descriptor 9 is closed.
    ///
    /// Returns the directory in the child, and `None` in the parent afterwards.
    fn with_inherited_descriptors(test: &str) -> Option<PathBuf> {
        with_redirections(test, "5<boot 6<>data 7>&6 8<>boot 9>&-")
    }

    /// Like [`with_inherited_descriptors`], but with descriptors 5 and 6 only.
    fn with_only_disk_descriptors(test: &str) -> Option<PathBuf> {
        with_redirections(test, "5<boot 6<>data 7>&- 8>&- 9>&-")
    }

    /// Like [`with_inherited_descriptors`], but with descriptors 0 to 2 only.
    fn with_no_descriptors(test: &str) -> Option<PathBuf> {
        with_redirections(test, "5>&- 6>&- 7>&- 8>&- 9>&-")
    }

    fn with_redirections(test: &str, redirections: &str) -> Option<PathBuf> {
        with_stdin_and_redirections(test, Stdio::null(), redirections)
    }

    /// Lets `redirections` duplicate a descriptor that a shell cannot open itself.
    fn with_stdin_and_redirections(
        test: &str,
        stdin: Stdio,
        redirections: &str,
    ) -> Option<PathBuf> {
        if let Some(directory) = std::env::var_os(CHILD_MARKER) {
            return Some(directory.into());
        }
        let directory = std::env::temp_dir().join(format!("fole-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("boot"), boot_image()).unwrap();
        std::fs::write(directory.join("data"), vec![0; DISK_SIZE]).unwrap();
        let output = Command::new("sh")
            .arg("-c")
            // Closes 3 and 4 in case the test runner leaks them.
            .arg(format!(
                r#"cd "$1" && exec "$0" --exact "$2" 3>&- 4>&- {redirections}"#
            ))
            .arg(std::env::current_exe().unwrap())
            .arg(&directory)
            .arg(format!("linux::{test}"))
            .env(CHILD_MARKER, &directory)
            .stdin(stdin)
            .output()
            .unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        None
    }

    /// A boot sector that writes itself to the second sector of the first BIOS
    /// disk, then to the second sector of the second one, and halts.
    fn boot_image() -> Vec<u8> {
        let mut image = vec![0; DISK_SIZE];
        let code = [
            0x31, 0xc0, // xor ax, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
            0xbc, 0x00, 0x7c, // mov sp, 0x7c00
            0xbb, 0x00, 0x7c, // mov bx, 0x7c00
            0xb9, 0x02, 0x00, // mov cx, 2
            0xba, 0x80, 0x00, // mov dx, 0x80
            0xb8, 0x01, 0x03, // mov ax, 0x0301
            0xcd, 0x13, // int 0x13
            0xba, 0x81, 0x00, // mov dx, 0x81
            0xb8, 0x01, 0x03, // mov ax, 0x0301
            0xcd, 0x13, // int 0x13
            0xf4, // hlt
            0xeb, 0xfd, // jmp to hlt
        ];
        image[..code.len()].copy_from_slice(&code);
        image[510..512].copy_from_slice(&[0x55, 0xaa]);
        image
    }

    fn regular(mut disk: QemuInheritedDiskConfig) -> QemuInheritedDiskConfig {
        disk.kind = QemuInheritedDiskKind::RegularFile;
        disk
    }

    fn regular_boot_and_data() -> Vec<QemuInheritedDiskConfig> {
        boot_and_data().into_iter().map(regular).collect()
    }

    fn descriptor_flags(fd: i32) -> String {
        std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))
            .unwrap()
            .lines()
            .find(|line| line.starts_with("flags:"))
            .unwrap()
            .to_owned()
    }

    #[test]
    fn verification_accepts_descriptors_from_a_launcher_and_keeps_their_flags() {
        let test = "verification_accepts_descriptors_from_a_launcher_and_keeps_their_flags";
        if with_only_disk_descriptors(test).is_none() {
            return;
        }
        let before = [descriptor_flags(5), descriptor_flags(6)];
        assert_eq!(verify_inherited_disks(&regular_boot_and_data()), Ok(()));
        assert_eq!(before, [descriptor_flags(5), descriptor_flags(6)]);
    }

    #[test]
    fn a_parsed_map_of_launcher_descriptors_passes_the_launch_check() {
        let test = "a_parsed_map_of_launcher_descriptors_passes_the_launch_check";
        if with_only_disk_descriptors(test).is_none() {
            return;
        }
        let before = [descriptor_flags(5), descriptor_flags(6)];
        let map = "v1;5:0:root:boot:RO;6:18446744073709551615:data:data:RW";
        let disks = parse_inherited_disk_map(map).unwrap();
        assert_eq!(disks, regular_boot_and_data());
        assert_eq!(verify_inherited_disks(&disks), Ok(()));
        assert!(build_matching(&disks).is_ok());
        assert_eq!(before, [descriptor_flags(5), descriptor_flags(6)]);
    }

    #[test]
    fn verification_rejects_descriptors_that_do_not_match_their_binding() {
        let test = "verification_rejects_descriptors_that_do_not_match_their_binding";
        if with_inherited_descriptors(test).is_none() {
            return;
        }
        let check = |change: &dyn Fn(&mut Vec<QemuInheritedDiskConfig>)| {
            let mut disks = regular_boot_and_data();
            change(&mut disks);
            verify_inherited_disks(&disks)
        };
        assert_eq!(
            check(&|disks| disks[0].fd = 9),
            Err(QemuConfigError::InheritedFdNotOpen(9))
        );
        // QEMU needs an exact access mode, so a writable descriptor is refused
        // for a read-only disk as well.
        assert_eq!(
            check(&|disks| disks[0].fd = 8),
            Err(QemuConfigError::InheritedFdAccessMismatch(8))
        );
        assert_eq!(
            check(&|disks| disks[0].access = StorageAccess::ReadWrite),
            Err(QemuConfigError::InheritedFdAccessMismatch(5))
        );
        assert_eq!(
            check(&|disks| disks[0].kind = QemuInheritedDiskKind::BlockDevice),
            Err(QemuConfigError::InheritedFdKindMismatch(5))
        );
        assert_eq!(
            check(&|disks| {
                disks[0].fd = 7;
                disks[0].access = StorageAccess::ReadWrite;
            }),
            Err(QemuConfigError::DuplicateInheritedFdTarget(6))
        );
        assert_eq!(
            check(&|disks| disks[0].fd = 0),
            Err(QemuConfigError::InvalidInheritedFd(0))
        );
    }

    #[test]
    fn verification_rejects_a_path_only_descriptor_for_either_access_mode() {
        use std::os::unix::fs::OpenOptionsExt;

        const O_PATH: i32 = 0o10000000;
        let test = "verification_rejects_a_path_only_descriptor_for_either_access_mode";
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_PATH)
            .open(std::env::current_exe().unwrap())
            .unwrap();
        // The Rust runtime opens /dev/null as an extra descriptor if standard input
        // is path-only, so only descriptor 5 may stay that way.
        let redirections = "5<&0 0</dev/null 6>&- 7>&- 8>&- 9>&-";
        if with_stdin_and_redirections(test, file.into(), redirections).is_none() {
            return;
        }
        let before = descriptor_flags(5);
        for access in [StorageAccess::ReadWrite, StorageAccess::ReadOnly] {
            let disk = regular(disk(5, 0, "root", StorageRole::Boot, access));
            assert_eq!(
                verify_inherited_disks(&[disk]),
                Err(QemuConfigError::InheritedFdAccessMismatch(5)),
                "{access:?}"
            );
        }
        assert_eq!(before, descriptor_flags(5));
    }

    #[test]
    fn verification_rejects_close_on_exec_descriptors_without_changing_them() {
        let path = std::env::temp_dir().join(format!("fole-cloexec-{}", std::process::id()));
        std::fs::write(&path, [0; 512]).unwrap();
        // Rust opens files close-on-exec.
        let file = std::fs::File::open(&path).unwrap();
        let fd = file.as_raw_fd();
        let before = descriptor_flags(fd);
        let disk = regular(disk(
            fd,
            0,
            "root",
            StorageRole::Boot,
            StorageAccess::ReadOnly,
        ));
        assert_eq!(
            verify_inherited_disks(&[disk]),
            Err(QemuConfigError::InheritedFdNotInheritable(fd))
        );
        assert_eq!(before, descriptor_flags(fd));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn verification_rejects_an_unlisted_inheritable_descriptor() {
        let test = "verification_rejects_an_unlisted_inheritable_descriptor";
        if with_redirections(test, "5<boot 6<>data 7</dev/null 8>&- 9>&-").is_none() {
            return;
        }
        let before = descriptor_flags(7);
        assert_eq!(
            verify_inherited_disks(&regular_boot_and_data()),
            Err(QemuConfigError::UnexpectedInheritedFd(7))
        );
        assert_eq!(before, descriptor_flags(7));
        // A disk descriptor is unexpected too once the VM no longer lists it.
        assert_eq!(
            verify_inherited_disks(&regular_boot_and_data()[..1]),
            Err(QemuConfigError::UnexpectedInheritedFd(6))
        );
    }

    #[test]
    fn verification_of_an_empty_list_rejects_an_unlisted_inheritable_descriptor() {
        let test = "verification_of_an_empty_list_rejects_an_unlisted_inheritable_descriptor";
        if with_redirections(test, "5>&- 6>&- 7</dev/null 8>&- 9>&-").is_none() {
            return;
        }
        let before = descriptor_flags(7);
        assert_eq!(
            verify_inherited_disks(&[]),
            Err(QemuConfigError::UnexpectedInheritedFd(7))
        );
        assert_eq!(before, descriptor_flags(7));
    }

    #[test]
    fn verification_of_an_empty_list_accepts_close_on_exec_descriptors_unchanged() {
        let test = "verification_of_an_empty_list_accepts_close_on_exec_descriptors_unchanged";
        let Some(directory) = with_no_descriptors(test) else {
            return;
        };
        // Rust opens files close-on-exec. Descriptors 0 to 2 stay inheritable.
        let file = std::fs::File::open(directory.join("boot")).unwrap();
        let fd = file.as_raw_fd();
        assert!(fd > 2);
        let before = descriptor_flags(fd);
        assert_eq!(verify_inherited_disks(&[]), Ok(()));
        assert_eq!(before, descriptor_flags(fd));
    }

    #[test]
    fn verification_accepts_an_unlisted_close_on_exec_descriptor_unchanged() {
        let test = "verification_accepts_an_unlisted_close_on_exec_descriptor_unchanged";
        let Some(directory) = with_only_disk_descriptors(test) else {
            return;
        };
        // Rust opens files close-on-exec.
        let file = std::fs::File::open(directory.join("boot")).unwrap();
        let fd = file.as_raw_fd();
        assert!(fd > 2 && ![5, 6].contains(&fd));
        let before = descriptor_flags(fd);
        assert_eq!(verify_inherited_disks(&regular_boot_and_data()), Ok(()));
        assert_eq!(before, descriptor_flags(fd));
    }

    fn start(
        backend: &mut QemuBackend,
        vm_id: u64,
        disks: &[QemuInheritedDiskConfig],
    ) -> Result<(), String> {
        let storage = attachments(disks);
        backend.start(
            vm_id,
            RESOURCES,
            IsolationProfile::Standard,
            &storage,
            &[],
            &[],
        )
    }

    fn write_executable(path: &Path, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path.to_owned()
    }

    /// A backend whose VMs all run an executable that creates `launched`.
    fn recording_backend(directory: &Path) -> QemuBackend {
        let launched = directory.join("launched");
        let executable = write_executable(
            &directory.join("qemu"),
            &format!("#!/bin/sh\n: > '{}'\n", launched.display()),
        );
        let mut backend = QemuBackend::new(directory.join("runtime"));
        for vm_id in [1, 2] {
            let mut launch = launch();
            launch.executable = executable.clone();
            backend.configure_vm(vm_id, launch).unwrap();
        }
        backend
    }

    #[test]
    fn start_checks_descriptors_before_launching() {
        let Some(directory) =
            with_inherited_descriptors("start_checks_descriptors_before_launching")
        else {
            return;
        };
        let mut backend = recording_backend(&directory);
        let mut disks = regular_boot_and_data();
        disks[0].fd = 9;
        backend.set_inherited_disks(1, disks.clone()).unwrap();
        let error = start(&mut backend, 1, &disks).unwrap_err();
        assert!(error.contains("InheritedFdNotOpen(9)"), "{error}");
        assert!(!directory.join("launched").exists());
    }

    #[test]
    fn start_refuses_to_leak_an_unlisted_descriptor() {
        let Some(directory) =
            with_inherited_descriptors("start_refuses_to_leak_an_unlisted_descriptor")
        else {
            return;
        };
        let mut backend = recording_backend(&directory);
        let disks = regular_boot_and_data();
        backend.set_inherited_disks(1, disks.clone()).unwrap();
        let error = start(&mut backend, 1, &disks).unwrap_err();
        assert!(error.contains("UnexpectedInheritedFd(7)"), "{error}");
        assert!(!directory.join("launched").exists());
    }

    #[test]
    fn start_without_disks_refuses_to_leak_an_unlisted_descriptor() {
        let test = "start_without_disks_refuses_to_leak_an_unlisted_descriptor";
        let redirections = "5>&- 6>&- 7</dev/null 8>&- 9>&-";
        let Some(directory) = with_redirections(test, redirections) else {
            return;
        };
        let mut backend = recording_backend(&directory);
        let error = start(&mut backend, 1, &[]).unwrap_err();
        assert!(error.contains("UnexpectedInheritedFd(7)"), "{error}");
        assert!(!directory.join("launched").exists());
    }

    #[test]
    fn start_names_the_other_vm_whose_descriptor_would_leak() {
        let test = "start_names_the_other_vm_whose_descriptor_would_leak";
        let Some(directory) = with_only_disk_descriptors(test) else {
            return;
        };
        let mut backend = recording_backend(&directory);
        let mut disks = regular_boot_and_data();
        let other = disks.split_off(1);
        backend.set_inherited_disks(1, disks.clone()).unwrap();
        backend.set_inherited_disks(2, other).unwrap();
        // Descriptor 6 is unlisted for VM 1, but the owner is more useful to report.
        let error = start(&mut backend, 1, &disks).unwrap_err();
        assert!(error.contains("InheritedDiskExposed"), "{error}");
        assert!(!directory.join("launched").exists());
    }

    #[test]
    fn start_refuses_to_leak_another_vms_descriptors() {
        let Some(directory) =
            with_inherited_descriptors("start_refuses_to_leak_another_vms_descriptors")
        else {
            return;
        };
        let mut backend = recording_backend(&directory);
        backend
            .set_inherited_disks(1, regular_boot_and_data())
            .unwrap();
        // Spawning VM 2 would also hand it descriptors 5 and 6.
        let error = start(&mut backend, 2, &[]).unwrap_err();
        assert!(error.contains("InheritedDiskExposed"), "{error}");
        assert!(!directory.join("launched").exists());
    }

    #[test]
    fn start_ignores_another_vms_closed_descriptors() {
        let test = "start_ignores_another_vms_closed_descriptors";
        let Some(directory) = with_no_descriptors(test) else {
            return;
        };
        let mut backend = recording_backend(&directory);
        // A closed descriptor cannot leak, so VM 2 is launched.
        let mut closed = regular_boot_and_data();
        closed.truncate(1);
        closed[0].fd = 9;
        backend.set_inherited_disks(1, closed).unwrap();
        let error = start(&mut backend, 2, &[]).unwrap_err();
        assert!(error.contains("exited before QMP"), "{error}");
        assert!(directory.join("launched").exists());
    }

    #[test]
    fn every_start_combines_firmware_with_vhost_user_and_inherited_disks() {
        use fole::device::DeviceAssignment;
        use fole::qemu::{
            build_arguments_for_bindings_with_firmware, QemuFirmwareConfig,
            QemuVhostUserDeviceConfig,
        };

        let test = "every_start_combines_firmware_with_vhost_user_and_inherited_disks";
        let Some(directory) = with_only_disk_descriptors(test) else {
            return;
        };
        let recorded = directory.join("arguments");
        let mut launch = launch();
        launch.executable = write_executable(
            &directory.join("qemu"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
                recorded.display()
            ),
        );
        let disks = regular_boot_and_data();
        let storage = attachments(&disks);
        let vhost_user_devices = [QemuVhostUserDeviceConfig {
            device_id: "host-gpu".into(),
            id: "gpu0".into(),
            model: "vhost-user-gpu-pci".into(),
            socket: "/run/devices/gpu0.sock".into(),
            virtio_device_id: None,
            queue_count: None,
            queue_size: None,
        }];
        let devices = [DeviceAssignment {
            device_id: "host-gpu".into(),
            guest_device_id: "gpu0".into(),
        }];
        let firmware = QemuFirmwareConfig {
            code: "/fw/CODE.fd".into(),
            vars: "/vm/VARS.fd".into(),
        };

        let runtime = directory.join("runtime");
        let mut backend = QemuBackend::new(runtime.clone());
        backend
            .configure_vm_with_vhost_user_devices(1, launch.clone(), vhost_user_devices.to_vec())
            .unwrap();
        backend.set_inherited_disks(1, disks.clone()).unwrap();
        backend.set_firmware(1, Some(firmware.clone())).unwrap();

        let assert_launched_with = |backend: &mut QemuBackend, firmware| {
            let error = backend
                .start(
                    1,
                    RESOURCES,
                    IsolationProfile::Standard,
                    &storage,
                    &[],
                    &devices,
                )
                .unwrap_err();
            assert!(error.contains("exited before QMP"), "{error}");
            let expected = build_arguments_for_bindings_with_firmware(
                &launch,
                RESOURCES,
                runtime.join("vm-1/qmp.sock").to_str().unwrap(),
                &QemuBindings {
                    storage: &storage,
                    vhost_user_devices: &vhost_user_devices,
                    devices: &devices,
                    inherited_disks: &disks,
                    ..QemuBindings::default()
                },
                firmware,
            )
            .unwrap();
            let text = std::fs::read_to_string(&recorded).unwrap();
            let mut launched: Vec<_> = text.lines().collect();
            // The backend adds the name that says whose process this is.
            let name = launched.split_off(launched.len() - 2);
            assert_eq!(name, ["-name", "guest=fole:vm-1"]);
            assert_eq!(launched, expected);
            std::fs::remove_file(&recorded).unwrap();
        };
        // The setting outlives a start, and `None` restores the default firmware.
        assert_launched_with(&mut backend, Some(&firmware));
        assert_launched_with(&mut backend, Some(&firmware));
        backend.set_firmware(1, None).unwrap();
        assert_launched_with(&mut backend, None);
    }

    /// Launches a script that records its arguments, one per line, and exits.
    fn argument_recording_launch(directory: &Path, recorded: &Path) -> QemuLaunchConfig {
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
            recorded.display()
        );
        QemuLaunchConfig {
            executable: write_executable(&directory.join("qemu"), &script),
            ..launch()
        }
    }

    fn keyboard_and_mouse() -> Vec<QemuEvdevInputConfig> {
        vec![
            QemuEvdevInputConfig {
                id: "kbd0".into(),
                path: "/dev/input/by-id/a,b-event-kbd".into(),
                grab_all: true,
            },
            QemuEvdevInputConfig {
                id: "mouse0".into(),
                path: "/dev/input/event7".into(),
                grab_all: false,
            },
        ]
    }

    #[test]
    fn every_start_combines_the_selected_inputs_with_firmware_and_inherited_disks() {
        use fole::qemu::{build_arguments_for_bindings_with_firmware, QemuFirmwareConfig};

        let test = "every_start_combines_the_selected_inputs_with_firmware_and_inherited_disks";
        let Some(directory) = with_only_disk_descriptors(test) else {
            return;
        };
        let recorded = directory.join("arguments");
        let launch = argument_recording_launch(&directory, &recorded);
        let disks = regular_boot_and_data();
        let storage = attachments(&disks);
        let firmware = QemuFirmwareConfig {
            code: "/fw/CODE.fd".into(),
            vars: "/vm/VARS.fd".into(),
        };
        let inputs = keyboard_and_mouse();
        let runtime = directory.join("runtime");
        let mut backend = QemuBackend::new(runtime.clone());
        backend.configure_vm(1, launch.clone()).unwrap();
        backend.configure_vm(2, launch.clone()).unwrap();
        backend.set_inherited_disks(1, disks.clone()).unwrap();
        backend.set_firmware(1, Some(firmware.clone())).unwrap();
        // Another VM's selection must not reach VM 1.
        let mut other = inputs[..1].to_vec();
        other[0].id = "other".into();
        backend.set_inputs(2, other).unwrap();

        let assert_launched_with = |backend: &mut QemuBackend, inputs: &[QemuEvdevInputConfig]| {
            let error = start(backend, 1, &disks).unwrap_err();
            assert!(error.contains("exited before QMP"), "{error}");
            let expected = build_arguments_for_bindings_with_firmware(
                &launch,
                RESOURCES,
                runtime.join("vm-1/qmp.sock").to_str().unwrap(),
                &QemuBindings {
                    storage: &storage,
                    inherited_disks: &disks,
                    inputs,
                    ..QemuBindings::default()
                },
                Some(&firmware),
            )
            .unwrap();
            let text = std::fs::read_to_string(&recorded).unwrap();
            let mut launched: Vec<_> = text.lines().collect();
            // The backend adds the name that says whose process this is.
            let name = launched.split_off(launched.len() - 2);
            assert_eq!(name, ["-name", "guest=fole:vm-1"]);
            assert_eq!(launched, expected);
            std::fs::remove_file(&recorded).unwrap();
        };
        assert_launched_with(&mut backend, &[]);
        backend.set_inputs(1, inputs.clone()).unwrap();
        assert_launched_with(&mut backend, &inputs);
        // A refused list leaves the earlier selection in place for later starts.
        let duplicated = vec![inputs[0].clone(), inputs[0].clone()];
        backend.set_inputs(1, duplicated).unwrap_err();
        assert_launched_with(&mut backend, &inputs);
        // A new list replaces the earlier one, and an empty list clears it.
        backend.set_inputs(1, inputs[1..].to_vec()).unwrap();
        assert_launched_with(&mut backend, &inputs[1..]);
        backend.set_inputs(1, vec![]).unwrap();
        assert_launched_with(&mut backend, &[]);
    }

    #[test]
    fn an_input_that_repeats_a_disk_id_is_refused_before_launching() {
        let test = "an_input_that_repeats_a_disk_id_is_refused_before_launching";
        let Some(directory) = with_only_disk_descriptors(test) else {
            return;
        };
        let mut backend = recording_backend(&directory);
        let disks = regular_boot_and_data();
        backend.set_inherited_disks(1, disks.clone()).unwrap();
        let mut inputs = keyboard_and_mouse();
        inputs[0].id = "root".into();
        // The disks can still change, so only the start can compare the IDs.
        backend.set_inputs(1, inputs).unwrap();
        let error = start(&mut backend, 1, &disks).unwrap_err();
        assert!(error.contains("DuplicateDeviceId(\"root\")"), "{error}");
        assert!(!directory.join("launched").exists());
    }

    #[test]
    fn a_start_after_manager_recovery_uses_only_inputs_set_on_the_new_backend() {
        use fole::file_store::FileManagerStore;

        let test = "a_start_after_manager_recovery_uses_only_inputs_set_on_the_new_backend";
        let Some(directory) = with_no_descriptors(test) else {
            return;
        };
        let recorded = directory.join("arguments");
        let launch = argument_recording_launch(&directory, &recorded);
        let recover = |inputs: Vec<QemuEvdevInputConfig>| {
            let mut backend = QemuBackend::new(directory.join("runtime"));
            backend.configure_vm(1, launch.clone()).unwrap();
            backend.set_inputs(1, inputs).unwrap();
            let store = FileManagerStore::new(directory.join("manager.state"));
            HypervisorManager::with_store(backend, ResourceLedger::new(RESOURCES), Box::new(store))
                .unwrap()
        };
        let launched_objects = |manager: &mut HypervisorManager<QemuBackend>| {
            manager.start(1).unwrap_err();
            let text = std::fs::read_to_string(&recorded).unwrap();
            std::fs::remove_file(&recorded).unwrap();
            let arguments: Vec<String> = text.lines().map(str::to_owned).collect();
            values(&arguments, "-object")
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let selected = [
            "input-linux,id=kbd0,evdev=/dev/input/by-id/a,,b-event-kbd,grab_all=on",
            "input-linux,id=mouse0,evdev=/dev/input/event7,grab_all=off",
        ];

        let mut manager = recover(keyboard_and_mouse());
        manager.register(1, RESOURCES).unwrap();
        manager
            .set_device_profile(1, fole::device_policy::DeviceProfile::OwnerDesktop)
            .unwrap();
        drop(manager);
        let state = directory.join("manager.state");
        let stopped = std::fs::read(&state).unwrap();
        assert_eq!(
            launched_objects(&mut recover(keyboard_and_mouse())),
            selected
        );
        // The script exits, which leaves the VM failed. Recover the stopped VM again.
        std::fs::write(&state, stopped).unwrap();
        // Inputs are not in the state file, so a new backend starts without them.
        assert!(launched_objects(&mut recover(vec![])).is_empty());
    }

    #[test]
    fn real_guest_boots_read_only_and_writes_through_inherited_descriptors() {
        let binary = std::env::var_os("FOLE_QEMU_BINARY").map(PathBuf::from);
        let fork = std::env::var_os("FOLE_QEMU_FORK_BINARY").map(PathBuf::from);
        if binary.is_none() && fork.is_none() {
            return;
        }
        let test = "real_guest_boots_read_only_and_writes_through_inherited_descriptors";
        let Some(directory) = with_only_disk_descriptors(test) else {
            return;
        };
        // Local build-tree QEMU needs its BIOS data directory supplied explicitly.
        let fork = fork.map(|fork| {
            let quoted = fork.display().to_string().replace('\'', "'\\''");
            let script = format!("#!/bin/sh\nexec '{quoted}' -L /usr/share/qemu \"$@\"\n");
            write_executable(&directory.join("qemu-fork"), &script)
        });
        let binaries: Vec<PathBuf> = binary.into_iter().chain(fork).collect();
        let boot = boot_image();
        let disks = regular_boot_and_data();
        let before = [descriptor_flags(5), descriptor_flags(6)];
        for executable in binaries {
            // Truncates in place, so descriptor 6 still names this file.
            std::fs::write(directory.join("data"), vec![0; DISK_SIZE]).unwrap();
            let mut backend = QemuBackend::new(directory.join("runtime"));
            let mut launch = launch();
            launch.executable = executable.clone();
            backend.configure_vm(1, launch).unwrap();
            backend.set_inherited_disks(1, disks.clone()).unwrap();
            let mut manager = HypervisorManager::new(backend, ResourceLedger::new(RESOURCES));
            manager.register(1, RESOURCES).unwrap();
            manager
                .set_storage_attachments(1, attachments(&disks))
                .unwrap();
            manager.start(1).unwrap();
            assert_eq!(
                manager.backend_mut().set_inherited_disks(1, vec![]),
                Err(QemuBackendError::AlreadyRunning { vm_id: 1 })
            );

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let mut data = Vec::new();
            while std::time::Instant::now() < deadline {
                data = std::fs::read(directory.join("data")).unwrap();
                if data[512..1024] == boot[..512] {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            manager.stop_immediately(1).unwrap();
            assert!(
                data[512..1024] == boot[..512],
                "{}: the guest did not write the data disk",
                executable.display()
            );
            // The guest tried this disk first.
            assert!(std::fs::read(directory.join("boot")).unwrap() == boot);
            assert_eq!(before, [descriptor_flags(5), descriptor_flags(6)]);
        }
    }
}
