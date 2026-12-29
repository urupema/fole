// SPDX-License-Identifier: BSD-3-Clause

#![cfg(target_os = "linux")]

use std::{
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::symlink},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use fole::capabilities::{
    validate_isolation_profile, IsolationProfile, KernelFeatureState, LinuxHostProbe,
    MemoryEncryption, PciDeviceInfo, ProbeStatus, SecurityCapabilityError, TpmBacking, TpmVersion,
};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct TestRoot(PathBuf);

impl TestRoot {
    fn new() -> Self {
        let id = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("fole-linux-probe-{}-{id}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn write(&self, relative: &str, contents: &str) {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn link(&self, relative: &str, target: &str) {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(target, path).unwrap();
    }

    fn pci_device(&self, bdf: &str) {
        self.write(&format!("sys/bus/pci/devices/{bdf}/vendor"), "0x8086\n");
        self.write(&format!("sys/bus/pci/devices/{bdf}/device"), "0x15b7\n");
        self.write(&format!("sys/bus/pci/devices/{bdf}/class"), "0x020000\n");
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn probe_reports_kernel_settings_and_tpm_version_without_claiming_hardware_backing() {
    let root = TestRoot::new();
    root.write("dev/kvm", "");
    root.write("sys/module/kvm_amd/parameters/sev", "Y\n");
    root.write("sys/module/kvm_amd/parameters/sev_snp", "Y\n");
    root.write("sys/module/kvm_intel/parameters/tdx", "N\n");
    root.write("sys/class/tpm/tpm0/tpm_version_major", "2\n");
    root.write("sys/class/tpm/tpmrm0/tpm_version_major", "2\n");

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.kvm_device, ProbeStatus::Present);
    assert_eq!(snapshot.sev, KernelFeatureState::Enabled);
    assert_eq!(snapshot.sev_snp, KernelFeatureState::Enabled);
    assert_eq!(snapshot.tdx, KernelFeatureState::Disabled);
    assert_eq!(snapshot.tpm_inventory, ProbeStatus::Present);
    assert_eq!(snapshot.tpms.len(), 1);
    assert_eq!(snapshot.tpms[0].name, "tpm0");
    assert_eq!(snapshot.tpms[0].version, Some(TpmVersion::V2_0));

    let capabilities = snapshot.reported_security_capabilities();
    assert_eq!(
        capabilities.memory_encryption,
        Some(MemoryEncryption::AmdSevSnp)
    );
    assert_eq!(capabilities.tpm, Some(TpmVersion::V2_0));
    assert_eq!(capabilities.tpm_backing, Some(TpmBacking::Unverified));
    assert_eq!(
        validate_isolation_profile(IsolationProfile::Confidential, capabilities),
        Err(SecurityCapabilityError::HardwareTpmRequired)
    );
}

#[test]
fn probe_preserves_missing_state_as_unavailable_instead_of_disabled() {
    let root = TestRoot::new();

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.kvm_device, ProbeStatus::Unavailable);
    assert_eq!(snapshot.sev_snp, KernelFeatureState::NotReported);
    assert_eq!(snapshot.tdx, KernelFeatureState::NotReported);
    assert_eq!(snapshot.tpm_inventory, ProbeStatus::Unavailable);
    assert!(snapshot.tpms.is_empty());
    assert_eq!(
        snapshot.reported_security_capabilities().memory_encryption,
        None
    );
}

#[test]
fn probe_does_not_treat_unrecognized_kernel_values_as_disabled() {
    let root = TestRoot::new();
    root.write("sys/module/kvm_amd/parameters/sev_snp", "maybe\n");
    root.write("sys/module/kvm_intel/parameters/tdx", "Y\n");
    root.write("sys/class/tpm/tpm0/tpm_version_major", "9\n");

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.sev_snp, KernelFeatureState::Unreadable);
    assert_eq!(snapshot.tdx, KernelFeatureState::Enabled);
    assert_eq!(snapshot.tpms[0].version, None);
    assert_eq!(snapshot.reported_security_capabilities().tpm, None);
}

