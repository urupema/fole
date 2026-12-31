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
    authorization::{AuthorizationDecision, CredentialInvalidator, RuntimeAuthorizationController},
    capabilities::IsolationProfile,
    device::{
        DeviceAssignment, DeviceAssignmentError, DeviceAssignmentLedger, DeviceDescriptor,
        DeviceHealth, HostDemand, HostDemandId, PreemptionAction,
    },
    device_policy::DeviceProfile,
    lifecycle::VmState,
    manager::{HypervisorError, HypervisorManager, VmBackend},
    network::NetworkAttachment,
    persistence::{ManagerSnapshot, ManagerStore, StoreError, VmSnapshot},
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
    /// Ledger whose owners `stop_immediately` records before it stops anything.
    stop_probe: Option<SharedLedger>,
    owners_during_stop: Option<[Option<u64>; 3]>,
    /// Ledger whose spare owner the first `check_running` records.
    check_probe: Option<SharedLedger>,
    spare_owner_during_first_check: Option<Option<u64>>,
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
        self.owners_during_stop = self.stop_probe.as_ref().map(owners);
        self.stop(vm_id)
    }

    fn check_running(&mut self, vm_id: u64) -> Result<bool, String> {
        if let Some(ledger) = self.check_probe.take() {
            self.spare_owner_during_first_check = Some(ledger.lock().unwrap().owner(SPARE));
        }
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

/// Demands every desktop resource without a checkpoint period.
fn demand_desktop(ledger: &SharedLedger) -> [HostDemand; 3] {
    let mut ledger = ledger.lock().unwrap();
    DESKTOP_RESOURCES.map(|device_id| {
        ledger
            .demand_for_host(device_id, Duration::ZERO, Instant::now())
            .unwrap()
    })
}

fn confirm(ledger: &SharedLedger, device_id: &str, demand: HostDemand) {
    ledger
        .lock()
        .unwrap()
        .confirm_quiesced(device_id, demand.vm_id, demand.id)
        .unwrap();
}

fn ids(demands: [HostDemand; 3]) -> [HostDemandId; 3] {
    demands.map(|demand| demand.id)
}

fn host_ready(ledger: &SharedLedger) -> [bool; 3] {
    let ledger = ledger.lock().unwrap();
    DESKTOP_RESOURCES.map(|device_id| ledger.is_host_ready(device_id))
}

fn reserved_for_host(device_id: &str) -> Result<(), HypervisorError> {
    Err(HypervisorError::DeviceAssignment(
        DeviceAssignmentError::ReservedForHost(device_id.into()),
    ))
}

/// The desktop is stopped and released, and the host uses every desktop resource.
fn preempted_desktop(ledger: &SharedLedger) -> (Manager, [HostDemand; 3]) {
    let mut manager = manager(ledger);
    manager.reserve_devices(DESKTOP).unwrap();
    let demands = demand_desktop(ledger);
    manager.release_devices(DESKTOP).unwrap();
    for (device_id, demand) in DESKTOP_RESOURCES.into_iter().zip(demands) {
        confirm(ledger, device_id, demand);
    }
    (manager, demands)
}

/// The previous holder belongs to another manager, so only the ledger connects them.
#[test]
fn owner_desktop_takes_over_devices_only_after_exit_release_and_confirmation() {
    const HOLDER: u64 = 3;
    let ledger = free_ledger();
    let mut desktop = manager(&ledger);
    let mut other = HypervisorManager::new(Backend::default(), ResourceLedger::new(CAPACITY));
    other.register(HOLDER, REQUEST).unwrap();
    other
        .set_device_profile(HOLDER, DeviceProfile::OwnerDesktop)
        .unwrap();
    other
        .set_device_assignments(HOLDER, DESKTOP_RESOURCES.map(assignment).into())
        .unwrap();
    other.set_device_ledger(Arc::clone(&ledger)).unwrap();
    other.reserve_devices(HOLDER).unwrap();
    other.start(HOLDER).unwrap();
    let demands = demand_desktop(&ledger);
    let still_owned = Err(HypervisorError::DeviceAssignment(
        DeviceAssignmentError::AlreadyAssigned {
            device_id: DESKTOP_RESOURCES[0].into(),
            vm_id: HOLDER,
        },
    ));

    assert_eq!(
        desktop.reserve_devices_from_host(DESKTOP, &ids(demands)),
        still_owned
    );
    for device_id in DESKTOP_RESOURCES {
        assert_eq!(
            other.enforce_host_demand(device_id, Instant::now()),
            Ok(PreemptionAction::AwaitQuiescence)
        );
    }
    assert!(other.backend().active.is_empty());
    assert_eq!(
        desktop.reserve_devices_from_host(DESKTOP, &ids(demands)),
        still_owned
    );
    other.release_devices(HOLDER).unwrap();
    // The holder exited, but no adapter has confirmed that a device is quiesced.
    assert_eq!(
        desktop.reserve_devices_from_host(DESKTOP, &ids(demands)),
        reserved_for_host(DESKTOP_RESOURCES[0])
    );
    for (device_id, demand) in DESKTOP_RESOURCES.into_iter().zip(demands) {
        confirm(&ledger, device_id, demand);
    }

    assert_eq!(
        desktop.reserve_devices_from_host(DESKTOP, &ids(demands)),
        Ok(())
    );

    assert_eq!(owners(&ledger), [Some(DESKTOP); 3]);
    assert_eq!(host_ready(&ledger), [false; 3]);
    // The takeover reserves only. The start stays a separate, fully checked step.
    assert_eq!(desktop.state(DESKTOP), Some(VmState::Stopped));
    assert!(matches!(
        other.start(HOLDER),
        Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::NotOwnedByVm { .. }
        ))
    ));
    desktop.start(DESKTOP).unwrap();
    assert!(desktop.backend().active.contains(&DESKTOP));
}

