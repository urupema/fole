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
reattaches over QMP, and requests a stop, which stays unconfirmed because the
process is detached. The QEMU adapter selects TCG or KVM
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
QEMU tap arguments explicitly disable host scripts and downscripts.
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
  batch is serial in VM ID order. Immediate stop now attempts the backend even
  when saving stop intent fails, as covered by the current regression slice.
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

## Previous slice — a detached QEMU exit is never assumed

Defect: for a QEMU process without a `Child` handle, the adapter treated a QMP
disconnect as an exit. The first version of this slice reconnected, but still
accepted a refused or missing socket as an exit. Neither is proof. The manager
could release resources and allow a second start on the same disks.

RED: `FOLE_QEMU_BINARY=/usr/bin/qemu-system-x86_64 cargo test --locked --offline
--test qemu_backend_contract` failed four tests. `is_running` returned
`Ok(false)` for refused and missing sockets, and both the scripted and the real
QEMU detached stops returned success.

GREEN: `Ok(false)` and a confirmed stop now require that this backend reaped its
own child. Otherwise the result is `QemuBackendError::LivenessUnknown`, and the
socket is left in place. Owned children and live reconnects behave as before.

A stress run then failed 10 of 60 times: a reconnect was reset instead of
refused, which returned a generic `Qmp` error. Any failed reconnect to a recorded
process now returns `LivenessUnknown`.

Files: `src/qemu/backend.rs`, `src/manager.rs` (documentation only),
`tests/qemu_backend_contract.rs`, `docs/architecture.md`, `README.md`, `.aicp`,
and this record.

Behavior changes: `is_running` returns `LivenessUnknown` instead of `Ok(false)`
for a VM that this backend never started. `start` no longer removes a stale
socket.

Limit: a detached stop is currently unrecoverable inside the library, even when
QEMU shut down normally. The VM stays `Stopping` with its resources reserved. If
an active VM's process is unreachable at restart, `with_store` fails for the
whole store. `docs/architecture.md` phase 4 has the details. Nothing here
establishes GPU, DMA, or memory quiescence.

Next: persist a process identity that is safe against PID reuse, so that a
detached exit can be proven. Phase 8 remains in progress.

## Previous slice — QMP socket removal checks identity

Defect: after reaping its own child, `QemuBackend::forget_reaped` unlinked the QMP
path unconditionally. If a live socket had replaced the child's, it became
unreachable.

Contract: the backend records the device, inode, and creation time (where
available) of the socket it connects to, on start, attach, and reconnect. It
removes the path only while it is still a socket with that identity. Detached
liveness semantics are unchanged.

RED: `cargo test --locked --offline --lib backend` failed four of five new tests:
the replacement was deleted by `forget_reaped`, by `is_running` after an explicit
reap, and after a failed start, and so was a regular file at the path. The fifth
test guards removal of the backend's own socket and already passed.

GREEN: the identity check passed those tests, but then
`failed_real_qemu_launch_does_not_leave_a_blocking_socket` failed. Real QEMU binds
its socket, rejects a bad disk path, and exits before the backend sees the socket.
The leftover would have made every retry return `LivenessUnknown`. A failed start
that never observed a socket now removes one only if it refuses connections.
The inode-reuse test was added after the identity check, so it has no RED; it
fails when creation time is ignored.

Files: `src/qemu/backend.rs` (including unit tests),
`tests/qemu_backend_contract.rs`, `docs/architecture.md`, `.aicp`, and this record.

The full suite with system QEMU and the urupema-virt `forja-runtime-check` build
(`FOLE_QEMU_BINARY` and `FOLE_QEMU_FORK_BINARY`) passed 245 tests. The backend
unit tests and QEMU backend suite then passed 60 repeated runs. Also passed
`cargo fmt --check`, `cargo check --locked --offline --all-targets`,
`cargo clippy --locked --offline --all-targets -- -D warnings`,
`cargo doc --locked --offline --no-deps`,
`cargo package --locked --offline --allow-dirty`, `git diff --check`, and a local
AICP checker.

### Review correction — a matching socket can still have a listener

Defect: identity alone does not show that nobody is listening. Another process, for
example one that inherited the listener, can still accept connections on the
recorded inode after the child is reaped. `record_reaped` unlinked that path.

RED: `cargo test --locked --offline --lib backend` failed only the new
`forget_reaped_keeps_its_own_socket_while_another_process_listens`, because the path
was gone. In that test a separate process is the only holder of the listener.

GREEN: a matching socket is now removed only if it also refuses connections. The
first attempt probed before comparing identity, which sent a stray connection to
replacement sockets and failed three existing tests. Identity is now compared first.

The full suite, with both QEMU variables set as above, passed 285 tests. The
library unit tests and QEMU backend suite then passed 60 repeated runs. The fmt,
check, clippy, doc, package, and `git diff --check` gates listed above passed again.
The local AICP checker was not rerun; manifest references were checked with a
one-off script.

Limit: the identity check, the connection probe, and the unlink are not atomic, so
the runtime directory must stay private to one manager. A socket kept because
something still listens blocks a new `start` of that VM while it exists. The probe
is a blocking connect, so a listener that never accepts and has a full backlog could
stall cleanup; the existing QMP connect has the same limit. On filesystems without creation times, a replacement that
reuses the inode number cannot be told apart.

Next: unchanged. Persist a process identity that is safe against PID reuse.

## Current slice — inherited disk descriptors

Contract: `QemuInheritedDiskConfig` binds an inherited descriptor number to a volume
ID, device ID, role, access mode, and storage kind. With the path disks, it must
match the persisted attachments one-to-one. The field set follows the attachment map
that `urupema-disk-attach` writes (urupema-os commit `fd511a2f9f`). Fole neither
names nor parses that map.

New API: `QemuInheritedDiskConfig`, `QemuInheritedDiskKind`, `QemuBindings`,
`build_arguments_for_bindings`, `verify_inherited_disks`, and
`QemuBackend::set_inherited_disks`. Existing functions and struct fields are
unchanged. `QemuConfigError` and `QemuBackendError` gained variants, so a consumer
that matches them exhaustively must add arms.

RED: against a compiling stub, 14 of 16 tests in
`tests/qemu_inherited_disk_contract.rs` failed. The two that passed were a guard that
valid descriptors keep their flags, and a node-name length test that was vacuous
until it also required four nodes.

GREEN: all 16 pass. With QEMU 11.1.4 and the urupema-virt `forja-runtime-check`
build, a boot sector on a read-only descriptor fails to write its own disk, then
writes a second disk through a writable descriptor. The test re-executes itself
through `sh` redirections, so descriptors really are inherited. 40 repeated runs
passed. Removing the protocol node's read-only option, the close-on-exec check, the
shared-target check, the cross-VM check, or the boot index each failed a test.

The full suite with both QEMU variables set passed 262 tests. Also passed the fmt,
check, clippy, doc, and package gates listed at the top, and `git diff --check`.

Decisions:

- `kind` is an addition to the launcher's fields. QEMU's `file` driver refuses block
  devices and `host_device` refuses regular files.
- A writable descriptor is refused for a read-only disk. QEMU does the same.
- Inherited device IDs must start with a letter, which QEMU requires. The launcher
  and `StorageAttachment` also allow a leading digit or punctuation, so such an ID is
  rejected with `InvalidDeviceId`.
- A start is refused while another VM's listed descriptor would be inherited.