#[test]
fn probe_reports_tpm_1_2_but_keeps_its_backing_unverified() {
    let root = TestRoot::new();
    root.write("sys/class/tpm/tpm0/tpm_version_major", "1\n");

    let capabilities = LinuxHostProbe::new(&root.0)
        .inspect()
        .reported_security_capabilities();

    assert_eq!(capabilities.tpm, Some(TpmVersion::V1_2));
    assert_eq!(capabilities.tpm_backing, Some(TpmBacking::Unverified));
}

#[test]
fn probe_reports_pci_devices_by_iommu_group_in_stable_order() {
    let root = TestRoot::new();
    root.write("sys/kernel/iommu_groups/12/devices/0000:03:00.0", "");
    root.write("sys/kernel/iommu_groups/2/devices/0000:00:01.0", "");
    root.write("sys/kernel/iommu_groups/2/devices/0000:00:02.0", "");
    root.write("sys/kernel/iommu_groups/not-a-group/devices/ignored", "");

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.iommu_inventory, ProbeStatus::Present);
    assert_eq!(snapshot.iommu_groups.len(), 2);
    assert_eq!(snapshot.iommu_groups[0].id, "2");
    assert_eq!(
        snapshot.iommu_groups[0].devices,
        vec!["0000:00:01.0", "0000:00:02.0"]
    );
    assert_eq!(snapshot.iommu_groups[1].id, "12");
    assert_eq!(snapshot.iommu_groups[1].devices, vec!["0000:03:00.0"]);
}

#[test]
fn probe_reports_iommu_inventory_unavailable_when_sysfs_is_absent() {
    let root = TestRoot::new();

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.iommu_inventory, ProbeStatus::Unavailable);
    assert!(snapshot.iommu_groups.is_empty());
}

#[test]
fn probe_marks_incomplete_iommu_group_inventory_unreadable() {
    let root = TestRoot::new();
    root.write("sys/kernel/iommu_groups/5", "not a group directory");

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.iommu_inventory, ProbeStatus::Unreadable);
}

fn pci_addresses(devices: &[PciDeviceInfo]) -> Vec<&str> {
    devices.iter().map(|device| device.bdf.as_str()).collect()
}

#[test]
fn probe_reports_pci_device_identity_driver_and_iommu_group() {
    let root = TestRoot::new();
    // Real sysfs exposes each device as a symlink into /sys/devices.
    let device = "sys/devices/pci0000:00/0000:03:00.0";
    root.write(&format!("{device}/vendor"), "0x10de\n");
    root.write(&format!("{device}/device"), "0x2684\n");
    root.write(&format!("{device}/class"), "0x030000\n");
    root.link(
        &format!("{device}/driver"),
        "../../../bus/pci/drivers/vfio-pci",
    );
    root.link(
        &format!("{device}/iommu_group"),
        "../../../kernel/iommu_groups/12",
    );
    root.link(
        "sys/bus/pci/devices/0000:03:00.0",
        "../../../devices/pci0000:00/0000:03:00.0",
    );

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.pci_inventory, ProbeStatus::Present);
    assert_eq!(
        snapshot.pci_devices,
        vec![PciDeviceInfo {
            bdf: "0000:03:00.0".to_owned(),
            vendor_id: 0x10de,
            device_id: 0x2684,
            class: 0x03_0000,
            driver: Some("vfio-pci".to_owned()),
            iommu_group: Some("12".to_owned()),
        }]
    );
}

#[test]
fn probe_reports_unbound_pci_device_without_driver_or_iommu_group() {
    let root = TestRoot::new();
    root.pci_device("0000:00:1f.6");

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.pci_inventory, ProbeStatus::Present);
    assert_eq!(pci_addresses(&snapshot.pci_devices), vec!["0000:00:1f.6"]);
    assert_eq!(snapshot.pci_devices[0].driver, None);
    assert_eq!(snapshot.pci_devices[0].iommu_group, None);
}

