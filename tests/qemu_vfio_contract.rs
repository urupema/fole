// SPDX-License-Identifier: BSD-3-Clause

//! Planning and QEMU arguments for whole IOMMU groups, using synthetic snapshots.
#![cfg(target_os = "linux")]

use std::path::PathBuf;

use fole::{
    capabilities::{
        IommuGroupInfo, KernelFeatureState, LinuxHostSnapshot, PciDeviceInfo, ProbeStatus,
    },
    device::{DeviceAssignment, DeviceAssignmentLedger, DeviceDescriptor, DeviceHealth},
    qemu::{
        build_arguments_for_bindings, plan_vfio_groups, QemuAccelerator, QemuBindings,
        QemuConfigError, QemuLaunchConfig, QemuVfioFunctionConfig, QemuVfioGroupConfig,
        QemuVfioPlan, QemuVfioPlanError, QemuVhostUserDeviceConfig,
    },
    VmConfig,
};

const GPU: &str = "0000:03:00.0";
const AUDIO: &str = "0000:03:00.1";
const NIC: &str = "0000:0a:00.0";

fn pci(bdf: &str, ids: (u16, u16), class: u32, group: &str) -> PciDeviceInfo {
    PciDeviceInfo {
        bdf: bdf.into(),
        vendor_id: ids.0,
        device_id: ids.1,
        class,
        driver: Some("vfio-pci".into()),
        iommu_group: Some(group.into()),
    }
}

fn iommu_group(id: &str, devices: &[&str]) -> IommuGroupInfo {
    IommuGroupInfo {
        id: id.into(),
        devices: devices.iter().map(|&name| name.into()).collect(),
    }
}

/// Group 14 holds a GPU and its audio function, and group 20 holds a NIC.
fn snapshot() -> LinuxHostSnapshot {
    LinuxHostSnapshot {
        kvm_device: ProbeStatus::Present,
        sev: KernelFeatureState::NotReported,
        sev_snp: KernelFeatureState::NotReported,
        tdx: KernelFeatureState::NotReported,
        tpm_inventory: ProbeStatus::Unavailable,
        tpms: vec![],
        iommu_inventory: ProbeStatus::Present,
        iommu_groups: vec![iommu_group("14", &[GPU, AUDIO]), iommu_group("20", &[NIC])],
        pci_inventory: ProbeStatus::Present,
        pci_devices: vec![
            pci(GPU, (0x10de, 0x2684), 0x030000, "14"),
            pci(AUDIO, (0x10de, 0x22ba), 0x040300, "14"),
            pci(NIC, (0x8086, 0x1572), 0x020000, "20"),
        ],
    }
}

fn function(bdf: &str, vendor_id: u16, device_id: u16) -> QemuVfioFunctionConfig {
    QemuVfioFunctionConfig {
        bdf: bdf.into(),
        vendor_id,
        device_id,
    }
}

fn gpu_group() -> QemuVfioGroupConfig {
    QemuVfioGroupConfig {
        device_id: "host-gpu".into(),
        id: "gpu0".into(),
        functions: vec![
            function(GPU, 0x10de, 0x2684),
            function(AUDIO, 0x10de, 0x22ba),
        ],
    }
}

fn nic_group() -> QemuVfioGroupConfig {
    QemuVfioGroupConfig {
        device_id: "host-nic".into(),
        id: "nic0".into(),
        functions: vec![function(NIC, 0x8086, 0x1572)],
    }
}

fn plan_error(groups: &[QemuVfioGroupConfig], snapshot: &LinuxHostSnapshot) -> QemuVfioPlanError {
    plan_vfio_groups(groups, snapshot).expect_err("the plan must be refused")
}

fn assignment(device_id: &str, guest_device_id: &str) -> DeviceAssignment {
    DeviceAssignment {
        device_id: device_id.into(),
        guest_device_id: guest_device_id.into(),
    }
}

fn build(machine: &str, bindings: &QemuBindings<'_>) -> Result<Vec<String>, QemuConfigError> {
    let launch = QemuLaunchConfig {
        executable: PathBuf::from("qemu-system-x86_64"),
        machine: machine.into(),
        cpu: "host".into(),
        accelerator: QemuAccelerator::Kvm,
        disks: vec![],
        networks: vec![],
    };
    let resources = VmConfig {
        vcpus: 1,
        memory_mib: 64,
    };
    Ok(
        build_arguments_for_bindings(&launch, resources, "/tmp/qmp.sock", bindings)?
            .into_iter()
            .map(|argument| argument.into_string().unwrap())
            .collect(),
    )
}

