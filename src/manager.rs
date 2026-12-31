// SPDX-License-Identifier: BSD-3-Clause

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
    time::Instant,
};

use crate::{
    authorization::{AuthorizationDecision, CredentialInvalidator, RuntimeAuthorizationController},
    capabilities::IsolationProfile,
    device::{
        validate_device_assignments, DeviceAssignment, DeviceAssignmentError,
        DeviceAssignmentLedger, HostDemandId, PreemptionAction, PreemptionError,
    },
    device_policy::{DeviceClass, DeviceProfile},
    lifecycle::{transition, LifecycleError, VmEvent, VmState},
    network::{validate_network_attachments, NetworkAttachment, NetworkAttachmentError},
    persistence::{ManagerSnapshot, ManagerStore, StoreError, VmSnapshot},
    reservation::{ReservationError, ResourceLedger},
    storage::{validate_storage_attachments, StorageAttachment, StorageAttachmentError},
    validate_vm, VmConfig, VmConfigError,
};

/// Backend operations required to start and stop a managed VM.
///
/// Implementations own hypervisor-specific effects. A failed start is
/// conservative by default because it may have created a process. Backends that
/// can prove a refusal happened before process creation should override
/// [`VmBackend::start_outcome`]. If stop returns an error, the VM may still be
/// active and its resources remain reserved.
pub trait VmBackend {
    /// Checks whether this backend can safely provide the requested isolation.
    ///
    /// Backends must override this method before accepting confidential VMs.
    /// The default permits ordinary virtualization only.
    fn validate_profile(&self, profile: IsolationProfile) -> Result<(), String> {
        match profile {
            IsolationProfile::Standard => Ok(()),
            IsolationProfile::Confidential => {
                Err("backend does not declare confidential VM support".into())
            }
        }
    }
    /// Validates whether this backend can bind the requested storage configuration.
    fn validate_storage(
        &self,
        _vm_id: u64,
        attachments: &[StorageAttachment],
    ) -> Result<(), String> {
        if attachments.is_empty() {
            Ok(())
        } else {
            Err("backend does not declare storage attachment support".into())
        }
    }
    /// Validates the complete storage assignment set for this backend.
    ///
    /// Backends that can identify host storage may refuse exact aliases assigned
    /// to separate VMs. The default preserves per-VM validation behavior.
    fn validate_storage_configuration(
        &self,
        _assignments: &[(u64, Vec<StorageAttachment>)],
    ) -> Result<(), String> {
        Ok(())
    }
    /// Validates whether this backend can bind the requested network configuration.
    fn validate_network(
        &self,
        _vm_id: u64,
        attachments: &[NetworkAttachment],
    ) -> Result<(), String> {
        if attachments.is_empty() {
            Ok(())
        } else {
            Err("backend does not declare network attachment support".into())
        }
    }
    /// Validates whether this backend can provide the requested device assignments.
    fn validate_devices(
        &self,
        _vm_id: u64,
        assignments: &[DeviceAssignment],
    ) -> Result<(), String> {
        if assignments.is_empty() {
            Ok(())
        } else {
            Err("backend does not declare device assignment support".into())
        }
    }
    /// Classifies one device assignment by what this backend would attach for it.
    ///
    /// Return [`DeviceClass::Unclassified`], the default, for anything that the
    /// backend cannot identify. [`DeviceProfile::Headless`] refuses that class.
    fn device_class(&self, _vm_id: u64, _assignment: &DeviceAssignment) -> DeviceClass {
        DeviceClass::Unclassified
    }
    /// Classifies every host device that the next start of this VM would use.
    ///
    /// Backends must override this if their own launch configuration can add a host
    /// device that is not a [`DeviceAssignment`], and wrappers must forward it.
    /// Otherwise the manager cannot apply the VM's [`DeviceProfile`] to that device.
    fn launch_device_classes(&self, _vm_id: u64) -> Vec<DeviceClass> {
        Vec::new()
    }
    /// Validates persisted device configuration without requiring current host state.
    ///
    /// Recovery uses this check to decide whether a VM that is already running
    /// can remain attached to the manager. Backends with dynamic hardware
    /// inventories should override it so transient probe failures do not cause
    /// an otherwise healthy VM to be stopped.
    fn validate_device_configuration(
        &self,
        vm_id: u64,
        assignments: &[DeviceAssignment],
    ) -> Result<(), String> {
        self.validate_devices(vm_id, assignments)
    }
    /// Creates and starts a VM with the requested resource configuration.
    fn start(
        &mut self,
        vm_id: u64,
        config: VmConfig,
        profile: IsolationProfile,
        storage: &[StorageAttachment],
        networks: &[NetworkAttachment],
        devices: &[DeviceAssignment],
    ) -> Result<(), String>;
    /// Starts a VM while distinguishing a refusal that created no process from
    /// a failure that may have left a process behind. Backends that cannot make
    /// this distinction keep the conservative legacy behavior.
    fn start_outcome(
        &mut self,
        vm_id: u64,
        config: VmConfig,
        profile: IsolationProfile,
        storage: &[StorageAttachment],
        networks: &[NetworkAttachment],
        devices: &[DeviceAssignment],
    ) -> Result<(), BackendStartError> {
        self.start(vm_id, config, profile, storage, networks, devices)
            .map_err(BackendStartError::MayHaveStarted)
    }
    /// Requests shutdown and returns success only after the backend is inactive.
    fn stop(&mut self, vm_id: u64) -> Result<(), String>;
    /// Stops a VM without allowing the guest's normal shutdown grace period.
    ///
    /// Returns success only after the backend confirms the VM is inactive.
    fn stop_immediately(&mut self, vm_id: u64) -> Result<(), String>;
    /// Reports whether the backend still owns a live VM process.
    ///
    /// `Ok(false)` confirms an exit and lets the manager release resources.
    /// Return an error when the backend cannot tell.
    fn check_running(&mut self, vm_id: u64) -> Result<bool, String>;
}

/// Describes what a backend error proves about a failed start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendStartError {
    /// The backend refused before creating a process. The manager must not stop
    /// a process that was already present under the same VM identity.
    Refused(String),
    /// A launch may have created a process, so liveness must be checked and
    /// cleanup attempted before resources can be released.
    MayHaveStarted(String),
}

/// Consumer-defined gate evaluated before a VM start reserves resources or
/// performs backend effects. Implementations can enforce admission, readiness,
/// or current authorization requirements.
pub trait VmAdmissionPolicy: Send {
    /// Accepts or rejects one requested VM start.
    fn admit(
        &mut self,
        vm_id: u64,
        config: VmConfig,
        profile: IsolationProfile,
    ) -> Result<(), String>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum HypervisorError {
    /// The VM resource request is invalid.
    InvalidConfig(VmConfigError),
    /// A reservation cannot be made or released.
    Reservation(ReservationError),
    /// The requested lifecycle event is invalid in the current state.
    Lifecycle(LifecycleError),
    /// A VM with this identity is already registered.
    DuplicateVm { vm_id: u64 },
    /// No VM is registered with this identity.
    UnknownVm { vm_id: u64 },
    /// A consumer-defined start admission policy rejected the VM.
    Admission(String),
    /// The selected backend cannot provide the requested security profile.
    SecurityProfile(String),
    /// The backend operation failed.
    Backend(String),
    /// The backend reports that a VM recorded as failed or stopped is still running.
    StillRunning { vm_id: u64 },
    /// Persisted manager state could not be read or written.
    Store(String),
    /// Storage attachment identities or roles are invalid.
    StorageAttachment(StorageAttachmentError),
    /// The backend does not match the requested storage configuration.
    StorageBackend(String),
    /// Storage configuration can only change while a VM is stopped.
    StorageBusy { vm_id: u64, state: VmState },
    /// The VM does not have the requested volume attached.
    UnknownStorageVolume { vm_id: u64, volume_id: u64 },
    /// Another registered VM already has this volume configured.
    VolumeAlreadyConfigured { volume_id: u64, owner_vm_id: u64 },
    /// Network attachment identities are invalid.
    NetworkAttachment(NetworkAttachmentError),
    /// The backend does not match the requested network configuration.
    NetworkBackend(String),
    /// Network configuration can only change while a VM is stopped.
    NetworkBusy { vm_id: u64, state: VmState },
    /// The VM does not have the requested guest network device attached.
    UnknownNetworkDevice { vm_id: u64, device_id: String },
    /// Device assignment identities are invalid, or the configured device
    /// ledger does not grant a device to the VM.
    DeviceAssignment(DeviceAssignmentError),
    /// A panic while the device ledger was locked left its state untrusted.
    DeviceLedgerPoisoned,
    /// The operation needs a device ledger, but none is configured.
    DeviceLedgerNotConfigured,
    /// The device ledger rejected a host-priority preemption request.
    DevicePreemption(PreemptionError),
    /// The backend cannot provide the requested device assignments.
    DeviceBackend(String),
    /// The VM's [`DeviceProfile`] does not permit this class of host device.
    DeviceClassForbidden { vm_id: u64, class: DeviceClass },
    /// Device configuration and reservations can only change while a VM is stopped.
    DeviceBusy { vm_id: u64, state: VmState },
    /// The VM does not have the requested device attached.
    UnknownDeviceAssignment { vm_id: u64, device_id: String },
    /// Another registered VM already has this device configured.
    DeviceAlreadyConfigured { device_id: String, owner_vm_id: u64 },
}

/// Cleanup failures observed while enforcing an authorization decision.
#[derive(Debug, PartialEq, Eq)]
pub struct AuthorizationEnforcementError {
    /// Runtime authorization controller failure, if no decision could be read.
    pub authorization_check: Option<String>,
    /// Credential invalidation failure, if revocation cleanup failed.
    pub credential_invalidation: Option<String>,
    /// VM shutdown failure, if stopping the guest failed.
    pub vm_shutdown: Option<HypervisorError>,
}

impl std::fmt::Display for AuthorizationEnforcementError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "authorization enforcement failed: {self:?}")
    }
}

