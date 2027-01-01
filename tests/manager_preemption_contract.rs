// SPDX-License-Identifier: BSD-3-Clause

use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    rc::Rc,
    sync::{Arc, Mutex, TryLockError},
    time::{Duration, Instant},
};

use fole::{
    capabilities::IsolationProfile,
    device::{
        CheckpointOutcome, DeviceAssignment, DeviceAssignmentError, DeviceAssignmentLedger,
        DeviceDescriptor, DeviceHealth, HostDemand, PreemptionAction, PreemptionError,
    },
    device_policy::DeviceProfile,
    lifecycle::VmState,
    manager::{HypervisorError, HypervisorManager, VmAdmissionPolicy, VmBackend},
    network::NetworkAttachment,
    persistence::{ManagerSnapshot, ManagerStore, StoreError, VmSnapshot},
    reservation::ResourceLedger,
    storage::StorageAttachment,
    VmConfig,
};

const VM: u64 = 12;
const OTHER_VM: u64 = 13;
const CAPACITY: VmConfig = VmConfig {
    vcpus: 2,
    memory_mib: 1024,
};
const REQUEST: VmConfig = VmConfig {
    vcpus: 1,
    memory_mib: 512,
};

type SharedLedger = Arc<Mutex<DeviceAssignmentLedger>>;

#[derive(Clone, Default)]
struct Store {
    snapshot: Rc<RefCell<Option<ManagerSnapshot>>>,
    saves: Rc<RefCell<usize>>,
    /// Successful saves left before every later save fails.
    saves_before_failure: Rc<Cell<Option<usize>>>,
    /// Ledger that `save` must find unlocked.
    probe: Rc<RefCell<Option<SharedLedger>>>,
    saves_while_locked: Rc<Cell<usize>>,
}

impl ManagerStore for Store {
    fn load(&mut self) -> Result<Option<ManagerSnapshot>, StoreError> {
        Ok(self.snapshot.borrow().clone())
    }

    fn save(&mut self, snapshot: &ManagerSnapshot) -> Result<(), StoreError> {
        if let Some(ledger) = self.probe.borrow().as_ref() {
            if ledger.try_lock().is_err() {
                self.saves_while_locked
                    .set(self.saves_while_locked.get() + 1);
            }
        }
        match self.saves_before_failure.get() {
            Some(0) => return Err(StoreError::Io("injected save failure".into())),
            left => self.saves_before_failure.set(left.map(|left| left - 1)),
        }
        *self.snapshot.borrow_mut() = Some(snapshot.clone());
        *self.saves.borrow_mut() += 1;
        Ok(())
    }
}

/// Supports every device, so only the ledger can reject an assignment.
#[derive(Default)]
struct Backend {
    active: BTreeSet<u64>,
    starts: usize,
    immediate_stops: usize,
    fail_start: bool,
    fail_stop: bool,
    fail_check: bool,
    /// Ledger that `start` and `stop_immediately` probe in place of another thread.
    probe: Option<SharedLedger>,
    demand_blocked_during_start: Option<bool>,
    ledger_free_during_stop: Option<bool>,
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
        self.starts += 1;
        self.demand_blocked_during_start = self
            .probe
            .as_ref()
            .map(|ledger| matches!(ledger.try_lock(), Err(TryLockError::WouldBlock)));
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
        self.immediate_stops += 1;
        self.ledger_free_during_stop = self.probe.as_ref().map(|ledger| ledger.try_lock().is_ok());
        self.stop(vm_id)
    }

    fn check_running(&mut self, vm_id: u64) -> Result<bool, String> {
        if self.fail_check {
            Err("injected liveness failure".into())
        } else {
            Ok(self.active.contains(&vm_id))
        }
    }
}

fn assignment(device_id: &str) -> DeviceAssignment {
    DeviceAssignment {
        device_id: device_id.into(),
        guest_device_id: format!("guest-{device_id}"),
    }
}

/// `gpu0` and `gpu1` are Ready and owned by `VM`.
fn owned_ledger() -> SharedLedger {
    let mut ledger = DeviceAssignmentLedger::new(
        ["gpu0", "gpu1"]
            .map(|device_id| DeviceDescriptor {
                device_id: device_id.into(),
                health: DeviceHealth::Ready,
            })
            .into(),
    )
    .unwrap();
    ledger
        .assign(VM, vec![assignment("gpu0"), assignment("gpu1")])
        .unwrap();
    Arc::new(Mutex::new(ledger))
}

fn demand(ledger: &SharedLedger, device_id: &str) {
    ledger
        .lock()
        .unwrap()
        .demand_for_host(device_id, Duration::from_secs(5), Instant::now())
        .unwrap();
}

fn poison(ledger: &SharedLedger) {
    let ledger = Arc::clone(ledger);
    std::thread::spawn(move || {
        let _guard = ledger.lock().unwrap();
        panic!("poison the device ledger");
    })
    .join()
    .unwrap_err();
}