fn build_plan(
    plan: &QemuVfioPlan,
    devices: &[DeviceAssignment],
) -> Result<Vec<String>, QemuConfigError> {
    build(
        "q35",
        &QemuBindings {
            devices,
            vfio: Some(plan),
            ..QemuBindings::default()
        },
    )
}

/// Every `-device` value, in command-line order.
fn device_values(arguments: &[String]) -> Vec<&str> {
    arguments
        .windows(2)
        .filter(|pair| pair[0] == "-device")
        .map(|pair| pair[1].as_str())
        .collect()
}

#[test]
fn whole_groups_become_one_root_port_and_device_per_function() {
    let plan = plan_vfio_groups(&[gpu_group(), nic_group()], &snapshot()).unwrap();
    let devices = [
        assignment("host-gpu", "gpu0"),
        assignment("host-nic", "nic0"),
    ];
    let arguments = build_plan(&plan, &devices).unwrap();

    assert_eq!(
        device_values(&arguments),
        [
            "pcie-root-port,id=gpu0-fn0-port,bus=pcie.0,chassis=1",
            "vfio-pci,host=0000:03:00.0,id=gpu0-fn0,bus=gpu0-fn0-port",
            "pcie-root-port,id=gpu0-fn1-port,bus=pcie.0,chassis=2",
            "vfio-pci,host=0000:03:00.1,id=gpu0-fn1,bus=gpu0-fn1-port",
            "pcie-root-port,id=nic0-fn0-port,bus=pcie.0,chassis=3",
            "vfio-pci,host=0000:0a:00.0,id=nic0-fn0,bus=nic0-fn0-port",
        ]
    );
}

#[test]
fn plan_does_not_depend_on_input_order() {
    let mut reversed_gpu = gpu_group();
    reversed_gpu.functions.reverse();
    let mut reversed_host = snapshot();
    reversed_host.pci_devices.reverse();
    reversed_host.iommu_groups.reverse();

    assert_eq!(
        plan_vfio_groups(&[nic_group(), reversed_gpu], &reversed_host),
        plan_vfio_groups(&[gpu_group(), nic_group()], &snapshot())
    );
}

#[test]
fn functions_are_ordered_by_numeric_address() {
    // As text, domain 10000 sorts before domain 9000.
    let (low, high) = ("9000:01:00.0", "10000:01:00.0");
    let mut host = snapshot();
    host.iommu_groups = vec![iommu_group("1", &[high, low])];
    host.pci_devices = vec![
        pci(high, (1, 2), 0x010802, "1"),
        pci(low, (1, 2), 0x010802, "1"),
    ];
    let group = QemuVfioGroupConfig {
        functions: vec![function(high, 1, 2), function(low, 1, 2)],
        ..gpu_group()
    };
    let plan = plan_vfio_groups(&[group], &host).unwrap();
    let arguments = build_plan(&plan, &[assignment("host-gpu", "gpu0")]).unwrap();

    assert_eq!(
        device_values(&arguments)[1],
        "vfio-pci,host=9000:01:00.0,id=gpu0-fn0,bus=gpu0-fn0-port"
    );
}

#[test]
fn incomplete_group_is_refused() {
    let mut group = gpu_group();
    group.functions.pop();
    assert_eq!(
        plan_error(&[group], &snapshot()),
        QemuVfioPlanError::IncompleteGroup {
            iommu_group: "14".into(),
            member: AUDIO.into(),
        }
    );
}

#[test]
fn group_split_across_configs_is_refused() {
    let (mut first, mut second) = (gpu_group(), nic_group());
    second.functions = first.functions.split_off(1);
    assert!(matches!(
        plan_error(&[first, second], &snapshot()),
        QemuVfioPlanError::IncompleteGroup { .. }
    ));
}

#[test]
fn group_member_outside_the_pci_bus_is_refused() {
    let mut host = snapshot();
    host.iommu_groups[1].devices.push("platform-dma".into());
    assert_eq!(
        plan_error(&[nic_group()], &host),
        QemuVfioPlanError::IncompleteGroup {
            iommu_group: "20".into(),
            member: "platform-dma".into(),
        }
    );
}

#[test]
fn member_reported_only_by_its_pci_link_is_refused() {
    let mut host = snapshot();
    let extra = "0000:0a:00.1";
    host.pci_devices
        .push(pci(extra, (0x8086, 0x1572), 0x020000, "20"));
    assert_eq!(
        plan_error(&[nic_group()], &host),
        QemuVfioPlanError::IncompleteGroup {
            iommu_group: "20".into(),
            member: extra.into(),
        }
    );
}

