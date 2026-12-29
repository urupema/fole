// SPDX-License-Identifier: BSD-3-Clause

//! Consumer-reported device inventory and exclusive assignment contracts.

use std::collections::{BTreeMap, BTreeSet};

/// Consumer-reported operational health for one assignable device resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceHealth {
    /// The consumer reports that assignment may be attempted.
    Ready,
    /// The device is temporarily unavailable.
    Unavailable,
    /// The device or its provider reports a fault.
    Faulted,
    /// The consumer cannot establish current health.
    Unknown,
}

/// One assignable resource discovered and named by the consuming application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceDescriptor {
    /// Stable inventory identity for this assignable resource.
    pub device_id: String,
    /// Last health state supplied by the consumer or device provider.
    pub health: DeviceHealth,
}

/// Exclusive assignment of one inventory resource to one guest device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceAssignment {
    /// Stable inventory identity supplied by the consumer.
    pub device_id: String,
    /// Stable guest-visible device identity.
    pub guest_device_id: String,
}

/// Device inventory or assignment violates an identity, readiness, or ownership rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceAssignmentError {
    /// An inventory device identity appears more than once.
    DuplicateDevice(String),
    /// An inventory or assignment identity is empty or cannot be serialized.
    InvalidDeviceId(String),
    /// The device is absent from the consumer-owned inventory.
    UnknownDevice(String),
    /// The consumer-reported health does not allow a new assignment.
    DeviceNotReady {
        /// Stable inventory identity for the device.
        device_id: String,
        /// Current consumer-reported status.
        health: DeviceHealth,
    },
    /// Another VM currently owns the device.
    AlreadyAssigned {
        /// Stable inventory identity for the device.
        device_id: String,
        /// Current VM owner.
        vm_id: u64,
    },
    /// A guest device identity is duplicated in one assignment request.
    DuplicateGuestDevice(String),
    /// A VM must release its current assignment set before replacing it.
    VmAlreadyHasDevices(u64),
    /// The VM has no assignment set to release.
    VmHasNoDevices(u64),
}

impl std::fmt::Display for DeviceAssignmentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "device assignment failed: {self:?}")
    }
}

impl std::error::Error for DeviceAssignmentError {}

/// Validates assignment identities and uniqueness without consulting a host inventory.
pub fn validate_device_assignments(
    assignments: &[DeviceAssignment],
) -> Result<(), DeviceAssignmentError> {
    let mut devices = BTreeSet::new();
    let mut guest_devices = BTreeSet::new();
    for assignment in assignments {
        validate_id(&assignment.device_id)?;
        validate_id(&assignment.guest_device_id)?;
        if !devices.insert(assignment.device_id.as_str()) {
            return Err(DeviceAssignmentError::DuplicateDevice(
                assignment.device_id.clone(),
            ));
        }
        if !guest_devices.insert(assignment.guest_device_id.as_str()) {
            return Err(DeviceAssignmentError::DuplicateGuestDevice(
                assignment.guest_device_id.clone(),
            ));
        }
    }
    Ok(())
}

/// Tracks consumer-reported inventory and exclusive ownership.
///
/// The ledger trusts health observations supplied by its consumer. It does not
/// discover hardware, configure IOMMU or host drivers, reset devices, implement
/// mediated sharing, or establish confidential processing. Provider-created
/// partitions can be modeled as distinct inventory IDs when the provider offers
/// and verifies those resources.
#[derive(Debug, Default)]
pub struct DeviceAssignmentLedger {
    inventory: BTreeMap<String, DeviceHealth>,
    owners: BTreeMap<String, u64>,
    assignments: BTreeMap<u64, Vec<DeviceAssignment>>,
}

impl DeviceAssignmentLedger {
    /// Creates a ledger from one consumer-supplied inventory snapshot.
    pub fn new(inventory: Vec<DeviceDescriptor>) -> Result<Self, DeviceAssignmentError> {
        let mut ledger = Self::default();
        for device in inventory {
            validate_id(&device.device_id)?;
            if ledger
                .inventory
                .insert(device.device_id.clone(), device.health)
                .is_some()
            {
                return Err(DeviceAssignmentError::DuplicateDevice(device.device_id));
            }
        }
        Ok(ledger)
    }

    /// Replaces the consumer-reported health value for a known inventory device.
    pub fn set_health(
        &mut self,
        device_id: &str,
        health: DeviceHealth,
    ) -> Result<(), DeviceAssignmentError> {
        validate_id(device_id)?;
        let current = self
            .inventory
            .get_mut(device_id)
            .ok_or_else(|| DeviceAssignmentError::UnknownDevice(device_id.to_owned()))?;
        *current = health;
        Ok(())
    }

    /// Returns the latest consumer-reported health value.
    pub fn health(&self, device_id: &str) -> Option<DeviceHealth> {
        self.inventory.get(device_id).copied()
    }

    /// Assigns all requested devices atomically if every resource is ready and free.
    pub fn assign(
        &mut self,
        vm_id: u64,
        requested: Vec<DeviceAssignment>,
    ) -> Result<(), DeviceAssignmentError> {
        if self.assignments.contains_key(&vm_id) {
            return Err(DeviceAssignmentError::VmAlreadyHasDevices(vm_id));
        }
        validate_device_assignments(&requested)?;
        for assignment in &requested {
            let health = self.inventory.get(&assignment.device_id).ok_or_else(|| {
                DeviceAssignmentError::UnknownDevice(assignment.device_id.clone())
            })?;
            if *health != DeviceHealth::Ready {
                return Err(DeviceAssignmentError::DeviceNotReady {
                    device_id: assignment.device_id.clone(),
                    health: *health,
                });
            }
            if let Some(vm_id) = self.owners.get(&assignment.device_id) {
                return Err(DeviceAssignmentError::AlreadyAssigned {
                    device_id: assignment.device_id.clone(),
                    vm_id: *vm_id,
                });
            }
        }

        if requested.is_empty() {
            return Ok(());
        }
        for assignment in &requested {
            self.owners.insert(assignment.device_id.clone(), vm_id);
        }
        self.assignments.insert(vm_id, requested);
        Ok(())
    }

    /// Releases every device currently owned by one VM.
    pub fn release(&mut self, vm_id: u64) -> Result<Vec<DeviceAssignment>, DeviceAssignmentError> {
        let assignments = self
            .assignments
            .remove(&vm_id)
            .ok_or(DeviceAssignmentError::VmHasNoDevices(vm_id))?;
        for assignment in &assignments {
            self.owners.remove(&assignment.device_id);
        }
        Ok(assignments)
    }

    /// Returns the current exclusive owner of a device, if assigned.
    pub fn owner(&self, device_id: &str) -> Option<u64> {
        self.owners.get(device_id).copied()
    }

    /// Returns one VM's device assignment set.
    pub fn assignments_for(&self, vm_id: u64) -> Option<&[DeviceAssignment]> {
        self.assignments.get(&vm_id).map(Vec::as_slice)
    }
}

fn validate_id(device_id: &str) -> Result<(), DeviceAssignmentError> {
    if device_id.is_empty()
        || !device_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err(DeviceAssignmentError::InvalidDeviceId(device_id.to_owned()));
    }
    Ok(())
}
