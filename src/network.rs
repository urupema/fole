// SPDX-License-Identifier: BSD-3-Clause

//! Backend-neutral network attachment identity contracts.

use std::collections::BTreeSet;

/// A consumer-owned network attached to one guest interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkAttachment {
    /// Stable network identity assigned by the consuming application.
    pub network_id: u64,
    /// Stable guest interface identifier.
    pub device_id: String,
}

/// Network attachments violate guest-interface identity or serialization rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkAttachmentError {
    /// Two attachments expose the same guest interface identifier.
    DuplicateDevice(String),
    /// A guest interface identifier is empty or contains unsupported characters.
    InvalidDeviceId(String),
}

impl std::fmt::Display for NetworkAttachmentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "invalid network attachment: {self:?}")
    }
}

impl std::error::Error for NetworkAttachmentError {}

/// Validates unique guest interface identifiers.
///
/// Multiple interfaces may attach to the same consumer-owned network identity.
pub fn validate_network_attachments(
    attachments: &[NetworkAttachment],
) -> Result<(), NetworkAttachmentError> {
    let mut devices = BTreeSet::new();
    for attachment in attachments {
        if attachment.device_id.is_empty()
            || !attachment
                .device_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err(NetworkAttachmentError::InvalidDeviceId(
                attachment.device_id.clone(),
            ));
        }
        if !devices.insert(attachment.device_id.as_str()) {
            return Err(NetworkAttachmentError::DuplicateDevice(
                attachment.device_id.clone(),
            ));
        }
    }
    Ok(())
}
