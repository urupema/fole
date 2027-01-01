// SPDX-License-Identifier: BSD-3-Clause

//! One authority for device ownership across processes, over a Linux Unix socket.
//!
//! Each process with its own `HypervisorManager` has its own
//! [`DeviceAssignmentLedger`], so those ledgers alone cannot stop two processes from
//! using one device. The [`Broker`] owns the single shared ledger. Launchers reserve
//! devices from it before they start a VM, and the host demands them back.
//!
//! Peers are identified by the UID that the kernel recorded for their connection.
//! Nothing in a message is used as an identity. Every doubt keeps a device blocked:
//!
//! - Only [`Request::Release`] and [`Request::Abandon`] take a device from a VM. Both need
//!   [`VmEvidence::Exited`] and the current lease's key and generation. Disconnects,
//!   timeouts, and restarts never do.
//! - Each launch attempt has its own lease generation, so a late message of an earlier
//!   attempt cannot free the devices of the next one.
//! - A change is saved before it is answered. After a failed save, the broker refuses
//!   everything until it is recovered from the saved state.
//! - A host demand blocks the device until an adapter confirmed it and the host
//!   ended its use.
//!
//! The broker does bookkeeping only. It stops no VM and touches no device, and it
//! binds only software that asks it. See `docs/architecture.md` for the protocol.

mod cgroup_monitor;
mod protocol;
mod socket;
mod state_file;

pub use cgroup_monitor::{CgroupMonitorError, CgroupVmMonitor};
pub use protocol::{CheckpointRequest, LeaseKey, Refusal, Reply, Request, MAX_REQUEST_BYTES};
pub use socket::{BrokerClient, BrokerServer, ClientError};

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::device::{
    DeviceAssignment, DeviceAssignmentError, DeviceAssignmentLedger, DeviceDescriptor,
    DeviceHealth, HostDemandId, PreemptionAction, PreemptionError,
};
use state_file::{Snapshot, StateFile};

/// What a UID may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// Reserve, poll, and release the devices of this VM only.
    Launcher {
        /// Unique among all VMs that use the broker.
        vm_id: u64,
    },
    /// Demand devices for the host and read their state. This role cannot give a device
    /// back or to a VM.
    HostDemand,
    /// End the host's use of a device, or choose the VM that takes it over, and read its
    /// state. It cannot demand a device. A UID with both host roles has the authority of both.
    HostUse,
    /// Confirm that a demanded device is quiesced.
    Adapter,
}

/// The roles of each UID. A UID that is not listed may do nothing, including root.
#[derive(Debug, Default)]
pub struct PeerPolicy {
    roles: BTreeMap<u32, BTreeSet<Role>>,
}

/// A policy entry would make an identity ambiguous.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyError {
    /// The kernel reports this UID for every user it cannot map, or it is no user.
    UnmappedUid(u32),
    /// Another UID already launches this VM.
    VmAlreadyGranted(u64),
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "invalid broker policy: {self:?}")
    }
}

impl std::error::Error for PolicyError {}

impl PeerPolicy {
    /// Linux's default `kernel.overflowuid`.
    const OVERFLOW_UID: u32 = 65534;

    /// Adds one role to a UID.
    pub fn allow(mut self, uid: u32, role: Role) -> Result<Self, PolicyError> {
        if uid == Self::OVERFLOW_UID || uid == u32::MAX {
            return Err(PolicyError::UnmappedUid(uid));
        }
        if let Role::Launcher { vm_id } = role {
            let mut others = self.roles.iter().filter(|(other, _)| **other != uid);
            if others.any(|(_, roles)| roles.contains(&role)) {
                return Err(PolicyError::VmAlreadyGranted(vm_id));
            }
        }
        self.roles.entry(uid).or_default().insert(role);
        Ok(self)
    }