impl std::error::Error for AuthorizationEnforcementError {}

/// Reason why [`HypervisorManager::start_authorized`] did not report a started VM.
#[derive(Debug, PartialEq, Eq)]
pub enum AuthorizedStartError {
    /// The controller could not supply a decision, so no start was attempted.
    Controller(String),
    /// The controller supplied this decision instead of
    /// [`AuthorizationDecision::Valid`], so no start was attempted.
    Denied(AuthorizationDecision),
    /// Authorization was valid, but [`HypervisorManager::start`] failed.
    Start(HypervisorError),
}

impl std::fmt::Display for AuthorizedStartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "authorized start failed: {self:?}")
    }
}

impl std::error::Error for AuthorizedStartError {}

/// Problems met while recovering one persisted active VM with
/// [`HypervisorManager::with_store_and_authorization`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AuthorizedRecoveryFailure {
    /// The backend could not tell whether the VM was live.
    pub liveness_check: Option<String>,
    /// The controller could not supply a decision.
    pub authorization_check: Option<String>,
    /// Credentials of a revoked VM could not be invalidated.
    pub credential_invalidation: Option<String>,
    /// The backend did not confirm the stop, so the VM may still be active. It
    /// is [`VmState::Stopping`] and keeps its resources reserved.
    pub vm_shutdown: Option<String>,
}

/// Manager restored by [`HypervisorManager::with_store_and_authorization`].
#[must_use = "failures can name VMs that may still be active"]
pub struct AuthorizedRecovery<B> {
    /// The restored manager, which can retry the failed work.
    pub manager: HypervisorManager<B>,
    /// Problems by VM identity. Empty when every decision was enforced.
    pub failures: BTreeMap<u64, AuthorizedRecoveryFailure>,
}

/// Reason why [`HypervisorManager::with_store_and_authorization`] returned no
/// manager.
#[derive(Debug, PartialEq, Eq)]
pub struct AuthorizedRecoveryError {
    /// The store or reservation failure that prevented recovery.
    pub error: HypervisorError,
    /// Problems met while enforcing decisions before that failure.
    pub failures: BTreeMap<u64, AuthorizedRecoveryFailure>,
}

impl std::fmt::Display for AuthorizedRecoveryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "authorized recovery failed: {self:?}")
    }
}

impl std::error::Error for AuthorizedRecoveryError {}

/// Device ledger entries that recovery added, by VM identity.
///
/// A listed VM lacked an owner entry, so it must not keep running. A VM leaves the
/// list when a recovery stop is attempted, because its entries then stay.
type RetainedDevices = BTreeMap<u64, Vec<DeviceAssignment>>;

/// Authorization failures collected while checking every registered VM.
#[derive(Debug, PartialEq, Eq)]
pub struct AuthorizationBatchError {
    /// Per-VM failures. Reconciliation continues after each failure.
    pub failures: BTreeMap<u64, AuthorizationEnforcementError>,
}

impl std::fmt::Display for AuthorizationBatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "authorization reconciliation failed for VMs: {:?}",
            self.failures.keys()
        )
    }
}

impl std::error::Error for AuthorizationBatchError {}

impl std::fmt::Display for HypervisorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for HypervisorError {}

struct ManagedVm {
    config: VmConfig,
    profile: IsolationProfile,
    state: VmState,
    storage_attachments: Vec<StorageAttachment>,
    network_attachments: Vec<NetworkAttachment>,
    device_assignments: Vec<DeviceAssignment>,
    device_profile: DeviceProfile,
}

impl ManagedVm {
    fn restored(persisted: &VmSnapshot, state: VmState) -> Self {
        Self {
            config: persisted.config,
            profile: persisted.profile,
            state,
            storage_attachments: persisted.storage_attachments.clone(),
            network_attachments: persisted.network_attachments.clone(),
            device_assignments: persisted.device_assignments.clone(),
            device_profile: persisted.device_profile,
        }
    }
}

/// Coordinates backend operations, lifecycle state, and resource reservations.
pub struct HypervisorManager<B> {
    backend: B,
    resources: ResourceLedger,
    vms: BTreeMap<u64, ManagedVm>,
    store: Option<Box<dyn ManagerStore>>,
    admission_policy: Option<Box<dyn VmAdmissionPolicy>>,
    device_ledger: Option<Arc<Mutex<DeviceAssignmentLedger>>>,
}

impl<B: VmBackend> HypervisorManager<B> {
    /// Creates a manager with a backend and a caller-supplied resource ledger.
    pub fn new(backend: B, resources: ResourceLedger) -> Self {
        Self {
            backend,
            resources,
            vms: BTreeMap::new(),
            store: None,
            admission_policy: None,
            device_ledger: None,
        }
    }

    /// Installs the device ledger that gates every later start of a VM with
    /// device assignments.
    ///
    /// Such a start then requires every assigned device to be known, Ready, owned
    /// by that VM, and free of host demands. The manager assigns and releases devices
    /// only in [`Self::reserve_devices`], [`Self::reserve_devices_from_host`], and
    /// [`Self::release_devices`], never as part of a start or stop, except that a
    /// recovery records missing owners. A VM stop or a confirmed QEMU unplug does not confirm
    /// quiescence. VMs without device assignments are not gated. Outstanding
    /// demands are enforced only by [`Self::enforce_host_demand`].
    ///
    /// The manager holds the ledger lock while it saves start intent and until
    /// [`VmBackend::start`] returns, so a concurrent host demand waits for the
    /// start to finish. The backend and the store must not lock the same ledger.
    /// If the lock is poisoned, starts fail with
    /// [`HypervisorError::DeviceLedgerPoisoned`].
    ///
    /// Returns [`HypervisorError::DeviceBusy`] and keeps the previous
    /// configuration if a VM with device assignments is already active. Use
    /// [`Self::with_store_and_device_ledger`] to recover active VMs.
    pub fn set_device_ledger(
        &mut self,
        ledger: Arc<Mutex<DeviceAssignmentLedger>>,
    ) -> Result<(), HypervisorError> {
        if let Some((vm_id, vm)) = self.vms.iter().find(|(_, vm)| {
            !vm.device_assignments.is_empty()
                && !matches!(vm.state, VmState::Stopped | VmState::Failed)
        }) {
            return Err(HypervisorError::DeviceBusy {
                vm_id: *vm_id,
                state: vm.state,
            });
        }
        self.device_ledger = Some(ledger);
        Ok(())
    }

    /// Installs or clears the consumer-defined start admission policy.
    ///
    /// The policy is checked for each start request before resource reservations,
    /// persistence of start intent, or backend effects.
    pub fn set_admission_policy(&mut self, policy: Option<Box<dyn VmAdmissionPolicy>>) {
        self.admission_policy = policy;
    }

    /// Loads durable registrations and reconciles active records with the backend.
    ///
    /// Configure backend-specific launch data before calling this method. The
    /// caller supplies host capacity because it is not persisted with VM state.
    pub fn with_store(
        backend: B,
        resources: ResourceLedger,
        store: Box<dyn ManagerStore>,
    ) -> Result<Self, HypervisorError> {
        Self::recover(Self::new(backend, resources), store)
    }

    /// Restores a manager as [`Self::with_store`] does, with a device ledger
    /// installed before any active record is reconciled.
    ///
    /// A live VM with device assignments is kept only if the ledger grants every
    /// device under the rules of [`Self::set_device_ledger`]. Otherwise, including
    /// when the ledger lock is poisoned, it is stopped immediately without a
    /// checkpoint period. An unconfirmed stop leaves the VM `Stopping` with its
    /// resources reserved so it can be retried.
    ///
    /// The ledger is not persisted. Before calling this, rebuild its inventory
    /// from current observations, assign each device to its recorded VM, and
    /// repeat any host demand that is still needed. The recovery stop does not
    /// release ledger ownership or confirm quiescence.
    ///
    /// Before any VM is checked, each VM not recorded as `Stopped` becomes the owner
    /// of its recorded devices that the ledger lists without an owner, whatever their
    /// health. This prevents another manager from claiming a device that may still be
    /// in use. It is no evidence that the VM is live and does not let it keep running.
    /// A device the ledger gives to another VM is left there.
    ///
    /// If recovery succeeds, the entries added for a VM that the backend reported as
    /// exited are removed again. Those of a VM that was stopped stay until
    /// [`Self::release_devices`]. If recovery fails after the state was loaded and
    /// validated, all of them stay, including those of VMs that were not checked. A
    /// later attempt with the same ledger then finds these VMs as owners. If the state
    /// cannot be loaded or is invalid, the VMs are unknown and nothing is added.
    pub fn with_store_and_device_ledger(
        backend: B,
        resources: ResourceLedger,
        store: Box<dyn ManagerStore>,
        ledger: Arc<Mutex<DeviceAssignmentLedger>>,
    ) -> Result<Self, HypervisorError> {
        let mut manager = Self::new(backend, resources);
        manager.device_ledger = Some(ledger);
        Self::recover(manager, store)
    }

