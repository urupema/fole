// SPDX-License-Identifier: BSD-3-Clause

//! Consumer-reported device inventory, exclusive assignment, and host-priority
//! preemption contracts.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// Consumer-reported operational health for one assignable device resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceHealth {
    /// The consumer reports that assignment may be attempted.
    Ready,
    /// The device is temporarily unavailable.
    Unavailable,
    /// The device or its provider reports a fault.
    Faulted,
    /// The consumer cannot establish current health.
    Unknown,
}

/// One assignable resource discovered and named by the consuming application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceDescriptor {
    /// Stable inventory identity for this assignable resource.
    pub device_id: String,
    /// Last health state supplied by the consumer or device provider.
    pub health: DeviceHealth,
}

/// Exclusive assignment of one inventory resource to one guest device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceAssignment {
    /// Stable inventory identity supplied by the consumer.
    pub device_id: String,
    /// Stable guest-visible device identity.
    pub guest_device_id: String,
}

/// Device inventory or assignment violates an identity, readiness, or ownership rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceAssignmentError {
    /// An inventory device identity appears more than once.
    DuplicateDevice(String),
    /// An inventory or assignment identity is empty or cannot be serialized.
    InvalidDeviceId(String),
    /// The device is absent from the consumer-owned inventory.
    UnknownDevice(String),
    /// The consumer-reported health does not allow a new assignment.
    DeviceNotReady {
        /// Stable inventory identity for the device.
        device_id: String,
        /// Current consumer-reported status.
        health: DeviceHealth,
    },
    /// Another VM currently owns the device.
    AlreadyAssigned {
        /// Stable inventory identity for the device.
        device_id: String,
        /// Current VM owner.
        vm_id: u64,
    },
    /// The host demanded the device and has not ended its use.
    ReservedForHost(String),
    /// The VM does not currently own the device in the ledger.
    NotOwnedByVm {
        /// Stable inventory identity for the device.
        device_id: String,
        /// VM that needs the device.
        vm_id: u64,
        /// Current VM owner, if any.
        owner_vm_id: Option<u64>,
    },
    /// A VM requested a guest identity different from its ledger assignment.
    GuestIdentityMismatch {
        /// Stable inventory identity for the device.
        device_id: String,
        /// Guest identity configured by the manager.
        requested_guest_device_id: String,
        /// Guest identity recorded by the device ledger.
        assigned_guest_device_id: String,
    },
    /// A guest device identity is duplicated in one assignment request.
    DuplicateGuestDevice(String),
    /// A VM must release its current assignment set before replacing it.
    VmAlreadyHasDevices(u64),
    /// The VM has no assignment set to release.
    VmHasNoDevices(u64),
}

impl std::fmt::Display for DeviceAssignmentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "device assignment failed: {self:?}")
    }
}

impl std::error::Error for DeviceAssignmentError {}

/// Longest checkpoint window a host demand may give a guest.
pub const MAX_CHECKPOINT_GRACE: Duration = Duration::from_secs(5);

/// Identifies one host demand so a late confirmation cannot satisfy a newer one.
///
/// Identities are unique within one ledger instance and are not persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostDemandId(u64);

/// One accepted host demand for a device owned by a guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostDemand {
    /// Identity the adapter must return when confirming quiescence.
    pub id: HostDemandId,
    /// VM that owned the device when the host first demanded it.
    pub vm_id: u64,
    /// Fixed monotonic instant by which the guest must be stopped.
    pub deadline: Instant,
}

/// What the consumer must do next for one demanded device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreemptionAction {
    /// The guest may still checkpoint. Poll again no later than the deadline.
    AwaitCheckpoint {
        /// Fixed monotonic deadline of the demand.
        deadline: Instant,
    },
    /// Stop this VM now. Returned once per demand; the consumer owns retries.
    StopGuest {
        /// VM that must be stopped.
        vm_id: u64,
    },
    /// The stop was already requested, or no VM owned the device when the host
    /// reserved it. The host must keep waiting for the adapter.
    AwaitQuiescence,
    /// The adapter confirmed that the host may use the device.
    HostReady,
}

/// A guest's answer to a checkpoint request, relayed by the consumer.
///
/// Fole cannot verify it. It can only shorten the guest's own grace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointOutcome {
    /// The guest reports that its work is saved.
    Saved,
    /// The guest will not or cannot checkpoint. Unsaved work is lost.
    Refused,
}