Limits: a data path only, with no confidentiality. No real block device was tested.
Unlisted inheritable descriptors are rejected for every VM, as described below. `docs/architecture.md` phase 6 has the full list.

Files: `src/qemu/inherited_disk.rs`, `src/qemu/mod.rs`, `src/qemu/backend.rs`,
`tests/qemu_inherited_disk_contract.rs`, `README.md`, `docs/architecture.md`,
`.aicp`, and this record.

### Follow-up — unlisted inheritable descriptors

Contract: a VM with inherited disks is not started while this process holds any
other descriptor from 3 up without close-on-exec. `verify_inherited_disks` lists
`/proc/self/fd` after the existing checks and returns the new
`QemuConfigError::UnexpectedInheritedFd`. Descriptors 0 to 2 are exempt because
`QemuBackend` redirects them. An unreadable list or an entry that is not a number
returns `InheritedDisksUnsupported`. No descriptor is changed.

RED: with only the error variant added, the unlisted-descriptor tests for
`verify_inherited_disks` and for `start` failed. The listing unit test failed against
a stub. The close-on-exec acceptance test and the cross-VM error test are guards and
passed at once. The second then failed when the scan was added, because the scan hid
`InheritedDiskExposed`; the backend now runs the cross-VM check first.

GREEN: the full suite with system QEMU 11.1.4 and the urupema-virt
`forja-runtime-check` build passed 267 tests. Removing the scan, or its
close-on-exec, listed-descriptor, or standard-stream exemption, each failed a test.
40 repeated runs of the inherited-disk tests passed. Also passed the fmt, check,
clippy, doc, and package gates listed at the top, and `git diff --check`.

This follow-up let an empty disk list skip the scan. The correction below removed
that exception.

Residual race: the listing is not atomic, and it is separate from `Command::spawn`.
Another thread can open an inheritable descriptor, clear close-on-exec, or replace a
listed descriptor in between, and QEMU then receives the result undetected. No other
thread may do so during a start.

### Correction — VMs without inherited disks

Contract: every QEMU launch is refused while this process holds an inheritable
descriptor from 3 up that is not in that VM's list, including when the list is empty.
Descriptors 0 to 2 stay exempt. Unlisted close-on-exec descriptors are accepted, and
no descriptor is changed.

RED: with production code unchanged, 2 of 24 tests in
`tests/qemu_inherited_disk_contract.rs` failed. `verify_inherited_disks(&[])` returned
`Ok(())` with descriptor 7 inheritable, and a VM without disks ran its executable.
The close-on-exec test for an empty list is a guard and passed at once.

GREEN: removing the empty-list return made all 24 pass. The full suite with system
QEMU 11.1.4 and the urupema-virt `forja-runtime-check` build passed 271 tests.

Test changes: the assertion that an empty list passes was removed. The second half of
`start_refuses_to_leak_another_vms_descriptors` launched a VM without disks while
other descriptors leaked, so it is now
`start_ignores_another_vms_closed_descriptors`, with only descriptors 0 to 2 inherited.

Behavior change: path-only and diskless VMs no longer start when the launcher leaks an
inheritable descriptor, or where descriptors cannot be checked (`/proc` missing,
non-Linux Unix, or an unsupported architecture). Reattachment is unaffected.

Next: test with a real block device under the launcher. The detached-exit work in the
previous slice is unchanged.

## Current slice — inherited disk map parser

Contract: `parse_inherited_disk_map` turns
`v1;<fd>:<volume_id>:<device_id>:<role>:<access>[;...]` into
`QemuInheritedDiskConfig` values in entry order. This is the format that
`urupema-disk-attach` writes, checked against its source. The role is `boot` or
`data`, and access is `RO` or `RW`. The function takes text, not an environment
variable name. This replaces the earlier decision that Fole does not parse the map.

New API: `parse_inherited_disk_map` and `QemuInheritedDiskMapError`. No existing type
or function changed, and no dependency was added. `verify_inherited_disks` and the
check at each start are unchanged and still required.

RED: `cargo test --locked --offline --no-fail-fast --test
qemu_inherited_disk_map_contract --test qemu_inherited_disk_contract` against a stub
returning an empty list exited 101. All 12 new tests failed on assertions, 11 in the
new file and one in the existing file. The 24 existing tests passed.

GREEN: the same command passed all 36.
`FOLE_QEMU_BINARY=/usr/bin/qemu-system-x86_64 cargo test --locked --offline` passed
283 tests, up from 271. `FOLE_QEMU_FORK_BINARY` was not set, so the fork-only checks
did not run. Also passed the fmt, check, clippy, doc, and package gates listed at the
top, and `git diff --check`. Removing the canonical-number check, the static
validation, the access check, or the kind lookup each failed a test.

Decisions:

- Text errors are reported before any descriptor is looked at.
- Signs, leading zeros, whitespace, a trailing `;`, and an empty map are refused. The
  launcher writes none of these.
- A map without a boot disk is accepted. The launcher requires one, but Fole does not.
- An access mismatch is refused during parsing. Close-on-exec, shared storage, and
  unlisted descriptors are left to the launch check.

Limits:

- No automated test covers block-device inference, because opening one needs host
  privileges. A temporary program that opened `/dev/loop0` with `O_PATH` got
  `BlockDevice`. No block device was read, and the parser was not run under the real
  launcher.
- That program also showed that an `O_PATH` descriptor was accepted as read-only, a gap
  shared with the launch check. The follow-up below closes it.
- A device ID that starts with a digit or punctuation is valid for the launcher but
  refused here, as before, because QEMU refuses it.
- The descriptor can change after parsing. The race limits of the launch check apply.

Files: `src/qemu/inherited_disk.rs`, `src/qemu/mod.rs`,
`tests/qemu_inherited_disk_map_contract.rs`, `tests/qemu_inherited_disk_contract.rs`,
`README.md`, `docs/architecture.md`, `.aicp`, and this record.

Next: use the parser in a manager process under the launcher with a real block device.

### Follow-up — `O_PATH` descriptors

Contract: `parse_inherited_disk_map` and `verify_inherited_disks` refuse a descriptor
opened with `O_PATH` for both `RO` and `RW`, with the existing
`QemuConfigError::InheritedFdAccessMismatch`. The parser wraps it in `InvalidDisks`.
Such a descriptor cannot be read or written, but its access bits look read-only.

RED: with production code unchanged, `cargo test --locked --offline --no-fail-fast
--test qemu_inherited_disk_map_contract --test qemu_inherited_disk_contract` exited 101
with 36 passed and the 2 new tests failed. For `RO`, the parser returned a disk and the
launch check returned `Ok(())`. `RW` was already refused.

GREEN: `observe` now includes `O_PATH` in the access mask. The same command passed all
38 tests.

The launch test moves the descriptor from standard input to 5 and then replaces
standard input. The Rust runtime treats an `O_PATH` standard input as closed and opens
an inheritable `/dev/null` as an extra descriptor, which would fail the test for
another reason.

Files: `src/qemu/inherited_disk.rs`, `src/qemu/mod.rs` (documentation only), both
inherited-disk test files, `docs/architecture.md`, `.aicp`, and this record.

### Follow-up — cross-process inherited-disk ownership

Contract boundary: Fole refuses a second VM that would inherit a listed descriptor
from another VM in the same `QemuBackend`. It does not arbitrate descriptor reuse
between separate processes. The consumer must give each writable open file
description to one QEMU and must not hand it out again before that QEMU exits.