/// Every state the ledger can hold that must keep `VM` from using `gpu1`.
fn rejected_ledgers() -> Vec<(&'static str, SharedLedger, HypervisorError)> {
    let unknown = Arc::new(Mutex::new(
        DeviceAssignmentLedger::new(vec![DeviceDescriptor {
            device_id: "gpu0".into(),
            health: DeviceHealth::Ready,
        }])
        .unwrap(),
    ));
    unknown
        .lock()
        .unwrap()
        .assign(VM, vec![assignment("gpu0")])
        .unwrap();

    let faulted = owned_ledger();
    faulted
        .lock()
        .unwrap()
        .set_health("gpu1", DeviceHealth::Faulted)
        .unwrap();

    let unowned = owned_ledger();
    {
        let mut ledger = unowned.lock().unwrap();
        ledger.release(VM).unwrap();
        ledger.assign(VM, vec![assignment("gpu0")]).unwrap();
    }

    let foreign = owned_ledger();
    {
        let mut ledger = foreign.lock().unwrap();
        ledger.release(VM).unwrap();
        ledger.assign(VM, vec![assignment("gpu0")]).unwrap();
        ledger.assign(OTHER_VM, vec![assignment("gpu1")]).unwrap();
    }

    let demanded = owned_ledger();
    demand(&demanded, "gpu1");

    let host_ready = owned_ledger();
    {
        let mut ledger = host_ready.lock().unwrap();
        let demand = ledger
            .demand_for_host("gpu1", Duration::ZERO, Instant::now())
            .unwrap();
        ledger.confirm_quiesced("gpu1", VM, demand.id).unwrap();
    }

    let poisoned = owned_ledger();
    poison(&poisoned);

    let rejected = HypervisorError::DeviceAssignment;
    vec![
        (
            "unknown",
            unknown,
            rejected(DeviceAssignmentError::UnknownDevice("gpu1".into())),
        ),
        (
            "faulted",
            faulted,
            rejected(DeviceAssignmentError::DeviceNotReady {
                device_id: "gpu1".into(),
                health: DeviceHealth::Faulted,
            }),
        ),
        (
            "unowned",
            unowned,
            rejected(DeviceAssignmentError::NotOwnedByVm {
                device_id: "gpu1".into(),
                vm_id: VM,
                owner_vm_id: None,
            }),
        ),
        (
            "owned by another VM",
            foreign,
            rejected(DeviceAssignmentError::NotOwnedByVm {
                device_id: "gpu1".into(),
                vm_id: VM,
                owner_vm_id: Some(OTHER_VM),
            }),
        ),
        (
            "demanded",
            demanded,
            rejected(DeviceAssignmentError::ReservedForHost("gpu1".into())),
        ),
        (
            "in host use",
            host_ready,
            rejected(DeviceAssignmentError::ReservedForHost("gpu1".into())),
        ),
        ("poisoned", poisoned, HypervisorError::DeviceLedgerPoisoned),
    ]
}

/// `VM` has both devices configured; `OTHER_VM` has none.
fn register_vms(manager: &mut HypervisorManager<Backend>) {
    manager.register(VM, REQUEST).unwrap();
    manager.register(OTHER_VM, REQUEST).unwrap();
    for vm_id in [VM, OTHER_VM] {
        manager
            .set_device_profile(vm_id, DeviceProfile::OwnerDesktop)
            .unwrap();
    }
    manager
        .set_device_assignments(VM, vec![assignment("gpu0"), assignment("gpu1")])
        .unwrap();
}

fn manager(backend: Backend) -> HypervisorManager<Backend> {
    let mut manager = HypervisorManager::new(backend, ResourceLedger::new(CAPACITY));
    register_vms(&mut manager);
    manager
}

fn persisted(state: VmState, devices: Vec<DeviceAssignment>) -> Store {
    let store = Store::default();
    *store.snapshot.borrow_mut() = Some(ManagerSnapshot {
        vms: vec![VmSnapshot {
            vm_id: VM,
            config: REQUEST,
            profile: IsolationProfile::Standard,
            state,
            storage_attachments: Vec::new(),
            network_attachments: Vec::new(),
            device_assignments: devices,
            device_profile: DeviceProfile::OwnerDesktop,
        }],
    });
    store
}

fn live_backend() -> Backend {
    Backend {
        active: BTreeSet::from([VM]),
        ..Backend::default()
    }
}

fn recover(backend: Backend, store: &Store, ledger: &SharedLedger) -> HypervisorManager<Backend> {
    HypervisorManager::with_store_and_device_ledger(
        backend,
        ResourceLedger::new(CAPACITY),
        Box::new(store.clone()),
        Arc::clone(ledger),
    )
    .unwrap()
}

fn persisted_state(store: &Store) -> VmState {
    store.snapshot.borrow().as_ref().unwrap().vms[0].state
}

#[test]
fn start_is_rejected_without_effects_unless_the_ledger_grants_every_device() {
    for (case, ledger, expected) in rejected_ledgers() {
        let store = Store::default();
        let mut manager = recover(Backend::default(), &store, &ledger);
        register_vms(&mut manager);
        let saves = *store.saves.borrow();

        assert_eq!(manager.start(VM), Err(expected), "{case}");

        assert_eq!(manager.state(VM), Some(VmState::Stopped), "{case}");
        assert_eq!(manager.resources().available(), CAPACITY, "{case}");
        assert_eq!(manager.backend().starts, 0, "{case}");
        assert_eq!(*store.saves.borrow(), saves, "{case}: no start intent");
    }
}

#[test]
fn start_requires_the_exact_guest_identity_recorded_in_the_ledger() {
    let ledger = owned_ledger();
    let mut manager = manager(Backend::default());
    manager
        .set_device_assignments(
            VM,
            vec![DeviceAssignment {
                device_id: "gpu0".into(),
                guest_device_id: "different-guest-id".into(),
            }],
        )
        .unwrap();
    manager.set_device_ledger(Arc::clone(&ledger)).unwrap();

    assert_eq!(
        manager.start(VM),
        Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::GuestIdentityMismatch {
                device_id: "gpu0".into(),
                requested_guest_device_id: "different-guest-id".into(),
                assigned_guest_device_id: "guest-gpu0".into(),
            }
        ))
    );
    assert_eq!(manager.backend().starts, 0);
    assert_eq!(manager.resources().available(), CAPACITY);
}

