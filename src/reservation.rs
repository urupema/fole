// SPDX-License-Identifier: BSD-3-Clause

use std::collections::BTreeMap;

use crate::{validate_vm, VmConfig, VmConfigError};

/// Tracks in-process reservations against an explicitly supplied capacity.
///
/// The ledger does not discover physical host capacity. A caller must obtain
/// capacity from its backend and serialize access to this mutable ledger.
#[derive(Debug)]
pub struct ResourceLedger {
    capacity: VmConfig,
    reservations: BTreeMap<u64, VmConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReservationError {
    InvalidConfig(VmConfigError),
    DuplicateVm { vm_id: u64 },
    UnknownVm { vm_id: u64 },
    InsufficientVcpus { requested: u32, available: u32 },
    InsufficientMemory { requested: u64, available: u64 },
}

impl std::fmt::Display for ReservationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for ReservationError {}

impl ResourceLedger {
    /// Creates an empty ledger with the capacity supplied by the caller.
    pub fn new(capacity: VmConfig) -> Self {
        Self {
            capacity,
            reservations: BTreeMap::new(),
        }
    }

    /// Reserves resources for a VM if its identity and capacity are available.
    pub fn reserve(&mut self, vm_id: u64, request: VmConfig) -> Result<(), ReservationError> {
        if self.reservations.contains_key(&vm_id) {
            return Err(ReservationError::DuplicateVm { vm_id });
        }
        validate_vm(&request).map_err(ReservationError::InvalidConfig)?;

        let available = self.available();
        if request.vcpus > available.vcpus {
            return Err(ReservationError::InsufficientVcpus {
                requested: request.vcpus,
                available: available.vcpus,
            });
        }
        if request.memory_mib > available.memory_mib {
            return Err(ReservationError::InsufficientMemory {
                requested: request.memory_mib,
                available: available.memory_mib,
            });
        }

        self.reservations.insert(vm_id, request);
        Ok(())
    }

    /// Releases a VM reservation and restores its resources to the ledger.
    pub fn release(&mut self, vm_id: u64) -> Result<(), ReservationError> {
        self.reservations
            .remove(&vm_id)
            .map(|_| ())
            .ok_or(ReservationError::UnknownVm { vm_id })
    }

    /// Returns capacity not currently reserved.
    pub fn available(&self) -> VmConfig {
        self.reservations
            .values()
            .fold(self.capacity, |available, reservation| VmConfig {
                vcpus: available.vcpus - reservation.vcpus,
                memory_mib: available.memory_mib - reservation.memory_mib,
            })
    }
}