    fn check(&self, uid: u32, request: &Request) -> Result<(), Refusal> {
        let roles = self.roles.get(&uid).ok_or(Refusal::Unauthorized)?;
        let allowed = match request {
            Request::Reserve { vm_id, .. }
            | Request::Release { vm_id, .. }
            | Request::Abandon { vm_id, .. }
            | Request::Lease { vm_id }
            | Request::Poll { vm_id, .. }
            | Request::Checkpoint { vm_id, .. } => {
                roles.contains(&Role::Launcher { vm_id: *vm_id })
            }
            Request::Demand { .. } => roles.contains(&Role::HostDemand),
            Request::AllowTakeover { .. } | Request::End { .. } => roles.contains(&Role::HostUse),
            Request::Status { .. } => [Role::HostDemand, Role::HostUse, Role::Adapter]
                .iter()
                .any(|role| roles.contains(role)),
            Request::Confirm { .. } => roles.contains(&Role::Adapter),
        };
        allowed.then_some(()).ok_or(Refusal::Forbidden)
    }
}

/// What is known about the process of a VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmEvidence {
    /// No process of the VM exists that can still use its devices.
    Exited,
    /// The VM is running.
    Running,
    /// Neither is certain. Devices stay held.
    Unknown,
}

/// The broker's own way to observe VMs, independent of what a launcher claims.
pub trait VmMonitor: Send {
    /// Reports on one VM.
    ///
    /// Called with the broker locked, so it must answer quickly and must not call the
    /// broker. Return [`VmEvidence::Exited`] only if it is certain. A missing process
    /// record, for example, is [`VmEvidence::Unknown`]. If this panics, the broker
    /// refuses every later request.
    fn evidence(&mut self, vm_id: u64) -> VmEvidence;
}

/// A broker or its server could not start.
#[derive(Debug)]
pub enum BrokerError {
    /// A file or socket operation failed.
    Io(std::io::Error),
    /// Another user could replace files in this directory.
    UnsafeDirectory(PathBuf),
    /// Another broker uses this state or socket.
    AlreadyRunning,
    /// [`Broker::initialize`] found earlier state. Use [`Broker::recover`].
    StateExists,
    /// [`Broker::recover`] found no state. VMs may be running with devices.
    StateMissing,
    /// The state is damaged or names a device that is not in the inventory.
    InvalidState,
    /// The inventory is invalid.
    Inventory(DeviceAssignmentError),
}

impl std::fmt::Display for BrokerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "device broker cannot start: {self:?}")
    }
}

impl std::error::Error for BrokerError {}

impl From<std::io::Error> for BrokerError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// The host's hold on one device.
struct Hold {
    /// Identity on the wire. Unlike `id`, it is unique across restarts.
    demand: u64,
    id: HostDemandId,
    /// VM that owned the device when it was demanded.
    preempted: Option<u64>,
    /// VM that the host allows to take the device over.
    takeover: Option<u64>,
}

/// The broker's record of one reservation. The ledger has its devices.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Lease {
    /// Unique across restarts, unlike the key, which the launcher chooses.
    generation: u64,
    key: LeaseKey,
    /// The monitor reported the VM as running under this lease.
    observed: bool,
}

struct State {
    ledger: DeviceAssignmentLedger,
    leases: BTreeMap<u64, Lease>,
    holds: BTreeMap<String, Hold>,
    next_demand: u64,
    next_generation: u64,
    monitor: Box<dyn VmMonitor>,
    file: StateFile,
    /// Memory may be ahead of the saved state, so neither can be trusted.
    failed: bool,
}

/// Decides every request on the devices of one host, one at a time.
pub struct Broker {
    policy: PeerPolicy,
    /// The only owner of leases, demands, and confirmations. Each request holds this lock
    /// from its checks until its change is saved, so a confirmation and a reservation
    /// cannot interleave.
    state: Mutex<State>,
}

impl Broker {
    /// Starts with no leases and creates the state file.
    ///
    /// The caller asserts that no VM is using any device in the inventory, for example
    /// because the host has just booted. Refused if the file exists.
    pub fn initialize(
        state: PathBuf,
        policy: PeerPolicy,
        inventory: Vec<DeviceDescriptor>,
        monitor: Box<dyn VmMonitor>,
    ) -> Result<Self, BrokerError> {
        let file = StateFile::lock(state)?;
        if file.exists()? {
            return Err(BrokerError::StateExists);
        }
        Self::restore(file, Snapshot::default(), policy, inventory, monitor)
    }