#[test]
fn host_demand_cannot_enter_the_ledger_until_backend_start_returns() {
    for fail_start in [false, true] {
        let ledger = owned_ledger();
        let mut manager = manager(Backend {
            fail_start,
            probe: Some(Arc::clone(&ledger)),
            ..Backend::default()
        });
        manager.set_device_ledger(Arc::clone(&ledger)).unwrap();

        assert_eq!(manager.start(VM).is_err(), fail_start);

        assert_eq!(manager.backend().demand_blocked_during_start, Some(true));
        assert!(ledger.try_lock().is_ok(), "start must release the ledger");
        demand(&ledger, "gpu0");
    }
}

#[test]
fn vm_without_devices_starts_regardless_of_the_ledger() {
    let ledger = owned_ledger();
    poison(&ledger);
    let mut manager = manager(Backend::default());
    manager.set_device_ledger(ledger).unwrap();

    manager.start(OTHER_VM).unwrap();

    assert_eq!(manager.state(OTHER_VM), Some(VmState::Running));
}

#[test]
fn device_vm_starts_without_a_configured_ledger() {
    let mut manager = manager(Backend::default());

    manager.start(VM).unwrap();

    assert_eq!(manager.state(VM), Some(VmState::Running));
}

#[test]
fn admission_policy_may_lock_the_ledger() {
    struct LedgerPolicy(SharedLedger);
    impl VmAdmissionPolicy for LedgerPolicy {
        fn admit(&mut self, _: u64, _: VmConfig, _: IsolationProfile) -> Result<(), String> {
            self.0
                .try_lock()
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
    }
    let ledger = owned_ledger();
    let mut manager = manager(Backend::default());
    manager.set_device_ledger(Arc::clone(&ledger)).unwrap();
    manager.set_admission_policy(Some(Box::new(LedgerPolicy(ledger))));

    manager.start(VM).unwrap();
}

#[test]
fn vm_stop_neither_releases_devices_nor_confirms_quiescence() {
    let ledger = owned_ledger();
    let mut manager = manager(Backend::default());
    manager.set_device_ledger(Arc::clone(&ledger)).unwrap();
    manager.start(VM).unwrap();
    demand(&ledger, "gpu0");

    manager.stop_immediately(VM).unwrap();

    {
        let ledger = ledger.lock().unwrap();
        assert_eq!(ledger.owner("gpu0"), Some(VM));
        assert!(!ledger.is_host_ready("gpu0"));
    }
    assert_eq!(
        manager.start(VM),
        Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::ReservedForHost("gpu0".into())
        ))
    );
}

#[test]
fn device_vm_can_restart_after_host_use_ends() {
    let ledger = owned_ledger();
    let mut manager = manager(Backend::default());
    manager.set_device_ledger(Arc::clone(&ledger)).unwrap();
    {
        let mut ledger = ledger.lock().unwrap();
        let demand = ledger
            .demand_for_host("gpu0", Duration::ZERO, Instant::now())
            .unwrap();
        ledger.confirm_quiesced("gpu0", VM, demand.id).unwrap();
    }
    assert!(manager.start(VM).is_err());

    ledger.lock().unwrap().end_host_use("gpu0").unwrap();

    manager.start(VM).unwrap();
}

#[test]
fn late_ledger_installation_is_rejected_while_a_device_vm_is_active() {
    let mut manager = manager(Backend {
        fail_stop: true,
        ..Backend::default()
    });
    manager.start(VM).unwrap();
    let ledger = owned_ledger();

    for state in [VmState::Running, VmState::Stopping] {
        assert_eq!(manager.state(VM), Some(state));
        assert_eq!(
            manager.set_device_ledger(Arc::clone(&ledger)),
            Err(HypervisorError::DeviceBusy { vm_id: VM, state })
        );
        assert_eq!(Arc::strong_count(&ledger), 1, "ledger must not be kept");
        // The injected failure leaves the VM in Stopping for the second pass.
        manager.stop(VM).unwrap_err();
    }

    manager.backend_mut().fail_stop = false;
    manager.stop(VM).unwrap();
    manager.set_device_ledger(ledger).unwrap();
}

#[test]
fn late_ledger_installation_ignores_active_vms_without_devices() {
    let ledger = owned_ledger();
    demand(&ledger, "gpu0");
    let mut manager = manager(Backend::default());
    manager.start(OTHER_VM).unwrap();

    manager.set_device_ledger(ledger).unwrap();

    assert_eq!(
        manager.start(VM),
        Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::ReservedForHost("gpu0".into())
        ))
    );
}

#[test]
fn recovery_immediately_stops_live_device_vms_the_ledger_does_not_grant() {
    for state in [VmState::Starting, VmState::Running, VmState::Stopping] {
        for (case, ledger, _) in rejected_ledgers() {
            let store = persisted(state, vec![assignment("gpu0"), assignment("gpu1")]);

            let manager = recover(live_backend(), &store, &ledger);

            assert_eq!(manager.state(VM), Some(VmState::Failed), "{state:?} {case}");
            assert_eq!(manager.backend().immediate_stops, 1, "{state:?} {case}");
            assert!(manager.backend().active.is_empty(), "{state:?} {case}");
            assert_eq!(
                manager.resources().available(),
                CAPACITY,
                "{state:?} {case}"
            );
            assert_eq!(persisted_state(&store), VmState::Failed, "{state:?} {case}");
        }
    }
}

#[test]
fn recovery_keeps_control_when_a_rejected_device_vm_cannot_be_stopped() {
    let ledger = owned_ledger();
    demand(&ledger, "gpu0");
    let store = persisted(VmState::Running, vec![assignment("gpu0")]);

    let mut manager = recover(
        Backend {
            fail_stop: true,
            ..live_backend()
        },
        &store,
        &ledger,
    );

    assert_eq!(manager.state(VM), Some(VmState::Stopping));
    assert_eq!(manager.resources().available(), REQUEST);
    manager.backend_mut().fail_stop = false;
    manager.stop_immediately(VM).unwrap();
    assert_eq!(manager.state(VM), Some(VmState::Stopped));
    assert_eq!(manager.resources().available(), CAPACITY);
}

