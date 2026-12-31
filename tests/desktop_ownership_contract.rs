// SPDX-License-Identifier: BSD-3-Clause

//! Ownership of host desktop resources by one VM next to a headless VM.
//!
//! The owner desktop VM holds a VFIO display group and two inputs as inventory
//! devices. The headless VM, such as a Talos node, has no devices. The backend is
//! a fake: these tests prove bookkeeping and ordering, not a real grab, reset, or
//! driver change. `QemuBackend` currently refuses inputs as device assignments.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use fole::{
    capabilities::IsolationProfile,
    device::{
        DeviceAssignment, DeviceAssignmentError, DeviceAssignmentLedger, DeviceDescriptor,
        DeviceHealth,
    },
    device_policy::DeviceProfile,
    lifecycle::VmState,
    manager::{HypervisorError, HypervisorManager, VmBackend},
    network::NetworkAttachment,
    reservation::ResourceLedger,
    storage::StorageAttachment,
    VmConfig,
};

const DESKTOP: u64 = 1;
const HEADLESS: u64 = 2;
const DESKTOP_RESOURCES: [&str; 3] = ["vfio-display", "input-keyboard", "input-mouse"];
/// Not a desktop resource, and never owned by the desktop VM.
const SPARE: &str = "spare-accelerator";
const REQUEST: VmConfig = VmConfig {
    vcpus: 1,
    memory_mib: 512,
};
const CAPACITY: VmConfig = VmConfig {
    vcpus: 2,
    memory_mib: 1024,
};

type SharedLedger = Arc<Mutex<DeviceAssignmentLedger>>;
type Manager = HypervisorManager<Backend>;

#[derive(Default)]
struct Backend {
    active: BTreeSet<u64>,
    fail_start: bool,
    fail_stop: bool,
    fail_check: bool,
}

impl VmBackend for Backend {
    fn validate_devices(&self, _vm_id: u64, _devices: &[DeviceAssignment]) -> Result<(), String> {
        Ok(())
    }

    fn start(
        &mut self,
        vm_id: u64,
        _config: VmConfig,
        _profile: IsolationProfile,
        _storage: &[StorageAttachment],
        _networks: &[NetworkAttachment],
        _devices: &[DeviceAssignment],
    ) -> Result<(), String> {
        if self.fail_start {
            return Err("injected start failure".into());
        }
        self.active.insert(vm_id);
        Ok(())
    }

    fn stop(&mut self, vm_id: u64) -> Result<(), String> {
        if self.fail_stop {
            return Err("injected stop failure".into());
        }
        self.active.remove(&vm_id);
        Ok(())
    }

    fn stop_immediately(&mut self, vm_id: u64) -> Result<(), String> {
        self.stop(vm_id)
    }

    fn check_running(&mut self, vm_id: u64) -> Result<bool, String> {
        if self.fail_check {
            return Err("injected liveness failure".into());
        }
        Ok(self.active.contains(&vm_id))
    }
}

fn assignment(device_id: &str) -> DeviceAssignment {
    DeviceAssignment {
        device_id: device_id.into(),
        guest_device_id: format!("guest-{device_id}"),
    }
}

/// Every desktop resource and the spare are Ready, and none is owned.
fn free_ledger() -> SharedLedger {
    let inventory = DESKTOP_RESOURCES
        .into_iter()
        .chain([SPARE])
        .map(|device_id| DeviceDescriptor {
            device_id: device_id.into(),
            health: DeviceHealth::Ready,
        })
        .collect();
    Arc::new(Mutex::new(DeviceAssignmentLedger::new(inventory).unwrap()))
}

/// Both VMs are registered and stopped. Only the desktop has devices.
fn manager(ledger: &SharedLedger) -> Manager {
    let mut manager = HypervisorManager::new(Backend::default(), ResourceLedger::new(CAPACITY));
    manager.register(DESKTOP, REQUEST).unwrap();
    manager.register(HEADLESS, REQUEST).unwrap();
    manager
        .set_device_profile(DESKTOP, DeviceProfile::OwnerDesktop)
        .unwrap();
    manager
        .set_device_assignments(DESKTOP, DESKTOP_RESOURCES.map(assignment).into())
        .unwrap();
    manager.set_device_ledger(Arc::clone(ledger)).unwrap();
    manager
}

fn owners(ledger: &SharedLedger) -> [Option<u64>; 3] {
    let ledger = ledger.lock().unwrap();
    DESKTOP_RESOURCES.map(|device_id| ledger.owner(device_id))
}