#[test]
fn takeover_waits_for_every_device_and_keeps_confirmed_host_use_meanwhile() {
    for unconfirmed in 0..DESKTOP_RESOURCES.len() {
        let ledger = free_ledger();
        let mut manager = manager(&ledger);
        manager.reserve_devices(DESKTOP).unwrap();
        let demands = demand_desktop(&ledger);
        manager.release_devices(DESKTOP).unwrap();
        let mut ready = [true; 3];
        ready[unconfirmed] = false;
        for index in (0..3).filter(|index| ready[*index]) {
            confirm(&ledger, DESKTOP_RESOURCES[index], demands[index]);
        }

        assert_eq!(
            manager.reserve_devices_from_host(DESKTOP, &ids(demands)),
            reserved_for_host(DESKTOP_RESOURCES[unconfirmed])
        );
        assert_eq!(owners(&ledger), [None; 3]);
        assert_eq!(host_ready(&ledger), ready);

        confirm(
            &ledger,
            DESKTOP_RESOURCES[unconfirmed],
            demands[unconfirmed],
        );
        assert_eq!(
            manager.reserve_devices_from_host(DESKTOP, &ids(demands)),
            Ok(())
        );
        assert_eq!(owners(&ledger), [Some(DESKTOP); 3]);
    }
}

#[test]
fn takeover_never_ends_host_use_that_the_caller_did_not_name() {
    let ledger = free_ledger();
    let (mut manager, demands) = preempted_desktop(&ledger);
    let [display, keyboard, _] = ids(demands);

    assert_eq!(
        manager.reserve_devices_from_host(DESKTOP, &[display, keyboard]),
        reserved_for_host("input-mouse")
    );
    assert_eq!(
        manager.reserve_devices(DESKTOP),
        reserved_for_host("vfio-display")
    );
    assert_eq!(owners(&ledger), [None; 3]);
    assert_eq!(host_ready(&ledger), [true; 3]);
}

#[test]
fn takeover_with_an_ended_demand_cannot_end_a_newer_one() {
    let ledger = free_ledger();
    let (mut manager, old) = preempted_desktop(&ledger);
    manager
        .reserve_devices_from_host(DESKTOP, &ids(old))
        .unwrap();
    let new = demand_desktop(&ledger);
    manager.release_devices(DESKTOP).unwrap();
    for (device_id, demand) in DESKTOP_RESOURCES.into_iter().zip(new) {
        confirm(&ledger, device_id, demand);
    }

    assert_eq!(
        manager.reserve_devices_from_host(DESKTOP, &ids(old)),
        reserved_for_host("vfio-display")
    );
    assert_eq!(host_ready(&ledger), [true; 3]);
    assert_eq!(
        manager.reserve_devices_from_host(DESKTOP, &ids(new)),
        Ok(())
    );
}