#[test]
fn recovery_stop_neither_releases_devices_nor_confirms_quiescence() {
    let ledger = owned_ledger();
    demand(&ledger, "gpu0");
    let store = persisted(VmState::Running, vec![assignment("gpu0")]);

    let manager = recover(live_backend(), &store, &ledger);

    assert_eq!(manager.backend().immediate_stops, 1);
    let ledger = ledger.lock().unwrap();
    assert_eq!(ledger.owner("gpu0"), Some(VM));
    assert!(!ledger.is_host_ready("gpu0"));
}

#[test]
fn recovery_preserves_active_device_vms_the_ledger_grants() {
    for (persisted_as, recovered) in [
        (VmState::Starting, VmState::Running),
        (VmState::Running, VmState::Running),
        (VmState::Stopping, VmState::Stopping),
    ] {
        let store = persisted(persisted_as, vec![assignment("gpu0")]);

        let manager = recover(live_backend(), &store, &owned_ledger());

        assert_eq!(manager.state(VM), Some(recovered));
        assert_eq!(manager.backend().immediate_stops, 0);
        assert_eq!(manager.resources().available(), REQUEST);
    }
}

#[test]
fn recovery_stops_live_vm_with_guest_identity_mismatch() {
    let ledger = owned_ledger();
    let store = persisted(
        VmState::Running,
        vec![DeviceAssignment {
            device_id: "gpu0".into(),
            guest_device_id: "unexpected-guest-id".into(),
        }],
    );

    let manager = recover(live_backend(), &store, &ledger);

    assert_eq!(manager.state(VM), Some(VmState::Failed));
    assert_eq!(manager.backend().immediate_stops, 1);
    assert!(manager.backend().active.is_empty());
}

#[test]
fn recovery_preserves_active_vms_without_devices_when_the_ledger_is_poisoned() {
    let ledger = owned_ledger();
    poison(&ledger);
    let store = persisted(VmState::Running, Vec::new());

    let manager = recover(live_backend(), &store, &ledger);

    assert_eq!(manager.state(VM), Some(VmState::Running));
    assert_eq!(manager.backend().immediate_stops, 0);
}

#[test]
fn recovery_without_a_ledger_keeps_supported_device_vms_running() {
    let store = persisted(VmState::Running, vec![assignment("gpu0")]);

    let manager = HypervisorManager::with_store(
        live_backend(),
        ResourceLedger::new(CAPACITY),
        Box::new(store),
    )
    .unwrap();

    assert_eq!(manager.state(VM), Some(VmState::Running));
    assert_eq!(manager.backend().immediate_stops, 0);
}

/// `VM` runs with both devices under a ledger that has no demands yet.
fn running_manager(backend: Backend, store: &Store) -> (HypervisorManager<Backend>, SharedLedger) {
    let ledger = owned_ledger();
    let mut manager = recover(backend, store, &ledger);
    register_vms(&mut manager);
    manager.start(VM).unwrap();
    (manager, ledger)
}

fn demand_with_grace(ledger: &SharedLedger, device_id: &str, grace: Duration) -> HostDemand {
    ledger
        .lock()
        .unwrap()
        .demand_for_host(device_id, grace, Instant::now())
        .unwrap()
}

fn assert_vm_untouched(manager: &HypervisorManager<Backend>, vm_id: u64) {
    assert_eq!(manager.state(vm_id), Some(VmState::Running));
    assert_eq!(manager.backend().immediate_stops, 0);
    assert!(manager.backend().active.contains(&vm_id));
}

#[test]
fn host_demand_does_not_stop_the_vm_before_its_deadline() {
    let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
    let deadline = demand_with_grace(&ledger, "gpu0", Duration::from_secs(5)).deadline;

    for early in [Duration::from_secs(5), Duration::from_nanos(1)] {
        assert_eq!(
            manager.enforce_host_demand("gpu0", deadline - early),
            Ok(PreemptionAction::AwaitCheckpoint { deadline })
        );
    }

    assert_vm_untouched(&manager, VM);
}

#[test]
fn due_host_demand_stops_the_owning_vm_once() {
    for late in [Duration::ZERO, Duration::from_secs(1)] {
        let store = Store::default();
        let (mut manager, ledger) = running_manager(Backend::default(), &store);
        manager.start(OTHER_VM).unwrap();
        let deadline = demand_with_grace(&ledger, "gpu0", Duration::from_secs(5)).deadline;

        for _ in 0..3 {
            assert_eq!(
                manager.enforce_host_demand("gpu0", deadline + late),
                Ok(PreemptionAction::AwaitQuiescence)
            );
        }

        assert_eq!(manager.backend().immediate_stops, 1);
        assert_eq!(manager.backend().active, BTreeSet::from([OTHER_VM]));
        assert_eq!(manager.state(VM), Some(VmState::Stopped));
        assert_eq!(persisted_state(&store), VmState::Stopped);
        assert_eq!(manager.resources().available(), REQUEST);
    }
}

#[test]
fn enforced_stop_neither_releases_devices_nor_confirms_quiescence() {
    let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
    let demand = demand_with_grace(&ledger, "gpu0", Duration::ZERO);

    assert_eq!(
        manager.enforce_host_demand("gpu0", demand.deadline),
        Ok(PreemptionAction::AwaitQuiescence)
    );

    {
        let mut ledger = ledger.lock().unwrap();
        assert_eq!(ledger.owner("gpu0"), Some(VM));
        assert!(!ledger.is_host_ready("gpu0"));
        assert_eq!(
            ledger.end_host_use("gpu0"),
            Err(PreemptionError::HostNotReady("gpu0".into()))
        );
    }
    assert_eq!(
        manager.start(VM),
        Err(HypervisorError::DeviceAssignment(
            DeviceAssignmentError::ReservedForHost("gpu0".into())
        ))
    );
}