The Claude Code Bridge review ran two Fole processes sharing one writable
descriptor and started four QEMU processes concurrently. The source also confirms
that the duplicate-storage check is local to one verification call and that
`QemuBackend::check_inherited_disks` only inspects one backend's configured VMs.
`/proc/self/fdinfo` does not expose whether the original block open used `O_EXCL`,
and QEMU can receive the same descriptor again through `-add-fd`.

No cross-process lock was added. A separate lock-file protocol would be
cooperative, would require a trusted common lock directory and lifecycle-safe
passing of lock descriptors into QEMU, and still could not constrain privileged
host software. Do not treat `O_EXCL` as proof against reuse of the same descriptor.
Regular-file `O_EXCL` is not an ownership mechanism. This API makes no claim to
protect storage from other host processes or a privileged owner.

I checked the documentation and AICP against the implementation.
`cargo doc --locked --offline --no-deps`, the AICP checker, and `git diff --check`
passed. No behavior changed, so no RED/GREEN cycle applies. The experiment is an
audit finding, not proof that every QEMU/storage path behaves identically.

### Follow-up — literal QMP address paths

Contract: the QEMU argument builder accepts only nonempty literal QMP paths
without comma, equals, or control characters. QEMU's `unix:` address parser
accepts option syntax such as `path=/socket`; allowing `=` could make the
consumer's path check apply to a different location than QEMU uses.

RED: after adding the `path=/tmp/qmp.sock` contract case,
`cargo test --locked --test qemu_backend_contract
rejects_invalid_machine_names_and_qmp_paths` exited 101. The builder returned
`Ok` and generated `unix:path=/tmp/qmp.sock,server=on,wait=off`.

GREEN: the same test passed after `build_arguments_inner` rejected `=` in the
QMP path. The owner-VM launcher also rejects `=` before checking the filesystem
path. Its integration regression test creates the misleading relative parent
directory and confirms refusal before fake QEMU executes.

The Claude Code Bridge review reported a real-QEMU repro in which a configured
`path=` value selected a different socket path and removed an existing file.
The review also claimed Fole device IDs must begin with a letter. Source review
of the pinned Fole commit showed `validate_name` accepts any ASCII
alphanumeric/`._-` character in the first position, so that finding did not
justify changing the disk-config contract.

## Current slice — optional x86 UEFI pflash firmware

Contract: `build_arguments_for_bindings_with_firmware` takes an optional
`QemuFirmwareConfig { code, vars }`. `None` gives exactly the previous arguments,
and `build_arguments_for_bindings` delegates with `None`. With firmware, a
read-only code drive (pflash unit 0) and a writable vars drive (unit 1) follow
`-display none` and precede every disk and device. Paths that are not absolute,
UTF-8 without terminal-control or bidirectional-format characters, or have a filename component return `InvalidFirmwarePath`. Path
strings that compare equal return `SharedFirmwarePath`. The builder does not check
whether either file exists.

Files: `src/qemu/mod.rs` and `tests/qemu_firmware_contract.rs`.

RED: `cargo test --locked --offline --test qemu_firmware_contract` ran against a
stub that ignored firmware. Four tests failed on their assertions. The legacy
default test passed because it characterizes existing behavior.

GREEN: all five tests passed after the implementation.

Smoke: a manual TCG run of the system QEMU used the same two drive options, typed
by hand, with the installed OVMF images and a temporary vars copy whose name
contained a comma. QMP reported `pflash0` read-only and `pflash1` writable. OVMF
reached its boot manager. The vars copy changed and the code image did not. This
run is not automated.

Limits: checks are textual, so links to one file are not detected. Machine support
for pflash is left to QEMU. Backend wiring is recorded in the next slice. The vars
file is an ordinary host file and is not TPM protected. The two new
`QemuConfigError` variants break consumers that match the enum exhaustively.

## Current slice — UEFI firmware in `QemuBackend`

Contract: `QemuBackend::set_firmware(vm_id, Option<QemuFirmwareConfig>)` stores the
firmware of one VM, and every later start passes it to
`build_arguments_for_bindings_with_firmware` with the VM's vhost-user devices and
inherited disks. `None` restores the default. An unconfigured VM returns
`UnknownVm`, a tracked process returns `AlreadyRunning`, and invalid paths return
`Config`. `QemuLaunchConfig` is unchanged.

Files: `src/qemu/backend.rs`, `src/qemu/mod.rs` (documentation only),
`tests/qemu_backend_contract.rs`, `tests/qemu_firmware_contract.rs`,
`tests/qemu_inherited_disk_contract.rs`, `README.md`, `docs/architecture.md`,
`.aicp`, and this record.

RED: `cargo test --locked --offline --test qemu_backend_contract
qemu_backend_starts_and_stops_a_vm_with_uefi_firmware` did not compile, because
`set_firmware` did not exist. With a no-op stub that test passed on real QEMU, so it
cannot show that firmware is applied. Three more tests failed on their assertions
against the stub: refused settings, refusal while running, and the arguments received
by a recording executable with firmware, vhost-user, and inherited disks combined.

GREEN: all four pass. The full suite passed 294 tests, both without the QEMU
variables and with `FOLE_QEMU_BINARY`, `FOLE_QEMU_FIRMWARE_CODE`, and
`FOLE_QEMU_FIRMWARE_VARS` set to QEMU 11.1.4 and the installed OVMF images. A manual
wrapper run confirmed that the real test passes both pflash drives. The fmt, check,
clippy, and doc commands above also passed.

Limits: the setting lives in the backend, not in the state file, so a new backend
needs it again. The real test checks start and stop, not that the guest boots, and is
skipped without the three variables. A `vars` file shared by two VMs is not detected.
Nothing here provides TPM protection, Secure Boot enforcement, or confidential launch.

## Current slice — real QEMU evidence that both pflash devices are attached

Contract: `qemu_backend_starts_and_stops_a_vm_with_uefi_firmware` fails unless a
running QEMU reports the code image attached read-only to `system.flash0` and the vars
image attached writable to `system.flash1`, with no other drive. Library code and the
public API are unchanged.

Files: `tests/qemu_backend_contract.rs`, `README.md`, `docs/architecture.md`, `.aicp`,
and this record.

Method: QMP `query-block`, whose `qdev` member names the device using a drive. The
backend occupies its only monitor, so a test launcher adds a second one.

RED: in a temporary copy, `None` replaced `self.firmware.get(&vm_id)` in
`src/qemu/backend.rs`. The earlier test passed; the new one failed with an empty drive
list. It also failed when the drives used `if=none`, which opens but does not attach
them.

GREEN: the test passes on the unmodified backend with QEMU 11.1.4 and the installed
OVMF images.

Limits: the test matches the text of QEMU's reply, so a change in member order,
spacing, or device paths would fail it. Only `q35` is covered. Guest boot and image
matching are not checked, and CI skips the test because it sets no firmware variables.

## Current slice — one VM per volume ID

Contract: a volume ID configured for one registered VM cannot be assigned to another,
even read-only or under a different device ID. A refused change leaves attachments and
saved state unchanged. A VM can update its own volume, and detaching releases the ID.
A snapshot with one volume ID in two VMs is invalid: the file store neither loads nor
saves it, and recovery fails before any backend call.

Files: `src/manager.rs`, `src/persistence.rs`, `tests/storage_manager_contract.rs`,
`tests/persistence_contract.rs`, `README.md`, `docs/architecture.md`, `.aicp`, and this
record.