    /// Restores a manager as [`Self::with_store`] does, but keeps a persisted
    /// active VM running only if the controller reports
    /// [`AuthorizationDecision::Valid`] for it.
    ///
    /// Every record persisted as `Starting`, `Running`, or `Stopping` is checked,
    /// in VM ID order, even after an earlier one failed:
    ///
    /// - `Valid`: the ordinary recovery rules apply, including backend support and
    ///   the optional device ledger of [`Self::with_store_and_device_ledger`]. Missing
    ///   device owners are recorded as described there, whatever the decision.
    /// - `Expired` (including a missing lease) or a controller error: the VM is
    ///   stopped immediately and becomes `Stopped`.
    /// - `Revoked`: credentials are invalidated first, even if the VM already
    ///   exited. The VM is then stopped as above, even if invalidation failed.
    /// - Unknown liveness: the VM is stopped immediately, even if authorized. An
    ///   authorized VM then becomes `Failed`.
    ///
    /// A VM whose stop is not confirmed becomes `Stopping` and keeps its resources
    /// reserved. Such problems are returned next to the manager in
    /// [`AuthorizedRecovery::failures`]. Retry a stop with
    /// [`Self::stop_immediately`], and a credential invalidation with
    /// [`Self::reconcile_authorization`] while the VM is still revoked.
    ///
    /// An error means that no manager exists. If the state could not be loaded or
    /// is invalid, no VM was checked or stopped. A reservation or state write
    /// failure is reported only after every record was checked. The new states
    /// were then not saved, so a later attempt checks the same records again.
    ///
    /// Leases are not persisted, so install fresh authenticated grants before
    /// calling this. Each decision is read once. Keep scheduling
    /// [`Self::reconcile_all_authorization`] afterwards, which also covers
    /// revocations of VMs persisted as inactive.
    pub fn with_store_and_authorization(
        backend: B,
        resources: ResourceLedger,
        store: Box<dyn ManagerStore>,
        device_ledger: Option<Arc<Mutex<DeviceAssignmentLedger>>>,
        controller: &mut dyn RuntimeAuthorizationController,
        credential_invalidator: &mut dyn CredentialInvalidator,
    ) -> Result<AuthorizedRecovery<B>, AuthorizedRecoveryError> {
        let mut manager = Self::new(backend, resources);
        manager.device_ledger = device_ledger;
        let mut failures = BTreeMap::new();
        match manager.recover_authorized(store, controller, credential_invalidator, &mut failures) {
            Ok(()) => Ok(AuthorizedRecovery { manager, failures }),
            Err(error) => Err(AuthorizedRecoveryError { error, failures }),
        }
    }

    fn recover_authorized(
        &mut self,
        mut store: Box<dyn ManagerStore>,
        controller: &mut dyn RuntimeAuthorizationController,
        credential_invalidator: &mut dyn CredentialInvalidator,
        failures: &mut BTreeMap<u64, AuthorizedRecoveryFailure>,
    ) -> Result<(), HypervisorError> {
        let snapshot = store.load().map_err(store_error)?;
        self.store = Some(store);
        let Some(snapshot) = snapshot else {
            return Ok(());
        };
        snapshot.validate().map_err(store_error)?;
        let mut retained = self.retain_recovery_devices(&snapshot.vms);

        // Nothing in this loop may return early: a later VM could be unauthorized.
        for persisted in &snapshot.vms {
            let state = if persisted.state == VmState::Stopped {
                VmState::Stopped
            } else {
                let (state, failure) = if persisted.state == VmState::Failed {
                    self.recover_failed_vm(
                        persisted,
                        &mut retained,
                        controller,
                        credential_invalidator,
                    )
                } else {
                    self.recover_active_vm(
                        persisted,
                        &mut retained,
                        controller,
                        credential_invalidator,
                    )
                };
                if failure != AuthorizedRecoveryFailure::default() {
                    failures.insert(persisted.vm_id, failure);
                }
                state
            };
            self.vms
                .insert(persisted.vm_id, ManagedVm::restored(persisted, state));
        }

        for (vm_id, vm) in &self.vms {
            if matches!(vm.state, VmState::Running | VmState::Stopping) {
                self.resources
                    .reserve(*vm_id, vm.config)
                    .map_err(HypervisorError::Reservation)?;
            }
        }
        if self.snapshot() != snapshot {
            self.persist()?;
        }
        self.forget_exited_vm_devices(&retained);
        Ok(())
    }

    /// Enforces the current decision on one persisted active VM and returns the
    /// state it recovers to.
    fn recover_active_vm(
        &mut self,
        persisted: &VmSnapshot,
        retained: &mut RetainedDevices,
        controller: &mut dyn RuntimeAuthorizationController,
        credential_invalidator: &mut dyn CredentialInvalidator,
    ) -> (VmState, AuthorizedRecoveryFailure) {
        let vm_id = persisted.vm_id;
        // The liveness check may block, so the decision is read after it.
        let liveness = self.backend.check_running(vm_id);
        let decision = controller.decision(vm_id);
        let authorized = decision == Ok(AuthorizationDecision::Valid);
        let mut failure = AuthorizedRecoveryFailure::default();
        if decision == Ok(AuthorizationDecision::Revoked) {
            failure.credential_invalidation = credential_invalidator.invalidate(vm_id).err();
        }
        failure.authorization_check = decision.err();

        let stopping = persisted.state == VmState::Stopping;
        let state = match liveness {
            Ok(false) if stopping => VmState::Stopped,
            Ok(false) => VmState::Failed,
            Ok(true) if authorized && self.can_keep_running(persisted, retained) => {
                if stopping {
                    VmState::Stopping
                } else {
                    VmState::Running
                }
            }
            liveness => {
                failure.liveness_check = liveness.err();
                match self.stop_recovered_vm(persisted, retained) {
                    Ok(()) if authorized => VmState::Failed,
                    Ok(()) => VmState::Stopped,
                    Err(error) => {
                        failure.vm_shutdown = Some(error);
                        VmState::Stopping
                    }
                }
            }
        };
        (state, failure)
    }

    /// Rechecks failed records because a backend start error or previous state
    /// loss may have left a live process behind. A failed record is never proof
    /// that the VM exited. Revoked credentials are invalidated even if it did.
    fn recover_failed_vm(
        &mut self,
        persisted: &VmSnapshot,
        retained: &mut RetainedDevices,
        controller: &mut dyn RuntimeAuthorizationController,
        credential_invalidator: &mut dyn CredentialInvalidator,
    ) -> (VmState, AuthorizedRecoveryFailure) {
        let vm_id = persisted.vm_id;
        let liveness = self.backend.check_running(vm_id);
        let decision = controller.decision(vm_id);
        let authorized = decision == Ok(AuthorizationDecision::Valid);
        let mut failure = AuthorizedRecoveryFailure::default();
        if decision == Ok(AuthorizationDecision::Revoked) {
            failure.credential_invalidation = credential_invalidator.invalidate(vm_id).err();
        }
        failure.authorization_check = decision.err();

        match liveness {
            Ok(false) => (VmState::Failed, failure),
            running => {
                failure.liveness_check = running.err();
                match self.stop_recovered_vm(persisted, retained) {
                    Ok(()) if authorized => (VmState::Failed, failure),
                    Ok(()) => (VmState::Stopped, failure),
                    Err(error) => {
                        failure.vm_shutdown = Some(error);
                        (VmState::Stopping, failure)
                    }
                }
            }
        }
    }

    fn recover(
        mut manager: Self,
        mut store: Box<dyn ManagerStore>,
    ) -> Result<Self, HypervisorError> {
        let snapshot = store.load().map_err(store_error)?;
        manager.store = Some(store);
        let Some(snapshot) = snapshot else {
            return Ok(manager);
        };
        snapshot.validate().map_err(store_error)?;
        // Everything after this can return early and leave later VMs unchecked.
        let mut retained = manager.retain_recovery_devices(&snapshot.vms);

        for persisted in &snapshot.vms {
            let state = match persisted.state {
                VmState::Stopped => VmState::Stopped,
                VmState::Failed => match manager.backend.check_running(persisted.vm_id) {
                    Ok(false) => VmState::Failed,
                    Ok(true) | Err(_) => {
                        if manager.stop_recovered_vm(persisted, &mut retained).is_ok() {
                            VmState::Failed
                        } else {
                            VmState::Stopping
                        }
                    }
                },
                VmState::Starting | VmState::Running => {
                    let running = manager
                        .backend
                        .check_running(persisted.vm_id)
                        .map_err(HypervisorError::Backend)?;
                    if running {
                        match manager.can_keep_running(persisted, &retained) {
                            true => VmState::Running,
                            false => match manager.stop_recovered_vm(persisted, &mut retained) {
                                Ok(()) => VmState::Failed,
                                Err(_) => VmState::Stopping,
                            },
                        }
                    } else {
                        VmState::Failed
                    }
                }
                VmState::Stopping => {
                    let running = manager
                        .backend
                        .check_running(persisted.vm_id)
                        .map_err(HypervisorError::Backend)?;
                    if running {
                        if !manager.can_keep_running(persisted, &retained)
                            && manager.stop_recovered_vm(persisted, &mut retained).is_ok()
                        {
                            VmState::Failed
                        } else {
                            VmState::Stopping
                        }
                    } else {
                        VmState::Stopped
                    }
                }
            };
            if matches!(state, VmState::Running | VmState::Stopping) {
                manager
                    .resources
                    .reserve(persisted.vm_id, persisted.config)
                    .map_err(HypervisorError::Reservation)?;
            }
            manager
                .vms
                .insert(persisted.vm_id, ManagedVm::restored(persisted, state));
        }

        if manager.snapshot() != snapshot {
            manager.persist()?;
        }
        manager.forget_exited_vm_devices(&retained);
        Ok(manager)
    }