#[test]
fn failed_enforced_stop_is_retried_until_the_vm_is_inactive() {
    let (mut manager, ledger) = running_manager(
        Backend {
            fail_stop: true,
            ..Backend::default()
        },
        &Store::default(),
    );
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;

    for attempt in 1..=2 {
        assert_eq!(
            manager.enforce_host_demand("gpu0", now),
            Err(HypervisorError::Backend("injected stop failure".into()))
        );
        assert_eq!(manager.backend().immediate_stops, attempt);
        assert_eq!(manager.state(VM), Some(VmState::Stopping));
        assert_eq!(manager.resources().available(), REQUEST);
    }

    manager.backend_mut().fail_stop = false;
    for _ in 0..2 {
        assert_eq!(
            manager.enforce_host_demand("gpu0", now),
            Ok(PreemptionAction::AwaitQuiescence)
        );
    }
    assert_eq!(manager.backend().immediate_stops, 3);
    assert_eq!(manager.state(VM), Some(VmState::Stopped));
    assert_eq!(manager.resources().available(), CAPACITY);
}

#[test]
fn enforced_stop_attempts_backend_when_stop_intent_cannot_be_saved() {
    let store = Store::default();
    let (mut manager, ledger) = running_manager(Backend::default(), &store);
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;

    store.saves_before_failure.set(Some(0));
    assert!(matches!(
        manager.enforce_host_demand("gpu0", now),
        Err(HypervisorError::Store(_))
    ));
    assert_eq!(manager.backend().immediate_stops, 1);
    assert!(!manager.backend().active.contains(&VM));
    assert_eq!(manager.state(VM), Some(VmState::Stopped));

    store.saves_before_failure.set(None);
    assert_eq!(
        manager.enforce_host_demand("gpu0", now),
        Ok(PreemptionAction::AwaitQuiescence)
    );
    assert_eq!(manager.backend().immediate_stops, 1);
    assert_eq!(manager.state(VM), Some(VmState::Stopped));
}

#[test]
fn failure_to_save_a_completed_enforced_stop_is_reported() {
    let store = Store::default();
    let (mut manager, ledger) = running_manager(Backend::default(), &store);
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;

    store.saves_before_failure.set(Some(1));
    assert!(matches!(
        manager.enforce_host_demand("gpu0", now),
        Err(HypervisorError::Store(_))
    ));

    assert_eq!(manager.state(VM), Some(VmState::Stopped));
    assert_eq!(persisted_state(&store), VmState::Stopping);
    assert_eq!(manager.backend().immediate_stops, 1);
}

#[test]
fn confirmed_host_demand_never_stops_the_vm() {
    let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
    let demand = demand_with_grace(&ledger, "gpu0", Duration::from_secs(5));
    ledger
        .lock()
        .unwrap()
        .confirm_quiesced("gpu0", VM, demand.id)
        .unwrap();

    for now in [demand.deadline - Duration::from_secs(1), demand.deadline] {
        assert_eq!(
            manager.enforce_host_demand("gpu0", now),
            Ok(PreemptionAction::HostReady)
        );
    }

    assert_vm_untouched(&manager, VM);
}

#[test]
fn confirmation_after_a_failed_stop_ends_the_retries() {
    let (mut manager, ledger) = running_manager(
        Backend {
            fail_stop: true,
            ..Backend::default()
        },
        &Store::default(),
    );
    let demand = demand_with_grace(&ledger, "gpu0", Duration::ZERO);
    assert_eq!(
        manager.enforce_host_demand("gpu0", demand.deadline),
        Err(HypervisorError::Backend("injected stop failure".into()))
    );
    ledger
        .lock()
        .unwrap()
        .confirm_quiesced("gpu0", VM, demand.id)
        .unwrap();

    assert_eq!(
        manager.enforce_host_demand("gpu0", demand.deadline),
        Ok(PreemptionAction::HostReady)
    );

    assert_eq!(manager.backend().immediate_stops, 1);
    assert_eq!(manager.state(VM), Some(VmState::Stopping));
}

#[test]
fn ledger_is_unlocked_during_enforced_backend_stop_and_saves() {
    let store = Store::default();
    let (mut manager, ledger) = running_manager(Backend::default(), &store);
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;
    manager.backend_mut().probe = Some(Arc::clone(&ledger));
    *store.probe.borrow_mut() = Some(Arc::clone(&ledger));
    let saves = *store.saves.borrow();

    assert_eq!(
        manager.enforce_host_demand("gpu0", now),
        Ok(PreemptionAction::AwaitQuiescence)
    );

    assert_eq!(manager.backend().ledger_free_during_stop, Some(true));
    assert_eq!(*store.saves.borrow(), saves + 2, "stop intent and result");
    assert_eq!(store.saves_while_locked.get(), 0);
    assert!(ledger.try_lock().is_ok());
}

#[test]
fn enforcing_a_host_demand_requires_a_configured_ledger() {
    let mut manager = manager(Backend::default());
    manager.start(VM).unwrap();

    assert_eq!(
        manager.enforce_host_demand("gpu0", Instant::now()),
        Err(HypervisorError::DeviceLedgerNotConfigured)
    );

    assert_vm_untouched(&manager, VM);
}

#[test]
fn enforcing_a_host_demand_reports_a_poisoned_ledger() {
    let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;
    poison(&ledger);

    assert_eq!(
        manager.enforce_host_demand("gpu0", now),
        Err(HypervisorError::DeviceLedgerPoisoned)
    );

    assert_vm_untouched(&manager, VM);
}