#[test]
fn takeover_ends_only_demands_on_the_devices_of_the_vm() {
    let ledger = free_ledger();
    let (mut manager, demands) = preempted_desktop(&ledger);
    manager.detach_device(DESKTOP, "input-mouse").unwrap();

    manager
        .reserve_devices_from_host(DESKTOP, &ids(demands))
        .unwrap();

    assert_eq!(owners(&ledger), [Some(DESKTOP), Some(DESKTOP), None]);
    assert_eq!(host_ready(&ledger), [false, false, true]);
}

#[test]
fn refused_takeover_keeps_the_host_use_of_every_device() {
    let ledger = free_ledger();
    let (mut manager, demands) = preempted_desktop(&ledger);
    // A reset that failed, for example.
    ledger
        .lock()
        .unwrap()
        .set_health("input-mouse", DeviceHealth::Unavailable)
        .unwrap();

    assert_eq!(
        manager.reserve_devices_from_host(DESKTOP, &ids(demands)),
        Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::DeviceNotReady {
                device_id: "input-mouse".into(),
                health: DeviceHealth::Unavailable,
            }
        ))
    );
    assert_eq!(owners(&ledger), [None; 3]);
    assert_eq!(host_ready(&ledger), [true; 3]);
}

/// An adapter may confirm before the guest exits, for example after an unplug.
#[test]
fn takeover_is_refused_while_the_desktop_is_not_stopped() {
    let ledger = free_ledger();
    let mut manager = manager(&ledger);
    manager.reserve_devices(DESKTOP).unwrap();
    manager.start(DESKTOP).unwrap();
    let demands = demand_desktop(&ledger);
    for (device_id, demand) in DESKTOP_RESOURCES.into_iter().zip(demands) {
        confirm(&ledger, device_id, demand);
    }

    assert_eq!(
        manager.reserve_devices_from_host(DESKTOP, &ids(demands)),
        Err(HypervisorError::DeviceBusy {
            vm_id: DESKTOP,
            state: VmState::Running,
        })
    );
    assert_eq!(host_ready(&ledger), [true; 3]);
}

/// State in which a crashed manager left the desktop.
struct CrashedStore(VmState);

impl ManagerStore for CrashedStore {
    fn load(&mut self) -> Result<Option<ManagerSnapshot>, StoreError> {
        Ok(Some(ManagerSnapshot {
            vms: vec![VmSnapshot {
                vm_id: DESKTOP,
                config: REQUEST,
                profile: IsolationProfile::Standard,
                state: self.0,
                storage_attachments: Vec::new(),
                network_attachments: Vec::new(),
                device_assignments: DESKTOP_RESOURCES.map(assignment).into(),
                device_profile: DeviceProfile::OwnerDesktop,
            }],
        }))
    }

    fn save(&mut self, _snapshot: &ManagerSnapshot) -> Result<(), StoreError> {
        Ok(())
    }
}

struct AlwaysValid;

impl RuntimeAuthorizationController for AlwaysValid {
    fn decision(&mut self, _vm_id: u64) -> Result<AuthorizationDecision, String> {
        Ok(AuthorizationDecision::Valid)
    }
}

impl CredentialInvalidator for AlwaysValid {
    fn invalidate(&mut self, _vm_id: u64) -> Result<(), String> {
        Ok(())
    }
}

/// Recovers a running desktop whose process is alive and cannot be stopped.
#[test]
fn failed_recovery_liveness_check_keeps_rebuilt_desktop_devices_reserved() {
    let ledger = free_ledger();
    let backend = Backend {
        fail_check: true,
        ..Backend::default()
    };
    let result = HypervisorManager::with_store_and_device_ledger(
        backend,
        ResourceLedger::new(CAPACITY),
        Box::new(CrashedStore(VmState::Running)),
        Arc::clone(&ledger),
    );
    assert!(
        matches!(result, Err(HypervisorError::Backend(ref message)) if message == "injected liveness failure")
    );

    let mut claimant = HypervisorManager::new(Backend::default(), ResourceLedger::new(CAPACITY));
    claimant.register(HEADLESS, REQUEST).unwrap();
    claimant
        .set_device_profile(HEADLESS, DeviceProfile::OwnerDesktop)
        .unwrap();
    claimant
        .set_device_assignments(HEADLESS, DESKTOP_RESOURCES.map(assignment).into())
        .unwrap();
    claimant.set_device_ledger(Arc::clone(&ledger)).unwrap();
    assert_eq!(
        claimant.reserve_devices(HEADLESS),
        Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::AlreadyAssigned {
                device_id: DESKTOP_RESOURCES[0].into(),
                vm_id: DESKTOP,
            }
        ))
    );
    assert_eq!(owners(&ledger), [Some(DESKTOP); 3]);
}