#[test]
fn functions_of_different_groups_in_one_config_are_refused() {
    let mut group = gpu_group();
    group.functions.extend(nic_group().functions);
    assert_eq!(
        plan_error(&[group], &snapshot()),
        QemuVfioPlanError::DifferentIommuGroup(NIC.into())
    );
}

#[test]
fn bridge_in_the_group_is_refused_whether_or_not_it_is_listed() {
    let bridge = "0000:00:01.0";
    let mut host = snapshot();
    host.iommu_groups[1].devices.push(bridge.into());
    host.pci_devices
        .push(pci(bridge, (0x8086, 0x460d), 0x060400, "20"));
    let mut listed = nic_group();
    listed.functions.push(function(bridge, 0x8086, 0x460d));

    for group in [nic_group(), listed] {
        assert_eq!(
            plan_error(&[group], &host),
            QemuVfioPlanError::UnsupportedBridge(bridge.into())
        );
    }
}

#[test]
fn missing_iommu_group_is_refused() {
    let mut unlinked = snapshot();
    unlinked.pci_devices[2].iommu_group = None;
    let mut unlisted_group = snapshot();
    unlisted_group.iommu_groups.pop();
    let mut unlisted_member = snapshot();
    unlisted_member.iommu_groups[1].devices.clear();

    for host in [unlinked, unlisted_group, unlisted_member] {
        assert_eq!(
            plan_error(&[nic_group()], &host),
            QemuVfioPlanError::MissingIommuGroup(NIC.into())
        );
    }
}

#[test]
fn vendor_or_device_mismatch_is_refused() {
    for (vendor_id, device_id) in [(0x8087, 0x1572), (0x8086, 0x1573)] {
        let mut group = nic_group();
        group.functions = vec![function(NIC, vendor_id, device_id)];
        assert_eq!(
            plan_error(&[group], &snapshot()),
            QemuVfioPlanError::IdentityMismatch {
                bdf: NIC.into(),
                vendor_id: 0x8086,
                device_id: 0x1572,
            }
        );
    }
}

#[test]
fn every_function_must_be_bound_to_vfio_pci() {
    for driver in [None, Some("snd_hda_intel".to_owned())] {
        let mut host = snapshot();
        host.pci_devices[1].driver = driver.clone();
        assert_eq!(
            plan_error(&[gpu_group()], &host),
            QemuVfioPlanError::NotBoundToVfioPci {
                bdf: AUDIO.into(),
                driver,
            }
        );
    }
}

#[test]
fn duplicate_functions_are_refused_within_and_across_configs() {
    let mut twice = nic_group();
    twice.functions.extend(nic_group().functions);
    let mut other = nic_group();
    other.device_id = "other".into();
    other.id = "other0".into();

    for groups in [vec![twice], vec![nic_group(), other]] {
        assert_eq!(
            plan_error(&groups, &snapshot()),
            QemuVfioPlanError::DuplicateFunction(NIC.into())
        );
    }
}

#[test]
fn unknown_and_malformed_addresses_are_refused() {
    let with_address = |bdf: &str| QemuVfioGroupConfig {
        functions: vec![function(bdf, 0x8086, 0x1572)],
        ..nic_group()
    };
    assert_eq!(
        plan_error(&[with_address("0000:0b:00.0")], &snapshot()),
        QemuVfioPlanError::UnknownFunction("0000:0b:00.0".into())
    );
    for bdf in ["", "0a:00.0", "0000:0A:00.0", "0000:0a:00.0,x-vga=on"] {
        assert_eq!(
            plan_error(&[with_address(bdf)], &snapshot()),
            QemuVfioPlanError::InvalidAddress(bdf.into())
        );
    }
}

#[test]
fn group_without_functions_is_refused() {
    let mut group = gpu_group();
    group.functions.clear();
    assert_eq!(
        plan_error(&[group], &snapshot()),
        QemuVfioPlanError::EmptyGroup("host-gpu".into())
    );
}

#[test]
fn partial_host_inventory_is_refused() {
    for status in [ProbeStatus::Unavailable, ProbeStatus::Unreadable] {
        let mut pci_partial = snapshot();
        pci_partial.pci_inventory = status;
        let mut iommu_partial = snapshot();
        iommu_partial.iommu_inventory = status;
        for host in [pci_partial, iommu_partial] {
            assert_eq!(
                plan_error(&[gpu_group()], &host),
                QemuVfioPlanError::IncompleteInventory
            );
        }
    }
}