/// A preemption request violates the grace, identity, or ordering rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreemptionError {
    /// The requested grace exceeds [`MAX_CHECKPOINT_GRACE`].
    GraceTooLong(Duration),
    /// The deadline cannot be represented by the monotonic clock.
    DeadlineOutOfRange,
    /// The device is absent from the consumer-owned inventory.
    UnknownDevice(String),
    /// No guest owns the device, so there is nothing to preempt. Use
    /// [`DeviceAssignmentLedger::reserve_idle_for_host`] instead.
    DeviceNotAssigned(String),
    /// A VM owns the device, so it is not idle. Use
    /// [`DeviceAssignmentLedger::demand_for_host`] to preempt it. For a confirmation,
    /// a VM that it does not cover owns the device: stop and release that VM first.
    DeviceAssigned {
        /// Stable inventory identity for the device.
        device_id: String,
        /// Current VM owner.
        vm_id: u64,
    },
    /// The host already holds the device through the other kind of demand: a
    /// preemption instead of an idle reservation, or the reverse.
    AlreadyDemanded(String),
    /// The device has no host demand or idle reservation.
    NoActiveDemand(String),
    /// The confirmation or checkpoint report names another VM or another demand.
    ConfirmationMismatch(String),
    /// The checkpoint window already ended, so a report has no effect.
    CheckpointClosed(String),
    /// The deadline passed, the guest answered, a stop was requested, or the host
    /// is already ready.
    CancellationClosed(String),
    /// Host use cannot end before the adapter confirmed quiescence.
    HostNotReady(String),
}

impl std::fmt::Display for PreemptionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "device preemption failed: {self:?}")
    }
}

impl std::error::Error for PreemptionError {}

