// SPDX-License-Identifier: BSD-3-Clause

//! Validated plans for PCI functions that are already bound to `vfio-pci`.

#[cfg(target_os = "linux")]
use std::collections::BTreeSet;

#[cfg(target_os = "linux")]
use crate::capabilities::{parse_pci_address, LinuxHostSnapshot, ProbeStatus};

/// Host, ISA, PCI-to-PCI, and other bridges, including PCI Express root ports.
#[cfg(target_os = "linux")]
const PCI_BASE_CLASS_BRIDGE: u32 = 0x06;

/// VGA, XGA, 3D, and other display controllers.
#[cfg(target_os = "linux")]
const PCI_BASE_CLASS_DISPLAY: u32 = 0x03;

/// One host PCI function and the identity it is expected to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuVfioFunctionConfig {
    /// Kernel PCI address in `domain:bus:device.function` form, such as `0000:03:00.0`.
    pub bdf: String,
    /// Expected PCI vendor ID.
    pub vendor_id: u16,
    /// Expected PCI device ID.
    pub device_id: u16,
}

/// One whole IOMMU group, assigned to a guest as a single inventory resource.
///
/// `functions` must list every member of the group. The group number is not
/// configured, because the kernel can renumber groups between boots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuVfioGroupConfig {
    /// Consumer-owned inventory identity, equal to `DeviceAssignment::device_id`.
    pub device_id: String,
    /// Stable guest device identity, equal to `DeviceAssignment::guest_device_id`.
    pub id: String,
    /// Every PCI function in the group, in any order.
    pub functions: Vec<QemuVfioFunctionConfig>,
}

/// Groups that matched one host snapshot. Only [`plan_vfio_groups`] creates it.
///
/// The plan describes the host when the snapshot was taken. Nothing keeps the
/// host in that state, so inspect the host and plan again before each launch.
///
/// A plan is not evidence of DMA isolation, a working device reset, cleared
/// device memory, or confidentiality.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuVfioPlan {
    pub(super) groups: Vec<QemuVfioGroupConfig>,
}

/// The requested groups do not match the host snapshot or cannot be passed through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QemuVfioPlanError {
    /// The PCI or IOMMU inventory is absent or may be partial.
    IncompleteInventory,
    /// The group with this inventory identity lists no functions.
    EmptyGroup(String),
    /// The address is not in canonical kernel form.
    InvalidAddress(String),
    /// The function is listed more than once, in one group or in several.
    DuplicateFunction(String),
    /// The snapshot has no PCI function at this address.
    UnknownFunction(String),
    /// The function at this address reports another vendor or device ID.
    IdentityMismatch {
        /// Address of the function.
        bdf: String,
        /// Vendor ID in the snapshot.
        vendor_id: u16,
        /// Device ID in the snapshot.
        device_id: u16,
    },
    /// The snapshot does not place this function in a listed IOMMU group.
    MissingIommuGroup(String),
    /// This function is in another IOMMU group than the first function of its config.
    DifferentIommuGroup(String),
    /// The IOMMU group contains this PCI bridge. Such groups are not supported.
    UnsupportedBridge(String),
    /// The IOMMU group has a member that the config does not list.
    IncompleteGroup {
        /// Kernel IOMMU group number.
        iommu_group: String,
        /// Name of the first unlisted member, which might not be a PCI function.
        member: String,
    },
    /// The function is not bound to `vfio-pci`.
    NotBoundToVfioPci {
        /// Address of the function.
        bdf: String,
        /// Driver in the snapshot, if any.
        driver: Option<String>,
    },
    /// No function of the group with this inventory identity is a display controller.
    NoDisplayFunction(String),
}

impl std::fmt::Display for QemuVfioPlanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "invalid VFIO plan: {self:?}")
    }
}

impl std::error::Error for QemuVfioPlanError {}

