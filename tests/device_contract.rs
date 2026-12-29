// SPDX-License-Identifier: BSD-3-Clause

use fole::device::{
    DeviceAssignment, DeviceAssignmentError, DeviceAssignmentLedger, DeviceDescriptor, DeviceHealth,
};

fn device(device_id: &str, health: DeviceHealth) -> DeviceDescriptor {
    DeviceDescriptor {
        device_id: device_id.into(),
        health,
    }
}

fn assignment(device_id: &str, guest_device_id: &str) -> DeviceAssignment {
    DeviceAssignment {
        device_id: device_id.into(),
        guest_device_id: guest_device_id.into(),
    }
}

#[test]
fn inventory_rejects_duplicate_and_invalid_stable_device_ids() {
    assert!(matches!(
        DeviceAssignmentLedger::new(vec![
            device("gpu0", DeviceHealth::Ready),
            device("gpu0", DeviceHealth::Ready),
        ]),
        Err(DeviceAssignmentError::DuplicateDevice(_))
    ));
    for device_id in ["", "gpu:0", "gpu 0"] {
        assert!(matches!(
            DeviceAssignmentLedger::new(vec![device(device_id, DeviceHealth::Ready)]),
            Err(DeviceAssignmentError::InvalidDeviceId(invalid)) if invalid == device_id
        ));
    }
}

#[test]
fn assignment_is_exclusive_and_release_returns_device_to_inventory() {
    let mut ledger =
        DeviceAssignmentLedger::new(vec![device("gpu0", DeviceHealth::Ready)]).unwrap();
    ledger
        .assign(10, vec![assignment("gpu0", "display0")])
        .unwrap();

    assert_eq!(ledger.owner("gpu0"), Some(10));
    assert_eq!(
        ledger.assign(11, vec![assignment("gpu0", "display1")]),
        Err(DeviceAssignmentError::AlreadyAssigned {
            device_id: "gpu0".into(),
            vm_id: 10,
        })
    );

    assert_eq!(
        ledger.release(10).unwrap(),
        vec![assignment("gpu0", "display0")]
    );
    assert_eq!(ledger.owner("gpu0"), None);
    ledger
        .assign(11, vec![assignment("gpu0", "display1")])
        .unwrap();
}

#[test]
fn assignment_rejects_unavailable_or_unknown_devices() {
    let mut ledger = DeviceAssignmentLedger::new(vec![
        device("gpu0", DeviceHealth::Unavailable),
        device("gpu1", DeviceHealth::Faulted),
        device("gpu2", DeviceHealth::Unknown),
    ])
    .unwrap();

    for id in ["gpu0", "gpu1", "gpu2"] {
        assert!(matches!(
            ledger.assign(10, vec![assignment(id, "display0")]),
            Err(DeviceAssignmentError::DeviceNotReady { .. })
        ));
    }
    assert_eq!(
        ledger.assign(10, vec![assignment("gpu3", "display0")]),
        Err(DeviceAssignmentError::UnknownDevice("gpu3".into()))
    );
}

#[test]
fn invalid_multi_device_assignment_does_not_partially_reserve_devices() {
    let mut ledger = DeviceAssignmentLedger::new(vec![
        device("gpu0", DeviceHealth::Ready),
        device("gpu1", DeviceHealth::Ready),
    ])
    .unwrap();
    ledger
        .assign(10, vec![assignment("gpu0", "display0")])
        .unwrap();

    assert!(matches!(
        ledger.assign(
            11,
            vec![
                assignment("gpu1", "display1"),
                assignment("gpu0", "display2")
            ]
        ),
        Err(DeviceAssignmentError::AlreadyAssigned { .. })
    ));
    assert_eq!(ledger.owner("gpu1"), None);
}

#[test]
fn guest_device_ids_are_unique_per_assignment_and_vm_has_one_assignment_set() {
    let mut ledger = DeviceAssignmentLedger::new(vec![
        device("gpu0", DeviceHealth::Ready),
        device("gpu1", DeviceHealth::Ready),
    ])
    .unwrap();
    assert_eq!(
        ledger.assign(
            10,
            vec![
                assignment("gpu0", "display0"),
                assignment("gpu1", "display0")
            ]
        ),
        Err(DeviceAssignmentError::DuplicateGuestDevice(
            "display0".into()
        ))
    );
    ledger
        .assign(10, vec![assignment("gpu0", "display0")])
        .unwrap();
    assert_eq!(
        ledger.assign(10, vec![assignment("gpu1", "display1")]),
        Err(DeviceAssignmentError::VmAlreadyHasDevices(10))
    );
}

#[test]
fn health_changes_do_not_silently_release_owned_devices() {
    let mut ledger =
        DeviceAssignmentLedger::new(vec![device("gpu0", DeviceHealth::Ready)]).unwrap();
    ledger
        .assign(10, vec![assignment("gpu0", "display0")])
        .unwrap();
    ledger.set_health("gpu0", DeviceHealth::Faulted).unwrap();

    assert_eq!(ledger.owner("gpu0"), Some(10));
    assert_eq!(ledger.health("gpu0"), Some(DeviceHealth::Faulted));
    assert_eq!(
        ledger.release(10).unwrap(),
        vec![assignment("gpu0", "display0")]
    );
}
