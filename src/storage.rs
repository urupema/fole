// SPDX-License-Identifier: BSD-3-Clause

//! Backend-neutral storage volume attachment contracts.

use std::collections::BTreeSet;

/// Role of a storage volume in the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageRole {
    /// Guest boot volume. A VM can have at most one configured boot volume.
    Boot,
    /// Guest data volume.
    Data,
}

/// Access rights granted to the guest for an attached volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageAccess {
    /// The guest may read but must not modify the volume.
    ReadOnly,
    /// The guest may read and write the volume.
    ReadWrite,
}

/// A consumer-owned storage volume attached at one stable guest device ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageAttachment {
    /// Stable volume identity from the consumer's storage system.
    pub volume_id: u64,
    /// Stable device identifier exposed to the guest.
    pub device_id: String,
    /// Whether the volume boots the guest or stores guest data.
    pub role: StorageRole,
    /// Guest-visible read/write policy.
    pub access: StorageAccess,
}

/// Storage attachments violate an identity or boot-volume constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageAttachmentError {
    /// The same volume is attached more than once to one VM.
    DuplicateVolume(u64),
    /// Two attachments expose the same guest device identifier.
    DuplicateDevice(String),
    /// More than one boot volume is configured for a VM.
    MultipleBootVolumes,
    /// A guest device identifier is empty or contains unsupported characters.
    InvalidDeviceId(String),
}

impl std::fmt::Display for StorageAttachmentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "invalid storage attachment: {self:?}")
    }
}

impl std::error::Error for StorageAttachmentError {}

/// Validates unique volume and guest-device identities and boot-volume count.
pub fn validate_storage_attachments(
    attachments: &[StorageAttachment],
) -> Result<(), StorageAttachmentError> {
    let mut volumes = BTreeSet::new();
    let mut devices = BTreeSet::new();
    let mut boot_volumes = 0;

    for attachment in attachments {
        if !volumes.insert(attachment.volume_id) {
            return Err(StorageAttachmentError::DuplicateVolume(
                attachment.volume_id,
            ));
        }
        if attachment.device_id.is_empty()
            || !attachment
                .device_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err(StorageAttachmentError::InvalidDeviceId(
                attachment.device_id.clone(),
            ));
        }
        if !devices.insert(attachment.device_id.as_str()) {
            return Err(StorageAttachmentError::DuplicateDevice(
                attachment.device_id.clone(),
            ));
        }
        if attachment.role == StorageRole::Boot {
            boot_volumes += 1;
            if boot_volumes > 1 {
                return Err(StorageAttachmentError::MultipleBootVolumes);
            }
        }
    }

    Ok(())
}
