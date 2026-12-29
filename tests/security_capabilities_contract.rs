// SPDX-License-Identifier: BSD-3-Clause

use fole::capabilities::{
    validate_isolation_profile, IsolationProfile, MemoryEncryption, SecurityCapabilities,
    SecurityCapabilityError, TpmBacking, TpmVersion,
};

#[test]
fn standard_profile_does_not_claim_memory_confidentiality() {
    assert_eq!(
        validate_isolation_profile(IsolationProfile::Standard, SecurityCapabilities::default()),
        Ok(())
    );
}

#[test]
fn confidential_profile_accepts_sev_snp_with_tpm_2() {
    let capabilities = SecurityCapabilities {
        memory_encryption: Some(MemoryEncryption::AmdSevSnp),
        tpm: Some(TpmVersion::V2_0),
        tpm_backing: Some(TpmBacking::Hardware),
    };

    assert_eq!(
        validate_isolation_profile(IsolationProfile::Confidential, capabilities),
        Ok(())
    );
}

#[test]
fn confidential_profile_accepts_tdx_with_tpm_2() {
    let capabilities = SecurityCapabilities {
        memory_encryption: Some(MemoryEncryption::IntelTdx),
        tpm: Some(TpmVersion::V2_0),
        tpm_backing: Some(TpmBacking::Hardware),
    };

    assert_eq!(
        validate_isolation_profile(IsolationProfile::Confidential, capabilities),
        Ok(())
    );
}

#[test]
fn confidential_profile_rejects_missing_memory_encryption() {
    let capabilities = SecurityCapabilities {
        memory_encryption: None,
        tpm: Some(TpmVersion::V2_0),
        tpm_backing: Some(TpmBacking::Hardware),
    };

    assert_eq!(
        validate_isolation_profile(IsolationProfile::Confidential, capabilities),
        Err(SecurityCapabilityError::MissingMemoryEncryption)
    );
}

#[test]
fn confidential_profile_rejects_missing_tpm() {
    let capabilities = SecurityCapabilities {
        memory_encryption: Some(MemoryEncryption::IntelTdx),
        tpm: None,
        tpm_backing: None,
    };

    assert_eq!(
        validate_isolation_profile(IsolationProfile::Confidential, capabilities),
        Err(SecurityCapabilityError::MissingTpm2)
    );
}

#[test]
fn confidential_profile_rejects_tpm_1_2() {
    let capabilities = SecurityCapabilities {
        memory_encryption: Some(MemoryEncryption::AmdSevSnp),
        tpm: Some(TpmVersion::V1_2),
        tpm_backing: Some(TpmBacking::Hardware),
    };

    assert_eq!(
        validate_isolation_profile(IsolationProfile::Confidential, capabilities),
        Err(SecurityCapabilityError::Tpm2Required)
    );
}

#[test]
fn confidential_profile_rejects_virtual_tpm_2() {
    let capabilities = SecurityCapabilities {
        memory_encryption: Some(MemoryEncryption::IntelTdx),
        tpm: Some(TpmVersion::V2_0),
        tpm_backing: Some(TpmBacking::Virtual),
    };

    assert_eq!(
        validate_isolation_profile(IsolationProfile::Confidential, capabilities),
        Err(SecurityCapabilityError::HardwareTpmRequired)
    );
}
