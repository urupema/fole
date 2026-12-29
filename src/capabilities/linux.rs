// SPDX-License-Identifier: BSD-3-Clause

//! Read-only observations of Linux KVM, confidential-computing module settings,
//! and TPM sysfs entries. These observations are not hardware attestation.

use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{MemoryEncryption, SecurityCapabilities, TpmBacking, TpmVersion};

/// Result of observing a host path or sysfs inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeStatus {
    /// The requested node or inventory exists and could be read.
    Present,
    /// The requested node or inventory is absent.
    Unavailable,
    /// The path exists or was enumerated but could not be read reliably.
    Unreadable,
}

/// State reported by a Linux KVM module parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelFeatureState {
    /// The kernel module reports this feature enabled.
    Enabled,
    /// The kernel module reports this feature disabled.
    Disabled,
    /// No corresponding module parameter was reported.
    NotReported,
    /// The parameter exists but has an unrecognized value or cannot be read.
    Unreadable,
}

/// Kernel IOMMU group and the PCI device names assigned to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IommuGroupInfo {
    /// Numeric group name reported under `/sys/kernel/iommu_groups`.
    pub id: String,
    /// PCI device names under this group's `devices` directory.
    pub devices: Vec<String>,
}

/// TPM device name and version observed under `/sys/class/tpm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TpmDeviceInfo {
    /// Kernel TPM class name, such as `tpm0`.
    pub name: String,
    /// TCG major version when the kernel exposes a recognized value.
    pub version: Option<TpmVersion>,
}

/// Read-only observation of selected Linux host virtualization interfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxHostSnapshot {
    /// Whether `/dev/kvm` was present and accessible to metadata inspection.
    pub kvm_device: ProbeStatus,
    /// Whether the KVM AMD SEV kernel setting was observed.
    pub sev: KernelFeatureState,
    /// Whether the KVM AMD SEV-SNP kernel setting was observed.
    pub sev_snp: KernelFeatureState,
    /// Whether the KVM Intel TDX kernel setting was observed.
    pub tdx: KernelFeatureState,
    /// Whether the TPM class directory was enumerated.
    pub tpm_inventory: ProbeStatus,
    /// TPM devices reported by sysfs. Their physical or virtual backing is unknown.
    pub tpms: Vec<TpmDeviceInfo>,
    /// Whether the IOMMU group directory was enumerated.
    pub iommu_inventory: ProbeStatus,
    /// PCI device names grouped by the kernel's IOMMU isolation boundaries.
    pub iommu_groups: Vec<IommuGroupInfo>,
}

impl LinuxHostSnapshot {
    /// Converts observed settings into an explicitly unverified capability report.
    ///
    /// Enabled KVM module parameters are host configuration observations. They
    /// do not prove that a specific QEMU build can launch a protected VM, that
    /// the VM is confidential, or that its attestation is valid. TPM backing is
    /// always marked unverified because Linux sysfs version data does not prove
    /// that the device is a physical TPM.
    pub fn reported_security_capabilities(&self) -> SecurityCapabilities {
        let memory_encryption = if self.sev_snp == KernelFeatureState::Enabled {
            Some(MemoryEncryption::AmdSevSnp)
        } else if self.tdx == KernelFeatureState::Enabled {
            Some(MemoryEncryption::IntelTdx)
        } else {
            None
        };
        let tpm = if self
            .tpms
            .iter()
            .any(|device| device.version == Some(TpmVersion::V2_0))
        {
            Some(TpmVersion::V2_0)
        } else if self
            .tpms
            .iter()
            .any(|device| device.version == Some(TpmVersion::V1_2))
        {
            Some(TpmVersion::V1_2)
        } else {
            None
        };

        SecurityCapabilities {
            memory_encryption,
            tpm,
            tpm_backing: tpm.map(|_| TpmBacking::Unverified),
        }
    }
}

/// Reads a Linux host capability snapshot beneath an injectable filesystem root.
///
/// Production callers normally use `/` as `root`. Supplying a temporary root
/// makes the sysfs parsing deterministic in tests and permits offline audits.
pub struct LinuxHostProbe {
    root: PathBuf,
}

impl Default for LinuxHostProbe {
    fn default() -> Self {
        Self::system()
    }
}