RED: `cargo test --test storage_manager_contract --test persistence_contract
--no-fail-fast` failed four tests on their assertions: the cross-VM assignment, snapshot
validation, file store, and recovery tests. Recovery reached the backend's
`check_running`. The same-VM update and release test already passed and guards existing
behavior.

GREEN: both targeted suites pass. The full suite passed 302 tests, both without the
QEMU variables and with `FOLE_QEMU_BINARY`, `FOLE_QEMU_FIRMWARE_CODE`, and
`FOLE_QEMU_FIRMWARE_VARS` set. The fmt, clippy, doc, and `git diff --check` commands
passed. The QEMU alias tests are unchanged and use distinct volume IDs.

Limits: only consumer-supplied IDs within one manager and its snapshot are compared.
Two IDs for the same storage are left to the QEMU exact-alias check, and other managers,
processes, and hosts are not coordinated. Existing state with a shared ID no longer
loads and needs manual correction. The new `HypervisorError::VolumeAlreadyConfigured`
variant breaks consumers that match the enum exhaustively.

## Current slice — display selection in the QEMU argument builder

Contract: `build_arguments_for_bindings_with_firmware_and_display` takes the inputs of
`build_arguments_for_bindings_with_firmware` plus a `QemuDisplay` (`None`, `Gtk`,
`Sdl`, or `Curses`), which sets only the value after `-display`. Every existing builder
keeps its signature and its exact `-display none` arguments.

Files: `src/qemu/mod.rs`, `tests/qemu_display_contract.rs`, `README.md`,
`docs/architecture.md`, `.aicp`, and this record.

RED: `cargo test --locked --offline --test qemu_display_contract` ran before any source
change and did not compile, because the enum and builder did not exist. With the API
present but the display ignored, the variant test failed on its assertion for `Gtk`,
with `none` in place of `gtk`. The tests for existing builders and binding validation
passed at that point and guard existing behavior.

GREEN: all three display tests and the six firmware tests pass. The full suite passed
305 tests, both without the QEMU variables and with `FOLE_QEMU_BINARY` set. The
firmware image variables were not set, so the real UEFI test was skipped. The fmt,
check, clippy, and doc commands passed.

Limits: no display was opened. The builder adds no guest video device, and does not
check that QEMU, a graphical session, or a terminal supports the display. `QemuBackend`
still launches with `-display none`.

## Current slice — start gated by runtime authorization

Contract: `HypervisorManager::start_authorized` starts a VM only when its
`RuntimeAuthorizationController` returns `Valid`. A missing, expired, or revoked lease
or a controller error never reaches `VmBackend::start` and leaves state and reservations
unchanged. `AuthorizedStartError` separates `Controller`, `Denied`, and `Start`. The
existing `start` is unchanged.

Files: `src/manager.rs`, `tests/authorization_contract.rs`, `README.md`,
`docs/architecture.md`, `.aicp`, and this record.

RED: `cargo test --locked --offline --test authorization_contract` first failed to
compile because the API did not exist. With a stub that ignored the controller, six of
the eight new tests failed, including every refusal test. With a stub that always
returned a controller error, all eight failed.

GREEN: all 15 tests in that suite pass. The full suite passed 313 tests with
`FOLE_QEMU_BINARY` set. The firmware and fork variables were not set, so those real
QEMU tests were skipped. The fmt, check, clippy, and doc commands passed.

Limits: the check is opt-in, because `start` does not consult a controller. The decision
is read once, so a lease can end during the start. `LeaseAuthorizationController`
reports a missing lease as `Expired`, so the error does not tell them apart.

## Current slice — immediate stop despite state-store failure

Contract: security-driven immediate stop still reaches the backend if persisting the
`Stopping` intent fails. If backend stop succeeds, the manager releases reservations,
records `Stopped`, and attempts to persist the final state. If backend stop fails, the
VM remains `Stopping` and reserved for retry, and the returned error includes the
failed intent write when one occurred.

Files: `src/manager.rs`, `tests/persistence_contract.rs`, `.aicp`, and this record.

RED: the regression test passed through the existing failing-store path, then failed
because the backend still reported the VM active after `stop_immediately` returned.

GREEN: both new persistence regressions and the updated device-preemption regression
pass. The full offline suite passes 315 tests; `cargo fmt --all -- --check`,
`cargo clippy --locked --offline --all-targets -- -D warnings`, and `git diff --check`
also pass.

Limits: this addresses failure while stopping an already-running VM. Fole still has no
host supervisor that continuously checks lease expiry, and the Urupema OS runtime does
not yet use this manager authorization API. Authorization on startup is covered by the
next slice.

## Current slice — recovery gated by runtime authorization

Contract: `HypervisorManager::with_store_and_authorization` keeps a persisted active VM
running only if its controller returns `Valid`. Any other decision or a controller error
stops the VM immediately before the manager is returned. Revocation invalidates
credentials first, and a failed invalidation does not prevent the stop. Unknown liveness
is also stopped, even when authorized. An unconfirmed stop stays `Stopping` and reserved.
`with_store` and `with_store_and_device_ledger` keep their behavior.

API choices: the call returns `AuthorizedRecovery { manager, failures }`, not only a
manager or an error, because an error would drop the only handle that can retry a failed
stop. `AuthorizedRecoveryError` means that no manager exists and carries the failures met
so far. The device ledger is an optional argument, because it cannot be installed after
recovery while a VM with devices is active.

Files: `src/manager.rs`, `tests/authorized_recovery_contract.rs`, `README.md`,
`docs/architecture.md`, `.aicp`, and this record.

RED: `cargo test --locked --offline --test authorized_recovery_contract` ran against a
stub that delegated to ordinary recovery. Ten of 14 tests failed, including every test of
a missing, expired, or revoked authorization. The four that passed cover behavior shared
with ordinary recovery.

GREEN: all 14 pass. A real QEMU test was added after the implementation, so it has no RED
run. It fails if the binary is not QEMU. The full suite passed 330 tests with
`FOLE_QEMU_BINARY` set. The firmware and fork variables were not set, so those real QEMU
tests were skipped. The fmt, check, clippy, and doc commands passed.

Limits: each decision is read once, so a lease can end later in the pass. Records
persisted as `Stopped` or `Failed` are not checked, so consumers should still run
`reconcile_all_authorization` for their revocations. A failed credential invalidation is
reported but not persisted. With QEMU, every VM denied at recovery is detached: it is told
to quit, but its exit cannot be confirmed, so it stays `Stopping` until an operator repairs
the state. Backend, controller, and invalidator calls have no time limit.

## VFIO backend launch integration

Contract: `configure_vm_with_vfio_groups` stores whole IOMMU groups, listed by PCI
address and expected vendor and device IDs. Device validation reads the live Linux
PCI/IOMMU inventory and checks every function and its `vfio-pci` binding. The start
path checks the inventory again immediately before argument construction. Each group
must match one persisted device assignment. The resulting `QemuVfioPlan` is passed
through `QemuBindings::vfio` to the argument builder.

Files: `src/qemu/vfio.rs`, `src/qemu/mod.rs`, `src/qemu/backend.rs`, `src/capabilities.rs`,
`src/capabilities/linux.rs`, `tests/qemu_vfio_contract.rs`, `README.md`,
`docs/architecture.md`, `.aicp`, and this record.

RED: the backend integration regression failed to compile because
`configure_vm_with_vfio_groups` did not exist. After implementation, the focused
backend regression passed and refused an impossible configured PCI address against
the live host inventory.