    /// Continues from the state of an earlier broker.
    ///
    /// Every lease is kept without checking whether its VM still runs. Every demand is
    /// kept under a new identity, with its stop due and its confirmation dropped. The
    /// inventory must list every device that is held; report one that is gone as
    /// [`DeviceHealth::Unavailable`].
    pub fn recover(
        state: PathBuf,
        policy: PeerPolicy,
        inventory: Vec<DeviceDescriptor>,
        monitor: Box<dyn VmMonitor>,
    ) -> Result<Self, BrokerError> {
        let file = StateFile::lock(state)?;
        let snapshot = file.load()?;
        Self::restore(file, snapshot, policy, inventory, monitor)
    }

    fn restore(
        file: StateFile,
        snapshot: Snapshot,
        policy: PeerPolicy,
        inventory: Vec<DeviceDescriptor>,
        monitor: Box<dyn VmMonitor>,
    ) -> Result<Self, BrokerError> {
        let mut state = State {
            ledger: DeviceAssignmentLedger::new(inventory).map_err(BrokerError::Inventory)?,
            leases: BTreeMap::new(),
            holds: BTreeMap::new(),
            next_demand: snapshot.next_demand,
            next_generation: snapshot.next_generation,
            monitor,
            file,
            failed: false,
        };
        for (vm_id, (lease, devices)) in snapshot.leases {
            // Adds only known devices without an owner, so a gap means bad state.
            if state.ledger.retain_unowned(vm_id, &devices) != devices {
                return Err(BrokerError::InvalidState);
            }
            state.leases.insert(vm_id, lease);
        }
        for device_id in snapshot.demanded {
            state
                .hold(&device_id, Duration::ZERO)
                .map_err(|_| BrokerError::InvalidState)?;
        }
        state.save()?;
        Ok(Self {
            policy,
            state: Mutex::new(state),
        })
    }

    /// Decides one request of the peer with this UID.
    ///
    /// [`BrokerServer`] passes the UID recorded by the kernel. Any other caller must
    /// authenticate the peer itself.
    pub fn handle(&self, uid: u32, request: &Request) -> Result<Reply, Refusal> {
        self.policy.check(uid, request)?;
        self.change(|state| state.apply(request))
    }

    /// Records a health observation made by the broker's own process.
    ///
    /// Only new reservations depend on it. It takes no device from a VM.
    pub fn set_health(&self, device_id: &str, health: DeviceHealth) -> Result<(), Refusal> {
        self.change(|state| Ok(state.ledger.set_health(device_id, health)?))
    }

    fn knows(&self, uid: u32) -> bool {
        self.policy.roles.contains_key(&uid)
    }

    /// Runs one operation under the lock and saves its effect before returning.
    fn change<T>(
        &self,
        operation: impl FnOnce(&mut State) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        // A poisoned lock means that an operation ended halfway.
        let mut state = self.state.lock().map_err(|_| Refusal::Unavailable)?;
        if state.failed {
            return Err(Refusal::Unavailable);
        }
        let before = state.snapshot();
        let result = operation(&mut state);
        if state.snapshot() != before && state.save().is_err() {
            state.failed = true;
            return Err(Refusal::Unavailable);
        }
        result
    }
}