impl LinuxHostProbe {
    /// Creates a probe for the current host filesystem.
    pub fn system() -> Self {
        Self::new("/")
    }

    /// Creates a probe using the given filesystem root.
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
        }
    }

    /// Reads KVM device presence, kernel module settings, and TPM versions.
    pub fn inspect(&self) -> LinuxHostSnapshot {
        let kvm_device = match fs::metadata(self.root.join("dev/kvm")) {
            Ok(_) => ProbeStatus::Present,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ProbeStatus::Unavailable,
            Err(_) => ProbeStatus::Unreadable,
        };
        let sev = read_kernel_feature(&self.root.join("sys/module/kvm_amd/parameters/sev"));
        let sev_snp = read_kernel_feature(&self.root.join("sys/module/kvm_amd/parameters/sev_snp"));
        let tdx = read_kernel_feature(&self.root.join("sys/module/kvm_intel/parameters/tdx"));
        let (tpm_inventory, tpms) = read_tpms(&self.root.join("sys/class/tpm"));
        let (iommu_inventory, iommu_groups) =
            read_iommu_groups(&self.root.join("sys/kernel/iommu_groups"));

        LinuxHostSnapshot {
            kvm_device,
            sev,
            sev_snp,
            tdx,
            tpm_inventory,
            tpms,
            iommu_inventory,
            iommu_groups,
        }
    }
}

fn read_kernel_feature(path: &Path) -> KernelFeatureState {
    let value = match fs::read_to_string(path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return KernelFeatureState::NotReported;
        }
        Err(_) => return KernelFeatureState::Unreadable,
    };

    match value.trim() {
        "Y" | "y" | "1" => KernelFeatureState::Enabled,
        "N" | "n" | "0" => KernelFeatureState::Disabled,
        _ => KernelFeatureState::Unreadable,
    }
}

fn read_tpms(path: &Path) -> (ProbeStatus, Vec<TpmDeviceInfo>) {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (ProbeStatus::Unavailable, Vec::new());
        }
        Err(_) => return (ProbeStatus::Unreadable, Vec::new()),
    };

    let mut devices = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return (ProbeStatus::Unreadable, devices);
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_tpm_device_name(&name) {
            continue;
        }

        let version_path = entry.path().join("tpm_version_major");
        let version = fs::read_to_string(version_path)
            .ok()
            .and_then(|value| match value.trim() {
                "1" => Some(TpmVersion::V1_2),
                "2" => Some(TpmVersion::V2_0),
                _ => None,
            });
        devices.push(TpmDeviceInfo { name, version });
    }
    devices.sort_by(|left, right| left.name.cmp(&right.name));
    (ProbeStatus::Present, devices)
}

fn is_tpm_device_name(name: &str) -> bool {
    name.strip_prefix("tpm").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn read_iommu_groups(path: &Path) -> (ProbeStatus, Vec<IommuGroupInfo>) {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (ProbeStatus::Unavailable, Vec::new());
        }
        Err(_) => return (ProbeStatus::Unreadable, Vec::new()),
    };

    let mut groups = Vec::new();
    let mut status = ProbeStatus::Present;
    for entry in entries {
        let Ok(entry) = entry else {
            status = ProbeStatus::Unreadable;
            continue;
        };
        let id = entry.file_name().to_string_lossy().into_owned();
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let device_entries = match fs::read_dir(entry.path().join("devices")) {
            Ok(entries) => entries,
            Err(_) => {
                status = ProbeStatus::Unreadable;
                continue;
            }
        };
        let mut devices = Vec::new();
        for device in device_entries {
            match device {
                Ok(device) => devices.push(device.file_name().to_string_lossy().into_owned()),
                Err(_) => status = ProbeStatus::Unreadable,
            }
        }
        devices.sort();
        groups.push(IommuGroupInfo { id, devices });
    }
    groups.sort_by(|left, right| {
        left.id
            .parse::<u64>()
            .expect("IOMMU group IDs were validated as decimal digits")
            .cmp(
                &right
                    .id
                    .parse::<u64>()
                    .expect("IOMMU group IDs were validated as decimal digits"),
            )
    });
    (status, groups)
}
