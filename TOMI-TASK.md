# Development handoff

The public library provides VM resource request validation, an in-process
resource ledger, VM lifecycle transitions, and a backend-neutral manager.
Positive vCPU and memory requests are accepted. Lifecycle transitions are
accepted only when valid for the current state. Invalid events return the
current state and event in a typed error.

Lifecycle tests were written before implementing the transition function. The
initial stub produced expected assertion failures. Resource validation also
has recorded RED-to-GREEN evidence from the initial slice.

Backend reconciliation contracts cover unexpected process exit, completed
shutdown, and status-query failure. The first compile after adding the status
contract exposed the missing QEMU adapter implementation. The complete contract
suite and real QEMU lifecycle tests now pass. Durable state uses the
`ManagerStore` contract and a versioned atomic file store. Manager startup
checks persisted active states against backend liveness before restoring
reservations. A real QEMU integration test drops and recreates the manager,
reattaches over QMP, and then stops the VM. The QEMU adapter selects TCG or KVM
explicitly. Local integration tests passed with both accelerators.

Run from the repository root:

    cargo fmt --check
    cargo test --locked --offline
    cargo check --locked --offline --all-targets
    cargo clippy --locked --offline --all-targets -- -D warnings
    cargo doc --locked --offline --no-deps
    cargo package --locked --offline --allow-dirty
    FOLE_QEMU_BINARY=/usr/bin/qemu-system-x86_64 cargo test --locked --offline

The contract suite uses no external Rust crates. The manager is synchronous,
and resource capacity is supplied by the consumer. Backend adapters are
responsible for rolling back partial start failures. File persistence stores VM
identities, resource requests, isolation profiles, and lifecycle intents. It
does not store backend launch configuration, guest disks, or secrets. Consumers must configure backend
launch data before restoring a manager. QEMU reattachment uses the existing
per-VM QMP socket on Unix hosts. Concurrent managers sharing one runtime
directory or state file are not coordinated. Resource accounting currently
covers vCPU and memory requests. Physical GPU/PCI passthrough and host bridge
creation remain outside this foundational slice. QEMU supports
multiple block devices plus user networking or a pre-existing tap interface.
Other backend adapters remain outside this slice. The compiling
usage example lives in `examples/qemu_manager.rs`.

The foundational library, persistence boundary, local file store, QEMU adapter,
consumer-defined start admission hook, isolation-profile persistence, and
capability-validation contract are implemented. The admission hook runs before
start intent, reservation, or backend effects. `LeaseAuthorizationController`
tracks consumer-authenticated grants against monotonic deadlines. Missing leases
expire, renewals replace the deadline, and explicit revocation remains until a
new grant. Batch authorization reconciliation checks every registered VM and
collects errors by identity. Unknown controller state attempts immediate
shutdown. Revocation invalidates consumer-owned credentials before immediate
shutdown and still attempts shutdown when invalidation fails. Consumers must
authenticate grants and schedule reconciliation. No background scheduler,
durable lease provider, or durable credential invalidation integration is
implemented. Capability validation requires SEV-SNP or TDX plus hardware-backed
TPM 2.0 for the confidential profile. The Linux probe observes kernel settings,
TPM versions, and IOMMU groups but does not verify hardware backing, launch
capability, device assignment, or attestation. Further work includes trusted
capability discovery, coordinated multi-manager ownership, richer resource
dimensions, boot integration, and additional backend adapters as their public
contracts are defined.

## Previous slice — monotonic authorization leases

Contract: a consumer-authenticated lease remains valid only until a monotonic
deadline, absence and expiry fail closed, explicit revocation persists until a
new grant, and manager reconciliation attempts shutdown when trusted local
state is unavailable. Batch reconciliation must continue through all registered
VMs and report failures by ID.

RED: `cargo test --locked --offline --test lease_contract` failed because the
lease controller and clock contract did not exist. The batch test then failed
because `reconcile_all_authorization` was absent.

GREEN: `FOLE_QEMU_BINARY=/usr/bin/qemu-system-x86_64 cargo test --locked --offline`
passed 75 contract tests, including real QEMU TCG/KVM lifecycle checks. Also
passed `cargo fmt --check`, `cargo check --locked --offline --all-targets`,
`cargo clippy --locked --offline --all-targets -- -D warnings`,
`cargo doc --locked --offline --no-deps`,
`cargo package --locked --offline --allow-dirty`, and `git diff --check`.

