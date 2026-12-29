// SPDX-License-Identifier: BSD-3-Clause

use fole::storage::{validate_storage_attachments, StorageAccess, StorageAttachment, StorageRole};

fn attachment(volume_id: u64, device_id: &str, role: StorageRole) -> StorageAttachment {
    StorageAttachment {
        volume_id,
        device_id: device_id.into(),
        role,
        access: StorageAccess::ReadWrite,
    }
}

#[test]
fn accepts_one_boot_volume_and_read_only_data_volumes() {
    let mut read_only_data = attachment(8, "data0", StorageRole::Data);
    read_only_data.access = StorageAccess::ReadOnly;

    assert_eq!(
        validate_storage_attachments(&[attachment(7, "boot0", StorageRole::Boot), read_only_data,]),
        Ok(())
    );
}

#[test]
fn rejects_duplicate_volume_identity() {
    assert_eq!(
        validate_storage_attachments(&[
            attachment(7, "boot0", StorageRole::Boot),
            attachment(7, "data0", StorageRole::Data),
        ]),
        Err(fole::storage::StorageAttachmentError::DuplicateVolume(7))
    );
}

#[test]
fn rejects_duplicate_guest_device_identity() {
    assert_eq!(
        validate_storage_attachments(&[
            attachment(7, "disk0", StorageRole::Boot),
            attachment(8, "disk0", StorageRole::Data),
        ]),
        Err(fole::storage::StorageAttachmentError::DuplicateDevice(
            "disk0".into()
        ))
    );
}

#[test]
fn rejects_multiple_boot_volumes() {
    assert_eq!(
        validate_storage_attachments(&[
            attachment(7, "boot0", StorageRole::Boot),
            attachment(8, "boot1", StorageRole::Boot),
        ]),
        Err(fole::storage::StorageAttachmentError::MultipleBootVolumes)
    );
}

#[test]
fn rejects_device_identifiers_that_cannot_be_safely_serialized() {
    assert_eq!(
        validate_storage_attachments(&[attachment(7, "disk;0", StorageRole::Boot)]),
        Err(fole::storage::StorageAttachmentError::InvalidDeviceId(
            "disk;0".into()
        ))
    );
}