#[test]
fn enforcing_an_unknown_host_demand_is_an_error() {
    let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;

    for device_id in ["gpu1", "missing"] {
        assert_eq!(
            manager.enforce_host_demand(device_id, now),
            Err(HypervisorError::DevicePreemption(
                PreemptionError::NoActiveDemand(device_id.into())
            ))
        );
    }

    assert_vm_untouched(&manager, VM);
}

#[test]
fn due_host_demand_for_an_unregistered_vm_is_an_error_on_every_call() {
    let ledger = owned_ledger();
    let mut manager = HypervisorManager::new(Backend::default(), ResourceLedger::new(CAPACITY));
    manager.set_device_ledger(Arc::clone(&ledger)).unwrap();
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;

    for _ in 0..2 {
        assert_eq!(
            manager.enforce_host_demand("gpu0", now),
            Err(HypervisorError::UnknownVm { vm_id: VM })
        );
    }

    assert_eq!(manager.backend().immediate_stops, 0);
}

#[test]
fn due_host_demand_stops_the_ledger_owner_even_if_metadata_omits_the_device() {
    let ledger = owned_ledger();
    let mut manager = manager(Backend::default());
    manager
        .set_device_assignments(VM, vec![assignment("gpu1")])
        .unwrap();
    manager.set_device_ledger(Arc::clone(&ledger)).unwrap();
    manager.start(VM).unwrap();
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;

    assert_eq!(
        manager.enforce_host_demand("gpu0", now),
        Ok(PreemptionAction::AwaitQuiescence)
    );
    assert_eq!(manager.state(VM), Some(VmState::Stopped));
    assert_eq!(manager.backend().immediate_stops, 1);
    assert!(!ledger.lock().unwrap().is_host_ready("gpu0"));
}

#[test]
fn due_host_demand_stops_the_ledger_owner_on_guest_identity_mismatch() {
    let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
    {
        let mut ledger = ledger.lock().unwrap();
        ledger.release(VM).unwrap();
        ledger
            .assign(
                VM,
                vec![DeviceAssignment {
                    device_id: "gpu0".into(),
                    guest_device_id: "changed".into(),
                }],
            )
            .unwrap();
    }
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;

    assert_eq!(
        manager.enforce_host_demand("gpu0", now),
        Ok(PreemptionAction::AwaitQuiescence)
    );
    assert_eq!(manager.state(VM), Some(VmState::Stopped));
    assert_eq!(manager.backend().immediate_stops, 1);
    assert!(!ledger.lock().unwrap().is_host_ready("gpu0"));
}

#[test]
fn ownership_released_during_a_demand_still_stops_the_recorded_vm() {
    let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;
    ledger.lock().unwrap().release(VM).unwrap();

    assert_eq!(
        manager.enforce_host_demand("gpu0", now),
        Ok(PreemptionAction::AwaitQuiescence)
    );
    assert_eq!(manager.state(VM), Some(VmState::Stopped));
    assert_eq!(manager.backend().immediate_stops, 1);
    assert!(!ledger.lock().unwrap().is_host_ready("gpu0"));
}

#[test]
fn due_host_demand_stops_another_active_vm_with_conflicting_metadata() {
    let ledger = owned_ledger();
    {
        let mut ledger = ledger.lock().unwrap();
        ledger.release(VM).unwrap();
        ledger.assign(OTHER_VM, vec![assignment("gpu0")]).unwrap();
    }
    let mut manager = manager(Backend::default());
    manager.set_device_assignments(VM, Vec::new()).unwrap();
    manager
        .set_device_assignments(OTHER_VM, vec![assignment("gpu0")])
        .unwrap();
    manager.set_device_ledger(Arc::clone(&ledger)).unwrap();
    manager.start(OTHER_VM).unwrap();
    {
        let mut ledger = ledger.lock().unwrap();
        ledger.release(OTHER_VM).unwrap();
        ledger.assign(VM, vec![assignment("gpu0")]).unwrap();
    }
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;

    assert_eq!(
        manager.enforce_host_demand("gpu0", now),
        Ok(PreemptionAction::AwaitQuiescence)
    );

    assert_eq!(manager.state(OTHER_VM), Some(VmState::Stopped));
    assert_eq!(manager.backend().immediate_stops, 1);
    assert!(!ledger.lock().unwrap().is_host_ready("gpu0"));
}

#[test]
fn due_host_demand_for_an_exited_vm_awaits_quiescence_without_a_stop() {
    let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;
    manager.backend_mut().active.clear();
    assert_eq!(manager.reconcile(VM), Ok(VmState::Failed));

    assert_eq!(
        manager.enforce_host_demand("gpu0", now),
        Ok(PreemptionAction::AwaitQuiescence)
    );

    assert_eq!(manager.backend().immediate_stops, 0);
    assert!(!ledger.lock().unwrap().is_host_ready("gpu0"));
}

#[test]
fn due_host_demand_stops_a_failed_vm_if_its_process_is_still_running() {
    let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;
    manager.backend_mut().active.clear();
    assert_eq!(manager.reconcile(VM), Ok(VmState::Failed));
    manager.backend_mut().active.insert(VM);

    assert_eq!(
        manager.enforce_host_demand("gpu0", now),
        Ok(PreemptionAction::AwaitQuiescence)
    );

    assert_eq!(manager.state(VM), Some(VmState::Stopped));
    assert_eq!(manager.backend().immediate_stops, 1);
    assert!(!ledger.lock().unwrap().is_host_ready("gpu0"));
}

#[test]
fn due_host_demand_attempts_to_stop_a_failed_vm_when_liveness_is_unknown() {
    let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
    let now = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;
    manager.backend_mut().active.clear();
    assert_eq!(manager.reconcile(VM), Ok(VmState::Failed));
    manager.backend_mut().active.insert(VM);
    manager.backend_mut().fail_check = true;

    assert_eq!(
        manager.enforce_host_demand("gpu0", now),
        Ok(PreemptionAction::AwaitQuiescence)
    );

    assert_eq!(manager.state(VM), Some(VmState::Stopped));
    assert_eq!(manager.backend().immediate_stops, 1);
    assert!(!ledger.lock().unwrap().is_host_ready("gpu0"));
}

