// SPDX-License-Identifier: BSD-3-Clause

use fole::{validate_vm, VmConfig, VmConfigError};

#[test]
fn accepts_a_vm_with_positive_cpu_and_memory_allocations() {
    let vm = VmConfig {
        vcpus: 2,
        memory_mib: 2048,
    };
    assert_eq!(validate_vm(&vm), Ok(()));
}

#[test]
fn rejects_zero_vcpus() {
    let vm = VmConfig {
        vcpus: 0,
        memory_mib: 2048,
    };
    assert_eq!(validate_vm(&vm), Err(VmConfigError::ZeroVcpus));
}

#[test]
fn rejects_zero_memory() {
    let vm = VmConfig {
        vcpus: 2,
        memory_mib: 0,
    };
    assert_eq!(validate_vm(&vm), Err(VmConfigError::ZeroMemory));
}

#[test]
fn reports_zero_vcpus_before_zero_memory() {
    let vm = VmConfig {
        vcpus: 0,
        memory_mib: 0,
    };
    assert_eq!(validate_vm(&vm), Err(VmConfigError::ZeroVcpus));
}
