// SPDX-License-Identifier: BSD-3-Clause

//! Security capability contracts for consumers and backend adapters.
//!
//! These types validate a capability report supplied by a backend. They do not
//! discover hardware, validate attestation, or prove that a backend's report is
//! trustworthy.

/// Requested VM isolation level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationProfile {
    /// Ordinary virtualization without a claim of confidentiality from a
    /// privileged host or hypervisor.
    Standard,
    /// Requires supported hardware memory encryption and TPM 2.0.
    Confidential,
}

/// Hardware-backed virtual-machine memory encryption technology.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryEncryption {
    /// AMD Secure Encrypted Virtualization with Secure Nested Paging.
    AmdSevSnp,
    /// Intel Trust Domain Extensions.
    IntelTdx,
}

/// TPM version available to the backend or host security service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TpmVersion {
    /// Trusted Platform Module 1.2.
    V1_2,
    /// Trusted Platform Module 2.0.
    V2_0,
}

/// Trust boundary that provides the TPM implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TpmBacking {
    /// A physical TPM provided by the host platform.
    Hardware,
    /// A TPM device emulated or virtualized by the host software stack.
    Virtual,
    /// Available observations do not prove whether the TPM is physical or virtual.
    Unverified,
}

/// Security capabilities reported by a backend or platform adapter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SecurityCapabilities {
    /// Hardware memory-encryption technology available to this VM.
    pub memory_encryption: Option<MemoryEncryption>,
    /// TPM version available for measured boot or key-sealing operations.
    pub tpm: Option<TpmVersion>,
    /// Whether the reported TPM is hardware-backed or virtualized.
    pub tpm_backing: Option<TpmBacking>,
}

/// A required capability is missing or has an unsupported version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityCapabilityError {
    /// Confidential isolation requires hardware-backed memory encryption.
    MissingMemoryEncryption,
    /// Confidential isolation requires a TPM.
    MissingTpm2,
    /// TPM 1.2 cannot satisfy the TPM 2.0 requirement.
    Tpm2Required,
    /// A virtual or unverified TPM cannot satisfy the hardware TPM requirement.
    HardwareTpmRequired,
}

impl std::fmt::Display for SecurityCapabilityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingMemoryEncryption => {
                formatter.write_str("confidential isolation requires hardware memory encryption")
            }
            Self::MissingTpm2 => formatter.write_str("confidential isolation requires TPM 2.0"),
            Self::Tpm2Required => formatter.write_str("confidential isolation requires TPM 2.0"),
            Self::HardwareTpmRequired => {
                formatter.write_str("confidential isolation requires a hardware-backed TPM")
            }
        }
    }
}

impl std::error::Error for SecurityCapabilityError {}

/// Checks whether a reported capability set meets the requested isolation profile.
///
/// Standard virtualization makes no memory-confidentiality assertion.
/// Confidential virtualization requires either AMD SEV-SNP or Intel TDX and
/// TPM 2.0. This check does not probe hardware or validate attestation evidence.
pub fn validate_isolation_profile(
    profile: IsolationProfile,
    capabilities: SecurityCapabilities,
) -> Result<(), SecurityCapabilityError> {
    if profile == IsolationProfile::Standard {
        return Ok(());
    }

    if capabilities.memory_encryption.is_none() {
        return Err(SecurityCapabilityError::MissingMemoryEncryption);
    }

    match capabilities.tpm {
        Some(TpmVersion::V2_0) => match capabilities.tpm_backing {
            Some(TpmBacking::Hardware) => Ok(()),
            Some(TpmBacking::Virtual | TpmBacking::Unverified) | None => {
                Err(SecurityCapabilityError::HardwareTpmRequired)
            }
        },
        Some(TpmVersion::V1_2) => Err(SecurityCapabilityError::Tpm2Required),
        None => Err(SecurityCapabilityError::MissingTpm2),
    }
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::parse_pci_address;
#[cfg(target_os = "linux")]
pub use linux::{
    IommuGroupInfo, KernelFeatureState, LinuxHostProbe, LinuxHostSnapshot, PciDeviceInfo,
    ProbeStatus, TpmDeviceInfo,
};