#[test]
fn each_demand_on_one_vm_keeps_its_own_deadline_and_shares_the_stop() {
    let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
    let first = demand_with_grace(&ledger, "gpu0", Duration::ZERO).deadline;
    let second = demand_with_grace(&ledger, "gpu1", Duration::from_secs(5)).deadline;

    assert_eq!(
        manager.enforce_host_demand("gpu1", first),
        Ok(PreemptionAction::AwaitCheckpoint { deadline: second })
    );
    assert_vm_untouched(&manager, VM);
    for (device_id, now) in [("gpu0", first), ("gpu1", second)] {
        assert_eq!(
            manager.enforce_host_demand(device_id, now),
            Ok(PreemptionAction::AwaitQuiescence)
        );
    }

    assert_eq!(manager.backend().immediate_stops, 1);
}

fn report(ledger: &SharedLedger, demand: HostDemand, outcome: CheckpointOutcome, now: Instant) {
    ledger
        .lock()
        .unwrap()
        .report_checkpoint("gpu0", demand.vm_id, demand.id, outcome, now)
        .unwrap();
}

#[test]
fn checkpoint_report_stops_the_vm_without_waiting_for_the_deadline() {
    for outcome in [CheckpointOutcome::Saved, CheckpointOutcome::Refused] {
        let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
        manager.start(OTHER_VM).unwrap();
        let demand = demand_with_grace(&ledger, "gpu0", Duration::from_secs(5));
        let early = demand.deadline - Duration::from_secs(4);
        report(&ledger, demand, outcome, early);
        assert_vm_untouched(&manager, VM);

        assert_eq!(
            manager.enforce_host_demand("gpu0", early),
            Ok(PreemptionAction::AwaitQuiescence)
        );

        assert_eq!(manager.backend().immediate_stops, 1);
        assert_eq!(manager.backend().active, BTreeSet::from([OTHER_VM]));
        assert_eq!(manager.state(VM), Some(VmState::Stopped));
        assert!(!ledger.lock().unwrap().is_host_ready("gpu0"));
    }
}

#[test]
fn failed_stop_after_a_checkpoint_report_is_retried_before_the_deadline() {
    let (mut manager, ledger) = running_manager(
        Backend {
            fail_stop: true,
            ..Backend::default()
        },
        &Store::default(),
    );
    let demand = demand_with_grace(&ledger, "gpu0", Duration::from_secs(5));
    let early = demand.deadline - Duration::from_secs(4);
    report(&ledger, demand, CheckpointOutcome::Saved, early);

    assert_eq!(
        manager.enforce_host_demand("gpu0", early),
        Err(HypervisorError::Backend("injected stop failure".into()))
    );
    assert_eq!(manager.state(VM), Some(VmState::Stopping));
    assert_eq!(
        manager.release_devices(VM),
        Err(HypervisorError::DeviceBusy {
            vm_id: VM,
            state: VmState::Stopping
        })
    );
    assert_eq!(ledger.lock().unwrap().owner("gpu0"), Some(VM));

    manager.backend_mut().fail_stop = false;
    assert_eq!(
        manager.enforce_host_demand("gpu0", early),
        Ok(PreemptionAction::AwaitQuiescence)
    );
    assert_eq!(manager.state(VM), Some(VmState::Stopped));
}

/// The whole sequence for an owner who needs the display GPU: with and without an
/// answer from the job, no other VM can take the device until host use ends.
#[test]
fn preempted_device_stays_with_the_host_from_demand_until_host_use_ends() {
    for answer in [
        Some(CheckpointOutcome::Saved),
        Some(CheckpointOutcome::Refused),
        None,
    ] {
        let (mut manager, ledger) = running_manager(Backend::default(), &Store::default());
        let demand = demand_with_grace(&ledger, "gpu0", Duration::from_secs(5));
        let now = match answer {
            Some(outcome) => {
                let early = demand.deadline - Duration::from_secs(4);
                report(&ledger, demand, outcome, early);
                early
            }
            None => demand.deadline,
        };
        let claim = || {
            ledger
                .lock()
                .unwrap()
                .assign(OTHER_VM, vec![assignment("gpu0")])
        };

        manager.enforce_host_demand("gpu0", now).unwrap();
        assert_eq!(ledger.lock().unwrap().checkpoint_outcome("gpu0"), answer);
        manager.release_devices(VM).unwrap();
        assert_eq!(ledger.lock().unwrap().owner("gpu0"), None);
        assert!(!ledger.lock().unwrap().is_host_ready("gpu0"));
        let blocked = Err(DeviceAssignmentError::ReservedForHost("gpu0".into()));
        assert_eq!(claim(), blocked);

        ledger
            .lock()
            .unwrap()
            .confirm_quiesced("gpu0", VM, demand.id)
            .unwrap();
        assert_eq!(
            manager.enforce_host_demand("gpu0", now),
            Ok(PreemptionAction::HostReady)
        );
        assert_eq!(claim(), blocked);

        ledger.lock().unwrap().end_host_use("gpu0").unwrap();
        assert_eq!(claim(), Ok(()));
    }
}

/// `gpu0` and `gpu1` are Ready, and no VM owns them.
fn idle_ledger() -> SharedLedger {
    let ledger = owned_ledger();
    ledger.lock().unwrap().release(VM).unwrap();
    ledger
}