/// Validates assignment identities and uniqueness without consulting a host inventory.
pub fn validate_device_assignments(
    assignments: &[DeviceAssignment],
) -> Result<(), DeviceAssignmentError> {
    let mut devices = BTreeSet::new();
    let mut guest_devices = BTreeSet::new();
    for assignment in assignments {
        validate_id(&assignment.device_id)?;
        validate_id(&assignment.guest_device_id)?;
        if !devices.insert(assignment.device_id.as_str()) {
            return Err(DeviceAssignmentError::DuplicateDevice(
                assignment.device_id.clone(),
            ));
        }
        if !guest_devices.insert(assignment.guest_device_id.as_str()) {
            return Err(DeviceAssignmentError::DuplicateGuestDevice(
                assignment.guest_device_id.clone(),
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreemptionPhase {
    Checkpointing,
    /// The guest answered before the deadline, so the stop need not wait for it.
    StopDue,
    /// Nothing is left to ask of a guest: its stop was requested, or none owned the
    /// device. Only the adapter can make the host ready.
    AwaitingQuiescence,
    HostReady,
}

#[derive(Debug)]
struct HostDemandRecord {
    id: HostDemandId,
    /// The preempted guest's terms, or `None` for a reservation of an idle device.
    preemption: Option<HostDemand>,
    phase: PreemptionPhase,
    outcome: Option<CheckpointOutcome>,
}

impl HostDemandRecord {
    fn check_identity(
        &self,
        device_id: &str,
        vm_id: u64,
        demand_id: HostDemandId,
    ) -> Result<(), PreemptionError> {
        if self.id != demand_id || self.preemption.map(|demand| demand.vm_id) != Some(vm_id) {
            return Err(PreemptionError::ConfirmationMismatch(device_id.to_owned()));
        }
        Ok(())
    }

    fn checkpoint_open(&self, now: Instant) -> bool {
        self.phase == PreemptionPhase::Checkpointing
            && self.preemption.is_some_and(|demand| now < demand.deadline)
    }
}

/// Tracks consumer-reported inventory and exclusive ownership.
///
/// The ledger trusts health observations supplied by its consumer. It does not
/// discover hardware, configure IOMMU or host drivers, reset devices, implement
/// mediated sharing, or establish confidential processing. Provider-created
/// partitions can be modeled as distinct inventory IDs when the provider offers
/// and verifies those resources.
#[derive(Debug, Default)]
pub struct DeviceAssignmentLedger {
    inventory: BTreeMap<String, DeviceHealth>,
    owners: BTreeMap<String, u64>,
    assignments: BTreeMap<u64, Vec<DeviceAssignment>>,
    host_demands: BTreeMap<String, HostDemandRecord>,
    next_demand_id: u64,
}

impl DeviceAssignmentLedger {
    /// Creates a ledger from one consumer-supplied inventory snapshot.
    pub fn new(inventory: Vec<DeviceDescriptor>) -> Result<Self, DeviceAssignmentError> {
        let mut ledger = Self::default();
        for device in inventory {
            validate_id(&device.device_id)?;
            if ledger
                .inventory
                .insert(device.device_id.clone(), device.health)
                .is_some()
            {
                return Err(DeviceAssignmentError::DuplicateDevice(device.device_id));
            }
        }
        Ok(ledger)
    }

    /// Replaces the consumer-reported health value for a known inventory device.
    pub fn set_health(
        &mut self,
        device_id: &str,
        health: DeviceHealth,
    ) -> Result<(), DeviceAssignmentError> {
        validate_id(device_id)?;
        let current = self
            .inventory
            .get_mut(device_id)
            .ok_or_else(|| DeviceAssignmentError::UnknownDevice(device_id.to_owned()))?;
        *current = health;
        Ok(())
    }

    /// Returns the latest consumer-reported health value.
    pub fn health(&self, device_id: &str) -> Option<DeviceHealth> {
        self.inventory.get(device_id).copied()
    }

    /// Assigns all requested devices atomically if every resource is ready and free.
    pub fn assign(
        &mut self,
        vm_id: u64,
        requested: Vec<DeviceAssignment>,
    ) -> Result<(), DeviceAssignmentError> {
        self.assign_from_host(vm_id, requested, &[])
    }

    /// Like [`Self::assign`], but also takes over requested devices that the host
    /// holds through the listed demands.
    ///
    /// This lets a device-ownership broker that shares the ledger, but has no
    /// `HypervisorManager`, hand devices to a VM. Ending the host use and claiming the
    /// whole set is one step, so nothing else sharing the ledger can claim a device in
    /// between. Identities come from [`Self::demand_for_host`] or
    /// [`Self::reserve_idle_for_host`].
    ///
    /// # Caller obligations
    ///
    /// - **Host use has ended.** Listing a [`HostDemandId`] asserts that the host has
    ///   stopped using that device. The ledger does not check this. A false assertion
    ///   lets the host and a guest use the device at the same time.
    /// - **VM IDs are unique in the shared ledger.** The ledger identifies a VM only by
    ///   `vm_id`. Every manager and broker sharing it must use distinct IDs for distinct
    ///   VMs. Otherwise one VM passes ownership checks for, or releases, the devices of
    ///   another.
    /// - **Identities come from this ledger.** Another ledger instance can issue equal
    ///   ones.
    ///
    /// The ledger verifies only its own records: that each held device has a listed
    /// identity matching its current demand, that this demand was confirmed as quiesced,
    /// that the device is reported [`DeviceHealth::Ready`], and that its previous VM
    /// released it. It cannot verify the confirmation, the health report, or that the
    /// previous VM exited. It stops or starts no VM and changes no driver or device.
    ///
    /// # Errors
    ///
    /// Any refusal leaves all ownership and every host demand unchanged:
    ///
    /// - [`DeviceAssignmentError::ReservedForHost`] if the current demand on a device is
    ///   not listed or not confirmed. An ended or cancelled demand never matches a newer
    ///   one.
    /// - [`DeviceAssignmentError::AlreadyAssigned`] if a VM still owns a device. Release
    ///   it first, even if its demand is confirmed.
    /// - [`DeviceAssignmentError::VmAlreadyHasDevices`] if `vm_id` already holds devices.
    /// - [`DeviceAssignmentError::DeviceNotReady`] or
    ///   [`DeviceAssignmentError::UnknownDevice`] for a device that is not ready or not in
    ///   the inventory, and the errors of [`validate_device_assignments`].
    ///
    /// Requested devices without a demand are claimed as by [`Self::assign`]. Listed
    /// demands on devices that are not requested, or that already ended, have no effect.
    pub fn assign_from_host(
        &mut self,
        vm_id: u64,
        requested: Vec<DeviceAssignment>,
        demands: &[HostDemandId],
    ) -> Result<(), DeviceAssignmentError> {
        if self.assignments.contains_key(&vm_id) {
            return Err(DeviceAssignmentError::VmAlreadyHasDevices(vm_id));
        }
        validate_device_assignments(&requested)?;
        for assignment in &requested {
            self.check_ready(&assignment.device_id)?;
            if let Some(vm_id) = self.owners.get(&assignment.device_id) {
                return Err(DeviceAssignmentError::AlreadyAssigned {
                    device_id: assignment.device_id.clone(),
                    vm_id: *vm_id,
                });
            }
            let host_use_ends =
                self.host_demands
                    .get(&assignment.device_id)
                    .is_some_and(|record| {
                        record.phase == PreemptionPhase::HostReady && demands.contains(&record.id)
                    });
            if !host_use_ends {
                self.check_not_demanded(&assignment.device_id)?;
            }
        }

        if requested.is_empty() {
            return Ok(());
        }
        for assignment in &requested {
            self.host_demands.remove(&assignment.device_id);
            self.owners.insert(assignment.device_id.clone(), vm_id);
        }
        self.assignments.insert(vm_id, requested);
        Ok(())
    }

    /// Records one VM as the owner of the listed devices that are in the inventory and
    /// have no owner, regardless of device health and host demands.
    ///
    /// This is for a VM that may already be using them. It grants no start. Returns
    /// the entries it added, for [`Self::forget_retained`].
    pub(crate) fn retain_unowned(
        &mut self,
        vm_id: u64,
        devices: &[DeviceAssignment],
    ) -> Vec<DeviceAssignment> {
        let mut added = Vec::new();
        for device in devices {
            if self.inventory.contains_key(&device.device_id)
                && !self.owners.contains_key(&device.device_id)
            {
                self.owners.insert(device.device_id.clone(), vm_id);
                self.assignments
                    .entry(vm_id)
                    .or_default()
                    .push(device.clone());
                added.push(device.clone());
            }
        }
        added
    }

    /// Removes entries that [`Self::retain_unowned`] added for one VM, except those
    /// that another VM owns by now. It does not confirm that a device is quiesced.
    pub(crate) fn forget_retained(&mut self, vm_id: u64, added: &[DeviceAssignment]) {
        let Some(assignments) = self.assignments.get_mut(&vm_id) else {
            return;
        };
        assignments.retain(|assignment| !added.contains(assignment));
        if assignments.is_empty() {
            self.assignments.remove(&vm_id);
        }
        for device in added {
            if self.owners.get(&device.device_id) == Some(&vm_id) {
                self.owners.remove(&device.device_id);
            }
        }
    }

    /// Releases every device currently owned by one VM.
    ///
    /// A device under host demand stays blocked from assignment, and release does
    /// not confirm that it is quiesced.
    pub fn release(&mut self, vm_id: u64) -> Result<Vec<DeviceAssignment>, DeviceAssignmentError> {
        let assignments = self
            .assignments
            .remove(&vm_id)
            .ok_or(DeviceAssignmentError::VmHasNoDevices(vm_id))?;
        for assignment in &assignments {
            self.owners.remove(&assignment.device_id);
        }
        Ok(assignments)
    }

    /// Checks that one VM may use every listed device now, without changing state.
    pub(crate) fn check_vm_may_use(
        &self,
        vm_id: u64,
        assignments: &[DeviceAssignment],
    ) -> Result<(), DeviceAssignmentError> {
        validate_device_assignments(assignments)?;
        for DeviceAssignment { device_id, .. } in assignments {
            self.check_ready(device_id)?;
            self.check_owner(vm_id, device_id)?;
            self.check_not_demanded(device_id)?;
        }
        for assignment in assignments {
            self.check_assigned(vm_id, assignment)?;
        }
        Ok(())
    }

    /// Checks that the ledger records this exact assignment for one VM,
    /// regardless of device health and host demands.
    pub(crate) fn check_assigned(
        &self,
        vm_id: u64,
        requested: &DeviceAssignment,
    ) -> Result<(), DeviceAssignmentError> {
        self.check_owner(vm_id, &requested.device_id)?;
        let assigned = self
            .assignments_for(vm_id)
            .and_then(|assignments| {
                assignments
                    .iter()
                    .find(|assignment| assignment.device_id == requested.device_id)
            })
            .expect("owner map and assignment map are updated atomically");
        if assigned.guest_device_id != requested.guest_device_id {
            return Err(DeviceAssignmentError::GuestIdentityMismatch {
                device_id: requested.device_id.clone(),
                requested_guest_device_id: requested.guest_device_id.clone(),
                assigned_guest_device_id: assigned.guest_device_id.clone(),
            });
        }
        Ok(())
    }

    fn check_owner(&self, vm_id: u64, device_id: &str) -> Result<(), DeviceAssignmentError> {
        let owner_vm_id = self.owner(device_id);
        if owner_vm_id != Some(vm_id) {
            return Err(DeviceAssignmentError::NotOwnedByVm {
                device_id: device_id.to_owned(),
                vm_id,
                owner_vm_id,
            });
        }
        Ok(())
    }

    fn check_ready(&self, device_id: &str) -> Result<(), DeviceAssignmentError> {
        match self.health(device_id) {
            Some(DeviceHealth::Ready) => Ok(()),
            Some(health) => Err(DeviceAssignmentError::DeviceNotReady {
                device_id: device_id.to_owned(),
                health,
            }),
            None => Err(DeviceAssignmentError::UnknownDevice(device_id.to_owned())),
        }
    }

    fn check_not_demanded(&self, device_id: &str) -> Result<(), DeviceAssignmentError> {
        if self.host_demands.contains_key(device_id) {
            return Err(DeviceAssignmentError::ReservedForHost(device_id.to_owned()));
        }
        Ok(())
    }

    /// Returns the current exclusive owner of a device, if assigned.
    pub fn owner(&self, device_id: &str) -> Option<u64> {
        self.owners.get(device_id).copied()
    }

    /// Returns one VM's device assignment set.
    pub fn assignments_for(&self, vm_id: u64) -> Option<&[DeviceAssignment]> {
        self.assignments.get(&vm_id).map(Vec::as_slice)
    }
}

/// Host-priority preemption of guest-owned devices, and reservation of idle ones.
///
/// This is bookkeeping only. It never contacts a guest, VM, driver, or device.
/// The consumer relays the checkpoint request, polls, and stops the guest. The
/// provider adapter performs PCI detach or hot-unplug, driver handling, and
/// device reset or memory clearing as its hardware requires, then confirms.
/// The ledger trusts that confirmation and cannot verify it. No GPU memory
/// confidentiality or hardware safety follows from [`PreemptionAction::HostReady`].
///
/// Callers supply `now` from [`Instant::now`] at the time of each call. Demands
/// are held in memory only.
impl DeviceAssignmentLedger {
    /// Records that the host wants a device and fixes the checkpoint deadline.
    ///
    /// Repeating a demand returns the original one unchanged, whatever valid
    /// grace is supplied. Until host use ends, the device cannot be assigned.
    ///
    /// A device that no VM owns is refused with
    /// [`PreemptionError::DeviceNotAssigned`]. Hold it with
    /// [`Self::reserve_idle_for_host`], under the same ledger lock so that no VM can
    /// claim it in between.
    pub fn demand_for_host(
        &mut self,
        device_id: &str,
        grace: Duration,
        now: Instant,
    ) -> Result<HostDemand, PreemptionError> {
        if grace > MAX_CHECKPOINT_GRACE {
            return Err(PreemptionError::GraceTooLong(grace));
        }
        if let Some(record) = self.host_demands.get(device_id) {
            return record
                .preemption
                .ok_or_else(|| PreemptionError::AlreadyDemanded(device_id.to_owned()));
        }
        if !self.inventory.contains_key(device_id) {
            return Err(PreemptionError::UnknownDevice(device_id.to_owned()));
        }
        let vm_id = self
            .owner(device_id)
            .ok_or_else(|| PreemptionError::DeviceNotAssigned(device_id.to_owned()))?;
        let demand = HostDemand {
            id: HostDemandId(self.next_demand_id),
            vm_id,
            deadline: now
                .checked_add(grace)
                .ok_or(PreemptionError::DeadlineOutOfRange)?,
        };
        self.next_demand_id += 1;
        self.host_demands.insert(
            device_id.to_owned(),
            HostDemandRecord {
                id: demand.id,
                preemption: Some(demand),
                phase: PreemptionPhase::Checkpointing,
                outcome: None,
            },
        );
        Ok(demand)
    }

    /// Holds a device that no VM owns for the host, so that no VM can claim it.
    ///
    /// Use this when the owner needs a device, such as the desktop's GPU, that is
    /// currently idle. It is a host demand without a guest to preempt: there is no
    /// checkpoint or stop, and [`Self::poll_host_demand`] returns
    /// [`PreemptionAction::AwaitQuiescence`] until [`Self::confirm_idle_quiesced`].
    /// Having no owner is not evidence that the device is quiesced.
    ///
    /// The hold does not expire and cannot be cancelled, because an adapter may
    /// already be preparing the device. It ends only after a confirmation, through
    /// [`Self::end_host_use`], [`Self::assign_from_host`], or
    /// `HypervisorManager::reserve_devices_from_host`.
    /// Repeating it returns the original identity.
    pub fn reserve_idle_for_host(
        &mut self,
        device_id: &str,
    ) -> Result<HostDemandId, PreemptionError> {
        if let Some(record) = self.host_demands.get(device_id) {
            return match record.preemption {
                None => Ok(record.id),
                Some(_) => Err(PreemptionError::AlreadyDemanded(device_id.to_owned())),
            };
        }
        if !self.inventory.contains_key(device_id) {
            return Err(PreemptionError::UnknownDevice(device_id.to_owned()));
        }
        self.check_idle(device_id)?;
        let id = HostDemandId(self.next_demand_id);
        self.next_demand_id += 1;
        self.host_demands.insert(
            device_id.to_owned(),
            HostDemandRecord {
                id,
                preemption: None,
                phase: PreemptionPhase::AwaitingQuiescence,
                outcome: None,
            },
        );
        Ok(id)
    }

    /// Records the adapter's statement that a device held by
    /// [`Self::reserve_idle_for_host`] is quiesced and safe for host use.
    ///
    /// Refused with [`PreemptionError::DeviceAssigned`] while a VM owns the device.
    /// That happens if a manager recovers a live VM that was using it: stop and
    /// release that VM, and then have the adapter check the device again.
    /// Repeating a matching confirmation has no further effect.
    pub fn confirm_idle_quiesced(
        &mut self,
        device_id: &str,
        demand_id: HostDemandId,
    ) -> Result<(), PreemptionError> {
        let record = self.host_demand_mut(device_id)?;
        if record.id != demand_id || record.preemption.is_some() {
            return Err(PreemptionError::ConfirmationMismatch(device_id.to_owned()));
        }
        self.check_idle(device_id)?;
        self.host_demand_mut(device_id)?.phase = PreemptionPhase::HostReady;
        Ok(())
    }

    /// Returns the next action for one demanded device.
    ///
    /// The first poll at or after the deadline, or after an accepted
    /// [`Self::report_checkpoint`], returns
    /// [`PreemptionAction::StopGuest`]; later polls do not repeat it. The ledger
    /// has no timer, so the stop is only as timely as the consumer's polling.
    pub fn poll_host_demand(
        &mut self,
        device_id: &str,
        now: Instant,
    ) -> Result<PreemptionAction, PreemptionError> {
        let record = self.host_demand_mut(device_id)?;
        let checkpoint_open = record.checkpoint_open(now);
        Ok(match (record.phase, record.preemption) {
            (PreemptionPhase::HostReady, _) => PreemptionAction::HostReady,
            (PreemptionPhase::AwaitingQuiescence, _) | (_, None) => {
                PreemptionAction::AwaitQuiescence
            }
            (_, Some(HostDemand { deadline, .. })) if checkpoint_open => {
                PreemptionAction::AwaitCheckpoint { deadline }
            }
            (_, Some(HostDemand { vm_id, .. })) => {
                record.phase = PreemptionPhase::AwaitingQuiescence;
                PreemptionAction::StopGuest { vm_id }
            }
        })
    }

    /// Records the guest's answer to the checkpoint request and ends its grace.
    ///
    /// Strictly before the deadline, the first report naming the current demand
    /// is accepted and makes the stop due at the next poll, whatever the outcome.
    /// It is final and closes cancellation. A later report is refused with
    /// [`PreemptionError::CheckpointClosed`]. A report never makes the host ready,
    /// changes ownership, or extends the deadline.
    ///
    /// If one VM owns several demanded devices, wait until all of its work is
    /// saved before reporting any of them, because the stop ends the whole VM.
    pub fn report_checkpoint(
        &mut self,
        device_id: &str,
        vm_id: u64,
        demand_id: HostDemandId,
        outcome: CheckpointOutcome,
        now: Instant,
    ) -> Result<(), PreemptionError> {
        let record = self.host_demand_mut(device_id)?;
        record.check_identity(device_id, vm_id, demand_id)?;
        if !record.checkpoint_open(now) {
            return Err(PreemptionError::CheckpointClosed(device_id.to_owned()));
        }
        record.outcome = Some(outcome);
        record.phase = PreemptionPhase::StopDue;
        Ok(())
    }

    /// Returns the accepted checkpoint report of the active demand, if any.
    ///
    /// `None` once the stop is due means that no answer arrived in time, so the
    /// guest's work must be treated as unsaved.
    pub fn checkpoint_outcome(&self, device_id: &str) -> Option<CheckpointOutcome> {
        self.host_demands
            .get(device_id)
            .and_then(|record| record.outcome)
    }

    /// Records the adapter's statement that the device is quiesced and safe for
    /// host use.
    ///
    /// A guest checkpoint or VM exit alone is not sufficient grounds to call
    /// this. Confirming during the grace period avoids the forced stop.
    /// Repeating a matching confirmation has no further effect.
    ///
    /// Refused with [`PreemptionError::DeviceAssigned`] while a VM other than the
    /// preempted one owns the device. That happens if a manager recovers a live VM
    /// that was using it: stop and release that VM, and then have the adapter check
    /// the device again.
    pub fn confirm_quiesced(
        &mut self,
        device_id: &str,
        vm_id: u64,
        demand_id: HostDemandId,
    ) -> Result<(), PreemptionError> {
        let record = self.host_demand_mut(device_id)?;
        record.check_identity(device_id, vm_id, demand_id)?;
        // The preempted VM may still own it, but the confirmation covers no other VM.
        if self.owner(device_id) != Some(vm_id) {
            self.check_idle(device_id)?;
        }
        self.host_demand_mut(device_id)?.phase = PreemptionPhase::HostReady;
        Ok(())
    }

    /// Withdraws a demand strictly before its deadline, leaving ownership as is.
    ///
    /// Refused once the stop is due, even if no poll has returned it yet,
    /// and once the host is ready.
    pub fn cancel_host_demand(
        &mut self,
        device_id: &str,
        now: Instant,
    ) -> Result<(), PreemptionError> {
        let record = self.host_demand_mut(device_id)?;
        if !record.checkpoint_open(now) {
            return Err(PreemptionError::CancellationClosed(device_id.to_owned()));
        }
        self.host_demands.remove(device_id);
        Ok(())
    }

    /// Returns whether an adapter confirmed the current demand for host use.
    ///
    /// Unassigned devices without a demand return `false`: this reports only
    /// grants made by the preemption protocol.
    pub fn is_host_ready(&self, device_id: &str) -> bool {
        self.host_demands
            .get(device_id)
            .is_some_and(|record| record.phase == PreemptionPhase::HostReady)
    }

    /// Ends confirmed host use and lifts the assignment block.
    ///
    /// Guest ownership is unchanged. The consumer must ensure that the host
    /// stopped using the device before calling this.
    pub fn end_host_use(&mut self, device_id: &str) -> Result<(), PreemptionError> {
        if self.host_demand_mut(device_id)?.phase != PreemptionPhase::HostReady {
            return Err(PreemptionError::HostNotReady(device_id.to_owned()));
        }
        self.host_demands.remove(device_id);
        Ok(())
    }

    /// Returns the VM that must be stopped for the active demand on a device: the
    /// preempted one, or for an idle reservation any VM recovered as its owner since.
    pub(crate) fn demanded_vm(&self, device_id: &str) -> Option<u64> {
        match self.host_demands.get(device_id)?.preemption {
            Some(demand) => Some(demand.vm_id),
            None => self.owner(device_id),
        }
    }

    fn check_idle(&self, device_id: &str) -> Result<(), PreemptionError> {
        match self.owner(device_id) {
            Some(vm_id) => Err(PreemptionError::DeviceAssigned {
                device_id: device_id.to_owned(),
                vm_id,
            }),
            None => Ok(()),
        }
    }

    fn host_demand_mut(
        &mut self,
        device_id: &str,
    ) -> Result<&mut HostDemandRecord, PreemptionError> {
        self.host_demands
            .get_mut(device_id)
            .ok_or_else(|| PreemptionError::NoActiveDemand(device_id.to_owned()))
    }
}

pub(crate) fn validate_id(device_id: &str) -> Result<(), DeviceAssignmentError> {
    if device_id.is_empty()
        || !device_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err(DeviceAssignmentError::InvalidDeviceId(device_id.to_owned()));
    }
    Ok(())
}