/// Two VMs that a crashed manager left behind, each with its own devices.
struct TwoVmStore {
    first: VmState,
    second: VmState,
    fail_save: bool,
}

impl ManagerStore for TwoVmStore {
    fn load(&mut self) -> Result<Option<ManagerSnapshot>, StoreError> {
        let mut snapshot = CrashedStore(self.first).load()?.unwrap();
        let mut second = snapshot.vms[0].clone();
        second.vm_id = HEADLESS;
        second.state = self.second;
        second.device_assignments = vec![assignment(SPARE)];
        snapshot.vms.push(second);
        Ok(Some(snapshot))
    }

    fn save(&mut self, _snapshot: &ManagerSnapshot) -> Result<(), StoreError> {
        if self.fail_save {
            return Err(StoreError::Io("injected save failure".into()));
        }
        Ok(())
    }
}

/// Recovery ends at the first VM, so it never learns whether the second one runs.
#[test]
fn failed_recovery_liveness_check_reserves_devices_of_later_possibly_live_vms() {
    const CLAIMANT: u64 = 3;
    for first in [VmState::Starting, VmState::Running, VmState::Stopping] {
        for (second, prior_owner, expected_owner) in [
            (VmState::Starting, None, Some(HEADLESS)),
            (VmState::Running, None, Some(HEADLESS)),
            (VmState::Stopping, None, Some(HEADLESS)),
            (VmState::Failed, None, Some(HEADLESS)),
            // A stopped VM is not possibly live, so its device stays free.
            (VmState::Stopped, None, None),
            // An owner that the ledger already names is never replaced.
            (VmState::Running, Some(CLAIMANT), Some(CLAIMANT)),
        ] {
            let case = format!("{first:?}, then {second:?} with owner {prior_owner:?}");
            let ledger = free_ledger();
            if let Some(vm_id) = prior_owner {
                ledger
                    .lock()
                    .unwrap()
                    .assign(vm_id, vec![assignment(SPARE)])
                    .unwrap();
            }

            let result = HypervisorManager::with_store_and_device_ledger(
                Backend {
                    fail_check: true,
                    ..Backend::default()
                },
                ResourceLedger::new(CAPACITY),
                Box::new(TwoVmStore {
                    first,
                    second,
                    fail_save: false,
                }),
                Arc::clone(&ledger),
            );

            assert_eq!(
                result.err(),
                Some(HypervisorError::Backend("injected liveness failure".into())),
                "{case}"
            );
            assert_eq!(owners(&ledger), [Some(DESKTOP); 3], "{case}");
            assert_eq!(
                ledger.lock().unwrap().owner(SPARE),
                expected_owner,
                "{case}"
            );

            let claim = ledger
                .lock()
                .unwrap()
                .assign(CLAIMANT, vec![assignment(SPARE)]);
            if expected_owner == Some(HEADLESS) {
                assert_eq!(
                    claim,
                    Err(DeviceAssignmentError::AlreadyAssigned {
                        device_id: SPARE.into(),
                        vm_id: HEADLESS,
                    }),
                    "{case}"
                );
            }
        }
    }
}

/// Recovers both VMs of a [`TwoVmStore`] through either constructor.
fn recover_two(
    ledger: &SharedLedger,
    backend: Backend,
    capacity: VmConfig,
    store: TwoVmStore,
    with_authorization: bool,
) -> Result<Manager, HypervisorError> {
    let resources = ResourceLedger::new(capacity);
    if with_authorization {
        HypervisorManager::with_store_and_authorization(
            backend,
            resources,
            Box::new(store),
            Some(Arc::clone(ledger)),
            &mut AlwaysValid,
            &mut AlwaysValid,
        )
        .map(|recovery| recovery.manager)
        .map_err(|error| error.error)
    } else {
        HypervisorManager::with_store_and_device_ledger(
            backend,
            resources,
            Box::new(store),
            Arc::clone(ledger),
        )
    }
}