#[test]
fn plan_must_match_the_ledger_assignments_exactly() {
    let plan = plan_vfio_groups(&[gpu_group()], &snapshot()).unwrap();
    let ready = |id: &str| DeviceDescriptor {
        device_id: id.into(),
        health: DeviceHealth::Ready,
    };
    let mut ledger =
        DeviceAssignmentLedger::new(vec![ready("host-gpu"), ready("host-nic")]).unwrap();
    ledger
        .assign(7, vec![assignment("host-gpu", "gpu0")])
        .unwrap();
    ledger
        .assign(8, vec![assignment("host-nic", "gpu0")])
        .unwrap();

    assert!(build_plan(&plan, ledger.assignments_for(7).unwrap()).is_ok());
    let extra = [
        assignment("host-gpu", "gpu0"),
        assignment("host-nic", "nic0"),
    ];
    for devices in [
        ledger.assignments_for(8).unwrap(),
        &[],
        &[assignment("host-gpu", "gpu1")],
        &extra,
    ] {
        assert_eq!(
            build_plan(&plan, devices),
            Err(QemuConfigError::DeviceAssignmentMismatch)
        );
    }
}

#[test]
fn vfio_and_vhost_user_devices_share_one_assignment_set() {
    let plan = plan_vfio_groups(&[nic_group()], &snapshot()).unwrap();
    let vhost_user = |id: &str| {
        [QemuVhostUserDeviceConfig {
            device_id: "virtual-gpu".into(),
            id: id.into(),
            model: "vhost-user-gpu-pci".into(),
            socket: "/run/gpu.sock".into(),
            virtio_device_id: None,
            queue_count: None,
            queue_size: None,
        }]
    };
    let build_with = |id: &str| {
        build(
            "q35",
            &QemuBindings {
                vhost_user_devices: &vhost_user(id),
                devices: &[
                    assignment("virtual-gpu", id),
                    assignment("host-nic", "nic0"),
                ],
                vfio: Some(&plan),
                ..QemuBindings::default()
            },
        )
    };

    let arguments = build_with("display0").unwrap();
    assert_eq!(
        device_values(&arguments),
        [
            "pcie-root-port,id=display0-port,bus=pcie.0,chassis=1",
            "vhost-user-gpu-pci,chardev=display0-chardev,id=display0,bus=display0-port",
            "pcie-root-port,id=nic0-fn0-port,bus=pcie.0,chassis=2",
            "vfio-pci,host=0000:0a:00.0,id=nic0-fn0,bus=nic0-fn0-port",
        ]
    );
    // Guest IDs are distinct, but the IDs generated from them collide.
    assert_eq!(
        build_with("nic0-fn0"),
        Err(QemuConfigError::DuplicateDeviceId("nic0-fn0".into()))
    );
}

#[test]
fn vfio_devices_need_a_q35_machine() {
    let plan = plan_vfio_groups(&[nic_group()], &snapshot()).unwrap();
    let devices = [assignment("host-nic", "nic0")];
    let bindings = QemuBindings {
        devices: &devices,
        vfio: Some(&plan),
        ..QemuBindings::default()
    };
    for machine in ["q35", "pc-q35-9.2"] {
        assert_eq!(
            device_values(&build(machine, &bindings).unwrap()).len(),
            2,
            "{machine}"
        );
    }
    for machine in ["pc", "virt", "microvm", "pc-q35-"] {
        assert_eq!(
            build(machine, &bindings),
            Err(QemuConfigError::UnsupportedVfioMachine(machine.into()))
        );
    }
}

#[test]
fn empty_plan_leaves_the_arguments_unchanged() {
    let plan = plan_vfio_groups(&[], &snapshot()).unwrap();
    for machine in ["q35", "pc"] {
        let without = build(machine, &QemuBindings::default()).unwrap();
        let with = build(
            machine,
            &QemuBindings {
                vfio: Some(&plan),
                ..QemuBindings::default()
            },
        )
        .unwrap();
        assert_eq!(with, without);
        assert_eq!(
            without,
            [
                "-no-user-config",
                "-nodefaults",
                "-machine",
                machine,
                "-accel",
                "kvm",
                "-cpu",
                "host",
                "-smp",
                "1",
                "-m",
                "64M",
                "-display",
                "none",
                "-qmp",
                "unix:/tmp/qmp.sock,server=on,wait=off",
            ]
        );
    }
}
