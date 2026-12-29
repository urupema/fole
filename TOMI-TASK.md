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
covers vCPU and memory requests. GPU/PCI device assignment and host bridge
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
mediated GPU sharing, scheduling, preemption, or confidential GPU support is
implemented.
