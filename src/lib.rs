// SPDX-License-Identifier: BSD-3-Clause

#[derive(Debug, PartialEq, Eq)]
pub struct VmConfig {
    pub vcpus: u32,
    pub memory_mib: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum VmConfigError {
    ZeroVcpus,
    ZeroMemory,
    Unimplemented,
}

/// Checks the minimum resource request for a VM without touching the host.
pub fn validate_vm(_config: &VmConfig) -> Result<(), VmConfigError> {
    Err(VmConfigError::Unimplemented)
}
