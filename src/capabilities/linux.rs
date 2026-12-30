// SPDX-License-Identifier: BSD-3-Clause

//! Read-only observations of Linux KVM, confidential-computing module settings,
//! TPM, and PCI sysfs entries. These observations are not hardware attestation
//! and do not prove that a device can be safely assigned to a guest.

use std::{
    collections::BTreeSet,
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
    /// The path exists or was enumerated but could not be read reliably, or
    /// its contents contradict a related inventory.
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

/// Kernel IOMMU group and the device names assigned to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IommuGroupInfo {
    /// Numeric group name reported under `/sys/kernel/iommu_groups`.
    pub id: String,
    /// Device names under this group's `devices` directory. These are usually
    /// PCI addresses, but a group may also contain devices from other buses.
    pub devices: Vec<String>,
}

/// PCI function observed under `/sys/bus/pci/devices`.
///
/// This records kernel-reported state only. A driver name or IOMMU group does
/// not prove that the device is isolated or safe to assign to a guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PciDeviceInfo {
    /// Kernel PCI address in `domain:bus:device.function` form, such as `0000:03:00.0`.
    pub bdf: String,
    /// PCI vendor ID.
    pub vendor_id: u16,
    /// PCI device ID.
    pub device_id: u16,
    /// 24-bit class code: base class, subclass, and programming interface.
    pub class: u32,
    /// Currently bound kernel driver, or `None` when no usable link was reported.
    pub driver: Option<String>,
    /// Numeric IOMMU group name, or `None` when no usable link was reported.
    pub iommu_group: Option<String>,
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
    /// Whether the TPM class directory was enumerated completely.
    ///
    /// `Unreadable` means that `tpms` may be partial because an entry could not
    /// be read or has a non-UTF-8 name. Other names that are not `tpm` followed
    /// by digits, such as `tpmrm0`, are ignored.
    pub tpm_inventory: ProbeStatus,
    /// TPM devices reported by sysfs. Their physical or virtual backing is unknown.
    pub tpms: Vec<TpmDeviceInfo>,
    /// Whether the IOMMU group directory was enumerated completely.
    ///
    /// `Unreadable` means that `iommu_groups` may be partial because of an
    /// unreadable group or a malformed group or member name, or that its PCI
    /// members disagree with the group links in `pci_devices`. The two views
    /// are compared only when both were otherwise read completely. UTF-8 names
    /// that are not made up of digits are ignored.
    pub iommu_inventory: ProbeStatus,
    /// Device names by kernel IOMMU group, in ascending numeric group order.
    pub iommu_groups: Vec<IommuGroupInfo>,
    /// Whether the PCI device directory was enumerated completely.
    ///
    /// `Unreadable` means that `pci_devices` may be partial: a device without
    /// valid vendor, device, and class values or with a non-UTF-8 name is
    /// omitted, and a malformed driver or IOMMU group link is reported as
    /// `None`. It is also used when the group links disagree with
    /// `iommu_groups`; both conflicting observations are then retained for
    /// diagnosis. UTF-8 names that are not canonical PCI addresses are ignored.
    pub pci_inventory: ProbeStatus,
    /// PCI devices in ascending numeric address order.
    pub pci_devices: Vec<PciDeviceInfo>,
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

    /// Reads KVM device presence, kernel module settings, TPM versions, IOMMU
    /// groups, and PCI devices without modifying host state.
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
        let (mut iommu_inventory, iommu_groups) =
            read_iommu_groups(&self.root.join("sys/kernel/iommu_groups"));
        let (mut pci_inventory, pci_devices) =
            read_pci_devices(&self.root.join("sys/bus/pci/devices"));
        // An incomplete inventory cannot show whether the other one is wrong.
        if iommu_inventory == ProbeStatus::Present
            && pci_inventory == ProbeStatus::Present
            && !iommu_membership_matches(&iommu_groups, &pci_devices)
        {
            iommu_inventory = ProbeStatus::Unreadable;
            pci_inventory = ProbeStatus::Unreadable;
        }

        LinuxHostSnapshot {
            kvm_device,
            sev,
            sev_snp,
            tdx,
            tpm_inventory,
            tpms,
            iommu_inventory,
            iommu_groups,
            pci_inventory,
            pci_devices,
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
    let mut status = ProbeStatus::Present;
    for entry in entries {
        let Ok(entry) = entry else {
            status = ProbeStatus::Unreadable;
            continue;
        };
        // A name that is not UTF-8 cannot be ruled out as a damaged TPM name.
        let Ok(name) = entry.file_name().into_string() else {
            status = ProbeStatus::Unreadable;
            continue;
        };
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
    (status, devices)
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
        // A name that is not UTF-8 cannot be ruled out as a damaged group ID.
        let Ok(id) = entry.file_name().into_string() else {
            status = ProbeStatus::Unreadable;
            continue;
        };
        if !id.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Some(number) = parse_iommu_group_id(&id) else {
            status = ProbeStatus::Unreadable;
            continue;
        };
        let device_entries = match fs::read_dir(entry.path().join("devices")) {
            Ok(entries) => entries,
            Err(_) => {
                status = ProbeStatus::Unreadable;
                continue;
            }
        };
        let mut devices = Vec::new();
        for device in device_entries {
            match device.map(|device| device.file_name().into_string()) {
                Ok(Ok(name)) => devices.push(name),
                Ok(Err(_)) | Err(_) => status = ProbeStatus::Unreadable,
            }
        }
        devices.sort();
        groups.push((number, IommuGroupInfo { id, devices }));
    }
    groups.sort_by_key(|(number, _)| *number);
    let groups = groups.into_iter().map(|(_, group)| group).collect();
    (status, groups)
}