#[test]
fn probe_sorts_pci_devices_by_numeric_address() {
    let root = TestRoot::new();
    for bdf in [
        "10000:00:00.0",
        "ffff:00:00.0",
        "0000:0a:00.0",
        "0000:02:00.1",
        "0000:02:00.0",
    ] {
        root.pci_device(bdf);
    }

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(
        pci_addresses(&snapshot.pci_devices),
        vec![
            "0000:02:00.0",
            "0000:02:00.1",
            "0000:0a:00.0",
            "ffff:00:00.0",
            "10000:00:00.0",
        ]
    );
}

#[test]
fn probe_ignores_entries_that_are_not_pci_addresses() {
    let root = TestRoot::new();
    root.pci_device("0000:00:01.0");
    for name in [
        "not-a-device",
        "00:01.0",
        "0000:00:20.0",
        "0000:00:01.8",
        "0000:00:+1.0",
        "0000:00:01.0.0",
    ] {
        root.pci_device(name);
    }

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.pci_inventory, ProbeStatus::Present);
    assert_eq!(pci_addresses(&snapshot.pci_devices), vec!["0000:00:01.0"]);
}

#[test]
fn probe_omits_pci_devices_with_missing_or_malformed_identity() {
    for attribute in ["vendor", "device", "class"] {
        for malformed in [
            None,
            Some(""),
            Some("8086"),
            Some("0x+123"),
            Some("0x1234567"),
        ] {
            let root = TestRoot::new();
            root.pci_device("0000:00:01.0");
            root.pci_device("0000:00:02.0");
            let path = format!("sys/bus/pci/devices/0000:00:01.0/{attribute}");
            match malformed {
                Some(value) => root.write(&path, value),
                None => fs::remove_file(root.0.join(&path)).unwrap(),
            }

            let snapshot = LinuxHostProbe::new(&root.0).inspect();

            let case = format!("{attribute}: {malformed:?}");
            assert_eq!(snapshot.pci_inventory, ProbeStatus::Unreadable, "{case}");
            assert_eq!(
                pci_addresses(&snapshot.pci_devices),
                vec!["0000:00:02.0"],
                "{case}"
            );
        }
    }
}

#[test]
fn probe_keeps_pci_device_but_marks_inventory_unreadable_for_malformed_links() {
    let device = "sys/bus/pci/devices/0000:00:01.0";

    let bad_driver = TestRoot::new();
    bad_driver.pci_device("0000:00:01.0");
    bad_driver.write(&format!("{device}/driver"), "not a link");
    bad_driver.link(&format!("{device}/iommu_group"), "../iommu_groups/3");
    let snapshot = LinuxHostProbe::new(&bad_driver.0).inspect();
    assert_eq!(snapshot.pci_inventory, ProbeStatus::Unreadable);
    assert_eq!(snapshot.pci_devices[0].driver, None);
    assert_eq!(snapshot.pci_devices[0].iommu_group.as_deref(), Some("3"));

    let bad_group = TestRoot::new();
    bad_group.pci_device("0000:00:01.0");
    bad_group.link(&format!("{device}/driver"), "../drivers/e1000e");
    bad_group.link(&format!("{device}/iommu_group"), "../iommu_groups/bogus");
    let snapshot = LinuxHostProbe::new(&bad_group.0).inspect();
    assert_eq!(snapshot.pci_inventory, ProbeStatus::Unreadable);
    assert_eq!(snapshot.pci_devices[0].driver.as_deref(), Some("e1000e"));
    assert_eq!(snapshot.pci_devices[0].iommu_group, None);
}

#[test]
fn probe_reports_pci_inventory_unavailable_when_sysfs_is_absent() {
    let root = TestRoot::new();

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.pci_inventory, ProbeStatus::Unavailable);
    assert!(snapshot.pci_devices.is_empty());
}