GREEN: all 20 VFIO planner and argument tests pass, the backend launch and
cross-VM duplicate-function regressions pass, and a deterministic snapshot test
proves recovery does not depend on a transient live inventory read. The full
offline suite passes with the system QEMU binary configured. `cargo fmt --all
-- --check`, Clippy with warnings denied, generated docs, and `git diff --check`
pass.

Limits: no driver binding, sysfs writes, device reset, or verified physical device
launch. Groups with any bridge are refused. The backend refreshes inventory before
launch, but the state can still change before QEMU opens the device. QEMU 11.1.4
parsed the device syntax with a nonexistent host address. Nothing here shows GPU
isolation, safe host/device switching, or confidentiality.

## Current slice — evdev inputs in the QEMU argument builder

Contract: `QemuBindings::inputs` lists `QemuEvdevInputConfig { id, path, grab_all }`
values. Every builder that takes `QemuBindings` emits one `input-linux` object for each,
in order and before `-qmp`. Function signatures are unchanged, and empty inputs keep the
exact earlier arguments. Malformed and repeated IDs return `InvalidDeviceId` and
`DuplicateDeviceId`. Paths that are not absolute, printable UTF-8 or that contain `..`
return the new `InvalidEvdevPath`.

Files: `src/qemu/mod.rs`, `src/qemu/backend.rs` (empty field only),
`tests/qemu_evdev_input_contract.rs`, `README.md`, `docs/architecture.md`, `.aicp`, and
this record.

RED: `cargo test --locked --offline --test qemu_evdev_input_contract` ran before any
source change and did not compile, because the type, field, and error did not exist.
With the API present but inputs ignored, seven of eight tests failed on assertions. The
eighth guards the unchanged arguments for empty inputs and passed.

GREEN: all eight pass. The full suite passed 360 tests, both without the QEMU variables
and with `FOLE_QEMU_BINARY` set. The firmware image and fork variables were not set, so
those real QEMU tests were skipped. The fmt, clippy, doc, and diff checks passed. Run by
hand with a nonexistent path, QEMU 11.1.4 parsed the object and its escaped comma, and
refused an ID that starts with a digit.

Limits: no physical input device was opened. Grabbing, the hotkey, `grab_all`, device
permissions, unplugging, and events reaching a guest are untested. One device listed
twice or used by two VMs is not detected. `QemuBackend` passes no inputs. The new field
breaks consumers that build `QemuBindings` without `..Default::default()`, and the new
error variant breaks those that match `QemuConfigError` exhaustively.

## Current slice — evdev inputs in `QemuBackend`

Contract: `QemuBackend::set_inputs(vm_id, Vec<QemuEvdevInputConfig>)` stores the inputs
of one VM, and every later start passes them through `QemuBindings::inputs`. An empty
list clears the selection. An unconfigured VM returns `UnknownVm`, a tracked process
returns `AlreadyRunning`, and invalid or repeated inputs return `Config` and keep the
earlier list. An ID that repeats another device of the VM is refused at start. The
builder and the setter share one validator. The setting is held in memory only.

Files: `src/qemu/backend.rs`, `src/qemu/mod.rs`, `tests/qemu_evdev_input_contract.rs`,
`tests/qemu_backend_contract.rs`, `tests/qemu_inherited_disk_contract.rs`, `README.md`,
`docs/architecture.md`, `.aicp`, and this record.

RED: the three test files did not compile, because `set_inputs` did not exist. Against a
no-op stub, all six new tests failed on assertions. The recovery test then needed a
correction, because it restarted a VM that a failed launch had left `Failed`. With the
setter in place but the start passing no inputs, the corrected test and the two other
launch tests failed again.

GREEN: all six pass. The full suite passed 366 tests, both without the QEMU variables and
with `FOLE_QEMU_BINARY`, `FOLE_QEMU_FIRMWARE_CODE`, and `FOLE_QEMU_FIRMWARE_VARS` set for
QEMU 11.1.4. The fork variable was not set. The fmt, clippy, doc, and diff checks passed.

Limits: launches with inputs were checked with a script that records its arguments, not
with a real QEMU. No physical input device was opened. Device permissions, grabbing, the
hotkey, `grab_all`, unplugging, and events reaching a guest are untested. A new backend
needs the setting again. One device listed twice or selected for two VMs is not detected.

## Current slice — reset of a failed VM

Contract: `HypervisorManager::reset_failed(vm_id)` moves a `Failed` VM to `Stopped`
through the new `VmEvent::ResetRequested`, after `VmBackend::check_running` returns
`Ok(false)`, and saves the state before returning. A live VM returns the new
`HypervisorError::StillRunning` and is not stopped. Unknown liveness returns `Backend`,
a failed save returns `Store`, and both leave the VM `Failed`. Any other state returns
`Lifecycle` before the backend is contacted. The state file format is unchanged.

Files: `src/lifecycle.rs`, `src/manager.rs`, `tests/lifecycle_contract.rs`,
`tests/manager_contract.rs`, `tests/authorization_contract.rs`,
`tests/persistence_contract.rs`, `tests/qemu_backend_contract.rs`, `README.md`,
`docs/architecture.md`, `.aicp`, and this record.

RED: four contract files did not compile, because the event, error, and method did not
exist. Against a stub that returned `Ok(())` and changed nothing, 15 of 16 new tests
failed on assertions, including both QEMU tests. The other one guards that a reset is
invalid in every state except `Failed`.

GREEN: all 16 pass. The full suite passed 382 tests, both without the QEMU variables and
with `FOLE_QEMU_BINARY` set. The firmware image and fork variables were not set.

Limits: the real QEMU test ends the process through a second QMP monitor, not a guest
power-off. After a manager restart, a new `QemuBackend` cannot confirm an earlier exit,
so the reset returns `LivenessUnknown`. The new event and error variants break consumers
that match `VmEvent` or `HypervisorError` exhaustively.

## Failed VM liveness enforcement (2026-12-30)

Security review reproduced a case where a backend returned `AlreadyRunning`,
the manager recorded `Failed` and released resources, and later revocation treated
the record as inactive while QEMU remained live. A failed backend start is now
followed by a liveness check. A confirmed inactive process releases its reservation.
A live process is stopped immediately. Unknown liveness or an unconfirmed stop leaves
the VM in `Stopping` with its reservation held for retry. Recovery checks persisted
`Failed` records, and authorization enforcement checks them before treating them as
inactive. Revoked credentials are invalidated even when a failed VM already exited.

RED/GREEN: regression tests first reproduced the released reservation and skipped
revocation. The manager, authorization and recovery tests now cover start errors with
live or unknown liveness, failed shutdown retaining capacity, revocation of a VM
recorded as failed, and startup recovery stopping a live failed record. Focused
the full `cargo test --locked --offline` suite passed. The change also passed
`cargo fmt --check`, `cargo clippy --locked --offline --all-targets -- -D warnings`,
`cargo doc --locked --offline --no-deps`, and `git diff --check`.

Limits: no guest or real revoked Talos VM was run. QEMU force-stop behavior and
cross-manager process ownership still depend on backend evidence. Files include
`src/manager.rs`, `src/lifecycle.rs`, the manager/authorization/recovery contract
tests, `README.md`, `docs/architecture.md`, and `.aicp`. Not committed.

## Recovery after a failed backend start (2026-12-30)

Contract: a QEMU start that fails before spawning can be confirmed inactive. A
persisted `Failed` record whose backend liveness is live or unknown gets an
immediate stop attempt during ordinary recovery. Recovery retains that VM's
resource reservation as `Stopping` when the stop cannot be confirmed, and
continues restoring unrelated records. A failed record confirmed inactive stays
`Failed` and holds no reservation.

