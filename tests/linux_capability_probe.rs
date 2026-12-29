// SPDX-License-Identifier: BSD-3-Clause

#![cfg(target_os = "linux")]

use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use fole::capabilities::{
    validate_isolation_profile, IsolationProfile, KernelFeatureState, LinuxHostProbe,
    MemoryEncryption, ProbeStatus, SecurityCapabilityError, TpmBacking, TpmVersion,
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