impl State {
    fn apply(&mut self, request: &Request) -> Result<Reply, Refusal> {
        match request {
            Request::Reserve {
                vm_id,
                key,
                devices,
            } => self.reserve(*vm_id, key, devices),
            Request::Release {
                vm_id,
                key,
                generation,
            } => self.give_up(*vm_id, key, *generation, true),
            Request::Abandon {
                vm_id,
                key,
                generation,
            } => self.give_up(*vm_id, key, *generation, false),
            Request::Lease { vm_id } => self.running_lease(*vm_id),
            Request::Poll { vm_id, generation } => self.poll(*vm_id, *generation),
            Request::Checkpoint {
                vm_id,
                device_id,
                demand,
                outcome,
            } => {
                let id = self.demanded(device_id, *demand)?.id;
                // The ledger also checks that the demand preempts this VM.
                let now = Instant::now();
                self.ledger
                    .report_checkpoint(device_id, *vm_id, id, *outcome, now)?;
                Ok(Reply::Done)
            }
            Request::Demand {
                device_id,
                grace_ms,
            } => {
                let demand = self.hold(device_id, Duration::from_millis(*grace_ms))?;
                Ok(Reply::Demand {
                    demand,
                    vm_id: self.ledger.owner(device_id),
                })
            }
            Request::Status { device_id } => self.status(device_id),
            Request::Confirm { device_id, demand } => self.confirm(device_id, *demand),
            Request::AllowTakeover {
                device_id,
                demand,
                vm_id,
            } => {
                self.demanded(device_id, *demand)?;
                if !self.ledger.is_host_ready(device_id) {
                    return Err(Refusal::HostNotReady);
                }
                if let Some(hold) = self.holds.get_mut(device_id) {
                    hold.takeover = Some(*vm_id);
                }
                Ok(Reply::Done)
            }
            Request::End { device_id, demand } => {
                self.demanded(device_id, *demand)?;
                self.ledger.end_host_use(device_id)?;
                self.holds.remove(device_id);
                Ok(Reply::Done)
            }
        }
    }

    fn reserve(
        &mut self,
        vm_id: u64,
        key: &LeaseKey,
        devices: &[DeviceAssignment],
    ) -> Result<Reply, Refusal> {
        if devices.is_empty() {
            return Err(Refusal::Malformed);
        }
        if let Some(current) = self.leases.get(&vm_id) {
            if self.ledger.assignments_for(vm_id) != Some(devices) {
                return Err(Refusal::VmBusy);
            }
            if current.key == *key {
                return Ok(self.lease(vm_id));
            }
            return match self.observe(vm_id) {
                VmEvidence::Running => Ok(self.lease(vm_id)),
                VmEvidence::Unknown => Err(Refusal::VmMayBeRunning),
                // The ledger keeps the devices and any demand on them.
                VmEvidence::Exited => self.start_lease(vm_id, key),
            };
        }
        // Checked first, so that a refusal leaves the ledger unchanged.
        self.next_generation
            .checked_add(1)
            .ok_or(Refusal::Unavailable)?;
        let takeovers: Vec<HostDemandId> = self
            .holds
            .values()
            .filter(|hold| hold.takeover == Some(vm_id))
            .map(|hold| hold.id)
            .collect();
        self.ledger
            .assign_from_host(vm_id, devices.to_vec(), &takeovers)?;
        for device in devices {
            self.holds.remove(&device.device_id);
        }
        self.start_lease(vm_id, key)
    }

    /// Records a lease with a new generation, in place of any earlier one of the VM.
    fn start_lease(&mut self, vm_id: u64, key: &LeaseKey) -> Result<Reply, Refusal> {
        let generation = self.next_generation;
        self.next_generation = generation.checked_add(1).ok_or(Refusal::Unavailable)?;
        self.leases.insert(
            vm_id,
            Lease {
                generation,
                key: key.clone(),
                observed: false,
            },
        );
        Ok(self.lease(vm_id))
    }

    /// Ends a lease whose VM ran and exited, or one whose VM was never seen running.
    fn give_up(
        &mut self,
        vm_id: u64,
        key: &LeaseKey,
        generation: u64,
        ran: bool,
    ) -> Result<Reply, Refusal> {
        let lease = self.leases.get(&vm_id).ok_or(Refusal::NoLease)?;
        if (lease.generation, &lease.key) != (generation, key) {
            return Err(Refusal::LeaseMismatch);
        }
        let observed = lease.observed;
        if self.observe(vm_id) != VmEvidence::Exited {
            return Err(Refusal::VmMayBeRunning);
        }
        match (ran, observed) {
            (true, false) => return Err(Refusal::VmNeverObserved),
            (false, true) => return Err(Refusal::VmWasObserved),
            _ => {}
        }
        self.ledger.release(vm_id)?;
        self.leases.remove(&vm_id);
        Ok(Reply::Done)
    }

