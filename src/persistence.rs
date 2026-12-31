// SPDX-License-Identifier: BSD-3-Clause

use crate::{
    capabilities::IsolationProfile,
    device::{validate_device_assignments, DeviceAssignment},
    device_policy::DeviceProfile,
    lifecycle::VmState,
    network::{validate_network_attachments, NetworkAttachment},
    storage::{validate_storage_attachments, StorageAttachment},
    validate_vm, VmConfig,
};

/// A persisted VM registration and its last durable lifecycle intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmSnapshot {
    /// Stable identity assigned by the consuming application.
    pub vm_id: u64,
    /// Resource request used when launching the VM.
    pub config: VmConfig,
    /// Isolation requirement selected when the VM was registered.
    pub profile: IsolationProfile,
    /// Last lifecycle state saved by the manager.
    pub state: VmState,
    /// Stable storage identities and guest attachment policy.
    pub storage_attachments: Vec<StorageAttachment>,
    /// Stable network identities and guest interface identifiers.
    pub network_attachments: Vec<NetworkAttachment>,
    /// Stable device identities assigned to guest-visible device IDs.
    pub device_assignments: Vec<DeviceAssignment>,
    /// Classes of host device the VM may use.
    pub device_profile: DeviceProfile,
}

/// Durable registrations owned by one manager instance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManagerSnapshot {
    /// VM registrations, serialized by identity in ascending order.
    pub vms: Vec<VmSnapshot>,
}

impl ManagerSnapshot {
    /// Checks configurations and identity uniqueness before loading or saving.
    pub fn validate(&self) -> Result<(), StoreError> {
        let mut ids = std::collections::BTreeSet::new();
        let mut managed_volumes = std::collections::BTreeSet::new();
        let mut managed_devices = std::collections::BTreeSet::new();
        for (index, vm) in self.vms.iter().enumerate() {
            if !ids.insert(vm.vm_id) {
                return Err(StoreError::InvalidFormat {
                    line: index + 2,
                    reason: format!("duplicate VM identity {}", vm.vm_id),
                });
            }
            validate_vm(&vm.config).map_err(|error| StoreError::InvalidFormat {
                line: index + 2,
                reason: format!("invalid VM configuration: {error}"),
            })?;
            validate_storage_attachments(&vm.storage_attachments).map_err(|error| {
                StoreError::InvalidFormat {
                    line: index + 2,
                    reason: error.to_string(),
                }
            })?;
            for attachment in &vm.storage_attachments {
                if !managed_volumes.insert(attachment.volume_id) {
                    return Err(StoreError::InvalidFormat {
                        line: index + 2,
                        reason: format!(
                            "volume {} is assigned to more than one VM",
                            attachment.volume_id
                        ),
                    });
                }
            }
            validate_network_attachments(&vm.network_attachments).map_err(|error| {
                StoreError::InvalidFormat {
                    line: index + 2,
                    reason: error.to_string(),
                }
            })?;
            validate_device_assignments(&vm.device_assignments).map_err(|error| {
                StoreError::InvalidFormat {
                    line: index + 2,
                    reason: error.to_string(),
                }
            })?;
            for assignment in &vm.device_assignments {
                if !managed_devices.insert(assignment.device_id.as_str()) {
                    return Err(StoreError::InvalidFormat {
                        line: index + 2,
                        reason: format!(
                            "device {} is assigned to more than one VM",
                            assignment.device_id
                        ),
                    });
                }
            }
        }
        Ok(())
    }
}

/// Persistence boundary for manager snapshots.
pub trait ManagerStore {
    /// Loads the last complete snapshot, or returns `None` when no state exists.
    fn load(&mut self) -> Result<Option<ManagerSnapshot>, StoreError>;
    /// Replaces the durable snapshot atomically when the implementation supports it.
    fn save(&mut self, snapshot: &ManagerSnapshot) -> Result<(), StoreError>;
}

/// Error returned while reading or writing manager state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// Filesystem or store I/O failed.
    Io(String),
    /// The data did not match the supported file format.
    InvalidFormat { line: usize, reason: String },
    /// The file uses a valid-looking but unsupported format version.
    UnsupportedVersion(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(message) => write!(formatter, "manager state I/O failed: {message}"),
            Self::InvalidFormat { line, reason } => {
                write!(formatter, "invalid manager state at line {line}: {reason}")
            }
            Self::UnsupportedVersion(version) => {
                write!(formatter, "unsupported manager state version {version}")
            }
        }
    }
}

impl std::error::Error for StoreError {}