Limit: lease grants are authenticated by consumers, leases are in-memory, and
the consumer must schedule reconciliation. No durable lease provider or
background scheduler is included. Continue with concrete capability discovery
and attestation, then platform-specific boot, storage, network, and device
adapters under the generic contracts in `docs/architecture.md`.

## Latest slice — Linux capability observation

Contract: inspect selected Linux KVM module settings, TPM sysfs versions, and
PCI IOMMU group membership. Keep absent and malformed states distinct, ignore
`tpmrm` aliases, and never infer physical TPM backing or safe device assignment
from sysfs alone.

RED: `cargo test --locked --offline --test linux_capability_probe` failed
because the host probe types, IOMMU inventory fields, and
`TpmBacking::Unverified` did not exist.

GREEN: `FOLE_QEMU_BINARY=/usr/bin/qemu-system-x86_64 cargo test --locked --offline`
passed 82 contract tests, including real QEMU TCG/KVM lifecycle tests.
`cargo run --locked --offline --example linux_host_probe` ran on this host and
reported an accessible KVM path, a TPM 2.0 with unverified backing, TDX disabled,
and IOMMU groups. Also passed `cargo fmt --check`, `cargo check --locked --offline --all-targets`,
`cargo clippy --locked --offline --all-targets -- -D warnings`,
`cargo doc --locked --offline --no-deps`,
`cargo package --locked --offline --allow-dirty`, and `git diff --check`.

## Current slice — storage attachments

Contract: attach consumer-owned stable volume identities to stopped VMs, with a
unique guest device ID, a boot or data role, and read-only or read/write access.
Persist metadata, restore it after manager restart, roll back changes on store
failure, and require adapters to validate it before launch. QEMU launch disks
must match the attachment IDs and access mode.

RED: storage contract tests were added for duplicate identities, multiple boot
volumes, and invalid device IDs before the storage API and manager behavior.

GREEN: the storage, manager, persistence, and QEMU targeted contract suites
passed. File-store v1/v2 snapshots migrate to v3 with empty attachments. Broader
offline validation is still pending for this slice.

Limit: Fole stores attachment metadata only. It does not allocate, delete,
encrypt, snapshot, or hotplug volumes. Device and volume ownership remain with
consuming applications and backend adapters.

Limits: this probe does not issue KVM capability ioctls, validate a QEMU launch,
verify the TPM physical trust boundary, bind devices, or perform attestation.
The host report is diagnostic input only and cannot authorize confidential
execution or device assignment by itself.

## Current slice — network attachment identity

Contract: preserve consumer-owned network IDs and stable guest interface IDs as
manager metadata. Multiple interfaces may use one network ID. Interface IDs are
unique per VM. Attachment changes are stopped-only and persistent, backend
support is required before launch and during recovery, and the QEMU adapter
matches both IDs before launch. Attachment identity does not imply route,
gateway, firewall, or isolation enforcement.

RED: `cargo test --locked --offline --test network_contract` failed because the
network module and public contract did not exist.

GREEN: all 106 contract tests pass, including network domain, manager,
persistence migration, QEMU binding, and real QEMU lifecycle coverage. Also
passed format, check, clippy, documentation, package, and diff validation.

Limit: gateway routing policy, bridge creation, firewall rules, and host-level
allowed/denied route tests are not implemented. The phase remains in progress.

## Device assignment integration

Device assignments now flow through `HypervisorManager`, persist in manager
state v5, and are checked before launch and recovery. One host inventory ID
cannot be configured for multiple VMs in the same manager. The QEMU adapter
fails closed for non-empty assignments because this backend does not implement
host-device assignment. The reusable `DeviceAssignmentLedger` remains the
consumer-side inventory and exclusive ownership contract.

RED: `cargo test --locked --offline --test device_manager_contract` failed
because backend device validation and manager assignment APIs did not exist.

GREEN: targeted device, manager, persistence, and QEMU contract suites pass,
including all-or-nothing ownership, cross-VM uniqueness, unsupported-backend
rejection, and v1-v4 state migration. Full repository validation is pending.

Limit: no physical inventory discovery, IOMMU or driver setup, device reset,
mediated GPU sharing, scheduling, or confidential GPU support is implemented.
Preemption bookkeeping was added in the next slice.

## Previous slice — host-priority device preemption

Contract: the host has priority for a guest-owned device. A demand gives the
guest at most five seconds to checkpoint, on a fixed monotonic deadline that
repeated demands cannot extend. At the deadline the consumer is told once to
stop the guest. The host is ready only after an adapter confirms quiescence for
the same device, VM, and demand. Cancellation is accepted only before the
deadline. Demands on different devices are independent.

