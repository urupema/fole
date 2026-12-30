// SPDX-License-Identifier: BSD-3-Clause

//! Linux evdev inputs in the QEMU argument builder and in the settings of
//! `QemuBackend`. No input device is opened.
#![cfg(unix)]

use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf};

use fole::device::DeviceAssignment;
use fole::network::NetworkAttachment;
use fole::qemu::{
    build_arguments_for_bindings, build_arguments_for_bindings_with_firmware_and_display,
    QemuAccelerator, QemuBackend, QemuBackendError, QemuBindings, QemuConfigError, QemuDiskConfig,
    QemuDisplay, QemuEvdevInputConfig, QemuFirmwareConfig, QemuInheritedDiskConfig,
    QemuInheritedDiskKind, QemuLaunchConfig, QemuNetworkBackend, QemuNetworkConfig,
    QemuVhostUserDeviceConfig,
};
use fole::storage::{StorageAccess, StorageAttachment, StorageRole};
use fole::VmConfig;

const RESOURCES: VmConfig = VmConfig {
    vcpus: 1,
    memory_mib: 64,
};
const QMP: &str = "/tmp/qmp.sock";
const BASE: [&str; 14] = [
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
];
const QMP_ARGUMENTS: [&str; 2] = ["-qmp", "unix:/tmp/qmp.sock,server=on,wait=off"];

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

fn input(id: &str, path: impl Into<PathBuf>, grab_all: bool) -> QemuEvdevInputConfig {
    QemuEvdevInputConfig {
        id: id.into(),
        path: path.into(),
        grab_all,
    }
}

fn build(inputs: &[QemuEvdevInputConfig]) -> Result<Vec<String>, QemuConfigError> {
    let bindings = QemuBindings {
        inputs,
        ..QemuBindings::default()
    };
    let arguments = build_arguments_for_bindings(&launch(), RESOURCES, QMP, &bindings)?;
    Ok(arguments
        .into_iter()
        .map(|argument| argument.into_string().unwrap())
        .collect())
}

#[test]
fn inputs_become_input_linux_objects_in_order() {
    let arguments = build(&[
        input("kbd0", "/dev/input/by-id/usb-Keyboard-event-kbd", true),
        input("mouse0", "/dev/input/event7", false),
    ])
    .unwrap();
    let mut expected = BASE.to_vec();
    expected.extend([
        "-object",
        "input-linux,id=kbd0,evdev=/dev/input/by-id/usb-Keyboard-event-kbd,grab_all=on",
        "-object",
        "input-linux,id=mouse0,evdev=/dev/input/event7,grab_all=off",
    ]);
    expected.extend(QMP_ARGUMENTS);
    assert_eq!(arguments, expected);
}

#[test]
fn inputs_only_add_arguments_when_firmware_and_a_display_are_selected() {
    let firmware = QemuFirmwareConfig {
        code: "/fw/CODE.fd".into(),
        vars: "/vm/VARS.fd".into(),
    };
    let build = |inputs: &[QemuEvdevInputConfig]| {
        build_arguments_for_bindings_with_firmware_and_display(
            &launch(),
            RESOURCES,
            QMP,
            &QemuBindings {
                inputs,
                ..QemuBindings::default()
            },
            Some(&firmware),
            QemuDisplay::Gtk,
        )
        .unwrap()
    };
    let mut expected = build(&[]);
    let qmp = expected.len() - QMP_ARGUMENTS.len();
    expected.splice(
        qmp..qmp,
        [
            "-object".into(),
            "input-linux,id=kbd0,evdev=/dev/input/event3,grab_all=off".into(),
        ],
    );
    assert_eq!(
        build(&[input("kbd0", "/dev/input/event3", false)]),
        expected
    );
}

#[test]
fn no_inputs_keep_the_exact_arguments() {
    assert!(QemuBindings::default().inputs.is_empty());
    let mut expected = BASE.to_vec();
    expected.extend(QMP_ARGUMENTS);
    assert_eq!(build(&[]).unwrap(), expected);
}

#[test]
fn option_syntax_in_a_path_stays_part_of_the_path() {
    let arguments = build(&[input("kbd0", "/dev/input/a,grab_all=on,,b=c d", false)]).unwrap();
    assert!(arguments.contains(
        &"input-linux,id=kbd0,evdev=/dev/input/a,,grab_all=on,,,,b=c d,grab_all=off".to_owned()
    ));
}

#[test]
fn malformed_ids_are_refused() {
    // QEMU requires object IDs to start with a letter.
    for id in [
        "", "0kbd", "-kbd", "_kbd", ".kbd", "k,x=y", "k=v", "k b", "k\n", "é",
    ] {
        assert_eq!(
            build(&[input(id, "/dev/input/event3", false)]),
            Err(QemuConfigError::InvalidDeviceId(id.into())),
            "{id:?}"
        );
    }
}