/// Reusable contract: the headless VM can get no desktop resource, whether it asks
/// through the desktop's manager or through another manager on the same ledger.
fn assert_headless_cannot_claim(desktop_manager: &mut Manager, ledger: &SharedLedger) {
    for device_id in DESKTOP_RESOURCES {
        assert_eq!(
            desktop_manager.attach_device(HEADLESS, assignment(device_id)),
            Err(HypervisorError::DeviceAlreadyConfigured {
                device_id: device_id.into(),
                owner_vm_id: DESKTOP,
            })
        );

        // This manager has no desktop metadata, and the profile here permits the
        // devices, so only the ledger can refuse. Profiles have their own tests in
        // `device_policy_contract.rs`.
        let mut other = HypervisorManager::new(Backend::default(), ResourceLedger::new(CAPACITY));
        other.register(HEADLESS, REQUEST).unwrap();
        other
            .set_device_profile(HEADLESS, DeviceProfile::OwnerDesktop)
            .unwrap();
        other
            .set_device_assignments(HEADLESS, vec![assignment(SPARE), assignment(device_id)])
            .unwrap();
        other.set_device_ledger(Arc::clone(ledger)).unwrap();
        assert_eq!(
            other.reserve_devices(HEADLESS),
            Err(HypervisorError::DeviceAssignment(
                DeviceAssignmentError::AlreadyAssigned {
                    device_id: device_id.into(),
                    vm_id: DESKTOP,
                }
            ))
        );
        assert!(matches!(
            other.start(HEADLESS),
            Err(HypervisorError::DeviceAssignment(
                DeviceAssignmentError::NotOwnedByVm { .. }
            ))
        ));
        assert_eq!(other.resources().available(), CAPACITY);
        assert!(other.backend().active.is_empty());
        // The refused request did not keep the free device either.
        assert_eq!(ledger.lock().unwrap().owner(SPARE), None);
    }
    assert_eq!(owners(ledger), [Some(DESKTOP); 3]);
}

#[test]
fn headless_vm_cannot_claim_reserved_desktop_resources() {
    let ledger = free_ledger();
    let mut manager = manager(&ledger);

    manager.reserve_devices(DESKTOP).unwrap();
    assert_headless_cannot_claim(&mut manager, &ledger);

    manager.start(DESKTOP).unwrap();
    assert_headless_cannot_claim(&mut manager, &ledger);

    // A stop alone keeps the reservation.
    manager.stop(DESKTOP).unwrap();
    assert_headless_cannot_claim(&mut manager, &ledger);
}

#[test]
fn desktop_resources_are_released_and_reserved_again_while_the_headless_vm_runs() {
    let ledger = free_ledger();
    let mut manager = manager(&ledger);
    manager.start(HEADLESS).unwrap();
    manager.reserve_devices(DESKTOP).unwrap();
    manager.start(DESKTOP).unwrap();
    manager.stop(DESKTOP).unwrap();

    manager.release_devices(DESKTOP).unwrap();

    assert_eq!(owners(&ledger), [None; 3]);
    assert_eq!(manager.state(HEADLESS), Some(VmState::Running));
    assert!(manager.backend().active.contains(&HEADLESS));
    assert_eq!(manager.resources().available(), REQUEST);
    // Without a reservation the desktop cannot start either.
    assert!(matches!(
        manager.start(DESKTOP),
        Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::NotOwnedByVm {
                owner_vm_id: None,
                ..
            }
        ))
    ));

    manager.reserve_devices(DESKTOP).unwrap();
    manager.start(DESKTOP).unwrap();
    assert_eq!(owners(&ledger), [Some(DESKTOP); 3]);
}

#[test]
fn released_desktop_resources_stay_configured_for_the_desktop() {
    let ledger = free_ledger();
    let mut manager = manager(&ledger);
    manager.reserve_devices(DESKTOP).unwrap();
    assert_eq!(owners(&ledger), [Some(DESKTOP); 3]);
    manager.release_devices(DESKTOP).unwrap();

    assert_eq!(owners(&ledger), [None; 3]);
    for device_id in DESKTOP_RESOURCES {
        assert_eq!(
            manager.attach_device(HEADLESS, assignment(device_id)),
            Err(HypervisorError::DeviceAlreadyConfigured {
                device_id: device_id.into(),
                owner_vm_id: DESKTOP,
            })
        );
    }
}

#[test]
fn reservation_cannot_change_while_the_desktop_is_not_stopped() {
    let ledger = free_ledger();
    let mut manager = manager(&ledger);
    manager.reserve_devices(DESKTOP).unwrap();
    manager.start(DESKTOP).unwrap();
    let busy = |state| {
        Err(HypervisorError::DeviceBusy {
            vm_id: DESKTOP,
            state,
        })
    };

    assert_eq!(manager.reserve_devices(DESKTOP), busy(VmState::Running));
    assert_eq!(manager.release_devices(DESKTOP), busy(VmState::Running));
    assert_headless_cannot_claim(&mut manager, &ledger);

    manager.backend_mut().fail_stop = true;
    manager.stop(DESKTOP).unwrap_err();
    assert_eq!(manager.release_devices(DESKTOP), busy(VmState::Stopping));
    assert_headless_cannot_claim(&mut manager, &ledger);

    manager.backend_mut().fail_stop = false;
    manager.stop(DESKTOP).unwrap();
    manager.release_devices(DESKTOP).unwrap();
    assert_eq!(owners(&ledger), [None; 3]);
}