#[test]
fn vm_can_neither_reserve_nor_start_with_an_idle_device_held_for_the_host() {
    let ledger = idle_ledger();
    let mut manager = manager(Backend::default());
    manager.set_device_ledger(Arc::clone(&ledger)).unwrap();
    let id = ledger
        .lock()
        .unwrap()
        .reserve_idle_for_host("gpu1")
        .unwrap();
    let blocked = Err(HypervisorError::DeviceAssignment(
        DeviceAssignmentError::ReservedForHost("gpu1".into()),
    ));

    assert_eq!(manager.reserve_devices(VM), blocked);
    // The refusal is atomic: the free device was not claimed either.
    assert_eq!(ledger.lock().unwrap().owner("gpu0"), None);
    assert!(manager.start(VM).is_err());
    assert_eq!(
        manager.enforce_host_demand("gpu1", Instant::now()),
        Ok(PreemptionAction::AwaitQuiescence)
    );
    ledger
        .lock()
        .unwrap()
        .confirm_idle_quiesced("gpu1", id)
        .unwrap();
    assert_eq!(manager.reserve_devices(VM), blocked);
    assert_eq!(manager.backend().starts, 0);
    assert_eq!(manager.backend().immediate_stops, 0);

    ledger.lock().unwrap().end_host_use("gpu1").unwrap();
    manager.reserve_devices(VM).unwrap();
    manager.start(VM).unwrap();
    assert_eq!(manager.state(VM), Some(VmState::Running));
}

/// Recovery can discover that a device reserved as idle is in use by a live VM.
#[test]
fn recovered_vm_on_an_idle_reserved_device_blocks_confirmation_until_released() {
    let ledger = idle_ledger();
    let id = ledger
        .lock()
        .unwrap()
        .reserve_idle_for_host("gpu0")
        .unwrap();
    let store = persisted(VmState::Running, vec![assignment("gpu0")]);
    let mut manager = recover(
        Backend {
            fail_stop: true,
            ..live_backend()
        },
        &store,
        &ledger,
    );
    let confirm = || ledger.lock().unwrap().confirm_idle_quiesced("gpu0", id);
    let in_use = Err(PreemptionError::DeviceAssigned {
        device_id: "gpu0".into(),
        vm_id: VM,
    });

    assert_eq!(manager.state(VM), Some(VmState::Stopping));
    assert_eq!(confirm(), in_use);
    // Enforcement retries the stop, as it does for a preempted VM.
    assert!(matches!(
        manager.enforce_host_demand("gpu0", Instant::now()),
        Err(HypervisorError::Backend(_))
    ));
    manager.backend_mut().fail_stop = false;
    assert_eq!(
        manager.enforce_host_demand("gpu0", Instant::now()),
        Ok(PreemptionAction::AwaitQuiescence)
    );
    assert!(manager.backend().active.is_empty());

    assert_eq!(confirm(), in_use);
    manager.release_devices(VM).unwrap();
    assert!(!ledger.lock().unwrap().is_host_ready("gpu0"));
    assert_eq!(confirm(), Ok(()));
}

/// A restarted manager can discover that another VM than the preempted one uses the
/// device. The preempted VM's exit and release say nothing about that VM.
#[test]
fn recovered_vm_on_a_preempted_device_blocks_confirmation_until_released() {
    let (mut preempted, ledger) = running_manager(Backend::default(), &Store::default());
    let demand = demand_with_grace(&ledger, "gpu0", Duration::ZERO);
    assert_eq!(
        preempted.enforce_host_demand("gpu0", demand.deadline),
        Ok(PreemptionAction::AwaitQuiescence)
    );
    preempted.release_devices(VM).unwrap();

    let store = persisted(VmState::Running, vec![assignment("gpu0")]);
    store.snapshot.borrow_mut().as_mut().unwrap().vms[0].vm_id = OTHER_VM;
    let mut restarted = recover(
        Backend {
            active: BTreeSet::from([OTHER_VM]),
            fail_stop: true,
            ..Backend::default()
        },
        &store,
        &ledger,
    );
    assert_eq!(restarted.state(OTHER_VM), Some(VmState::Stopping));
    assert!(restarted.backend().active.contains(&OTHER_VM));
    let confirm = || {
        ledger
            .lock()
            .unwrap()
            .confirm_quiesced("gpu0", VM, demand.id)
    };
    let in_use = Err(PreemptionError::DeviceAssigned {
        device_id: "gpu0".into(),
        vm_id: OTHER_VM,
    });

    // A retry is no better than the first attempt.
    for _ in 0..2 {
        assert_eq!(confirm(), in_use);
        assert!(!ledger.lock().unwrap().is_host_ready("gpu0"));
    }

    restarted.backend_mut().fail_stop = false;
    restarted.stop_immediately(OTHER_VM).unwrap();
    assert!(restarted.backend().active.is_empty());
    assert_eq!(confirm(), in_use);
    restarted.release_devices(OTHER_VM).unwrap();
    assert!(!ledger.lock().unwrap().is_host_ready("gpu0"));
    assert_eq!(confirm(), Ok(()));
    assert!(ledger.lock().unwrap().is_host_ready("gpu0"));
}

/// The ledger owner may belong to another manager, which has to stop it.
#[test]
fn enforcing_an_idle_reservation_reports_an_owner_this_manager_does_not_know() {
    let ledger = idle_ledger();
    ledger
        .lock()
        .unwrap()
        .reserve_idle_for_host("gpu0")
        .unwrap();
    let store = persisted(VmState::Running, vec![assignment("gpu0")]);
    let _holder = recover(
        Backend {
            fail_stop: true,
            ..live_backend()
        },
        &store,
        &ledger,
    );
    let mut other = HypervisorManager::new(Backend::default(), ResourceLedger::new(CAPACITY));
    other.set_device_ledger(Arc::clone(&ledger)).unwrap();

    assert_eq!(
        other.enforce_host_demand("gpu0", Instant::now()),
        Err(HypervisorError::UnknownVm { vm_id: VM })
    );
}