#[test]
fn probe_marks_unenumerable_pci_inventory_unreadable() {
    let root = TestRoot::new();
    root.write("sys/bus/pci/devices", "not a directory");

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.pci_inventory, ProbeStatus::Unreadable);
    assert!(snapshot.pci_devices.is_empty());
}

#[test]
fn probe_marks_pci_inventory_unreadable_for_non_utf8_device_names() {
    let root = TestRoot::new();
    root.pci_device("0000:00:01.0");
    let devices = root.0.join("sys/bus/pci/devices");
    fs::create_dir(devices.join(OsStr::from_bytes(b"0000:00:02.\xff"))).unwrap();

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.pci_inventory, ProbeStatus::Unreadable);
    assert_eq!(pci_addresses(&snapshot.pci_devices), vec!["0000:00:01.0"]);
}

#[test]
fn probe_marks_unenumerable_iommu_inventory_unreadable() {
    let root = TestRoot::new();
    root.write("sys/kernel/iommu_groups", "not a directory");

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.iommu_inventory, ProbeStatus::Unreadable);
    assert!(snapshot.iommu_groups.is_empty());
}

#[test]
fn probe_marks_iommu_inventory_unreadable_for_malformed_numeric_group_ids() {
    // Kernel group IDs are canonical integers. The first value overflows u64.
    for malformed in ["99999999999999999999999", "4294967296", "02"] {
        let root = TestRoot::new();
        root.write("sys/kernel/iommu_groups/7/devices/platform-device", "");
        root.write(
            &format!("sys/kernel/iommu_groups/{malformed}/devices/other-device"),
            "",
        );

        let snapshot = LinuxHostProbe::new(&root.0).inspect();

        assert_eq!(
            snapshot.iommu_inventory,
            ProbeStatus::Unreadable,
            "{malformed}"
        );
        assert_eq!(snapshot.iommu_groups.len(), 1, "{malformed}");
        assert_eq!(snapshot.iommu_groups[0].id, "7", "{malformed}");
    }
}

#[test]
fn probe_marks_iommu_inventory_unreadable_for_non_utf8_group_names() {
    for malformed in [&b"12\xff"[..], b"\xff12", b"1\xff2", b"\xff"] {
        let root = TestRoot::new();
        root.write("sys/kernel/iommu_groups/7/devices/platform-device", "");
        let group = root
            .0
            .join("sys/kernel/iommu_groups")
            .join(OsStr::from_bytes(malformed));
        fs::create_dir_all(group.join("devices")).unwrap();

        let snapshot = LinuxHostProbe::new(&root.0).inspect();

        let case = malformed.escape_ascii();
        assert_eq!(snapshot.iommu_inventory, ProbeStatus::Unreadable, "{case}");
        assert_eq!(snapshot.iommu_groups.len(), 1, "{case}");
        assert_eq!(snapshot.iommu_groups[0].id, "7", "{case}");
    }
}

#[test]
fn probe_omits_non_utf8_iommu_member_names_instead_of_rewriting_them() {
    let root = TestRoot::new();
    root.write("sys/kernel/iommu_groups/7/devices/platform-device", "");
    let invalid = OsStr::from_bytes(b"device-\xff");
    fs::write(
        root.0
            .join("sys/kernel/iommu_groups/7/devices")
            .join(invalid),
        "",
    )
    .unwrap();

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.iommu_inventory, ProbeStatus::Unreadable);
    assert_eq!(snapshot.iommu_groups[0].devices, vec!["platform-device"]);
}