/// The ledger grants the desktop its devices, so recovery keeps it running.
fn desktop_ledger() -> SharedLedger {
    let ledger = free_ledger();
    ledger
        .lock()
        .unwrap()
        .assign(DESKTOP, DESKTOP_RESOURCES.map(assignment).into())
        .unwrap();
    ledger
}

/// Without capacity for the first VM, recovery fails before the second is recovered.
#[test]
fn failed_recovery_reservation_reserves_devices_of_later_possibly_live_vms() {
    const CLAIMANT: u64 = 3;
    for with_authorization in [false, true] {
        for (second, prior_owner, expected_owner) in [
            (VmState::Starting, None, Some(HEADLESS)),
            (VmState::Running, None, Some(HEADLESS)),
            (VmState::Stopping, None, Some(HEADLESS)),
            (VmState::Failed, None, Some(HEADLESS)),
            (VmState::Stopped, None, None),
            (VmState::Running, Some(CLAIMANT), Some(CLAIMANT)),
        ] {
            let case = format!(
                "{second:?} with owner {prior_owner:?}, authorization: {with_authorization}"
            );
            let ledger = desktop_ledger();
            if let Some(vm_id) = prior_owner {
                ledger
                    .lock()
                    .unwrap()
                    .assign(vm_id, vec![assignment(SPARE)])
                    .unwrap();
            }

            let result = recover_two(
                &ledger,
                Backend {
                    active: BTreeSet::from([DESKTOP, HEADLESS]),
                    ..Backend::default()
                },
                VmConfig {
                    vcpus: 0,
                    memory_mib: 0,
                },
                TwoVmStore {
                    first: VmState::Running,
                    second,
                    fail_save: false,
                },
                with_authorization,
            );

            assert!(
                matches!(result, Err(HypervisorError::Reservation(_))),
                "{case}"
            );
            assert_eq!(owners(&ledger), [Some(DESKTOP); 3], "{case}");
            assert_eq!(
                ledger.lock().unwrap().owner(SPARE),
                expected_owner,
                "{case}"
            );
        }
    }
}

/// The failed write leaves the record active, so its devices stay owned as well.
#[test]
fn failed_recovery_state_write_reserves_devices_of_every_recorded_active_vm() {
    for with_authorization in [false, true] {
        let ledger = free_ledger();

        let result = recover_two(
            &ledger,
            Backend::default(),
            CAPACITY,
            TwoVmStore {
                first: VmState::Running,
                second: VmState::Stopping,
                fail_save: true,
            },
            with_authorization,
        );

        assert!(matches!(result, Err(HypervisorError::Store(_))));
        assert_eq!(owners(&ledger), [Some(DESKTOP); 3]);
        assert_eq!(ledger.lock().unwrap().owner(SPARE), Some(HEADLESS));
    }
}

/// Work on the first VM can take long, and another manager can ask meanwhile.
#[test]
fn recovery_owns_devices_of_later_vms_before_it_checks_the_first() {
    for with_authorization in [false, true] {
        let ledger = desktop_ledger();

        let manager = recover_two(
            &ledger,
            Backend {
                active: BTreeSet::from([DESKTOP, HEADLESS]),
                check_probe: Some(Arc::clone(&ledger)),
                ..Backend::default()
            },
            CAPACITY,
            TwoVmStore {
                first: VmState::Running,
                second: VmState::Running,
                fail_save: false,
            },
            with_authorization,
        )
        .unwrap();

        assert_eq!(
            manager.backend().spare_owner_during_first_check,
            Some(Some(HEADLESS))
        );
        // The early entry is no grant: the rebuilt ledger did not list this owner.
        assert_eq!(manager.state(DESKTOP), Some(VmState::Running));
        assert_eq!(manager.state(HEADLESS), Some(VmState::Failed));
        assert!(!manager.backend().active.contains(&HEADLESS));
    }
}