    /// Records each VM not persisted as `Stopped` as the owner of its devices that the
    /// ledger lists without one, and returns the added entries.
    ///
    /// The rebuilt ledger can lack them, and any of these VMs may be live. This runs
    /// before any of them is checked, because recovering one can take long or end
    /// recovery, and another manager on the same ledger must not claim them meanwhile.
    fn retain_recovery_devices(&self, vms: &[VmSnapshot]) -> RetainedDevices {
        let mut retained = RetainedDevices::new();
        // Nothing can be claimed through a poisoned lock.
        if let Some(Ok(mut ledger)) = self.device_ledger.as_deref().map(Mutex::lock) {
            for vm in vms.iter().filter(|vm| vm.state != VmState::Stopped) {
                let added = ledger.retain_unowned(vm.vm_id, &vm.device_assignments);
                if !added.is_empty() {
                    retained.insert(vm.vm_id, added);
                }
            }
        }
        retained
    }

    /// Removes the entries added for VMs that the backend reported as exited, once
    /// recovery can no longer fail.
    ///
    /// Every other listed VM was live or unknown, so a stop took it off the list.
    fn forget_exited_vm_devices(&self, retained: &RetainedDevices) {
        if let Some(Ok(mut ledger)) = self.device_ledger.as_deref().map(Mutex::lock) {
            for (vm_id, added) in retained {
                ledger.forget_retained(*vm_id, added);
            }
        }
    }

    /// Stops a persisted VM that may be live. Its retained devices stay owned, even
    /// after a confirmed stop.
    fn stop_recovered_vm(
        &mut self,
        persisted: &VmSnapshot,
        retained: &mut RetainedDevices,
    ) -> Result<(), String> {
        retained.remove(&persisted.vm_id);
        self.backend.stop_immediately(persisted.vm_id)
    }

    /// Reports whether a live persisted VM still has the support it needs.
    ///
    /// Entries that recovery itself added to the device ledger grant nothing.
    fn can_keep_running(&self, vm: &VmSnapshot, retained: &RetainedDevices) -> bool {
        !retained.contains_key(&vm.vm_id)
            && self.backend.validate_profile(vm.profile).is_ok()
            && self
                .backend
                .validate_storage(vm.vm_id, &vm.storage_attachments)
                .is_ok()
            && self
                .backend
                .validate_network(vm.vm_id, &vm.network_attachments)
                .is_ok()
            && self
                .backend
                .validate_device_configuration(vm.vm_id, &vm.device_assignments)
                .is_ok()
            && admit_devices(
                self.device_ledger.as_deref(),
                vm.vm_id,
                &vm.device_assignments,
            )
            .is_ok()
    }

    /// Registers a valid VM configuration without reserving host resources.
    pub fn register(&mut self, vm_id: u64, config: VmConfig) -> Result<(), HypervisorError> {
        self.register_with_profile(vm_id, config, IsolationProfile::Standard)
    }

    /// Registers a VM with an explicit isolation profile.
    pub fn register_with_profile(
        &mut self,
        vm_id: u64,
        config: VmConfig,
        profile: IsolationProfile,
    ) -> Result<(), HypervisorError> {
        if self.vms.contains_key(&vm_id) {
            return Err(HypervisorError::DuplicateVm { vm_id });
        }
        validate_vm(&config).map_err(HypervisorError::InvalidConfig)?;
        self.vms.insert(
            vm_id,
            ManagedVm {
                config,
                profile,
                state: VmState::Stopped,
                storage_attachments: Vec::new(),
                network_attachments: Vec::new(),
                device_assignments: Vec::new(),
                device_profile: DeviceProfile::default(),
            },
        );
        if let Err(error) = self.persist() {
            self.vms.remove(&vm_id);
            return Err(error);
        }
        Ok(())
    }

    /// Adds one storage volume to a stopped VM and persists the attachment.
    pub fn attach_storage(
        &mut self,
        vm_id: u64,
        attachment: StorageAttachment,
    ) -> Result<(), HypervisorError> {
        let mut attachments = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?
            .storage_attachments
            .clone();
        attachments.push(attachment);
        self.set_storage_attachments(vm_id, attachments)
    }

    /// Removes one storage volume from a stopped VM and persists the change.
    pub fn detach_storage(&mut self, vm_id: u64, volume_id: u64) -> Result<(), HypervisorError> {
        let vm = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?;
        let mut attachments = vm.storage_attachments.clone();
        let Some(index) = attachments
            .iter()
            .position(|item| item.volume_id == volume_id)
        else {
            return Err(HypervisorError::UnknownStorageVolume { vm_id, volume_id });
        };
        attachments.remove(index);
        self.set_storage_attachments(vm_id, attachments)
    }

    /// Returns storage attachments in their configured order.
    pub fn storage_attachments(&self, vm_id: u64) -> Option<&[StorageAttachment]> {
        self.vms
            .get(&vm_id)
            .map(|vm| vm.storage_attachments.as_slice())
    }