/// Checks whole IOMMU groups against one host snapshot without changing the host.
///
/// Every member of each group must be listed, have the expected identity, and
/// already be bound to `vfio-pci`. Binding drivers is the consumer's task. Groups
/// that contain any PCI bridge, including a root port, are refused even when the
/// kernel could assign their other members.
///
/// The plan orders groups and functions by address, whatever the input order.
/// Inventory and guest identities are checked against the device assignments when
/// the arguments are built.
#[cfg(target_os = "linux")]
pub fn plan_vfio_groups(
    groups: &[QemuVfioGroupConfig],
    snapshot: &LinuxHostSnapshot,
) -> Result<QemuVfioPlan, QemuVfioPlanError> {
    if snapshot.pci_inventory != ProbeStatus::Present
        || snapshot.iommu_inventory != ProbeStatus::Present
    {
        return Err(QemuVfioPlanError::IncompleteInventory);
    }
    let mut seen = BTreeSet::new();
    let mut planned = Vec::new();
    for group in groups {
        let mut functions = Vec::new();
        for function in &group.functions {
            let address = parse_pci_address(&function.bdf)
                .ok_or_else(|| QemuVfioPlanError::InvalidAddress(function.bdf.clone()))?;
            if !seen.insert(address) {
                return Err(QemuVfioPlanError::DuplicateFunction(function.bdf.clone()));
            }
            functions.push((address, function.clone()));
        }
        functions.sort_by_key(|(address, _)| *address);
        let Some(&(first_address, _)) = functions.first() else {
            return Err(QemuVfioPlanError::EmptyGroup(group.device_id.clone()));
        };
        let group = QemuVfioGroupConfig {
            functions: functions
                .into_iter()
                .map(|(_, function)| function)
                .collect(),
            ..group.clone()
        };
        check_group(&group.functions, snapshot)?;
        planned.push((first_address, group));
    }
    planned.sort_by_key(|(address, _)| *address);
    Ok(QemuVfioPlan {
        groups: planned.into_iter().map(|(_, group)| group).collect(),
    })
}

/// Plans IOMMU groups that must each contain a display controller, such as a GPU.
///
/// The rules of [`plan_vfio_groups`] apply. At least one function of every group must
/// also report the PCI display controller base class in the snapshot. That includes VGA
/// and 3D controllers. It does not show that the device has a video output, that a monitor
/// is connected, or that the guest has a working driver.
#[cfg(target_os = "linux")]
pub fn plan_vfio_display_groups(
    groups: &[QemuVfioGroupConfig],
    snapshot: &LinuxHostSnapshot,
) -> Result<QemuVfioPlan, QemuVfioPlanError> {
    let plan = plan_vfio_groups(groups, snapshot)?;
    let is_display = |function: &QemuVfioFunctionConfig| {
        snapshot.pci_devices.iter().any(|device| {
            device.bdf == function.bdf && device.class >> 16 == PCI_BASE_CLASS_DISPLAY
        })
    };
    if let Some(group) = groups
        .iter()
        .find(|group| !group.functions.iter().any(is_display))
    {
        return Err(QemuVfioPlanError::NoDisplayFunction(
            group.device_id.clone(),
        ));
    }
    Ok(plan)
}

#[cfg(target_os = "linux")]
fn check_group(
    functions: &[QemuVfioFunctionConfig],
    snapshot: &LinuxHostSnapshot,
) -> Result<(), QemuVfioPlanError> {
    let mut found = Vec::new();
    for QemuVfioFunctionConfig {
        bdf,
        vendor_id,
        device_id,
    } in functions
    {
        let device = snapshot
            .pci_devices
            .iter()
            .find(|device| device.bdf == *bdf)
            .ok_or_else(|| QemuVfioPlanError::UnknownFunction(bdf.clone()))?;
        if (device.vendor_id, device.device_id) != (*vendor_id, *device_id) {
            return Err(QemuVfioPlanError::IdentityMismatch {
                bdf: bdf.clone(),
                vendor_id: device.vendor_id,
                device_id: device.device_id,
            });
        }
        // Snapshots can be built by hand, so both views of membership are checked.
        let group = snapshot
            .iommu_groups
            .iter()
            .find(|group| {
                device.iommu_group.as_ref() == Some(&group.id) && group.devices.contains(bdf)
            })
            .ok_or_else(|| QemuVfioPlanError::MissingIommuGroup(bdf.clone()))?;
        found.push((device, group));
    }
    let Some(&(_, group)) = found.first() else {
        return Ok(());
    };
    if let Some((device, _)) = found.iter().find(|(_, other)| other.id != group.id) {
        return Err(QemuVfioPlanError::DifferentIommuGroup(device.bdf.clone()));
    }

    let linked = snapshot
        .pci_devices
        .iter()
        .filter(|device| device.iommu_group.as_ref() == Some(&group.id));
    // Checked before completeness, because listing the bridge would not help.
    if let Some(bridge) = linked
        .clone()
        .find(|device| device.class >> 16 == PCI_BASE_CLASS_BRIDGE)
    {
        return Err(QemuVfioPlanError::UnsupportedBridge(bridge.bdf.clone()));
    }
    if let Some(member) = group
        .devices
        .iter()
        .chain(linked.map(|device| &device.bdf))
        .find(|name| !functions.iter().any(|function| function.bdf == **name))
    {
        return Err(QemuVfioPlanError::IncompleteGroup {
            iommu_group: group.id.clone(),
            member: member.clone(),
        });
    }
    if let Some((device, _)) = found
        .iter()
        .find(|(device, _)| device.driver.as_deref() != Some("vfio-pci"))
    {
        return Err(QemuVfioPlanError::NotBoundToVfioPci {
            bdf: device.bdf.clone(),
            driver: device.driver.clone(),
        });
    }
    Ok(())
}