/// Completed recovery leaves the entries of an exited VM as the consumer rebuilt them.
#[test]
fn completed_recovery_adds_no_owner_for_a_vm_that_exited() {
    for with_authorization in [false, true] {
        for state in [
            VmState::Starting,
            VmState::Running,
            VmState::Stopping,
            VmState::Failed,
        ] {
            for recorded in [0, 1] {
                let case = format!("{state:?}, {recorded}, authorization: {with_authorization}");
                let ledger = free_ledger();
                if recorded == 1 {
                    ledger
                        .lock()
                        .unwrap()
                        .assign(DESKTOP, vec![assignment(DESKTOP_RESOURCES[0])])
                        .unwrap();
                }

                recover_desktop(&ledger, Backend::default(), state, with_authorization);

                let ledger = ledger.lock().unwrap();
                let recorded = (recorded == 1).then_some(DESKTOP);
                assert_eq!(
                    DESKTOP_RESOURCES.map(|device_id| ledger.owner(device_id)),
                    [recorded, None, None],
                    "{case}"
                );
                assert_eq!(
                    ledger.assignments_for(DESKTOP).map(<[_]>::len),
                    recorded.map(|_| 1),
                    "{case}"
                );
            }
        }
    }
}

fn recover_unstoppable_desktop(ledger: &SharedLedger, with_authorization: bool) -> Manager {
    let backend = Backend {
        active: BTreeSet::from([DESKTOP]),
        fail_stop: true,
        ..Backend::default()
    };
    recover_desktop(ledger, backend, VmState::Running, with_authorization)
}

fn recover_desktop(
    ledger: &SharedLedger,
    backend: Backend,
    state: VmState,
    with_authorization: bool,
) -> Manager {
    let resources = ResourceLedger::new(CAPACITY);
    if with_authorization {
        HypervisorManager::with_store_and_authorization(
            backend,
            resources,
            Box::new(CrashedStore(state)),
            Some(Arc::clone(ledger)),
            &mut AlwaysValid,
            &mut AlwaysValid,
        )
        .unwrap()
        .manager
    } else {
        HypervisorManager::with_store_and_device_ledger(
            backend,
            resources,
            Box::new(CrashedStore(state)),
            Arc::clone(ledger),
        )
        .unwrap()
    }
}

/// The ledger is not persisted, so the one rebuilt after a crash can lack devices
/// that a live desktop still holds.
#[test]
fn desktop_that_survives_recovery_keeps_devices_the_rebuilt_ledger_lacks() {
    const CLAIMANT: u64 = 3;
    let owned = |count: usize| DESKTOP_RESOURCES[..count].iter().copied().map(assignment);
    for (with_authorization, recorded) in [(false, 0), (false, 1), (true, 0), (true, 1)] {
        let case = format!("authorization: {with_authorization}, recorded: {recorded}");
        let ledger = free_ledger();
        if recorded > 0 {
            ledger
                .lock()
                .unwrap()
                .assign(DESKTOP, owned(recorded).collect())
                .unwrap();
        }
        let mut claimant =
            HypervisorManager::new(Backend::default(), ResourceLedger::new(CAPACITY));
        claimant.register(CLAIMANT, REQUEST).unwrap();
        claimant
            .set_device_profile(CLAIMANT, DeviceProfile::OwnerDesktop)
            .unwrap();
        // The rebuilt ledger never lists an owner for this device.
        claimant
            .set_device_assignments(CLAIMANT, vec![assignment("input-mouse")])
            .unwrap();
        claimant.set_device_ledger(Arc::clone(&ledger)).unwrap();
        let still_owned = Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::AlreadyAssigned {
                device_id: "input-mouse".into(),
                vm_id: DESKTOP,
            },
        ));

        let mut desktop = recover_unstoppable_desktop(&ledger, with_authorization);

        assert_eq!(desktop.state(DESKTOP), Some(VmState::Stopping), "{case}");
        assert!(desktop.backend().active.contains(&DESKTOP), "{case}");
        assert_eq!(claimant.reserve_devices(CLAIMANT), still_owned, "{case}");
        assert_eq!(owners(&ledger), [Some(DESKTOP); 3], "{case}");

        // Even a confirmation that comes too early frees nothing for another VM.
        let demands = demand_desktop(&ledger);
        confirm(&ledger, "input-mouse", demands[2]);
        assert_eq!(
            claimant.reserve_devices_from_host(CLAIMANT, &ids(demands)),
            still_owned,
            "{case}"
        );
        assert_eq!(
            desktop.release_devices(DESKTOP),
            Err(HypervisorError::DeviceBusy {
                vm_id: DESKTOP,
                state: VmState::Stopping,
            }),
            "{case}"
        );

        desktop.backend_mut().fail_stop = false;
        desktop.stop_immediately(DESKTOP).unwrap();
        assert_eq!(
            claimant.reserve_devices_from_host(CLAIMANT, &ids(demands)),
            still_owned,
            "{case}"
        );
        desktop.release_devices(DESKTOP).unwrap();
        assert_eq!(
            claimant.reserve_devices_from_host(CLAIMANT, &ids(demands)),
            Ok(()),
            "{case}"
        );
    }
}

