// SPDX-License-Identifier: BSD-3-Clause

//! Backend-neutral VM lifecycle, resource reservation, and backend coordination.
//!
//! The optional QEMU adapter is available on Unix platforms.

#![forbid(unsafe_code)]

pub mod authorization;
#[cfg(target_os = "linux")]
pub mod broker;
pub mod capabilities;
pub mod device;
pub mod device_policy;
pub mod file_store;
pub mod lifecycle;
pub mod manager;
pub mod network;
pub mod persistence;
#[cfg(unix)]
pub mod qemu;
pub mod reservation;
pub mod storage;

/// Resource request for a virtual machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmConfig {
    /// Number of virtual CPUs requested.
    pub vcpus: u32,
    /// Guest memory in mebibytes.
    pub memory_mib: u64,
}

/// A resource field is outside the supported request contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmConfigError {
    /// A VM requires at least one virtual CPU.
    ZeroVcpus,
    /// A VM requires a positive memory allocation.
    ZeroMemory,
}

impl std::fmt::Display for VmConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ZeroVcpus => formatter.write_str("VM configuration requires at least one vCPU"),
            Self::ZeroMemory => formatter.write_str("VM configuration requires positive memory"),
        }
    }
}

impl std::error::Error for VmConfigError {}

/// Validates a VM resource request independently of host availability.
pub fn validate_vm(config: &VmConfig) -> Result<(), VmConfigError> {
    if config.vcpus == 0 {
        return Err(VmConfigError::ZeroVcpus);
    }

    if config.memory_mib == 0 {
        return Err(VmConfigError::ZeroMemory);
    }

    Ok(())
}
