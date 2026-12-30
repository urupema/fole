// SPDX-License-Identifier: BSD-3-Clause

//! Display selection in the QEMU argument builder.
#![cfg(unix)]

use std::path::PathBuf;

use fole::qemu::{
    build_arguments, build_arguments_for_attachments, build_arguments_for_bindings,
    build_arguments_for_bindings_with_firmware,
    build_arguments_for_bindings_with_firmware_and_display, build_arguments_for_devices,
    build_arguments_for_storage, QemuAccelerator, QemuBindings, QemuConfigError, QemuDisplay,
    QemuFirmwareConfig, QemuLaunchConfig, QemuVhostUserDeviceConfig,
};
use fole::VmConfig;

const RESOURCES: VmConfig = VmConfig {
    vcpus: 1,
    memory_mib: 64,
};
const QMP: &str = "/tmp/qmp.sock";
const DISPLAYS: [(QemuDisplay, &str); 4] = [
    (QemuDisplay::None, "none"),
    (QemuDisplay::Gtk, "gtk"),
    (QemuDisplay::Sdl, "sdl"),
    (QemuDisplay::Curses, "curses"),
];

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

fn firmware() -> QemuFirmwareConfig {
    QemuFirmwareConfig {
        code: "/fw/CODE.fd".into(),
        vars: "/vm/VARS.fd".into(),
    }
}

/// The complete command line of `launch()` with one display and optional firmware.
fn expected(display: &'static str, with_firmware: bool) -> Vec<&'static str> {
    let mut arguments = vec![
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
        display,
    ];
    if with_firmware {
        arguments.extend([
            "-drive",
            "if=pflash,format=raw,unit=0,readonly=on,file=/fw/CODE.fd",
            "-drive",
            "if=pflash,format=raw,unit=1,readonly=off,file=/vm/VARS.fd",
        ]);
    }
    arguments.extend(["-qmp", "unix:/tmp/qmp.sock,server=on,wait=off"]);
    arguments
}

#[test]
fn each_display_changes_only_the_display_value() {
    let firmware = firmware();
    for (display, name) in DISPLAYS {
        for firmware in [None, Some(&firmware)] {
            let arguments = build_arguments_for_bindings_with_firmware_and_display(
                &launch(),
                RESOURCES,
                QMP,
                &QemuBindings::default(),
                firmware,
                display,
            )
            .unwrap();
            assert_eq!(arguments, expected(name, firmware.is_some()), "{display:?}");
        }
    }
}

#[test]
fn existing_builders_keep_display_none() {
    let launch = launch();
    let bindings = QemuBindings::default();
    for arguments in [
        build_arguments(&launch, RESOURCES, QMP),
        build_arguments_for_storage(&launch, RESOURCES, QMP, &[]),
        build_arguments_for_attachments(&launch, RESOURCES, QMP, &[], &[]),
        build_arguments_for_devices(&launch, RESOURCES, QMP, &[], &[], &[], &[]),
        build_arguments_for_bindings(&launch, RESOURCES, QMP, &bindings),
        build_arguments_for_bindings_with_firmware(&launch, RESOURCES, QMP, &bindings, None),
    ] {
        assert_eq!(arguments.unwrap(), expected("none", false));
    }
    let firmware = firmware();
    let arguments = build_arguments_for_bindings_with_firmware(
        &launch,
        RESOURCES,
        QMP,
        &bindings,
        Some(&firmware),
    );
    assert_eq!(arguments.unwrap(), expected("none", true));
}

#[test]
fn display_selection_keeps_binding_validation() {
    let unassigned = [QemuVhostUserDeviceConfig {
        device_id: "gpu".into(),
        id: "gpu0".into(),
        model: "vhost-user-gpu-pci".into(),
        socket: "/run/gpu.sock".into(),
        virtio_device_id: None,
        queue_count: None,
        queue_size: None,
    }];
    let bindings = QemuBindings {
        vhost_user_devices: &unassigned,
        ..QemuBindings::default()
    };
    for (display, _) in DISPLAYS {
        assert_eq!(
            build_arguments_for_bindings_with_firmware_and_display(
                &launch(),
                RESOURCES,
                QMP,
                &bindings,
                None,
                display,
            ),
            Err(QemuConfigError::DeviceAssignmentMismatch)
        );
    }
}