    /// Asks the monitor about a VM and remembers for its lease that it ran.
    fn observe(&mut self, vm_id: u64) -> VmEvidence {
        let evidence = self.monitor.evidence(vm_id);
        if evidence == VmEvidence::Running {
            if let Some(lease) = self.leases.get_mut(&vm_id) {
                lease.observed = true;
            }
        }
        evidence
    }

    /// Shows a lease only for adoption. A new launch must not continue an old one.
    fn running_lease(&mut self, vm_id: u64) -> Result<Reply, Refusal> {
        if !self.leases.contains_key(&vm_id) {
            return Ok(Reply::NoLease);
        }
        match self.observe(vm_id) {
            VmEvidence::Running => Ok(self.lease(vm_id)),
            VmEvidence::Exited => Ok(Reply::NoLease),
            VmEvidence::Unknown => Err(Refusal::VmMayBeRunning),
        }
    }

    fn lease(&self, vm_id: u64) -> Reply {
        match (self.leases.get(&vm_id), self.ledger.assignments_for(vm_id)) {
            (Some(lease), Some(devices)) => Reply::Lease {
                generation: lease.generation,
                key: lease.key.clone(),
                devices: devices.to_vec(),
            },
            _ => Reply::NoLease,
        }
    }

    fn poll(&mut self, vm_id: u64, generation: u64) -> Result<Reply, Refusal> {
        let lease = self.leases.get(&vm_id).ok_or(Refusal::NoLease)?;
        if lease.generation != generation {
            return Err(Refusal::LeaseMismatch);
        }
        if !lease.observed {
            self.observe(vm_id);
        }
        let devices = self
            .ledger
            .assignments_for(vm_id)
            .ok_or(Refusal::NoLease)?
            .to_vec();
        let now = Instant::now();
        let mut requests = Vec::new();
        for DeviceAssignment { device_id, .. } in devices {
            let Some(hold) = self.holds.get(&device_id) else {
                continue;
            };
            // The ledger asks for a stop once. Every other answer than a checkpoint
            // means that the stop is still due, because the VM still has its lease.
            match self.ledger.poll_host_demand(&device_id, now)? {
                PreemptionAction::AwaitCheckpoint { deadline } => {
                    let remaining = deadline.saturating_duration_since(now).as_millis();
                    requests.push(CheckpointRequest {
                        device_id,
                        demand: hold.demand,
                        remaining_ms: remaining.try_into().unwrap_or(0),
                    });
                }
                _ => return Ok(Reply::Stop { generation }),
            }
        }
        Ok(if requests.is_empty() {
            Reply::Continue { generation }
        } else {
            Reply::Checkpoint {
                generation,
                requests,
            }
        })
    }

    /// Demands a device, or repeats the demand, and returns its identity on the wire.
    fn hold(&mut self, device_id: &str, grace: Duration) -> Result<u64, Refusal> {
        if grace > crate::device::MAX_CHECKPOINT_GRACE {
            return Err(Refusal::GraceTooLong);
        }
        if let Some(hold) = self.holds.get_mut(device_id) {
            // The host wants the device again, so no VM may take it.
            hold.takeover = None;
            if self.ledger.is_host_ready(device_id) {
                // An end or a takeover of the earlier use may still arrive and must not
                // match. No VM had the device since, so its confirmation stays valid.
                let demand = self.next_demand;
                self.next_demand = demand.checked_add(1).ok_or(Refusal::Unavailable)?;
                hold.demand = demand;
            }
            return Ok(hold.demand);
        }
        let demand = self.next_demand;
        let next_demand = demand.checked_add(1).ok_or(Refusal::Unavailable)?;
        let (id, preempted) = if self.ledger.owner(device_id).is_some() {
            let record = self
                .ledger
                .demand_for_host(device_id, grace, Instant::now())?;
            (record.id, Some(record.vm_id))
        } else {
            (self.ledger.reserve_idle_for_host(device_id)?, None)
        };
        self.next_demand = next_demand;
        self.holds.insert(
            device_id.to_owned(),
            Hold {
                demand,
                id,
                preempted,
                takeover: None,
            },
        );
        Ok(demand)
    }