#[test]
fn failed_desktop_start_keeps_the_reservation_until_the_failure_is_reset() {
    let ledger = free_ledger();
    let mut manager = manager(&ledger);
    manager.reserve_devices(DESKTOP).unwrap();
    manager.backend_mut().fail_start = true;
    manager.start(DESKTOP).unwrap_err();

    assert_eq!(
        manager.release_devices(DESKTOP),
        Err(HypervisorError::DeviceBusy {
            vm_id: DESKTOP,
            state: VmState::Failed,
        })
    );
    assert_eq!(manager.resources().available(), CAPACITY);
    assert_headless_cannot_claim(&mut manager, &ledger);

    manager.reset_failed(DESKTOP).unwrap();
    manager.release_devices(DESKTOP).unwrap();
    assert_eq!(owners(&ledger), [None; 3]);
}

/// A refused start records `Stopped` even if a process already uses the identity.
#[test]
fn release_of_a_stopped_desktop_needs_a_confirmed_exit() {
    let ledger = free_ledger();
    let mut manager = manager(&ledger);
    manager.reserve_devices(DESKTOP).unwrap();

    manager.backend_mut().active.insert(DESKTOP);
    assert_eq!(
        manager.release_devices(DESKTOP),
        Err(HypervisorError::StillRunning { vm_id: DESKTOP })
    );
    assert!(manager.backend().active.contains(&DESKTOP));
    assert_headless_cannot_claim(&mut manager, &ledger);

    manager.backend_mut().active.clear();
    manager.backend_mut().fail_check = true;
    assert_eq!(
        manager.release_devices(DESKTOP),
        Err(HypervisorError::Backend("injected liveness failure".into()))
    );
    assert_headless_cannot_claim(&mut manager, &ledger);
}

#[test]
fn refused_reservation_keeps_no_desktop_resource() {
    for unavailable in DESKTOP_RESOURCES {
        let ledger = free_ledger();
        let mut manager = manager(&ledger);
        ledger
            .lock()
            .unwrap()
            .set_health(unavailable, DeviceHealth::Unavailable)
            .unwrap();

        assert_eq!(
            manager.reserve_devices(DESKTOP),
            Err(HypervisorError::DeviceAssignment(
                DeviceAssignmentError::DeviceNotReady {
                    device_id: unavailable.into(),
                    health: DeviceHealth::Unavailable,
                }
            ))
        );
        assert_eq!(owners(&ledger), [None; 3], "{unavailable}");
    }
}

#[test]
fn release_does_not_lift_a_host_demand() {
    let ledger = free_ledger();
    let mut manager = manager(&ledger);
    manager.reserve_devices(DESKTOP).unwrap();
    ledger
        .lock()
        .unwrap()
        .demand_for_host("vfio-display", Duration::ZERO, Instant::now())
        .unwrap();

    manager.release_devices(DESKTOP).unwrap();

    assert!(!ledger.lock().unwrap().is_host_ready("vfio-display"));
    assert_eq!(
        manager.reserve_devices(DESKTOP),
        Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::ReservedForHost("vfio-display".into())
        ))
    );
    assert_eq!(owners(&ledger), [None; 3]);
}

#[test]
fn reservation_changes_need_a_registered_vm_and_a_usable_ledger() {
    let ledger = free_ledger();
    let mut with_ledger = manager(&ledger);
    let unknown = Err(HypervisorError::UnknownVm { vm_id: 99 });
    assert_eq!(with_ledger.reserve_devices(99), unknown);
    assert_eq!(with_ledger.release_devices(99), unknown);

    let mut without_ledger =
        HypervisorManager::new(Backend::default(), ResourceLedger::new(CAPACITY));
    without_ledger.register(DESKTOP, REQUEST).unwrap();
    let missing = Err(HypervisorError::DeviceLedgerNotConfigured);
    assert_eq!(without_ledger.reserve_devices(DESKTOP), missing);
    assert_eq!(without_ledger.release_devices(DESKTOP), missing);

    let poisoner = Arc::clone(&ledger);
    std::thread::spawn(move || {
        let _guard = poisoner.lock().unwrap();
        panic!("poison the device ledger");
    })
    .join()
    .unwrap_err();
    let poisoned = Err(HypervisorError::DeviceLedgerPoisoned);
    assert_eq!(with_ledger.reserve_devices(DESKTOP), poisoned);
    assert_eq!(with_ledger.release_devices(DESKTOP), poisoned);
}