/// Repairing the ledger must not take a device from the VM that it names.
#[test]
fn desktop_that_survives_recovery_takes_no_device_from_another_owner() {
    for with_authorization in [false, true] {
        let ledger = free_ledger();
        ledger
            .lock()
            .unwrap()
            .assign(HEADLESS, vec![assignment("input-mouse")])
            .unwrap();

        let desktop = recover_unstoppable_desktop(&ledger, with_authorization);

        assert_eq!(desktop.state(DESKTOP), Some(VmState::Stopping));
        assert_eq!(
            owners(&ledger),
            [Some(DESKTOP), Some(DESKTOP), Some(HEADLESS)]
        );
    }
}

/// Another manager can ask while the recovery stop is still in progress, and a
/// confirmed exit does not hand the devices back by itself.
#[test]
fn recovery_stop_owns_the_devices_before_it_begins_and_after_it_succeeds() {
    for state in [
        VmState::Starting,
        VmState::Running,
        VmState::Stopping,
        VmState::Failed,
    ] {
        for with_authorization in [false, true] {
            let ledger = free_ledger();
            let backend = Backend {
                active: BTreeSet::from([DESKTOP]),
                stop_probe: Some(Arc::clone(&ledger)),
                ..Backend::default()
            };

            let mut desktop = recover_desktop(&ledger, backend, state, with_authorization);

            let case = format!("{state:?}, authorization: {with_authorization}");
            assert_eq!(desktop.state(DESKTOP), Some(VmState::Failed), "{case}");
            assert_eq!(
                desktop.backend().owners_during_stop,
                Some([Some(DESKTOP); 3]),
                "{case}"
            );
            assert_eq!(owners(&ledger), [Some(DESKTOP); 3], "{case}");

            desktop.reset_failed(DESKTOP).unwrap();
            desktop.release_devices(DESKTOP).unwrap();
            assert_eq!(owners(&ledger), [None; 3], "{case}");
        }
    }
}

/// The owner reserves idle devices first, so the desktop VM can take them over later
/// without a moment in which another manager could claim one.
#[test]
fn owner_desktop_takes_over_idle_devices_only_after_confirmation() {
    let ledger = free_ledger();
    let mut desktop = manager(&ledger);
    let ids = DESKTOP_RESOURCES.map(|device_id| {
        ledger
            .lock()
            .unwrap()
            .reserve_idle_for_host(device_id)
            .unwrap()
    });

    assert_eq!(
        desktop.reserve_devices_from_host(DESKTOP, &ids),
        reserved_for_host(DESKTOP_RESOURCES[0])
    );
    for (device_id, id) in DESKTOP_RESOURCES.into_iter().zip(ids) {
        ledger
            .lock()
            .unwrap()
            .confirm_idle_quiesced(device_id, id)
            .unwrap();
    }
    // Host use that the caller does not declare over stays in force.
    assert_eq!(
        desktop.reserve_devices(DESKTOP),
        reserved_for_host(DESKTOP_RESOURCES[0])
    );

    desktop.reserve_devices_from_host(DESKTOP, &ids).unwrap();
    assert_eq!(owners(&ledger), [Some(DESKTOP); 3]);
    assert_eq!(host_ready(&ledger), [false; 3]);
    desktop.start(DESKTOP).unwrap();
}
