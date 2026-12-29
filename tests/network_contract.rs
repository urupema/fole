// SPDX-License-Identifier: BSD-3-Clause

use fole::network::{validate_network_attachments, NetworkAttachment, NetworkAttachmentError};

fn attachment(network_id: u64, device_id: &str) -> NetworkAttachment {
    NetworkAttachment {
        network_id,
        device_id: device_id.into(),
    }
}

#[test]
fn allows_multiple_guest_interfaces_on_the_same_consumer_network() {
    assert!(validate_network_attachments(&[attachment(7, "net0"), attachment(7, "net1"),]).is_ok());
}

#[test]
fn rejects_duplicate_guest_device_identity() {
    assert_eq!(
        validate_network_attachments(&[attachment(7, "net0"), attachment(8, "net0")]),
        Err(NetworkAttachmentError::DuplicateDevice("net0".into()))
    );
}

#[test]
fn rejects_empty_or_unsafe_guest_device_identifiers() {
    for device_id in ["", "net:0", "net 0"] {
        assert_eq!(
            validate_network_attachments(&[attachment(7, device_id)]),
            Err(NetworkAttachmentError::InvalidDeviceId(device_id.into()))
        );
    }
}