    fn status(&self, device_id: &str) -> Result<Reply, Refusal> {
        self.ledger
            .health(device_id)
            .ok_or(Refusal::UnknownDevice)?;
        let owner = self.ledger.owner(device_id);
        let Some(&Hold {
            demand, takeover, ..
        }) = self.holds.get(device_id)
        else {
            return Ok(owner.map_or(Reply::Free, |vm_id| Reply::Assigned { vm_id }));
        };
        Ok(match (owner, takeover) {
            (Some(vm_id), _) => Reply::AwaitingVm { demand, vm_id },
            (None, _) if !self.ledger.is_host_ready(device_id) => {
                Reply::AwaitingQuiescence { demand }
            }
            (None, Some(vm_id)) => Reply::TakeoverAllowed { demand, vm_id },
            (None, None) => Reply::HostReady { demand },
        })
    }

    /// Stricter than the ledger, which accepts a confirmation while the preempted VM still
    /// owns the device.
    ///
    /// Once no VM owns a demanded device, none can reserve it before the demand is confirmed
    /// and [`Role::HostUse`] ends it or allows a takeover. A later demand has another identity.
    fn confirm(&mut self, device_id: &str, demand: u64) -> Result<Reply, Refusal> {
        let hold = self.demanded(device_id, demand)?;
        let (id, preempted) = (hold.id, hold.preempted);
        if self.ledger.owner(device_id).is_some() {
            return Err(Refusal::VmMayBeRunning);
        }
        match preempted {
            Some(vm_id) => self.ledger.confirm_quiesced(device_id, vm_id, id)?,
            None => self.ledger.confirm_idle_quiesced(device_id, id)?,
        }
        Ok(Reply::Done)
    }

    fn demanded(&self, device_id: &str, demand: u64) -> Result<&Hold, Refusal> {
        self.holds
            .get(device_id)
            .filter(|hold| hold.demand == demand)
            .ok_or(Refusal::DemandMismatch)
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            next_demand: self.next_demand,
            next_generation: self.next_generation,
            leases: self
                .leases
                .iter()
                .map(|(vm_id, lease)| {
                    let devices = self.ledger.assignments_for(*vm_id).unwrap_or_default();
                    (*vm_id, (lease.clone(), devices.to_vec()))
                })
                .collect(),
            demanded: self.holds.keys().cloned().collect(),
        }
    }

    fn save(&self) -> std::io::Result<()> {
        self.file.save(&self.snapshot())
    }
}

impl From<DeviceAssignmentError> for Refusal {
    fn from(error: DeviceAssignmentError) -> Self {
        match error {
            DeviceAssignmentError::UnknownDevice(_) => Self::UnknownDevice,
            DeviceAssignmentError::DeviceNotReady { .. } => Self::DeviceNotReady,
            DeviceAssignmentError::AlreadyAssigned { .. } => Self::DeviceBusy,
            DeviceAssignmentError::ReservedForHost(_) => Self::HostReserved,
            DeviceAssignmentError::VmAlreadyHasDevices(_) => Self::VmBusy,
            DeviceAssignmentError::VmHasNoDevices(_) => Self::NoLease,
            DeviceAssignmentError::DuplicateDevice(_)
            | DeviceAssignmentError::InvalidDeviceId(_)
            | DeviceAssignmentError::DuplicateGuestDevice(_) => Self::Malformed,
            _ => Self::Unavailable,
        }
    }
}

impl From<PreemptionError> for Refusal {
    fn from(error: PreemptionError) -> Self {
        match error {
            PreemptionError::GraceTooLong(_) => Self::GraceTooLong,
            PreemptionError::UnknownDevice(_) => Self::UnknownDevice,
            PreemptionError::NoActiveDemand(_) | PreemptionError::ConfirmationMismatch(_) => {
                Self::DemandMismatch
            }
            PreemptionError::CheckpointClosed(_) => Self::CheckpointClosed,
            PreemptionError::HostNotReady(_) => Self::HostNotReady,
            _ => Self::Unavailable,
        }
    }
}