/// Parses a canonical kernel IOMMU group ID into its numeric sort key.
fn parse_iommu_group_id(name: &str) -> Option<u32> {
    let id = name.parse::<u32>().ok()?;
    // Reformatting rejects signs and leading zeros.
    (id.to_string() == name).then_some(id)
}

/// Checks that group listings and PCI device links report the same membership.
///
/// Group members that are not PCI addresses have no PCI view to compare with.
fn iommu_membership_matches(groups: &[IommuGroupInfo], devices: &[PciDeviceInfo]) -> bool {
    let listed: BTreeSet<_> = groups
        .iter()
        .flat_map(|group| group.devices.iter().map(move |name| (name, &group.id)))
        .filter(|(name, _)| parse_pci_address(name).is_some())
        .collect();
    let linked: BTreeSet<_> = devices
        .iter()
        .filter_map(|device| Some((&device.bdf, device.iommu_group.as_ref()?)))
        .collect();
    listed == linked
}

fn read_pci_devices(path: &Path) -> (ProbeStatus, Vec<PciDeviceInfo>) {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (ProbeStatus::Unavailable, Vec::new());
        }
        Err(_) => return (ProbeStatus::Unreadable, Vec::new()),
    };

    let mut devices = Vec::new();
    let mut status = ProbeStatus::Present;
    for entry in entries {
        let Ok(entry) = entry else {
            status = ProbeStatus::Unreadable;
            continue;
        };
        // A name that is not UTF-8 cannot be ruled out as a damaged address.
        let Ok(bdf) = entry.file_name().into_string() else {
            status = ProbeStatus::Unreadable;
            continue;
        };
        let Some(address) = parse_pci_address(&bdf) else {
            continue;
        };
        let device_path = entry.path();
        let (Some(vendor_id), Some(device_id), Some(class)) = (
            read_pci_id(&device_path.join("vendor")),
            read_pci_id(&device_path.join("device")),
            read_sysfs_hex(&device_path.join("class"), 6),
        ) else {
            status = ProbeStatus::Unreadable;
            continue;
        };
        let driver = read_link_name(&device_path.join("driver"), "drivers").unwrap_or_else(|_| {
            status = ProbeStatus::Unreadable;
            None
        });
        let iommu_group = match read_link_name(&device_path.join("iommu_group"), "iommu_groups") {
            Ok(None) => None,
            Ok(Some(id)) if parse_iommu_group_id(&id).is_some() => Some(id),
            Ok(Some(_)) | Err(_) => {
                status = ProbeStatus::Unreadable;
                None
            }
        };
        devices.push((
            address,
            PciDeviceInfo {
                bdf,
                vendor_id,
                device_id,
                class,
                driver,
                iommu_group,
            },
        ));
    }
    devices.sort_by_key(|(address, _)| *address);
    let devices = devices.into_iter().map(|(_, device)| device).collect();
    (status, devices)
}

/// Parses a canonical kernel PCI address into its numeric sort key.
pub(crate) fn parse_pci_address(name: &str) -> Option<(u32, u8, u8, u8)> {
    let (domain, rest) = name.split_once(':')?;
    let (bus, rest) = rest.split_once(':')?;
    let (device, function) = rest.split_once('.')?;
    let domain = u32::from_str_radix(domain, 16).ok()?;
    let bus = u8::from_str_radix(bus, 16).ok()?;
    let device = u8::from_str_radix(device, 16).ok()?;
    let function = u8::from_str_radix(function, 16).ok()?;

    // Reformatting rejects signs, uppercase digits, and non-canonical widths.
    (device < 32
        && function < 8
        && format!("{domain:04x}:{bus:02x}:{device:02x}.{function}") == name)
        .then_some((domain, bus, device, function))
}

fn read_pci_id(path: &Path) -> Option<u16> {
    read_sysfs_hex(path, 4).and_then(|value| u16::try_from(value).ok())
}

/// Reads a `0x`-prefixed sysfs value with exactly `digits` hexadecimal digits.
fn read_sysfs_hex(path: &Path, digits: usize) -> Option<u32> {
    let contents = fs::read_to_string(path).ok()?;
    let value = contents.trim().strip_prefix("0x")?;
    if value.len() != digits || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(value, 16).ok()
}

/// Returns the name of a sysfs link's target within the `parent` directory.
///
/// An absent link is `Ok(None)`. A non-link, or a target that is not a direct
/// child of a directory named `parent`, is an error. The target is not opened.
fn read_link_name(path: &Path, parent: &str) -> std::io::Result<Option<String>> {
    let target = match fs::read_link(path) {
        Ok(target) => target,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let in_parent = target.parent().and_then(Path::file_name) == Some(parent.as_ref());
    target
        .file_name()
        .filter(|_| in_parent)
        .and_then(|name| name.to_str())
        .map(|name| Some(name.to_owned()))
        .ok_or_else(|| std::io::ErrorKind::InvalidData.into())
}