#[test]
fn probe_rejects_pci_links_that_do_not_name_the_expected_sysfs_object() {
    let device = "sys/bus/pci/devices/0000:00:01.0";
    for (link, target) in [
        ("driver", "../unrelated/e1000e"),
        ("driver", "../drivers"),
        ("driver", "../drivers/.."),
        ("iommu_group", "../unrelated/3"),
        ("iommu_group", "3"),
        ("iommu_group", "../iommu_groups/03"),
        ("iommu_group", "../iommu_groups/99999999999999999999999"),
    ] {
        let root = TestRoot::new();
        root.pci_device("0000:00:01.0");
        root.link(&format!("{device}/{link}"), target);

        let snapshot = LinuxHostProbe::new(&root.0).inspect();

        let case = format!("{link} -> {target}");
        assert_eq!(snapshot.pci_inventory, ProbeStatus::Unreadable, "{case}");
        assert_eq!(snapshot.pci_devices.len(), 1, "{case}");
        assert_eq!(snapshot.pci_devices[0].driver, None, "{case}");
        assert_eq!(snapshot.pci_devices[0].iommu_group, None, "{case}");
    }
}

#[test]
fn probe_omits_non_utf8_pci_link_targets_instead_of_rewriting_them() {
    for (link, target) in [
        ("driver", &b"../drivers/e1000\xff"[..]),
        ("iommu_group", b"../iommu_groups/3\xff"),
    ] {
        let root = TestRoot::new();
        root.pci_device("0000:00:01.0");
        let path = root.0.join("sys/bus/pci/devices/0000:00:01.0").join(link);
        symlink(OsStr::from_bytes(target), path).unwrap();

        let snapshot = LinuxHostProbe::new(&root.0).inspect();

        assert_eq!(snapshot.pci_inventory, ProbeStatus::Unreadable, "{link}");
        assert_eq!(snapshot.pci_devices.len(), 1, "{link}");
        assert_eq!(snapshot.pci_devices[0].driver, None, "{link}");
        assert_eq!(snapshot.pci_devices[0].iommu_group, None, "{link}");
    }
}

#[test]
fn probe_accepts_matching_pci_and_iommu_views() {
    let root = TestRoot::new();
    root.pci_device("0000:00:01.0");
    root.pci_device("0000:00:02.0");
    root.link(
        "sys/bus/pci/devices/0000:00:01.0/iommu_group",
        "../iommu_groups/3",
    );
    root.write("sys/kernel/iommu_groups/3/devices/0000:00:01.0", "");
    // Groups may also contain devices that are not on the PCI bus.
    root.write("sys/kernel/iommu_groups/3/devices/platform-device", "");

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.pci_inventory, ProbeStatus::Present);
    assert_eq!(snapshot.iommu_inventory, ProbeStatus::Present);
}

#[test]
fn probe_marks_both_inventories_unreadable_when_group_membership_disagrees() {
    let bdf = "0000:00:01.0";
    for (case, linked_group, listings) in [
        ("listed in another group", Some("3"), vec![("4", bdf)]),
        ("not listed by its group", Some("3"), vec![]),
        ("listed without a device link", None, vec![("3", bdf)]),
        (
            "listed in two groups",
            Some("3"),
            vec![("3", bdf), ("4", bdf)],
        ),
        (
            "group lists an unknown PCI device",
            Some("3"),
            vec![("3", bdf), ("3", "0000:00:02.0")],
        ),
    ] {
        let root = TestRoot::new();
        root.pci_device(bdf);
        fs::create_dir_all(root.0.join("sys/kernel/iommu_groups/3/devices")).unwrap();
        if let Some(group) = linked_group {
            root.link(
                &format!("sys/bus/pci/devices/{bdf}/iommu_group"),
                &format!("../iommu_groups/{group}"),
            );
        }
        for (group, member) in &listings {
            root.write(
                &format!("sys/kernel/iommu_groups/{group}/devices/{member}"),
                "",
            );
        }

        let snapshot = LinuxHostProbe::new(&root.0).inspect();

        assert_eq!(snapshot.pci_inventory, ProbeStatus::Unreadable, "{case}");
        assert_eq!(snapshot.iommu_inventory, ProbeStatus::Unreadable, "{case}");
        // The conflicting observations stay visible for diagnosis.
        assert_eq!(snapshot.pci_devices.len(), 1, "{case}");
        assert_eq!(
            snapshot.pci_devices[0].iommu_group.as_deref(),
            linked_group,
            "{case}"
        );
        let members: usize = snapshot
            .iommu_groups
            .iter()
            .map(|group| group.devices.len())
            .sum();
        assert_eq!(members, listings.len(), "{case}");
    }
}