#[test]
fn unsafe_paths_are_refused() {
    let non_utf8 = PathBuf::from(OsStr::from_bytes(b"/dev/input/\xff"));
    let paths = [
        "",
        "/",
        "event3",
        "dev/input/event3",
        "./event3",
        "/dev/input/..",
        "/dev/input/../sda",
        "/dev/input/event3\n",
        "/dev/input/\0event3",
        "/dev/input/\u{202e}event3",
    ]
    .map(PathBuf::from);
    for path in paths.into_iter().chain([non_utf8]) {
        assert_eq!(
            build(&[input("kbd0", path.clone(), false)]),
            Err(QemuConfigError::InvalidEvdevPath(path.clone())),
            "{path:?}"
        );
    }
}

#[test]
fn duplicate_input_ids_are_refused() {
    assert_eq!(
        build(&[
            input("kbd0", "/dev/input/event3", false),
            input("kbd0", "/dev/input/event4", false),
        ]),
        Err(QemuConfigError::DuplicateDeviceId("kbd0".into()))
    );
}

#[test]
fn input_ids_cannot_repeat_another_id_of_the_vm() {
    let mut launch = launch();
    launch.disks = vec![QemuDiskConfig {
        id: "disk0".into(),
        image: "/vm/disk.raw".into(),
        format: fole::qemu::DiskFormat::Raw,
        read_only: false,
    }];
    launch.networks = vec![QemuNetworkConfig {
        network_id: 1,
        id: "net0".into(),
        model: "virtio-net-pci".into(),
        backend: QemuNetworkBackend::User,
    }];
    let attachment = |volume_id, device_id: &str| StorageAttachment {
        volume_id,
        device_id: device_id.into(),
        role: StorageRole::Data,
        access: StorageAccess::ReadWrite,
    };
    let bindings = QemuBindings {
        storage: &[attachment(1, "disk0"), attachment(2, "disk1")],
        networks: &[NetworkAttachment {
            network_id: 1,
            device_id: "net0".into(),
        }],
        vhost_user_devices: &[QemuVhostUserDeviceConfig {
            device_id: "host-gpu".into(),
            id: "gpu0".into(),
            model: "vhost-user-gpu-pci".into(),
            socket: "/run/gpu.sock".into(),
            virtio_device_id: None,
            queue_count: None,
            queue_size: None,
        }],
        devices: &[DeviceAssignment {
            device_id: "host-gpu".into(),
            guest_device_id: "gpu0".into(),
        }],
        inherited_disks: &[QemuInheritedDiskConfig {
            fd: 9,
            volume_id: 2,
            device_id: "disk1".into(),
            role: StorageRole::Data,
            access: StorageAccess::ReadWrite,
            kind: QemuInheritedDiskKind::RegularFile,
        }],
        ..QemuBindings::default()
    };
    let build = |id: &str| {
        build_arguments_for_bindings(
            &launch,
            RESOURCES,
            QMP,
            &QemuBindings {
                inputs: &[input(id, "/dev/input/event3", false)],
                ..bindings
            },
        )
    };
    build("kbd0").unwrap();
    // The last one names the memory object that vhost-user devices need.
    for id in [
        "disk0",
        "disk1",
        "net0",
        "gpu0",
        "gpu0-port",
        "fole-shared-memory",
    ] {
        assert_eq!(
            build(id),
            Err(QemuConfigError::DuplicateDeviceId(id.into())),
            "{id}"
        );
    }
}

#[test]
fn backend_refuses_inputs_for_unknown_vms() {
    let mut backend = QemuBackend::new(std::env::temp_dir().join("fole-inputs-unused"));
    for inputs in [vec![input("kbd0", "/dev/input/event3", true)], vec![]] {
        assert_eq!(
            backend.set_inputs(1, inputs),
            Err(QemuBackendError::UnknownVm { vm_id: 1 })
        );
    }
}

#[test]
fn backend_refuses_invalid_inputs_when_they_are_set() {
    let mut backend = QemuBackend::new(std::env::temp_dir().join("fole-inputs-unused"));
    backend.configure_vm(1, launch()).unwrap();
    let valid = input("kbd0", "/dev/input/event3", true);
    for (second, error) in [
        (
            input("0mouse", "/dev/input/event4", false),
            QemuConfigError::InvalidDeviceId("0mouse".into()),
        ),
        (
            input("kbd0", "/dev/input/event4", false),
            QemuConfigError::DuplicateDeviceId("kbd0".into()),
        ),
        (
            input("mouse0", "event4", false),
            QemuConfigError::InvalidEvdevPath("event4".into()),
        ),
    ] {
        assert_eq!(
            backend.set_inputs(1, vec![valid.clone(), second]),
            Err(QemuBackendError::Config(error))
        );
    }
    assert_eq!(backend.set_inputs(1, vec![valid]), Ok(()));
    assert_eq!(backend.set_inputs(1, vec![]), Ok(()));
}