Files: `src/qemu/backend.rs`, `src/manager.rs`,
`tests/qemu_backend_contract.rs`, `tests/persistence_contract.rs`,
`README.md`, `docs/architecture.md`, and this record.

RED/GREEN: the regression test first reproduced `LivenessUnknown` after a
configuration failure that occurred before QEMU spawn. The backend now tracks a
confirmed pre-spawn no-process result, clears it when a spawn succeeds, and the
test passes. Recovery tests prove an unknown failed VM remains reserved without
blocking another VM's recovery. Full `cargo test --offline`,
`cargo fmt --all -- --check`, and
`cargo clippy --offline --all-targets -- -D warnings` passed.

Limits: a detached QEMU process after manager restart still lacks persisted
positive process-exit identity. If its QMP endpoint stays unreachable, the VM
remains `Stopping` with resources reserved and needs an operator or a later
successful stop retry. No real Talos guest or host-restart scenario was run.
Not committed.

## Detached exit from a persisted process identity (2026-12-30)

Contract: after a manager restart, a detached QEMU whose QMP is gone is a confirmed
exit only when its launch record proves it, including after PID reuse or a reboot.
Anything inconclusive stays `LivenessUnknown`. The manager store format is unchanged.

Files: `src/qemu/process_identity.rs` (new), `src/qemu/backend.rs`, `src/qemu/mod.rs`,
`tests/qemu_backend_contract.rs`, `tests/authorized_recovery_contract.rs`, `README.md`,
`docs/architecture.md`, `.aicp`, and this record.

RED: with a stub that recorded nothing, the new identity and detached-exit tests
failed. GREEN: the full suite passed with
`FOLE_QEMU_BINARY=/usr/bin/qemu-system-x86_64`. Removing each of 13 guards in turn made
a test fail, after one missing test was added. A stress run then failed rarely: the
evidence was read twice, and a process that exited in between made a successful stop
return `LivenessUnknown`. It is now read once.

Contract changes: three tests expected a detached stop or a restarted failed VM to stay
unconfirmed. They now expect confirmation, and cover the old result with the record
removed.

Limits: `docs/architecture.md` phase 4 lists them. PID reuse and reboot were simulated by
editing the record or a fake `/proc`, not forced on a real host. Not committed.

### Follow-up — include stale failed VMs in device preemption

A due host demand previously skipped every VM recorded as `Failed`. That state
can be stale while QEMU is still using the assigned GPU. The manager now passes
all non-`Stopped` matching VMs to `stop_immediately`. That operation skips a
`Failed` VM only after the backend confirms it exited, and attempts a stop when
liveness is live or unknown. Only an independent provider confirmation can make
the GPU host-ready.

RED: two fake-backend regressions first created a `Failed` record, then restored
or obscured backend liveness. The live case failed because the manager left the
state `Failed` instead of attempting the device-owner stop.

GREEN: `cargo test --offline --locked --test manager_preemption_contract`
passed all 38 tests, including live, unknown, and confirmed-exited `Failed`
VMs. `cargo fmt --check`, `cargo clippy --offline --locked --all-targets -- -D
warnings`, and `git diff --check` pass. No physical GPU or driver transition was
tested.

## Refused start does not stop a live guest (2026-12-31)

Contract: a backend may prove that a requested start was refused before it
created a process. The manager must release the new reservation and return the
VM to `Stopped` without stopping the process already using that identity.
Backends that cannot make this distinction retain the conservative
`MayHaveStarted` liveness and cleanup path.

Files: `src/manager.rs`, `src/qemu/backend.rs`,
`tests/manager_contract.rs`, `README.md`, `docs/architecture.md`, and `.aicp`.

RED/GREEN: the contract test first failed to compile because the typed start
outcome was absent. `BackendStartError` and the default-compatible
`VmBackend::start_outcome` were added. The manager now distinguishes a confirmed
refusal, and QEMU marks its live-process refusal as `Refused`. The focused test
passes.

Limits: the regression is covered with a fake backend. A real second manager
attempting the same live QEMU identity has not yet been verified end to end.
No host restart, live GPU, owner Linux, or Talos guest was used. Not committed.

## An unconfigured stopped guest does not block configured storage validation (2026-12-31)

Contract: global exact-storage alias checks cover every VM with QEMU launch data.
A stopped guest whose launch data is not installed cannot start, but its dormant
attachment metadata does not prevent another configured guest from starting.
Adding launch data brings its volumes into cross-VM alias checks.

Files: `src/qemu/backend.rs`, `tests/qemu_backend_contract.rs`, `README.md`,
`docs/architecture.md`, and `.aicp`.

RED/GREEN: a new contract test first failed because the configured owner VM's
validation returned `UnknownVm` for an unconfigured Talos VM. Global validation
now skips only that VM. Per-VM start validation still requires its launch
configuration, and a configured hard-link alias regression remains refused.

Limits: the regression uses a synthetic path and backend configuration. It does
not prove host-level disk ownership, partition-range overlap detection, a booted
owner Linux, or a running Talos guest. Not committed.

## Desktop passthrough lifecycle (2026-12-31)

Contract: a desktop VM configured with a display group and evdev inputs survives stop,
start, and manager restart. `stop` of an owned QEMU process that holds inputs does not
leave it alive: a failed powerdown request keeps the grace period, then QMP `quit` and a
kill follow. A failed start includes the beginning of QEMU's standard error, and
`QemuBackend::with_start_timeout` replaces the fixed 5 second wait for QMP. VMs without
inputs keep the earlier stop behavior.

Files: `src/qemu/backend.rs`, `tests/qemu_desktop_passthrough_contract.rs`, `README.md`,
`docs/architecture.md`, `.aicp`, and this record.

RED: against an inert `with_start_timeout`, six of seven new contract tests failed on
assertions. The seventh guards the unchanged stop of a VM without inputs. GREEN: all
435 tests pass, both without QEMU variables and with `FOLE_QEMU_BINARY` set. The manager
lifecycle test was added with the implementation; it fails when the kill is removed.

Limits: the display inventory and the stopped process were synthetic. Real QEMU 11.1.4
only showed its error for a missing input device. No physical GPU, input device, or grab
was used. A reattached process that ignores QMP cannot be killed. Not committed.

## Desktop device reservation next to a headless VM (2026-12-31)

Contract: `HypervisorManager::reserve_devices` claims a stopped VM's whole configured
device set or nothing. `release_devices` frees it only when the VM is `Stopped` and the
backend confirms the exit. Meanwhile a headless VM cannot configure, reserve, or start
with any of the devices, through this manager or another one on the same ledger.

Files: `src/manager.rs`, `tests/desktop_ownership_contract.rs`, `README.md`,
`docs/architecture.md`, `.aicp`, and this record.

RED: against inert stubs all nine contract tests failed on missing behavior. GREEN: they
pass after implementation, and so does the full suite.

Limits: the backend was a fake. `QemuBackend` refuses evdev inputs as device assignments,
so the ledger does not cover them with QEMU. The ledger is in memory, and Urupema OS does
not use it yet. No physical GPU, input, driver, or Talos guest was used. Not committed.

## Device profiles keep host devices from headless VMs (2026-12-31)