    /// Atomically replaces all storage attachment metadata for a stopped VM.
    ///
    /// A volume configured for another VM in this manager is rejected, even when
    /// both attachments are read-only. Other managers and hosts are not checked.
    /// Backend launch configuration is verified at start and during recovery.
    pub fn set_storage_attachments(
        &mut self,
        vm_id: u64,
        attachments: Vec<StorageAttachment>,
    ) -> Result<(), HypervisorError> {
        let vm = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?;
        if vm.state != VmState::Stopped {
            return Err(HypervisorError::StorageBusy {
                vm_id,
                state: vm.state,
            });
        }
        validate_storage_attachments(&attachments).map_err(HypervisorError::StorageAttachment)?;
        for attachment in &attachments {
            if let Some((owner_vm_id, _)) = self.vms.iter().find(|(other_vm_id, other_vm)| {
                **other_vm_id != vm_id
                    && other_vm
                        .storage_attachments
                        .iter()
                        .any(|item| item.volume_id == attachment.volume_id)
            }) {
                return Err(HypervisorError::VolumeAlreadyConfigured {
                    volume_id: attachment.volume_id,
                    owner_vm_id: *owner_vm_id,
                });
            }
        }
        let assignments = self
            .vms
            .iter()
            .map(|(id, managed)| {
                (
                    *id,
                    if *id == vm_id {
                        attachments.clone()
                    } else {
                        managed.storage_attachments.clone()
                    },
                )
            })
            .collect::<Vec<_>>();
        self.backend
            .validate_storage_configuration(&assignments)
            .map_err(HypervisorError::StorageBackend)?;
        let previous = std::mem::replace(
            &mut self
                .vms
                .get_mut(&vm_id)
                .expect("VM checked above")
                .storage_attachments,
            attachments,
        );
        if let Err(error) = self.persist() {
            self.vms
                .get_mut(&vm_id)
                .expect("VM checked above")
                .storage_attachments = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Adds one network interface to a stopped VM and persists the attachment.
    pub fn attach_network(
        &mut self,
        vm_id: u64,
        attachment: NetworkAttachment,
    ) -> Result<(), HypervisorError> {
        let mut attachments = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?
            .network_attachments
            .clone();
        attachments.push(attachment);
        self.set_network_attachments(vm_id, attachments)
    }

    /// Removes one guest network device from a stopped VM and persists the change.
    pub fn detach_network(&mut self, vm_id: u64, device_id: &str) -> Result<(), HypervisorError> {
        let vm = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?;
        let mut attachments = vm.network_attachments.clone();
        let Some(index) = attachments
            .iter()
            .position(|item| item.device_id == device_id)
        else {
            return Err(HypervisorError::UnknownNetworkDevice {
                vm_id,
                device_id: device_id.to_owned(),
            });
        };
        attachments.remove(index);
        self.set_network_attachments(vm_id, attachments)
    }

    /// Returns network attachments in their configured order.
    pub fn network_attachments(&self, vm_id: u64) -> Option<&[NetworkAttachment]> {
        self.vms
            .get(&vm_id)
            .map(|vm| vm.network_attachments.as_slice())
    }

    /// Atomically replaces all network attachment metadata for a stopped VM.
    ///
    /// Backend launch configuration is verified at start and during recovery.
    pub fn set_network_attachments(
        &mut self,
        vm_id: u64,
        attachments: Vec<NetworkAttachment>,
    ) -> Result<(), HypervisorError> {
        let vm = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?;
        if vm.state != VmState::Stopped {
            return Err(HypervisorError::NetworkBusy {
                vm_id,
                state: vm.state,
            });
        }
        validate_network_attachments(&attachments).map_err(HypervisorError::NetworkAttachment)?;
        let previous = std::mem::replace(
            &mut self
                .vms
                .get_mut(&vm_id)
                .expect("VM checked above")
                .network_attachments,
            attachments,
        );
        if let Err(error) = self.persist() {
            self.vms
                .get_mut(&vm_id)
                .expect("VM checked above")
                .network_attachments = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Returns the device profile of a registered VM.
    pub fn device_profile(&self, vm_id: u64) -> Option<DeviceProfile> {
        self.vms.get(&vm_id).map(|vm| vm.device_profile)
    }

    /// Sets which classes of host device a stopped VM may use, and saves it.
    ///
    /// A registered VM is [`DeviceProfile::Headless`] until this is called. The
    /// profile is checked, whatever the device ledger says, when a device is added
    /// to the configuration, when devices are reserved, and at every start before
    /// any other backend or ledger check. A refusal returns
    /// [`HypervisorError::DeviceClassForbidden`]. The start also covers host devices
    /// that only the backend's launch configuration names.
    ///
    /// A profile that does not permit the VM's present devices is refused. Recovery
    /// keeps a VM that is already running and leaves the check to its next start.
    /// Only code that may grant host devices should call this method.
    pub fn set_device_profile(
        &mut self,
        vm_id: u64,
        profile: DeviceProfile,
    ) -> Result<(), HypervisorError> {
        let vm = self.stopped_vm(vm_id)?;
        let previous = vm.device_profile;
        self.check_device_classes(vm_id, profile, &vm.device_assignments)?;
        self.check_launch_device_classes(vm_id, profile)?;
        self.vms
            .get_mut(&vm_id)
            .expect("VM checked above")
            .device_profile = profile;
        if let Err(error) = self.persist() {
            self.vms
                .get_mut(&vm_id)
                .expect("VM checked above")
                .device_profile = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Checks assignments against a profile, using the backend's classification.
    fn check_device_classes<'a>(
        &self,
        vm_id: u64,
        profile: DeviceProfile,
        assignments: impl IntoIterator<Item = &'a DeviceAssignment>,
    ) -> Result<(), HypervisorError> {
        permit_classes(
            vm_id,
            profile,
            assignments
                .into_iter()
                .map(|assignment| self.backend.device_class(vm_id, assignment)),
        )
    }

    /// Checks every host device of the backend's launch configuration.
    fn check_launch_device_classes(
        &self,
        vm_id: u64,
        profile: DeviceProfile,
    ) -> Result<(), HypervisorError> {
        permit_classes(vm_id, profile, self.backend.launch_device_classes(vm_id))
    }

    /// Adds one device assignment to a stopped VM and persists the metadata.
    pub fn attach_device(
        &mut self,
        vm_id: u64,
        assignment: DeviceAssignment,
    ) -> Result<(), HypervisorError> {
        let mut assignments = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?
            .device_assignments
            .clone();
        assignments.push(assignment);
        self.set_device_assignments(vm_id, assignments)
    }

    /// Removes one device from a stopped VM and persists the metadata.
    pub fn detach_device(&mut self, vm_id: u64, device_id: &str) -> Result<(), HypervisorError> {
        let vm = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?;
        let mut assignments = vm.device_assignments.clone();
        let Some(index) = assignments
            .iter()
            .position(|item| item.device_id == device_id)
        else {
            return Err(HypervisorError::UnknownDeviceAssignment {
                vm_id,
                device_id: device_id.to_owned(),
            });
        };
        assignments.remove(index);
        self.set_device_assignments(vm_id, assignments)
    }

    /// Returns configured device assignments in their stored order.
    pub fn device_assignments(&self, vm_id: u64) -> Option<&[DeviceAssignment]> {
        self.vms
            .get(&vm_id)
            .map(|vm| vm.device_assignments.as_slice())
    }

    /// Atomically replaces all device assignment metadata for a stopped VM.
    /// Actual host assignment remains a backend responsibility.
    ///
    /// Each added device must be of a class that the VM's [`DeviceProfile`] permits,
    /// even if it is free. Configure the backend first, because it classifies the
    /// device. Devices can always be removed.
    pub fn set_device_assignments(
        &mut self,
        vm_id: u64,
        assignments: Vec<DeviceAssignment>,
    ) -> Result<(), HypervisorError> {
        let vm = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?;
        if vm.state != VmState::Stopped {
            return Err(HypervisorError::DeviceBusy {
                vm_id,
                state: vm.state,
            });
        }
        validate_device_assignments(&assignments).map_err(HypervisorError::DeviceAssignment)?;
        for assignment in &assignments {
            if let Some((owner_vm_id, _)) = self.vms.iter().find(|(other_vm_id, other_vm)| {
                **other_vm_id != vm_id
                    && other_vm
                        .device_assignments
                        .iter()
                        .any(|item| item.device_id == assignment.device_id)
            }) {
                return Err(HypervisorError::DeviceAlreadyConfigured {
                    device_id: assignment.device_id.clone(),
                    owner_vm_id: *owner_vm_id,
                });
            }
        }
        self.check_device_classes(
            vm_id,
            vm.device_profile,
            assignments
                .iter()
                .filter(|assignment| !vm.device_assignments.contains(assignment)),
        )?;
        let previous = std::mem::replace(
            &mut self
                .vms
                .get_mut(&vm_id)
                .expect("VM checked above")
                .device_assignments,
            assignments,
        );
        if let Err(error) = self.persist() {
            self.vms
                .get_mut(&vm_id)
                .expect("VM checked above")
                .device_assignments = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Reserves every device configured for a stopped VM in the device ledger.
    ///
    /// The configured set from [`Self::set_device_assignments`] is claimed as a
    /// whole. If any device is unknown, not Ready, owned by a VM, or demanded by the
    /// host, [`HypervisorError::DeviceAssignment`] is returned and nothing is
    /// claimed. A VM that already holds devices in the ledger is refused as well. A
    /// VM without configured devices claims nothing.
    ///
    /// The reservation outlasts stops and failed starts until
    /// [`Self::release_devices`]. Like the ledger, it is held in memory only and
    /// changes no driver or device.
    ///
    /// Returns [`HypervisorError::DeviceBusy`] unless the VM is `Stopped`. The
    /// caller must not hold the ledger lock.
    pub fn reserve_devices(&mut self, vm_id: u64) -> Result<(), HypervisorError> {
        self.reserve_devices_from_host(vm_id, &[])
    }

    /// Reserves devices as [`Self::reserve_devices`] does, and takes over those that
    /// the host obtained through the listed demands.
    ///
    /// Use this to hand preempted devices to a VM, such as the owner's desktop.
    /// Ending the host use and claiming the devices is one step under the ledger lock,
    /// so nothing else sharing the ledger can claim one in between.
    ///
    /// Reservations from [`DeviceAssignmentLedger::reserve_idle_for_host`] are listed
    /// and taken over like demands.
    ///
    /// Each demanded device needs a listed demand that an adapter has confirmed as
    /// quiesced, and its previous VM must have released it. Otherwise
    /// [`HypervisorError::DeviceAssignment`] is returned, no device is claimed, and
    /// every demand stays in force. Devices without a demand are claimed as usual.
    /// Listed demands on other devices, or that already ended, have no effect.
    ///
    /// Pass only demands whose host use is over: listing one states that the host
    /// stopped using the device, which is not checked. No VM is stopped or started,
    /// and no driver or device is changed.
    pub fn reserve_devices_from_host(
        &mut self,
        vm_id: u64,
        demands: &[HostDemandId],
    ) -> Result<(), HypervisorError> {
        let vm = self.stopped_vm(vm_id)?;
        self.check_device_classes(vm_id, vm.device_profile, &vm.device_assignments)?;
        let devices = vm.device_assignments.clone();
        self.lock_device_ledger()?
            .assign_from_host(vm_id, devices, demands)
            .map_err(HypervisorError::DeviceAssignment)
    }

    /// Releases every device that the ledger records for a stopped VM.
    ///
    /// `Stopped` alone does not prove an exit, because a refused start also ends in
    /// that state. The backend must therefore confirm that the VM is inactive.
    /// [`HypervisorError::StillRunning`] or the backend's error is returned
    /// otherwise, and the VM keeps its devices. A backend that cannot tell, such as
    /// QEMU for a VM without a launch record, blocks the release.
    ///
    /// Returns [`HypervisorError::DeviceBusy`] in any other state. Clear a `Failed`
    /// VM with [`Self::reset_failed`] first. The caller must not hold the ledger lock.
    ///
    /// The configured assignments are kept, so no other VM of this manager can be
    /// configured with the devices until they are detached. A host demand stays in
    /// force. A release does not show that a device was reset, returned to its host
    /// driver, or is safe to reuse.
    pub fn release_devices(&mut self, vm_id: u64) -> Result<(), HypervisorError> {
        self.stopped_vm(vm_id)?;
        // Reported before the backend is asked, and the lock is not held meanwhile.
        drop(self.lock_device_ledger()?);
        if self
            .backend
            .check_running(vm_id)
            .map_err(HypervisorError::Backend)?
        {
            return Err(HypervisorError::StillRunning { vm_id });
        }
        self.lock_device_ledger()?
            .release(vm_id)
            .map_err(HypervisorError::DeviceAssignment)?;
        Ok(())
    }

    fn stopped_vm(&self, vm_id: u64) -> Result<&ManagedVm, HypervisorError> {
        let vm = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?;
        if vm.state != VmState::Stopped {
            return Err(HypervisorError::DeviceBusy {
                vm_id,
                state: vm.state,
            });
        }
        Ok(vm)
    }

    fn lock_device_ledger(
        &self,
    ) -> Result<MutexGuard<'_, DeviceAssignmentLedger>, HypervisorError> {
        self.device_ledger
            .as_deref()
            .ok_or(HypervisorError::DeviceLedgerNotConfigured)?
            .lock()
            .map_err(|_| HypervisorError::DeviceLedgerPoisoned)
    }

    /// Reserves resources and starts a registered VM.
    ///
    /// If the backend started the VM but its `Running` state cannot be saved, the VM
    /// is stopped immediately, once, without a guest grace period:
    ///
    /// - A confirmed stop returns the [`HypervisorError::Store`] error. The VM is
    ///   `Stopped`, its resources are released, and it can be started again.
    /// - Otherwise [`HypervisorError::Backend`] says that the VM may still be running
    ///   and includes both failures. The VM is `Stopping` and keeps its resources
    ///   reserved. Retry with [`Self::stop_immediately`].
    ///
    /// While the store keeps failing, its last record of the VM stays `Starting`, so
    /// recovery checks the backend for it.
    pub fn start(&mut self, vm_id: u64) -> Result<(), HypervisorError> {
        let vm = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?;
        let config = vm.config;
        let profile = vm.profile;
        let storage = vm.storage_attachments.clone();
        let networks = vm.network_attachments.clone();
        let devices = vm.device_assignments.clone();
        let next =
            transition(vm.state, VmEvent::StartRequested).map_err(HypervisorError::Lifecycle)?;
        // Repeated here because stored metadata and the backend's launch configuration
        // can both change without going through `set_device_assignments`.
        self.check_device_classes(vm_id, vm.device_profile, &devices)?;
        self.check_launch_device_classes(vm_id, vm.device_profile)?;
        self.backend
            .validate_profile(profile)
            .map_err(HypervisorError::SecurityProfile)?;
        self.backend
            .validate_storage(vm_id, &storage)
            .map_err(HypervisorError::StorageBackend)?;
        let storage_assignments = self
            .vms
            .iter()
            .map(|(id, managed)| (*id, managed.storage_attachments.clone()))
            .collect::<Vec<_>>();
        self.backend
            .validate_storage_configuration(&storage_assignments)
            .map_err(HypervisorError::StorageBackend)?;
        self.backend
            .validate_network(vm_id, &networks)
            .map_err(HypervisorError::NetworkBackend)?;
        self.backend
            .validate_devices(vm_id, &devices)
            .map_err(HypervisorError::DeviceBackend)?;
        if let Some(policy) = &mut self.admission_policy {
            policy
                .admit(vm_id, config, profile)
                .map_err(HypervisorError::Admission)?;
        }
        // Held until the backend start returns, so no host demand can be accepted
        // between this check and the VM owning its devices. Taken after the
        // admission policy, which may lock the ledger itself.
        let device_ledger = self.device_ledger.clone();
        let device_guard = admit_devices(device_ledger.as_deref(), vm_id, &devices)?;
        self.resources
            .reserve(vm_id, config)
            .map_err(HypervisorError::Reservation)?;
        self.vms.get_mut(&vm_id).expect("VM checked above").state = next;
        if let Err(error) = self.persist() {
            self.vms.get_mut(&vm_id).expect("VM checked above").state = VmState::Stopped;
            self.resources
                .release(vm_id)
                .map_err(HypervisorError::Reservation)?;
            return Err(error);
        }

        let started = self
            .backend
            .start_outcome(vm_id, config, profile, &storage, &networks, &devices);
        drop(device_guard);
        match started {
            Ok(()) => {
                let running =
                    transition(next, VmEvent::Started).map_err(HypervisorError::Lifecycle)?;
                self.vms.get_mut(&vm_id).expect("VM checked above").state = running;
                self.persist()
                    .map_err(|error| self.roll_back_unsaved_start(vm_id, error))
            }
            Err(BackendStartError::Refused(error)) => {
                self.vms.get_mut(&vm_id).expect("VM checked above").state = VmState::Stopped;
                self.resources
                    .release(vm_id)
                    .map_err(HypervisorError::Reservation)?;
                self.persist()?;
                Err(HypervisorError::Backend(error))
            }
            Err(BackendStartError::MayHaveStarted(error)) => {
                match self.backend.check_running(vm_id) {
                    Ok(false) => {
                        self.vms.get_mut(&vm_id).expect("VM checked above").state = VmState::Failed;
                        self.resources
                            .release(vm_id)
                            .map_err(HypervisorError::Reservation)?;
                        self.persist()?;
                        Err(HypervisorError::Backend(error))
                    }
                    Ok(true) => {
                        // A failed launch may still have created a live process. Keep its
                        // reservation and stop intent until the backend confirms exit.
                        self.vms.get_mut(&vm_id).expect("VM checked above").state =
                            VmState::Stopping;
                        let intent_error = self.persist().err();
                        match self.backend.stop_immediately(vm_id) {
                            Ok(()) => {
                                self.resources
                                    .release(vm_id)
                                    .map_err(HypervisorError::Reservation)?;
                                self.vms.get_mut(&vm_id).expect("VM checked above").state =
                                    VmState::Failed;
                                self.persist()?;
                                Err(HypervisorError::Backend(match intent_error {
                                    Some(store_error) => format!(
                                        "{error}; stop intent persistence failed: {store_error}"
                                    ),
                                    None => error,
                                }))
                            }
                            Err(stop_error) => {
                                let persist_error = self.persist().err();
                                Err(HypervisorError::Backend(format!(
                                    "{error}; immediate stop failed: {stop_error}{}",
                                    persist_error.map_or_else(String::new, |store_error| {
                                        format!("; stop state persistence failed: {store_error}")
                                    })
                                )))
                            }
                        }
                    }
                    Err(check_error) => {
                        // Unknown liveness is not evidence that the process exited.
                        self.vms.get_mut(&vm_id).expect("VM checked above").state =
                            VmState::Stopping;
                        let persist_error = self.persist().err();
                        match self.backend.stop_immediately(vm_id) {
                            Ok(()) => {
                                self.resources
                                    .release(vm_id)
                                    .map_err(HypervisorError::Reservation)?;
                                self.vms.get_mut(&vm_id).expect("VM checked above").state =
                                    VmState::Failed;
                                self.persist()?;
                                Err(HypervisorError::Backend(format!(
                                    "{error}; backend liveness check failed: {check_error}{}",
                                    persist_error.map_or_else(String::new, |store_error| {
                                        format!("; stop state persistence failed: {store_error}")
                                    })
                                )))
                            }
                            Err(stop_error) => {
                                let final_persist_error = self.persist().err();
                                Err(HypervisorError::Backend(format!(
                                    "{error}; backend liveness check failed: {check_error}; immediate stop failed: {stop_error}{}{}",
                                    persist_error.map_or_else(String::new, |store_error| {
                                        format!("; stop intent persistence failed: {store_error}")
                                    }),
                                    final_persist_error.map_or_else(String::new, |store_error| {
                                        format!("; stop state persistence failed: {store_error}")
                                    })
                                )))
                            }
                        }
                    }
                }
            }
        }
    }

    /// Stops a VM whose `Running` state could not be saved, because of `error`, and
    /// returns the error that the start must report.
    fn roll_back_unsaved_start(&mut self, vm_id: u64, error: HypervisorError) -> HypervisorError {
        match self.stop_immediately(vm_id) {
            // `Stopped` confirms the exit, even if saving that state failed as well.
            Err(stop_error) if self.state(vm_id) != Some(VmState::Stopped) => {
                HypervisorError::Backend(format!(
                    "VM {vm_id} may still be running: its start could not be saved: {error}; \
                     rollback failed: {stop_error}"
                ))
            }
            _ => error,
        }
    }

    /// Starts a registered VM only if the controller currently reports
    /// [`AuthorizationDecision::Valid`] for it.
    ///
    /// The controller is asked once, before anything else. Any other decision or a
    /// controller error returns without reserving resources, saving intent, or
    /// calling the backend. A valid decision continues with [`Self::start`],
    /// including its admission policy.
    ///
    /// This guards only calls to this method: [`Self::start`] does not consult a
    /// controller. The decision is not checked again, so a lease can end while the
    /// start is in progress. A refusal does not stop a VM that is already active
    /// or invalidate credentials. Keep scheduling [`Self::reconcile_authorization`]
    /// for both.
    pub fn start_authorized(
        &mut self,
        vm_id: u64,
        controller: &mut dyn RuntimeAuthorizationController,
    ) -> Result<(), AuthorizedStartError> {
        match controller.decision(vm_id) {
            Ok(AuthorizationDecision::Valid) => {
                self.start(vm_id).map_err(AuthorizedStartError::Start)
            }
            Ok(decision) => Err(AuthorizedStartError::Denied(decision)),
            Err(error) => Err(AuthorizedStartError::Controller(error)),
        }
    }

    /// Stops a running VM. A failed backend stop remains reserved and can be retried.
    pub fn stop(&mut self, vm_id: u64) -> Result<(), HypervisorError> {
        let vm = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?;
        let state = vm.state;
        let previous_state = state;
        match state {
            VmState::Running => {
                let stopping = transition(state, VmEvent::StopRequested)
                    .map_err(HypervisorError::Lifecycle)?;
                self.vms.get_mut(&vm_id).expect("VM checked above").state = stopping;
            }
            VmState::Stopping => {}
            _ => {
                return Err(HypervisorError::Lifecycle(
                    LifecycleError::InvalidTransition {
                        state,
                        event: VmEvent::StopRequested,
                    },
                ));
            }
        }

        if previous_state != VmState::Stopping {
            if let Err(error) = self.persist() {
                self.vms.get_mut(&vm_id).expect("VM checked above").state = previous_state;
                return Err(error);
            }
        }

        self.backend.stop(vm_id).map_err(HypervisorError::Backend)?;
        self.resources
            .release(vm_id)
            .map_err(HypervisorError::Reservation)?;
        self.vms.get_mut(&vm_id).expect("VM checked above").state = VmState::Stopped;
        self.persist()
    }

    /// Stops a VM without allowing a guest shutdown grace period.
    ///
    /// This operation is intended for explicit security revocation and lease
    /// expiry. It records stop intent before the backend effect when possible,
    /// but still attempts an immediate stop if that persistence fails. It keeps
    /// resource reservations if the backend cannot confirm that the VM stopped.
    pub fn stop_immediately(&mut self, vm_id: u64) -> Result<(), HypervisorError> {
        let state = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?
            .state;
        if state == VmState::Stopped {
            return Ok(());
        }
        let (failed_running, failed_liveness_error) = if state == VmState::Failed {
            match self.backend.check_running(vm_id) {
                Ok(false) => return Ok(()),
                Ok(true) => (true, None),
                Err(error) => (true, Some(error)),
            }
        } else {
            (false, None)
        };
        let failed_reservation = if failed_running {
            let config = self.vms.get(&vm_id).expect("VM checked above").config;
            self.resources.reserve(vm_id, config).err()
        } else {
            None
        };
        let intent_persistence_error = if state == VmState::Running || failed_running {
            let stopping =
                transition(state, VmEvent::StopRequested).map_err(HypervisorError::Lifecycle)?;
            self.vms.get_mut(&vm_id).expect("VM checked above").state = stopping;
            self.persist().err().map(|error| error.to_string())
        } else if state != VmState::Stopping {
            return Err(HypervisorError::Lifecycle(
                LifecycleError::InvalidTransition {
                    state,
                    event: VmEvent::StopRequested,
                },
            ));
        } else {
            None
        };

        if let Err(backend_error) = self.backend.stop_immediately(vm_id) {
            let mut message = backend_error;
            if let Some(store_error) = intent_persistence_error {
                message.push_str(&format!(
                    "; stop intent persistence also failed: {store_error}"
                ));
            }
            if let Some(liveness_error) = failed_liveness_error {
                message.push_str(&format!(
                    "; failed VM liveness check also failed: {liveness_error}"
                ));
            }
            let message = failed_reservation.map_or(message.clone(), |reservation_error| {
                format!(
                    "{message}; failed VM resource reservation also failed: {reservation_error}"
                )
            });
            return Err(HypervisorError::Backend(message));
        }
        if !failed_running || failed_reservation.is_none() {
            self.resources
                .release(vm_id)
                .map_err(HypervisorError::Reservation)?;
        }
        self.vms.get_mut(&vm_id).expect("VM checked above").state = VmState::Stopped;
        self.persist().map_err(|error| {
            if let Some(liveness_error) = failed_liveness_error {
                HypervisorError::Backend(format!(
                    "VM stopped but the failed VM liveness check errored: {liveness_error}; {error}"
                ))
            } else {
                error
            }
        })
    }

    /// Clears the failure of an inactive VM so that it can be started again.
    ///
    /// Use this after a guest powered off, its process exited, or a start failed.
    /// The VM moves from `Failed` to `Stopped`, which is saved before this returns.
    /// It is not started, and its configuration and attachments are unchanged.
    ///
    /// The backend must first confirm the exit. A live VM is refused with
    /// [`HypervisorError::StillRunning`] and is not stopped. If the backend cannot
    /// tell, its error is returned. After either refusal, or if the new state could
    /// not be saved, the VM stays `Failed` and this can be called again. A VM in any
    /// other state is rejected without contacting the backend.
    ///
    /// A reset grants no authorization. Every check of the next start still applies,
    /// but only [`Self::start_authorized`] consults a runtime authorization
    /// controller. A reset also does not confirm that assigned devices are quiesced.
    pub fn reset_failed(&mut self, vm_id: u64) -> Result<(), HypervisorError> {
        let state = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?
            .state;
        let next =
            transition(state, VmEvent::ResetRequested).map_err(HypervisorError::Lifecycle)?;
        if self
            .backend
            .check_running(vm_id)
            .map_err(HypervisorError::Backend)?
        {
            return Err(HypervisorError::StillRunning { vm_id });
        }
        self.vms.get_mut(&vm_id).expect("VM checked above").state = next;
        if let Err(error) = self.persist() {
            self.vms.get_mut(&vm_id).expect("VM checked above").state = state;
            return Err(error);
        }
        Ok(())
    }

    /// Polls one host demand in the configured device ledger and immediately stops
    /// the VM it names once the checkpoint deadline has passed or the guest's answer
    /// was accepted by [`DeviceAssignmentLedger::report_checkpoint`].
    ///
    /// Returns what the consumer must do next. It never returns
    /// [`PreemptionAction::StopGuest`], because the manager performs that stop:
    ///
    /// - [`PreemptionAction::AwaitCheckpoint`]: the stop is not due and
    ///   nothing was stopped.
    /// - [`PreemptionAction::AwaitQuiescence`]: the manager records the VM as
    ///   inactive. **This does not show that the device is quiesced.**
    /// - [`PreemptionAction::HostReady`]: an adapter confirmed quiescence. The VM
    ///   is not stopped, even if it is still running.
    ///
    /// After an error, call this again: while the demand is unconfirmed, every call
    /// once the stop is due retries a VM that is still `Running` or `Stopping`.
    /// There is no timer, so the stop is only as timely as the calls.
    ///
    /// Inconsistent metadata does not suppress the host-priority stop. The
    /// manager stops the ledger owner and any other active registered VM whose
    /// metadata names the device. An unregistered ledger owner is reported after
    /// known matching VMs have been stopped. The device remains blocked until an
    /// adapter independently confirms quiescence.
    ///
    /// A device held by [`DeviceAssignmentLedger::reserve_idle_for_host`] has no
    /// checkpoint period, so a VM that recovery recorded as its owner, or that
    /// conflicting metadata names, is stopped at once.
    ///
    /// The ledger lock is released before any backend or store call, so do not
    /// hold it when calling this. A confirmation arriving after the release does
    /// not prevent the stop. The manager never confirms quiescence, releases
    /// ownership, or ends the demand.
    pub fn enforce_host_demand(
        &mut self,
        device_id: &str,
        now: Instant,
    ) -> Result<PreemptionAction, HypervisorError> {
        let ledger = self
            .device_ledger
            .clone()
            .ok_or(HypervisorError::DeviceLedgerNotConfigured)?;
        let mut ledger = ledger
            .lock()
            .map_err(|_| HypervisorError::DeviceLedgerPoisoned)?;
        let action = ledger
            .poll_host_demand(device_id, now)
            .map_err(HypervisorError::DevicePreemption)?;
        // The ledger reports `StopGuest` only once, so a failed stop has to be
        // retried from `AwaitQuiescence`.
        if !matches!(
            action,
            PreemptionAction::StopGuest { .. } | PreemptionAction::AwaitQuiescence
        ) {
            return Ok(action);
        }
        // An idle reservation names no VM, unless recovery has found one since.
        let owner_vm_id = ledger.demanded_vm(device_id);
        let mut stop_vm_ids = Vec::new();
        if let Some(vm_id) = owner_vm_id {
            if self
                .vms
                .get(&vm_id)
                .is_some_and(|vm| vm.state != VmState::Stopped)
            {
                stop_vm_ids.push(vm_id);
            }
        }

        for (vm_id, vm) in &self.vms {
            if Some(*vm_id) != owner_vm_id
                && vm.state != VmState::Stopped
                && vm
                    .device_assignments
                    .iter()
                    .any(|assignment| assignment.device_id == device_id)
            {
                stop_vm_ids.push(*vm_id);
            }
        }
        drop(ledger);

        let mut stop_error = None;
        for vm_id in stop_vm_ids {
            if let Err(error) = self.stop_immediately(vm_id) {
                stop_error.get_or_insert(error);
            }
        }
        if let Some(error) = stop_error {
            return Err(error);
        }
        if let Some(vm_id) = owner_vm_id.filter(|vm_id| !self.vms.contains_key(vm_id)) {
            return Err(HypervisorError::UnknownVm { vm_id });
        }
        Ok(PreemptionAction::AwaitQuiescence)
    }

    /// Applies a runtime authorization decision to one registered VM.
    ///
    /// Expired leases stop an active VM. Explicit revocation first asks the
    /// consumer to invalidate credentials, then attempts VM shutdown even if
    /// credential invalidation failed. This method applies a decision supplied
    /// by a runtime controller. It does not poll a remote service or track lease
    /// deadlines itself.
    pub fn apply_authorization_decision(
        &mut self,
        vm_id: u64,
        decision: AuthorizationDecision,
        credential_invalidator: &mut dyn CredentialInvalidator,
    ) -> Result<(), AuthorizationEnforcementError> {
        if decision == AuthorizationDecision::Valid {
            return Ok(());
        }

        let credential_invalidation = if decision == AuthorizationDecision::Revoked {
            credential_invalidator.invalidate(vm_id).err()
        } else {
            None
        };

        let vm_shutdown = match self.state(vm_id) {
            Some(VmState::Running | VmState::Stopping) => self.stop_immediately(vm_id).err(),
            Some(VmState::Stopped) => None,
            Some(VmState::Failed) => match self.backend.check_running(vm_id) {
                Ok(false) => None,
                Ok(true) | Err(_) => self.stop_immediately(vm_id).err(),
            },
            Some(VmState::Starting) => Some(HypervisorError::Lifecycle(
                LifecycleError::InvalidTransition {
                    state: VmState::Starting,
                    event: VmEvent::StopRequested,
                },
            )),
            None => Some(HypervisorError::UnknownVm { vm_id }),
        };

        if credential_invalidation.is_some() || vm_shutdown.is_some() {
            Err(AuthorizationEnforcementError {
                authorization_check: None,
                credential_invalidation,
                vm_shutdown,
            })
        } else {
            Ok(())
        }
    }

    /// Checks the consumer's runtime authorization source and enforces its decision.
    ///
    /// If the controller cannot provide a trusted local decision, the manager
    /// attempts immediate shutdown and returns the check error. Consumers that
    /// allow temporary provider outages should return their cached lease state
    /// until its locally tracked deadline instead of returning an error.
    pub fn reconcile_authorization(
        &mut self,
        vm_id: u64,
        controller: &mut dyn RuntimeAuthorizationController,
        credential_invalidator: &mut dyn CredentialInvalidator,
    ) -> Result<(), AuthorizationEnforcementError> {
        let decision = match controller.decision(vm_id) {
            Ok(decision) => decision,
            Err(authorization_check) => {
                let vm_shutdown = match self.state(vm_id) {
                    Some(VmState::Running | VmState::Stopping) => {
                        self.stop_immediately(vm_id).err()
                    }
                    Some(VmState::Stopped) | None => None,
                    Some(VmState::Failed) => match self.backend.check_running(vm_id) {
                        Ok(false) => None,
                        Ok(true) | Err(_) => self.stop_immediately(vm_id).err(),
                    },
                    Some(VmState::Starting) => Some(HypervisorError::Lifecycle(
                        LifecycleError::InvalidTransition {
                            state: VmState::Starting,
                            event: VmEvent::StopRequested,
                        },
                    )),
                };
                return Err(AuthorizationEnforcementError {
                    authorization_check: Some(authorization_check),
                    credential_invalidation: None,
                    vm_shutdown,
                });
            }
        };
        self.apply_authorization_decision(vm_id, decision, credential_invalidator)
    }

    /// Checks runtime authorization for every registered VM.
    ///
    /// Each VM is checked even when an earlier check or shutdown fails. The
    /// returned map preserves failures by VM identity so a consumer scheduler
    /// can report and retry individual cleanup work.
    pub fn reconcile_all_authorization(
        &mut self,
        controller: &mut dyn RuntimeAuthorizationController,
        credential_invalidator: &mut dyn CredentialInvalidator,
    ) -> Result<(), AuthorizationBatchError> {
        let vm_ids: Vec<_> = self.vms.keys().copied().collect();
        let mut failures = BTreeMap::new();
        for vm_id in vm_ids {
            if let Err(error) =
                self.reconcile_authorization(vm_id, controller, credential_invalidator)
            {
                failures.insert(vm_id, error);
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(AuthorizationBatchError { failures })
        }
    }

    /// Reconciles manager state with the backend after an out-of-band exit.
    ///
    /// A VM found stopped while `Running` becomes `Failed`. A VM already in
    /// `Stopping` becomes `Stopped`. If a live VM's profile is no longer
    /// supported, reconciliation attempts immediate shutdown. Failed shutdown
    /// retains the `Stopping` state and resources so it can be retried.
    pub fn reconcile(&mut self, vm_id: u64) -> Result<VmState, HypervisorError> {
        let state = self
            .vms
            .get(&vm_id)
            .ok_or(HypervisorError::UnknownVm { vm_id })?
            .state;
        let profile = self.vms.get(&vm_id).expect("VM checked above").profile;
        if !matches!(state, VmState::Running | VmState::Stopping) {
            return Ok(state);
        }

        let is_running = self
            .backend
            .check_running(vm_id)
            .map_err(HypervisorError::Backend)?;
        if is_running {
            let storage = self
                .vms
                .get(&vm_id)
                .expect("VM checked above")
                .storage_attachments
                .clone();
            if self.backend.validate_profile(profile).is_err()
                || self.backend.validate_storage(vm_id, &storage).is_err()
            {
                if state == VmState::Running {
                    self.vms.get_mut(&vm_id).expect("VM checked above").state = VmState::Stopping;
                    if let Err(error) = self.persist() {
                        self.vms.get_mut(&vm_id).expect("VM checked above").state = state;
                        return Err(error);
                    }
                }
                self.backend
                    .stop_immediately(vm_id)
                    .map_err(HypervisorError::Backend)?;
                self.resources
                    .release(vm_id)
                    .map_err(HypervisorError::Reservation)?;
                self.vms.get_mut(&vm_id).expect("VM checked above").state = VmState::Failed;
                self.persist()?;
                return Ok(VmState::Failed);
            }
            return Ok(state);
        }

        let next_state = match state {
            VmState::Running => VmState::Failed,
            VmState::Stopping => VmState::Stopped,
            _ => unreachable!("state was checked above"),
        };
        self.resources
            .release(vm_id)
            .map_err(HypervisorError::Reservation)?;
        self.vms.get_mut(&vm_id).expect("VM checked above").state = next_state;
        self.persist()?;
        Ok(next_state)
    }

    /// Returns the currently known lifecycle state for a registered VM.
    pub fn state(&self, vm_id: u64) -> Option<VmState> {
        self.vms.get(&vm_id).map(|vm| vm.state)
    }

    /// Returns the configured isolation profile for a registered VM.
    pub fn profile(&self, vm_id: u64) -> Option<IsolationProfile> {
        self.vms.get(&vm_id).map(|vm| vm.profile)
    }

    /// Returns the manager's resource ledger.
    pub fn resources(&self) -> &ResourceLedger {
        &self.resources
    }

    /// Returns the backend for read-only inspection.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Returns the backend for operations that require mutable access.
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    fn snapshot(&self) -> ManagerSnapshot {
        ManagerSnapshot {
            vms: self
                .vms
                .iter()
                .map(|(vm_id, vm)| VmSnapshot {
                    vm_id: *vm_id,
                    config: vm.config,
                    profile: vm.profile,
                    state: vm.state,
                    storage_attachments: vm.storage_attachments.clone(),
                    network_attachments: vm.network_attachments.clone(),
                    device_assignments: vm.device_assignments.clone(),
                    device_profile: vm.device_profile,
                })
                .collect(),
        }
    }

    fn persist(&mut self) -> Result<(), HypervisorError> {
        let snapshot = self.snapshot();
        if let Some(store) = &mut self.store {
            store.save(&snapshot).map_err(store_error)?;
        }
        Ok(())
    }
}

fn permit_classes(
    vm_id: u64,
    profile: DeviceProfile,
    classes: impl IntoIterator<Item = DeviceClass>,
) -> Result<(), HypervisorError> {
    match classes.into_iter().find(|class| !profile.permits(*class)) {
        Some(class) => Err(HypervisorError::DeviceClassForbidden { vm_id, class }),
        None => Ok(()),
    }
}

/// Checks a VM's devices against the ledger and returns the lock still held.
///
/// Returns `None` when no ledger is configured or the VM has no devices.
fn admit_devices<'a>(
    ledger: Option<&'a Mutex<DeviceAssignmentLedger>>,
    vm_id: u64,
    devices: &[DeviceAssignment],
) -> Result<Option<MutexGuard<'a, DeviceAssignmentLedger>>, HypervisorError> {
    let Some(ledger) = ledger.filter(|_| !devices.is_empty()) else {
        return Ok(None);
    };
    let guard = ledger
        .lock()
        .map_err(|_| HypervisorError::DeviceLedgerPoisoned)?;
    guard
        .check_vm_may_use(vm_id, devices)
        .map_err(HypervisorError::DeviceAssignment)?;
    Ok(Some(guard))
}

fn store_error(error: StoreError) -> HypervisorError {
    HypervisorError::Store(error.to_string())
}