Files: `src/device.rs` and `tests/device_preemption_contract.rs`. The state lives
in `DeviceAssignmentLedger` because it owns device ownership and must block
reassignment of a demanded device. This adds the public
`DeviceAssignmentError::ReservedForHost` variant, so exhaustive matches in
consumers need a new arm.

RED: `cargo test --locked --offline --test device_preemption_contract` first
failed to compile because the API did not exist (exit 101). With logic-free
stubs, 14 of 16 tests then failed. The other two were the grace constant check
and the early-confirmation test, whose expected value matched the stub's.

GREEN: the same command passed all 16 tests. The device, manager, persistence,
and QEMU regression suites passed.
`FOLE_QEMU_BINARY=/usr/bin/qemu-system-x86_64 cargo test --locked --offline`
passed 161 tests, up from 145, including real QEMU lifecycle tests. Also passed
`cargo fmt --check`, `cargo check --locked --offline --all-targets`,
`cargo clippy --locked --offline --all-targets -- -D warnings`,
`cargo doc --locked --offline --no-deps`,
`cargo package --locked --offline --allow-dirty`, and `git diff --check`.

Limit: this is in-memory bookkeeping tested without hardware. It provides no GPU
memory confidentiality, driver reset, PCI detach, guest checkpointing, QEMU
hot-unplug, or hardware safety. Those remain adapter responsibilities, and the
ledger cannot verify an adapter's confirmation. Consumers must poll by the
deadline, perform and retry the stop, and keep `HypervisorManager` from starting
a VM whose device is demanded or in host use. Demands are lost on restart.

The next slice added a QEMU step toward the provider adapter.

## Previous slice — QEMU vhost-user devices and confirmed unplug

Contract: a VM may be configured with vhost-user PCI devices, each matching one
persisted `DeviceAssignment` on inventory ID and guest ID. Any other non-empty
assignment is still rejected. The argument builder accepts Q35, ARM `virt`, and
`sbsa-ref` machine names because its root ports attach to `pcie.0`. QEMU still
validates whether the selected executable supplies that machine and bus.
`request_device_unplug` succeeds only after QEMU accepts `device_del` and emits
`DEVICE_DELETED` for exactly that guest device ID.

Files: `src/qemu/mod.rs` (configuration, validation, arguments),
`src/qemu/backend.rs` (registration, unplug operation), new `src/qemu/qmp.rs`
(session, parser, correlation), and `tests/qemu_device_contract.rs`. No
dependency was added. `QemuLaunchConfig` and existing functions keep their
signatures, so no call site changed. `QemuConfigError` and `QemuBackendError`
gained variants, so exhaustive matches in consumers need new arms. All QMP
commands now use the session: responses are matched by command ID and each
command has a two-second total deadline.

RED: `cargo test --locked --offline --test qemu_device_contract` first failed to
compile because the API did not exist. With logic-free stubs, 21 of 22 contract
tests and the command-encoding unit test failed. The remaining test checks that
existing arguments are unchanged.

GREEN: the same tests passed after implementation. Later machine-compatibility
tests first failed for ARM `virt`, versioned `virt`, and `sbsa-ref`, then passed
after widening the accepted machine names. The GPU model test was added
afterwards to record observed QEMU behavior, so it has no RED. The full suite
with system QEMU and the fork integration binary passed 195 tests, up from 161.
Also passed `cargo fmt --check`,
`cargo check --locked --offline --all-targets`,
`cargo clippy --locked --offline --all-targets -- -D warnings`,
`cargo doc --locked --offline --no-deps`,
`cargo package --locked --offline --allow-dirty`, `git diff --check`, and the
current AICP checker.

Real QEMU 11.1.4 evidence: a `vhost-user-blk-pci` device served by
`qemu-storage-daemon` was removed after a small guest acknowledged ejection, and
the request timed out with a halted guest. `vhost-user-gpu-pci` started with
QEMU's `vhost-user-gpu` backend, but QEMU refused its unplug with "does not
support hotplugging". Freeing that model still requires stopping the VM.
QEMU 11.1.4 also started the `virt`, `virt-9.2`, and `sbsa-ref` machines with a
vhost-user block device behind a root port on `pcie.0`. ARM unplug was not tested.

Limit: the machine gate uses names and does not verify the executable
architecture or `pcie.0` bus. Removal does not show a guest checkpoint, backend process shutdown, GPU
memory clearing or reset, safe host GPU reuse, or confidentiality. It does not
change the ledger or persisted assignments. The backend process can access all
guest RAM. No physical GPU or full guest operating system was tested. Removal
that completes while no QMP session is attached cannot be confirmed.