Contract: each VM has a saved `DeviceProfile`. `Headless`, the default, refuses displays,
inputs, physical PCI functions, and unclassified devices when they are attached or
reserved and at every start, whatever the ledger grants. `OwnerDesktop` permits them. A
refused start has no backend, admission, reservation, or store effect. Classes come from
the backend's launch configuration, so evdev inputs are covered and names are not used.

Files: `src/device_policy.rs`, `src/manager.rs`, `src/persistence.rs`, `src/file_store.rs`,
`src/qemu/backend.rs`, `src/lib.rs`, `tests/device_policy_contract.rs`, older tests whose
VMs own devices, `README.md`, `docs/architecture.md`, `.aicp`, and this record.

RED: against an inert policy, 14 of 21 new policy tests and seven persistence tests failed
on assertions. GREEN: all 473 tests pass, both without QEMU variables and with
`FOLE_QEMU_BINARY` set.

Limits: consumers must call `set_device_profile` for desktop VMs, including those saved by
an earlier version, and earlier versions cannot read the new state format v6. Recovery
keeps a running VM without applying the profile. Direct backend calls bypass it. No
physical GPU, input, or Talos guest was used. Not committed.

## QEMU processes belong to one VM and owner (2026-12-31)

Contract: every launch is named `fole:[owner:]vm-<id>`. A backend adopts a process only if
it reports that name, so separate managers for the desktop VM and Talos VMs cannot stop
or replace each other's process through an equal VM ID or a misplaced socket. The result
is `ForeignProcess`, and a start over it is refused before launch.

Files: `src/qemu/qmp.rs`, `src/qemu/backend.rs`, `tests/qemu_process_ownership_contract.rs`,
fake QMP peers and exact launch arguments in older tests, `README.md`,
`docs/architecture.md`, `.aicp`, and this record.

RED: against an inert stub, four of five new tests failed on assertions; with real QEMU, a
second backend adopted the other VM's process. GREEN: all 478 tests pass, both without
QEMU variables and with `FOLE_QEMU_BINARY` set.

Limits: consumers must call `with_owner`; without it only the VM ID is compared, and
unnamed processes of earlier versions are accepted. The process record carries no owner,
so each manager still needs its own runtime directory. The name does not authenticate a
hostile process. No Talos guest was used. Not committed.

## Several displays and a start timeout that holds (2026-12-31)

Contract: `QemuDesktopPassthroughConfig::displays` hands every listed display group to one
desktop VM. No group, a group without a live display function, a function listed twice, or
one configured for another VM is refused before launch. `with_start_timeout` also bounds a
QEMU that listens but does not greet yet, which is what QEMU does while it pins memory.

Files: `src/qemu/mod.rs`, `src/qemu/vfio.rs`, `src/qemu/qmp.rs`, `src/qemu/backend.rs`,
`tests/qemu_desktop_passthrough_contract.rs`, `tests/device_policy_contract.rs`,
`README.md`, `docs/architecture.md`, `.aicp`, and this record.

RED: a start limited to 300 ms took 2.1 s, and a peer that accepted after 2.5 s found its
first connection closed. With QEMU's short queue, later connects could block without a
limit. With several groups accepted but only the first one checked, three display tests
failed on assertions. GREEN: all 484 tests pass with `FOLE_QEMU_BINARY` set.

Limits: `display` and `plan_vfio_display_group` were never committed, so their replacement
breaks no released API. The inventory and peers were synthetic. No physical GPU, monitor,
or input device was used.

## Taking over preempted devices for a desktop VM (2026-12-31)

Contract: `HypervisorManager::reserve_devices_from_host` ends the host use of the listed,
confirmed demands and claims a stopped VM's whole device set in one step under the ledger
lock. An unlisted, stale, or unconfirmed demand, or any device that cannot be claimed,
refuses the whole set and keeps every demand.

Files: `src/device.rs`, `src/manager.rs`, `tests/desktop_ownership_contract.rs`,
`tests/qemu_desktop_passthrough_contract.rs`, `README.md`, `docs/architecture.md`, `.aicp`,
and this record.

RED: against a stub that ignored the demands, seven of eight new tests failed on
assertions. The eighth guards the existing refusal for a VM that is not stopped. GREEN:
all eight pass after implementation, and so does the full suite.

Limits: the adapter's confirmation and the end of host use are trusted. QEMU inputs stay
outside the ledger. `QemuBackend` cannot move a configured VFIO function to another VM.
The QEMU test used a stand-in process. No physical GPU, reset, display, or input was used.
Not committed.

## Graceful stop of a suspended guest (2026-12-31)

Contract: `HypervisorManager::stop` with QEMU wakes a suspended guest before each ACPI
powerdown request and sends at most three requests within
`QemuBackend::with_shutdown_timeout`, then QMP `quit`. Unanswered repeats do not extend
that period. A guest that already exited is confirmed as stopped without any request.

Files: `src/qemu/qmp.rs`, `src/qemu/backend.rs`, `tests/qemu_backend_contract.rs`,
`tests/qemu_desktop_passthrough_contract.rs`, `README.md`, `docs/architecture.md`,
`.aicp`, and this record.

RED: the current tests were run in a scratch copy with `qmp.rs` and `backend.rs` from
commit b7dd057. Seven of 14 selected scripted tests failed on assertions, including the
one through `HypervisorManager`, and the real QEMU guest in S3 ended by `quit` instead of
its own shutdown. The two manager tests were added after the implementation. The one for
an already stopped guest passes on both versions, because it guards existing behavior.
GREEN: all 503 tests pass, both without QEMU variables and with `FOLE_QEMU_BINARY` set.

Limits: the first request can take six more seconds if QMP does not answer, and `quit`
up to seven. Without evdev inputs, a failed first request returns an error and leaves the
process running. The S3 guest was a boot sector under TCG, not a full operating system.
Not committed.

## Recovery stops keep desktop devices owned (2026-12-31)

Contract: after a manager failure, the rebuilt ledger can lack devices of a desktop VM
that is still live. Before any recovery stop, the manager records the VM as the owner of
its configured devices that have none. No other manager on the ledger can claim them until
the VM has exited and `release_devices` was called, even if the stop fails or an adapter
confirms a demand too early.

Files: `src/device.rs`, `src/manager.rs`, `tests/desktop_ownership_contract.rs`,
`README.md`, `docs/architecture.md`, `.aicp`, and this record.

RED: a second manager reserved `input-mouse` while the desktop was live and `Stopping`.
Two tests failed on assertions before the fix. The third was added with the fix and
failed with the repair disabled. GREEN: all three pass with both recovery constructors, and all 506
tests pass, both without QEMU variables and with `FOLE_QEMU_BINARY` set.

Limits: a recovery that returns an error, for example because `with_store_and_device_ledger`
met unknown liveness, leaves missing entries missing. `release_devices` without a host
demand frees a device after the exit alone, without evidence that the host got it back.
The backend was a fake. Not committed.

## Recovery reserves configured desktop devices before liveness checks

Contract: `with_store_and_device_ledger` restores ownership for every persisted
VM's devices that are present in the rebuilt inventory and unowned before returning from a backend liveness error or starting a recovery stop. If backend liveness or shutdown fails, another manager
sharing the ledger cannot take those device IDs. Existing owners are left alone.

Files: `src/manager.rs`, `tests/desktop_ownership_contract.rs`,
`docs/architecture.md`, `.aicp`. A focused regression test failed first because a
second manager successfully reserved the desktop's GPU after recovery's liveness
check returned an error. After ownership was retained before returning the liveness error, the
same test passed and confirmed the claimant was refused for all desktop resources.

