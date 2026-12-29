// SPDX-License-Identifier: BSD-3-Clause

//! Optional x86 UEFI pflash firmware in the QEMU argument builder.
#![cfg(unix)]

use std::{
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
};

use fole::network::NetworkAttachment;
use fole::qemu::{
    build_arguments_for_bindings, build_arguments_for_bindings_with_firmware, DiskFormat,
    QemuAccelerator, QemuBackend, QemuBackendError, QemuBindings, QemuConfigError, QemuDiskConfig,
    QemuFirmwareConfig, QemuLaunchConfig, QemuNetworkBackend, QemuNetworkConfig,
};
use fole::storage::{StorageAccess, StorageAttachment, StorageRole};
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
        disks: vec![QemuDiskConfig {
            id: "root".into(),
            image: PathBuf::from("/images/root.raw"),
            format: DiskFormat::Raw,
            read_only: false,
        }],
        networks: vec![QemuNetworkConfig {
            network_id: 1,
            id: "net0".into(),
            model: "virtio-net-pci".into(),
            backend: QemuNetworkBackend::User,
        }],
    }
}

fn firmware(code: impl Into<PathBuf>, vars: impl Into<PathBuf>) -> QemuFirmwareConfig {
    QemuFirmwareConfig {
        code: code.into(),
        vars: vars.into(),
    }
}

/// Builds with `firmware`, or through the existing function when `None`.
fn build(firmware: Option<&QemuFirmwareConfig>) -> Result<Vec<OsString>, QemuConfigError> {
    let storage = [StorageAttachment {
        volume_id: 1,
        device_id: "root".into(),
        role: StorageRole::Boot,
        access: StorageAccess::ReadWrite,
    }];
    let networks = [NetworkAttachment {
        network_id: 1,
        device_id: "net0".into(),
    }];
    let bindings = QemuBindings {
        storage: &storage,
        networks: &networks,
        ..QemuBindings::default()
    };
    let qmp = "/tmp/qmp.sock";
    let explicit =
        build_arguments_for_bindings_with_firmware(&launch(), RESOURCES, qmp, &bindings, firmware);
    if firmware.is_none() {
        let existing = build_arguments_for_bindings(&launch(), RESOURCES, qmp, &bindings);
        assert_eq!(existing, explicit);
    }
    explicit
}

/// The complete legacy BIOS command line, which must not change.
const LEGACY: [&str; 26] = [
    "-no-user-config",
    "-nodefaults",
    "-machine",
    "q35",
    "-accel",
    "tcg",
    "-cpu",
    "max",
    "-smp",
    "1",
    "-m",
    "64M",
    "-display",
    "none",
    "-blockdev",
    "driver=file,node-name=root-file,filename=/images/root.raw",
    "-blockdev",
    "driver=raw,node-name=root-disk,file=root-file",
    "-device",
    "virtio-blk-pci,drive=root-disk,id=root,bootindex=1",
    "-netdev",
    "user,id=net0",
    "-device",
    "virtio-net-pci,netdev=net0,id=net0",
    "-qmp",
    "unix:/tmp/qmp.sock,server=on,wait=off",
];

#[test]
fn without_firmware_the_legacy_bios_arguments_are_unchanged() {
    assert_eq!(build(None).unwrap(), LEGACY);
}

#[test]
fn firmware_adds_read_only_code_then_writable_vars_before_guest_devices() {
    let arguments = build(Some(&firmware("/fw/CODE.fd", "/vm/VARS.fd"))).unwrap();
    let mut expected = LEGACY.to_vec();
    expected.splice(
        14..14,
        [
            "-drive",
            "if=pflash,format=raw,unit=0,readonly=on,file=/fw/CODE.fd",
            "-drive",
            "if=pflash,format=raw,unit=1,readonly=off,file=/vm/VARS.fd",
        ],
    );
    assert_eq!(arguments, expected);
}

#[test]
fn commas_in_firmware_paths_cannot_add_drive_options() {
    let arguments = build(Some(&firmware(
        "/fw/a,readonly=off",
        "/vm/b,format=qcow2 c=d",
    )))
    .unwrap();
    assert_eq!(
        arguments[15],
        "if=pflash,format=raw,unit=0,readonly=on,file=/fw/a,,readonly=off"
    );
    assert_eq!(
        arguments[17],
        "if=pflash,format=raw,unit=1,readonly=off,file=/vm/b,,format=qcow2 c=d"
    );
}

#[test]
fn rejects_unsafe_firmware_paths_in_either_position() {
    let non_utf8 = PathBuf::from(OsStr::from_bytes(b"/fw/\xff.fd"));
    let mut paths: Vec<PathBuf> = [
        "",
        "CODE.fd",
        "./CODE.fd",
        // QEMU reads these as protocol names, not as local files.
        "nbd:localhost:10809",
        "json:{}",
        "/fw/a\nb",
        "/fw/a\0b",
        "/fw/a\u{7f}",
        "/fw/a\u{202e}b",
        "/fw/a\u{2066}b",
        "/",
        "/fw/..",
    ]
    .map(PathBuf::from)
    .to_vec();
    paths.push(non_utf8);
    for path in paths {
        for config in [
            firmware(path.clone(), "/vm/VARS.fd"),
            firmware("/fw/CODE.fd", path.clone()),
        ] {
            assert_eq!(
                build(Some(&config)),
                Err(QemuConfigError::InvalidFirmwarePath(path.clone()))
            );
        }
    }
}

#[test]
fn rejects_one_file_as_both_code_and_vars() {
    for vars in ["/fw/CODE.fd", "/fw//./CODE.fd"] {
        assert_eq!(
            build(Some(&firmware("/fw/CODE.fd", vars))),
            Err(QemuConfigError::SharedFirmwarePath(vars.into()))
        );
    }
}

#[test]
fn backend_refuses_firmware_for_unknown_vms_and_invalid_paths() {
    let valid = firmware("/fw/CODE.fd", "/vm/VARS.fd");
    let mut backend = QemuBackend::new(std::env::temp_dir().join("fole-firmware-unused"));
    for setting in [Some(valid.clone()), None] {
        assert_eq!(
            backend.set_firmware(1, setting),
            Err(QemuBackendError::UnknownVm { vm_id: 1 })
        );
    }
    backend.configure_vm(1, launch()).unwrap();
    assert_eq!(
        backend.set_firmware(1, Some(firmware("CODE.fd", "/vm/VARS.fd"))),
        Err(QemuBackendError::Config(
            QemuConfigError::InvalidFirmwarePath("CODE.fd".into())
        ))
    );
    assert_eq!(
        backend.set_firmware(1, Some(firmware("/fw/CODE.fd", "/fw/CODE.fd"))),
        Err(QemuBackendError::Config(
            QemuConfigError::SharedFirmwarePath("/fw/CODE.fd".into())
        ))
    );
    assert_eq!(backend.set_firmware(1, Some(valid)), Ok(()));
    assert_eq!(backend.set_firmware(1, None), Ok(()));
}