The next slice integrated preemption with the manager.

## Previous slice — manager integration of device preemption

Contract: `HypervisorManager` can share an `Arc<Mutex<DeviceAssignmentLedger>>`.
A VM with device assignments then starts only if every device is known, Ready,
owned by that VM, and free of host demands. The lock is held from that check until
`VmBackend::start` returns. Poisoning rejects the start before reservation, saved
intent, or backend effects. Behavior without a ledger is unchanged.
`with_store_and_device_ledger` installs the ledger before recovery and immediately
stops live device VMs it does not grant. `set_device_ledger` is refused while a
device VM is active. The manager never assigns, releases, or confirms devices.

Files: `src/manager.rs` (setter, recovery constructor, start gate),
`src/device.rs` (crate-private check, sharing the readiness and demand rules with
`assign`), and new `tests/manager_preemption_contract.rs`. No dependency was
added. `DeviceAssignmentError::NotOwnedByVm`,
`DeviceAssignmentError::GuestIdentityMismatch`, and
`HypervisorError::DeviceLedgerPoisoned` are new, so exhaustive matches in
consumers need new arms.

Decisions: the ledger check follows the consumer admission policy, so a policy may
lock the ledger itself. During recovery a poisoned ledger stops the live device
VM instead of returning an error, because an error would leave it running
unchecked. VMs without device assignments never use the ledger.

RED: `cargo test --locked --offline --test manager_preemption_contract` first
failed to compile because the API did not exist. With logic-free stubs, 9 of 15
tests failed. The other six preserve behavior that already held: no ledger, VMs
without devices, granted recovery, and a policy that locks the ledger. Six
temporary defects showed that those six, and the lock-scope test, can fail: early
lock release, gating VMs without devices, late installation during recovery,
locking before the policy, rejecting when no ledger is configured, and rejecting
granted VMs during recovery. All were reverted.

GREEN: all 17 tests pass. A follow-up audit added two tests for exact guest
identity matching during start and recovery. The full suite with system QEMU
11.1.4 and the QEMU fork binary (`FOLE_QEMU_BINARY` and
`FOLE_QEMU_FORK_BINARY`) passed 212 tests, up from 195, and the fork unplug test
ran without skipping. Also passed
`cargo fmt --check`, `cargo check --locked --offline --all-targets`,
`cargo clippy --locked --offline --all-targets -- -D warnings`,
`cargo doc --locked --offline --no-deps`,
`cargo package --locked --offline --allow-dirty`, `git diff --check`, and the AICP
checker.

Consumer responsibilities: keep ledger ownership in step with manager metadata;
never lock the ledger from a backend or store, or while calling `start`; take
`Instant::now` after acquiring the lock for a demand; keep polling demands for
running VMs, because `reconcile` does not consult the ledger.

Restart responsibilities: the ledger is not persisted. Rebuild its inventory from
current health, assign each device to its recorded VM, and repeat demands that are
still needed before calling the recovery constructor. A device already demanded
at that point causes an immediate stop without checkpoint grace. If the
constructor returns an error, recovery may be incomplete and VMs may still be
running. Retry stops left in `Stopping`. The full order is in
`docs/architecture.md`, phase 8.

Limit: tested with a fake backend and no hardware. A VM stop or `DEVICE_DELETED`
is still not evidence of GPU quiescence. The ledger is in-memory, and a demanded
device discovered during recovery causes immediate stop without checkpoint grace.

The next slice made the manager enforce due demands.

## Current slice — manager enforcement of host demands

Contract: `HypervisorManager::enforce_host_demand(device_id, now)` polls one
existing demand. Before the deadline it returns `AwaitCheckpoint` without a stop.
At or after it, the manager immediately stops the VM named by the demand and
returns `AwaitQuiescence`. While the demand is unconfirmed, each call retries a
VM still `Running` or `Stopping`, because the ledger issues `StopGuest` only
once. `HostReady` never causes a stop. The lock is released before backend and
store calls. The manager never confirms quiescence, releases ownership, or ends a
demand.

Files: `src/manager.rs` (operation and errors), `src/device.rs` (crate-private
demand owner lookup, plus an exact-assignment check extracted from the start
gate), and `tests/manager_preemption_contract.rs`. No dependency was added.
`HypervisorError::DeviceLedgerNotConfigured` and
`HypervisorError::DevicePreemption` are new, so exhaustive matches in consumers
need new arms.

Decisions:

