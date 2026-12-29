// SPDX-License-Identifier: BSD-3-Clause

use fole::{
    reservation::{ReservationError, ResourceLedger},
    VmConfig, VmConfigError,
};

fn capacity(vcpus: u32, memory_mib: u64) -> VmConfig {
    VmConfig { vcpus, memory_mib }
}

#[test]
fn reserves_resources_and_reports_remaining_capacity() {
    let mut ledger = ResourceLedger::new(capacity(8, 8192));
    ledger.reserve(1, capacity(2, 2048)).unwrap();
    assert_eq!(ledger.available(), capacity(6, 6144));
}

#[test]
fn rejects_capacity_overcommit_without_changing_existing_reservations() {
    let mut ledger = ResourceLedger::new(capacity(4, 4096));
    ledger.reserve(1, capacity(3, 3072)).unwrap();
    assert_eq!(
        ledger.reserve(2, capacity(2, 1024)),
        Err(ReservationError::InsufficientVcpus {
            requested: 2,
            available: 1
        })
    );
    assert_eq!(ledger.available(), capacity(1, 1024));
}

#[test]
fn rejects_duplicate_vm_identity_without_double_reserving() {
    let mut ledger = ResourceLedger::new(capacity(8, 8192));
    ledger.reserve(1, capacity(2, 1024)).unwrap();
    assert_eq!(
        ledger.reserve(1, capacity(2, 1024)),
        Err(ReservationError::DuplicateVm { vm_id: 1 })
    );
    assert_eq!(ledger.available(), capacity(6, 7168));
}

#[test]
fn releasing_a_vm_restores_its_capacity() {
    let mut ledger = ResourceLedger::new(capacity(8, 8192));
    ledger.reserve(1, capacity(2, 2048)).unwrap();
    ledger.release(1).unwrap();
    assert_eq!(ledger.available(), capacity(8, 8192));
}

#[test]
fn releasing_an_unknown_vm_returns_an_error() {
    let mut ledger = ResourceLedger::new(capacity(8, 8192));
    assert_eq!(
        ledger.release(9),
        Err(ReservationError::UnknownVm { vm_id: 9 })
    );
}

#[test]
fn rejects_memory_overcommit_without_changing_existing_reservations() {
    let mut ledger = ResourceLedger::new(capacity(8, 4096));
    ledger.reserve(1, capacity(2, 3072)).unwrap();
    assert_eq!(
        ledger.reserve(2, capacity(1, 2048)),
        Err(ReservationError::InsufficientMemory {
            requested: 2048,
            available: 1024
        })
    );
    assert_eq!(ledger.available(), capacity(6, 1024));
}

#[test]
fn rejects_invalid_requests_without_changing_capacity() {
    let mut ledger = ResourceLedger::new(capacity(8, 8192));
    assert_eq!(
        ledger.reserve(1, capacity(0, 2048)),
        Err(ReservationError::InvalidConfig(VmConfigError::ZeroVcpus))
    );
    assert_eq!(ledger.available(), capacity(8, 8192));
}