#[test]
fn probe_does_not_infer_disagreement_from_an_incomplete_pci_inventory() {
    let root = TestRoot::new();
    root.pci_device("0000:00:01.0");
    root.write("sys/bus/pci/devices/0000:00:01.0/vendor", "malformed");
    root.write("sys/kernel/iommu_groups/3/devices/0000:00:01.0", "");

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.pci_inventory, ProbeStatus::Unreadable);
    assert_eq!(snapshot.iommu_inventory, ProbeStatus::Present);
}

#[test]
fn probe_does_not_infer_disagreement_from_an_incomplete_iommu_inventory() {
    let root = TestRoot::new();
    root.pci_device("0000:00:01.0");
    root.link(
        "sys/bus/pci/devices/0000:00:01.0/iommu_group",
        "../iommu_groups/3",
    );
    // Group 3 exists, but its member directory cannot be enumerated.
    root.write("sys/kernel/iommu_groups/3/devices", "not a directory");

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.iommu_inventory, ProbeStatus::Unreadable);
    assert_eq!(snapshot.pci_inventory, ProbeStatus::Present);
    assert_eq!(snapshot.pci_devices[0].iommu_group.as_deref(), Some("3"));
}

#[test]
fn probe_marks_unenumerable_tpm_inventory_unreadable() {
    let root = TestRoot::new();
    root.write("sys/class/tpm", "not a directory");

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.tpm_inventory, ProbeStatus::Unreadable);
    assert!(snapshot.tpms.is_empty());
    let capabilities = snapshot.reported_security_capabilities();
    assert_eq!(capabilities.tpm, None);
    assert_eq!(capabilities.tpm_backing, None);
}

#[test]
fn probe_marks_tpm_inventory_unreadable_for_non_utf8_entry_names() {
    for malformed in [&b"tpm\xff"[..], b"tpm1\xff", b"\xfftpm1", b"\xff"] {
        let root = TestRoot::new();
        root.write("sys/class/tpm/tpm0/tpm_version_major", "2\n");
        root.write("sys/class/tpm/tpm2/tpm_version_major", "1\n");
        let class = root.0.join("sys/class/tpm");
        fs::create_dir(class.join(OsStr::from_bytes(malformed))).unwrap();

        let snapshot = LinuxHostProbe::new(&root.0).inspect();

        let case = malformed.escape_ascii();
        assert_eq!(snapshot.tpm_inventory, ProbeStatus::Unreadable, "{case}");
        let observed: Vec<_> = snapshot
            .tpms
            .iter()
            .map(|tpm| (tpm.name.as_str(), tpm.version))
            .collect();
        assert_eq!(
            observed,
            vec![
                ("tpm0", Some(TpmVersion::V2_0)),
                ("tpm2", Some(TpmVersion::V1_2)),
            ],
            "{case}"
        );
    }
}

#[test]
fn probe_distinguishes_unreadable_kvm_state_from_absent_state() {
    let root = TestRoot::new();
    // A non-directory parent makes metadata inspection fail without NotFound.
    root.write("dev", "not a directory");
    // A directory exists at the parameter path but has no readable value.
    fs::create_dir_all(root.0.join("sys/module/kvm_amd/parameters/sev_snp")).unwrap();

    let snapshot = LinuxHostProbe::new(&root.0).inspect();

    assert_eq!(snapshot.kvm_device, ProbeStatus::Unreadable);
    assert_eq!(snapshot.sev_snp, KernelFeatureState::Unreadable);
    assert_eq!(snapshot.sev, KernelFeatureState::NotReported);
}