- A due host demand takes priority over manager/ledger metadata consistency. The
  manager attempts to stop the ledger owner and any other active registered VM
  whose metadata names the device. A missing owner registration is reported
  after known matching VMs are stopped.
- An inactive VM needs no stop. This does not confirm provider quiescence.
- A failed stop keeps the demand unconfirmed and is retried on the next call.

RED: the 19 new tests first failed to compile because the API did not exist. With
a stub that returned a fixed `StopGuest` for an invalid VM, all 19 failed on
assertions and the 17 existing tests passed.

GREEN: all 36 tests in the file pass. They cover deadline boundaries, confirmed
demands, retries, persistence errors, unlocked backend/store calls, missing and
poisoned ledgers, unknown demands and VMs, inconsistent records, exited VMs, and
multiple demands for one VM. Mutation testing was not rerun after the contract
correction, so no mutation score is claimed.

Review correction: a due demand must still stop the ledger owner when manager
metadata omits the device, guest IDs disagree, or ledger ownership was released
while the demand remained active. The original assertions left that VM running
after the deadline. They were changed first and `cargo test --locked --offline
--test manager_preemption_contract` reproduced four failures. The manager now
attempts the host-priority stop for the owner and all active registered VMs
whose metadata names the device. All 36 focused tests pass after the correction.

The full suite with system QEMU and the urupema-virt `forja-runtime-check` build
(`FOLE_QEMU_BINARY` and `FOLE_QEMU_FORK_BINARY`) passed 231 tests, up from 212.
Also passed `cargo fmt --check`,
`cargo check --locked --offline --all-targets`,
`cargo clippy --locked --offline --all-targets -- -D warnings`,
`cargo doc --locked --offline --no-deps`,
`cargo package --locked --offline --allow-dirty`, `git diff --check`, and the AICP
checker. With the `arch-scope` fork build, the fork unplug test fails because that
QEMU aborts at launch. It fails the same way on commit 04656fb, without this
change.

Limit: tested with a fake backend and no hardware. Enforcement is only as timely
as the consumer's calls. A confirmation that arrives after the lock is released
does not prevent the stop. If saving the final `Stopped` state fails, the error
is returned once; a later call sees an inactive VM and does not save again. The
stored `Stopping` record is resolved by recovery or replaced by the next save.

Next: supervise backend processes and define the evidence needed to confirm
quiescence. Phase 8 remains in progress.

## Current slice — authorization scheduling decision

Question: can Fole offer a reusable periodic authorization scheduler without
owning the manager, controller, or invalidator lifecycle, or a runtime executor?

Decision: no. It could not bound the delay from a lease deadline to a confirmed
stop, so no scheduler or timer helper was added. The reasons and the minimal host
runtime contract are in `docs/architecture.md`, phase 4.

Evidence:

- `src/manager.rs`: start, stop, and reconciliation all need `&mut self`. The
  batch is serial in VM ID order. `stop_immediately` returns before the backend
  call when saving the stop intent fails.
- `src/qemu/backend.rs`: start waits up to five seconds for QMP, plus any
  connection attempt in progress. Graceful stop waits 30 seconds by default, then
  up to about five more. A detached process that ignores QMP cannot be killed.
- A temporary crate outside the repository, checked with `cargo check --offline`:
  `HypervisorManager<QemuBackend>` failed a `Send` bound because of
  `dyn ManagerStore` (E0277), and so did `dyn CredentialInvalidator` (E0277).
  Calling `grant_for` while another thread borrowed the lease controller mutably
  failed with E0499. `QemuBackend` and `LeaseAuthorizationController` are `Send`.

RED and GREEN: not applicable. No behavior changed and no test was added. The
compile failures above are design evidence, not a RED step.

Files: `docs/architecture.md`, `README.md`, `.aicp`, and this record.

Regression: `FOLE_QEMU_BINARY=/usr/bin/qemu-system-x86_64 cargo test --locked
--offline` passed 231 tests, with `FOLE_QEMU_FORK_BINARY` unset, so the fork
unplug test did not exercise a fork build. Also passed `cargo fmt --check`,
`cargo check --locked --offline --all-targets`,
`cargo clippy --locked --offline --all-targets -- -D warnings`,
`cargo doc --locked --offline --no-deps`, and `git diff --check`.
No AICP checker was found locally; the manifest got only a quote, duplicate-ID,
and single-header check.

Limit: the host contract is documented, not implemented or tested here. The
timings were read from the code, not measured.

Next: a durable lease source and stale-response policy, and durable credential
invalidation. Phase 4 remains in progress.