Limits: the ledger is still consumer-supplied and in-memory. A resource omitted
from the rebuilt inventory cannot be discovered here. This does not verify driver
rebinding, reset, DMA isolation or physical GPU behavior.

Follow-up (2026-12-31): the liveness error retained only the devices of the VM whose check
failed. Devices of later persisted VMs stayed claimable although those VMs were never
checked. Recovery now also retains them for each later VM not persisted as `Stopped`. This
does not claim that such a VM is live. The two-VM regression test failed first because the
second VM's device had no owner.

Second follow-up (2026-12-31): a resource reservation or state write failure also ended
recovery with device owners missing, and later devices were claimable while earlier VMs
were being recovered. Both recovery constructors now retain unowned devices for every VM
not persisted as `Stopped` once, before the first liveness check. Every later error keeps
them. As before, a live VM whose entries were missing is stopped, and a successful
recovery adds no owner for a VM that exited. With a poisoned ledger, a liveness error is
now returned as `Backend` instead of `DeviceLedgerPoisoned`.

RED: three new tests failed on missing owners. A fourth guards the unchanged result for
exited VMs and passed before and after.

Limits: a snapshot that cannot be loaded or validated names no trustworthy VMs, so nothing
is retained. After a failed recovery, a retry with the same ledger finds the retained
owners and can keep such a VM running. Retention is not evidence of liveness or
quiescence. The backend was a fake. Not committed.

## Checkpoint answers end the grace early (2026-12-31)

Contract: a job that has saved its work, or refuses to, no longer holds a demanded device
until the deadline. `report_checkpoint` accepts one `Saved` or `Refused` answer for the
current demand, strictly before its deadline of at most five seconds. The stop is then due
at the next `enforce_host_demand`. Without an answer it is due at the deadline, as before.
An answer never makes the host ready, changes ownership, or extends the deadline.

Files: `src/device.rs`, `src/manager.rs` (documentation only),
`tests/device_preemption_contract.rs`, `tests/manager_preemption_contract.rs`,
`README.md`, `docs/architecture.md`, `.aicp`, and this record.

RED: against an inert stub, eight of nine new tests failed on assertions. The ninth guards
existing invariants and passed.

Limits: Fole does not detect a game, contact the job, or run a timer. The five seconds
bound the checkpoint, not the backend stop or the adapter's work after it. The host cannot
demand a device that no VM owns; the next section adds a reservation for that case. The
backend was a fake and no GPU was used. Not committed.

## Idle devices can be held for the owner (2026-12-31)

Contract: `reserve_idle_for_host` holds a device that no VM owns, so no VM can claim it
while the owner needs it. The host is ready only after `confirm_idle_quiesced`. Only then
can `end_host_use` free the device or `reserve_devices_from_host` hand it to the desktop
VM. Preemption of guest-owned devices is unchanged.

Files: `src/device.rs`, `src/manager.rs`, `tests/device_preemption_contract.rs`,
`tests/manager_preemption_contract.rs`, `tests/desktop_ownership_contract.rs`,
`README.md`, `docs/architecture.md`, `.aicp`, and this record.

RED: against an inert stub, all eleven new tests failed, because a VM could claim the idle
device and the ledger held no reservation. GREEN: all eleven pass.

Limits: Fole does not detect that the owner needs a device. The hold is in memory and has
no expiry or cancellation, so a device whose adapter never confirms stays blocked. The
backend was a fake and no GPU was used. Not committed.

## Device broker for separate processes (2026-12-31)

Contract: one broker owns device assignments for launchers in separate processes. Peers are
identified by `SO_PEERCRED`. A VM's devices are freed only by a release with its lease key
and the broker's own evidence of its exit.

Files: `src/broker.rs`, `src/broker/`, `src/lib.rs`, `src/device.rs` (`validate_id` is now
crate-visible), `Cargo.toml`, `Cargo.lock`, `tests/broker_contract.rs`,
`tests/broker_process_contract.rs`, `README.md`, `docs/architecture.md`, `.aicp`, and this record.

Dependency: `nix` (MIT), Linux only. `UnixStream::peer_cred` is unstable and the crate forbids
unsafe code. `rustix` was rejected: its `UCred` cannot represent the PID 0 that the kernel
reports for a peer in an unrelated PID namespace.

RED: against an inert stub, 30 contract tests failed. The connection limit test and the reply
codec unit test were added with or after their implementation, so no RED was observed for them.

Limits: no manager calls the broker, Fole ships no `VmMonitor`, and Urupema OS is unchanged. A
socket peer with a really different UID was not tested, because `newuidmap` is blocked here.
See "Device broker for separate processes" in `docs/architecture.md`. Not committed.

## Exit evidence from systemd cgroups (2026-12-31)

Contract: `CgroupVmMonitor` reports `Exited` only after it read a unit's cgroup and every
process in it and none runs the configured QEMU binary. Anything uncertain is `Unknown`. This
replaces the limit above that Fole ships no `VmMonitor`. No service is wired to it.

Files: `src/broker/cgroup_monitor.rs`, `src/broker.rs`, `README.md`, `docs/architecture.md`,
`.aicp`, and this record.

RED: against stubs that always answer `Exited` or always `Unknown`, each test that ran failed
with at least one of them. The four race tests were first run with the implementation, because
they block without one; removing the second listing or the opened directories makes three of
them fail.

Limits: `Exited` is also the answer before QEMU first starts. A stopped unit has no cgroup and
is `Unknown`. The real-cgroup test used a copy of `sleep` in a user scope, not QEMU or a system
service. See "Exit evidence from systemd units" in `docs/architecture.md`. Not committed.

## Lease rotation for new launch attempts (2026-12-31)

Contract: a launcher that restarts before QEMU runs reserves with a fresh key and gets a new
generation, so a delayed `abandon` of the earlier attempt cannot free its devices. Retries with
one key keep the generation. A running VM's lease is returned for adoption, and uncertainty is
refused. `lease` shows only the lease of a running VM.

Files: `src/broker.rs`, `src/broker/protocol.rs`, `tests/broker_contract.rs`,
`tests/broker_process_contract.rs`, `README.md`, `docs/architecture.md`, `.aicp`, and this record.
The wire and state formats are unchanged.

RED: six new contract tests and the updated process test failed against the earlier broker.

Limits: two launchers of one VM that overlap before QEMU is visible can replace each other's
lease. See "Limits" in `docs/architecture.md`. Not committed.

## Separate broker roles for demand and host use (2026-12-31)

Contract: `Role::OwnerHost` is replaced by `HostDemand` (`demand`, `status`) and `HostUse`
(`end`, `allow-takeover`, `status`). A demand principal cannot end host use or allow a takeover,
also not after the adapter's confirmation. `Adapter` is unchanged.

Files: `src/broker.rs`, `src/broker/protocol.rs`, `tests/broker_contract.rs`,
`docs/architecture.md`, `.aicp`, and this record. The wire and state formats are unchanged.
Fole has no policy parser or command; consumers map their own configuration to `Role`.

RED: four role tests failed against a stub that gave both roles the former authority. After the
confirmation, the demand UID's `allow-takeover` was answered `Ok(Done)`. The two tests of the
order of confirmation and reservation passed at once, because the broker's lock already
guaranteed it; they fail if the owner check in `confirm` is removed.

Limits: a UID with both roles has both authorities. The broker cannot check when the adapter
began to examine the device. See "Confirmation and new reservations" in `docs/architecture.md`.
Not committed.
