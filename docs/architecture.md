# Architecture and implementation plan

## Purpose

Fole is a reusable hypervisor-management project. Its core owns VM definitions,
resource accounting, lifecycle coordination, and backend-neutral contracts.
Platform integration, deployment, security policy, and workload scheduling are
implemented through explicit adapters so downstream projects can compose Fole
without inheriting one product's names or operating assumptions.

The current crate is a library. It does not install an operating system, alter
the host boot chain, create network bridges, assign PCI devices, or claim to
provide confidential computing.

## Architecture boundaries

- **Core contracts** define resource requests, VM lifecycle, admission checks,
  reservations, persistence, and backend operations. They contain no host-side
  policy or product identity.
- **Backend adapters** implement VM creation, control, and observation. The
  initial adapter launches QEMU through QMP on Unix systems. Adapter-specific
  launch configuration is kept outside persisted manager state.
- **Consumer policy** supplies admission, placement, workload, networking, and
  authorization decisions. Admission runs before every start request, but it
  does not monitor a running VM or enforce expiry and revocation.
- **Host integration** is a separate boundary for boot entries, host inventory,
  storage discovery, network setup, and service management. The core library
  must not rewrite a consumer's boot configuration or networking by surprise.
- **Security evidence** is attached to concrete backend and platform
  capabilities. A requested security profile must fail closed when its required
  capabilities or evidence are missing.

The dependency direction is consumer → manager/core contracts → backend
interface → concrete adapter. Platform deployment tools may compose these
layers but must not be required by the core library.

## Security model and limits

A TPM can protect key use through measured state and sealing. A physical TPM,
by itself, does not encrypt a VM's active RAM and does not prevent a privileged
host or hypervisor from reading guest memory. Software encryption performed by
the guest cannot conceal plaintext from a host that can inspect or control that
guest's memory.

Therefore, a VM without a hardware-backed memory-protection mechanism may
receive ordinary VM isolation, but must not be represented as confidential
against a privileged host. Confidential profiles require supported hardware
memory encryption such as AMD SEV-SNP or Intel TDX, a hardware-backed TPM 2.0,
a validated host/backend configuration, and an attestation path that binds the
launched VM to the expected measurement. A virtual TPM is host-controlled and
does not satisfy the hardware TPM requirement. TPM 2.0 may add measured-boot
and key-sealing functions. It does not replace the memory-protection mechanism.

GPU isolation is an independent capability. PCI passthrough, host/guest GPU
sharing, GPU memory protection, and confidential GPU execution have different
security properties. A backend must report which one it provides. Fole must
not send sensitive workloads to a GPU path whose isolation evidence is absent
or insufficient for the requested profile.

Remote authorization needs two distinct controls. Admission decides whether a
new VM may start. Runtime reconciliation enforces lease expiry, explicit
revocation, and credential invalidation for running VMs. The included local
controller tracks monotonic in-process deadlines, while consumers authenticate
grants, provide durable or remote lease sources when needed, and schedule
reconciliation. Loss of connectivity may preserve operation only until the
currently valid lease expires. Revocation must take effect immediately.

## Backend implementation references

QEMU documents separate SEV-SNP and TDX launch flows. The TDX documentation
requires an initialized TDX module and KVM support, and currently describes
remote TDX quote/attestation support in QEMU/KVM as future work. Therefore a
successful TDX guest launch alone is not sufficient evidence for Fole's
confidential profile. The QEMU TPM passthrough backend uses a host hardware TPM
for one guest, should not share that TPM with host applications, and disables
migration. Backend work must account for those constraints and verify the
specific QEMU/KVM release in use.

- [QEMU AMD SEV and SEV-SNP documentation](https://www.qemu.org/docs/master/system/i386/amd-memory-encryption.html)
- [QEMU Intel TDX documentation](https://www.qemu.org/docs/master/system/i386/tdx.html)
- [QEMU TPM device documentation](https://www.qemu.org/docs/master/specs/tpm.html)
- [Linux KVM AMD memory-encryption ABI](https://www.kernel.org/doc/html/latest/virt/kvm/x86/amd-memory-encryption.html)
- [Linux KVM Intel TDX ABI](https://www.kernel.org/doc/html/latest/virt/kvm/x86/intel-tdx.html)
- [Linux TPM sysfs ABI](https://github.com/torvalds/linux/blob/master/Documentation/ABI/stable/sysfs-class-tpm)
- [Linux IOMMU group sysfs ABI](https://github.com/torvalds/linux/blob/master/Documentation/ABI/testing/sysfs-kernel-iommu_groups)

## Implementation phases

### Phase 1 — reusable VM contracts — implemented

Provide resource validation, explicit lifecycle transitions, a backend
interface, CPU and memory reservations, and consumer-defined start admission.
Reject an admission request before persistence, reservation, or backend effects.

Acceptance evidence includes deterministic contract tests for successful and
rejected starts, lifecycle transitions, and reservation limits.

### Phase 2 — backend lifecycle and recovery — implemented

Add the QEMU adapter, QMP process ownership, graceful shutdown, liveness
reconciliation, and manager recovery after restart. Keep launch details in the
consumer and expose the backend through a replaceable interface.

A backend start error is not proof that the process did not start. The manager
checks liveness before releasing the just-acquired reservation. If the process is
live, it attempts immediate shutdown. If liveness is unknown or shutdown cannot
be confirmed, it keeps the reservation and records `Stopping` for retry.
Persisted `Failed` records are also checked during recovery and authorization
enforcement, so stale state cannot make a live process invisible to revocation.

`VmBackend::start_outcome` lets a backend identify a refusal that it knows happened
before process creation. Such a refusal unwinds only the new reservation and leaves
the existing process untouched. The default maps legacy `start` errors to
`MayHaveStarted`, which keeps the liveness check and conservative cleanup path.
QEMU reports its already-running refusal through this typed result.

`HypervisorManager::reset_failed` clears a confirmed inactive failure to `Stopped`.
`stop_immediately` may move a stale live or uncertain failed process to `Stopping`
so shutdown can be retried. Reset uses the `ResetRequested` event and the existing
`VmBackend::check_running`, so adapters need no new operation:

| Condition | Result | State |
| --- | --- | --- |
| VM is not `Failed` | `Lifecycle`, backend not contacted | unchanged |
| Backend confirms the exit | saved, then `Ok` | `Stopped` |
| Backend reports the VM live | `StillRunning`, VM not stopped | `Failed` |
| Backend cannot tell | `Backend` | `Failed` |
| New state cannot be saved | `Store` | `Failed` |

A failed VM whose backend is confirmed inactive holds no CPU or memory reservation.
When liveness is live or unknown during start failure, shutdown, or recovery, the
manager keeps or reacquires the reservation while the VM is `Stopping`. A reset does
not add a reservation or change other VMs, attachments, or device ownership. The next
start repeats every check, including admission and the device ledger. As before, only
`start_authorized` consults a runtime authorization controller.

`reset_failed` remains a state reset, not a stop operation. If it reports
`StillRunning`, use `stop_immediately` to terminate the stale process, then reset
after the backend confirms exit. `stop_immediately` also checks a `Failed` record
before treating it as inactive. A QEMU backend created after a manager restart
may not have enough process evidence to prove exit; recovery still attempts an
immediate stop and keeps an unconfirmed process in `Stopping`.

Acceptance evidence includes real QEMU TCG and KVM lifecycle tests, independent
QMP endpoints for concurrent VMs, restart reattachment tests, and reset tests for
each row above, across manager restarts, and with a real QEMU that exits on its own.

### Phase 3 — capabilities and security profiles — in progress

The typed isolation-profile contract is implemented and persisted with each
VM registration. The manager asks the backend to validate the profile before
admission, reservation, persistence of start intent, or launch. A backend that
does not implement confidential support rejects that profile. During recovery,
an active VM whose profile is no longer supported is stopped before it can be
reported as managed. Standard VMs make no memory-confidentiality claim.
Confidential requirements currently require SEV-SNP or TDX plus TPM 2.0, with
tests for missing memory encryption, missing TPM, TPM 1.2, and each accepted
memory-encryption technology. The QEMU backend currently supports only the
Standard profile.

`LinuxHostProbe` now records `/dev/kvm` metadata, AMD SEV and SEV-SNP kernel
settings, Intel TDX kernel settings, TPM major versions, PCI vendor/device/class
IDs, current driver links, IOMMU group links, and group membership. Its report
marks TPM backing unverified and cannot authorize the confidential profile.
Unreadable or malformed PCI attributes and links, malformed numeric IOMMU group
IDs, and non-UTF-8 names mark the affected inventory unreadable. Other names
that are not canonical PCI addresses or group IDs are ignored. When both
inventories are otherwise complete but disagree about group membership, both are
marked unreadable and the conflicting observations are retained. Agreement
between them is a consistency check, not evidence of isolation.
These sysfs observations describe kernel-reported state only. They do not bind
devices, verify DMA isolation, prove that a specific QEMU binary can launch
protected guests, query KVM capability ioctls, or validate attestation. Still needed
are trusted host/backend capability discovery for architecture and accelerators,
plus validation that IOMMU topology and device state are safe for a specific
assignment. Attestation evidence is also required. Never infer a capability
from a model name or a requested configuration alone.

Acceptance evidence for the completed phase includes table-driven
capability-matrix tests and backend integration tests showing that unsupported
profiles fail before launch.

### Phase 4 — authorization leases and revocation — in progress

The manager accepts runtime `Valid`, `Expired`, and `Revoked` decisions from a
consumer-provided `RuntimeAuthorizationController`. The included
`LeaseAuthorizationController` keeps a locally installed, consumer-authenticated
lease valid during an outage only until its monotonic deadline. Missing leases
are expired by default. Lease records are in-memory only, so a process restart
requires a fresh authenticated grant. Renewal replaces the local deadline.
Explicit revocation remains in force until a new grant is installed. Consumers
must authenticate grants before calling `grant_for` and schedule
`reconcile_all_authorization` often enough to enforce their required expiry
bounds. Batch reconciliation checks every registered VM and returns failures
by VM identity without stopping at the first failure.

`start_authorized` asks the controller once before a start and continues only on
`Valid`. A refusal or controller error leaves state, reservations, and the backend
untouched, and `AuthorizedStartError` separates controller errors, denials, and
start failures. The check is opt-in: `start` does not consult a controller. The
decision is not repeated, so a lease can end during admission, persistence, or
backend launch, and reconciliation must catch it. A refusal neither stops an
active VM nor invalidates credentials.

`with_store_and_authorization` applies the decision during recovery. `with_store`
and `with_store_and_device_ledger` are unchanged and do not consult a controller.
For every record persisted as `Starting`, `Running`, `Stopping`, or `Failed`, it
checks liveness, reads the decision once, and then:

| Decision | Backend reports live | Backend reports exited | Liveness unknown |
| --- | --- | --- | --- |
| `Valid` | ordinary recovery rules; a persisted `Failed` VM is stopped and stays `Failed` | ordinary recovery rules; a persisted `Failed` VM stays `Failed` | stop, then `Failed` |
| `Expired` or controller error | stop, then `Stopped`; a persisted `Failed` VM stays `Failed` after confirmed exit | ordinary recovery rules; a persisted `Failed` VM stays `Failed` | stop, then `Stopped` |
| `Revoked` | invalidate, stop, then `Stopped`; a persisted `Failed` VM is checked and stopped if live | invalidate, then ordinary rules; a persisted `Failed` VM is checked | invalidate, stop, then `Stopped` |

An unconfirmed stop always gives `Stopping` with resources reserved. A failed
invalidation never prevents the stop. The optional device ledger still applies to
authorized VMs.

One VM's failure does not end the pass, because a later VM may be unauthorized.
Failures are returned with the manager instead of replacing it: a bare error would
drop the only handle that can retry them. `AuthorizedRecoveryError` is reserved for
a missing manager. A load or validation error means nothing was checked or stopped.
A reservation or save error comes after every record was checked, carries the
failures met so far, and leaves the stored records active, so a retry checks them
again. Records persisted as `Stopped` are not checked. Persisted `Failed`
records are checked because a backend error or earlier state loss may have left a
live process behind. Revocation still invalidates credentials for an inactive
failed record.

Expiry uses immediate backend shutdown. Revocation asks the consumer to
invalidate credentials first, then attempts immediate shutdown even if
invalidation fails. A controller error also triggers an immediate stop attempt
because no trusted authorization state is available. Unconfirmed shutdown
keeps the VM in `Stopping` and retains resource reservations for retry. The QEMU
backend sends QMP `quit` without the normal guest grace period and kills an
owned child if it remains alive after one second. A detached process that
ignores QMP cannot be force-killed by the current adapter.

The QEMU backend confirms an exit by reaping a child that it started or, for a
detached process, from the process record described below. Neither a lost QMP
session nor a refused or missing socket proves an exit: a live process can lose
its session, and its socket file can be removed by something else. The adapter
reconnects while the socket answers. Without proof it returns `LivenessUnknown`
and leaves the socket in place.

After a confirmed exit, the adapter removes the QMP socket only if the path
still holds the socket it recorded: same device, inode, and creation time where
the filesystem reports one, and still a socket. Creation time matters because
inode numbers can be reused. That socket must also refuse connections, because
another process can hold the same listener after the child exits, for example by
inheriting it. Anything else at the path is left alone. A child can
also bind its socket and exit before the adapter sees it, for example with a bad
disk path. The adapter then removes a socket that appeared during that launch
only if it refuses connections. The checks and the removal are separate system
calls, so the runtime directory must stay private to one manager. A socket that is
kept blocks a new `start` of that VM while it exists.

Each launch writes `vm-<id>/process` beside the QMP socket. The manager's saved
state and its format are unchanged. The record holds the PID, its start time, the
boot ID, the machine ID, and the PID and time namespaces. A later backend on the
same runtime directory compares it with `/proc`:

| Observation | Result |
| --- | --- |
| Same PID and start time | alive |
| PID absent, or used by a process with another start time | exited |
| Same process, but a zombie with no other thread | exited |
| Another boot ID, same machine ID and PID namespace | exited (host reboot) |
| Another boot ID, machine ID different or not known | unknown |
| Another PID or time namespace | unknown |
| `/proc` mounted with `hidepid`, or for another PID namespace | unknown |
| Record missing, damaged, or of another version | unknown |

An exit also requires that nothing listens on the QMP socket. The earlier record
is removed before each spawn, and a start fails if it cannot be, because it would
prove an exit while the new process is alive. The record is kept after an exit, so
a manager that restarts again can still confirm it.

The record can prove an exit, but not that the process answering on a socket belongs
to this VM. Each launch is therefore also named with QEMU's `-name`: `fole:vm-<id>`, or
`fole:<owner>:vm-<id>` after `QemuBackend::with_owner`. Whenever the adapter connects, it
asks for that name before anything else:

| Reported name | Result |
| --- | --- |
| Same VM ID and owner | adopted |
| Another VM ID or owner | `ForeignProcess` |
| None, and this backend has no owner | adopted (launched by an earlier version) |
| None, and this backend has an owner | `ForeignProcess` |

A foreign process gets no stop request, and its socket and record stay in place. A
start is refused before anything is launched, so the manager leaves the VM `Stopped`
and releases only that attempt's reservation. Separate managers, such as one for the
desktop VM and one for Talos VMs, should each set their own owner and keep it across
restarts.

Limits:

- The owner is not saved and does not cover the files in the runtime directory. In a
  directory shared by mistake, one manager can still read the exit record of the
  other's process with the same VM ID. Use one directory per manager.
- The name prevents mistakes between managers of the same user. It does not
  authenticate a hostile process.
- Setting or changing the owner makes VMs that are already running foreign. Stop them
  first. A wrapper must not change `-name`.

- A manager that dies between the spawn and the write leaves no record. If the
  identity cannot be read or written, the start still succeeds without one. After
  a failed spawn there is no record either. A later manager then reports the exit
  as unknown, and an operator must establish it and repair the saved state.
- A reboot is recognized only if the runtime directory survives it. On a tmpfs
  such as `/run`, the record is lost.
- A manager moved to a new container has another PID namespace and cannot confirm
  exits from the old one. A process launched by an earlier version has no record.
- The record names the launched executable. A wrapper must `exec` QEMU.
- `start` refuses a VM whose recorded process is alive or whose socket exists but
  does not answer, unless the exit is proven. When no socket or usable record
  exists, it relies on the manager's recorded state.
- The record proves only a process exit, not device, DMA, or memory quiescence. It
  is not used to signal a process, so a detached QEMU that ignores QMP still cannot
  be killed. It is not protected against someone who can write to the runtime
  directory.

Still needed are a durable lease source and stale-response policy, and a durable
credential invalidation integration. Fole does not run a background monitor. A
consumer must continue scheduling reconciliation during connectivity loss so an
expired lease is enforced.
The local host OS remains outside this library and can provide its own boot
fallback.

Acceptance evidence includes tests for valid lease continuity, expiry at the
monotonic deadline, missing, renewed, zero-duration, and unrepresentable leases, immediate revocation,
credential invalidation ordering, controller failure, backend stop failure,
loss of connectivity until expiry, authorized starts that never reach the
backend without a valid decision, and authorized recovery with each decision,
failure, and persisted active state.

#### Decision: reconciliation scheduling belongs to the host

Fole does not include a periodic authorization scheduler. The delay that matters
runs from a lease deadline to a confirmed VM stop. A scheduler that owns neither
the manager nor a runtime controls only how often it asks, so it cannot bound
that delay:

- **Access to the manager.** Reconciliation needs `&mut HypervisorManager`, and
  so do `start` and `stop`. With QEMU, a start can hold it for five seconds or
  more. A graceful stop of an owned process can hold it for the shutdown timeout
  (30 seconds by default) plus about 13 seconds if QMP stops answering: six for the
  first powerdown request, two for the response to `quit`, and five for the exit.
  With evdev inputs, the final kill can add three. A due check waits for that call
  to return.
- **Threads.** `HypervisorManager` is not `Send`, because `ManagerStore` has no
  `Send` bound. `CredentialInvalidator` has none either. A library thread would
  need new public bounds and would impose a locking model on every consumer.
- **Renewal.** A blocking loop on the caller's thread would hold `&mut` borrows
  of the manager and the lease controller. The host could not call `grant_for`,
  `revoke`, `start`, or `stop` while it ran.
- **Unbounded calls.** `decision`, `invalidate`, `ManagerStore::save`, and
  `VmBackend::stop_immediately` have no time limit in their contracts. A batch
  runs them serially in VM ID order, so one slow VM delays all later ones.
- **Failed stops.** A failed stop-intent write no longer prevents
  `stop_immediately` from attempting the backend stop. The final stopped state
  is persisted when the backend confirms shutdown. A detached QEMU process that
  ignores QMP still cannot be killed by the adapter. More frequent polling
  fixes neither.
- **Process loss.** QEMU guests survive the manager process. No in-process timer
  can enforce a deadline after that process exits or hangs.

A helper that only reports whether an interval has elapsed would have the same
limits and add nothing to the host's own timer.

The host runtime must provide at least the following:

1. **One owner.** Serialize all access to the manager, lease controller, and
   credential invalidator. Do not hold that access while idle, so renewals and
   revocations can proceed.
2. **Timely wakeups.** Reconcile by the earliest deadline it granted, and
   immediately after a revocation, a VM start, and recovery through `with_store`
   or `with_store_and_device_ledger`. `start` and those two recovery calls do not
   consult the authorization controller. `start_authorized` and
   `with_store_and_authorization` do, once per VM. After a restart, install fresh
   authenticated grants first, because a missing lease stops the VM. Keep a periodic
   `reconcile_all_authorization` as a fallback.
3. **Due VMs first.** Call `reconcile_authorization` for VMs known to be due
   before running a batch.
4. **Bounded calls.** Put time limits on its controller, invalidator, store, and
   backend. Keep long starts and graceful stops within the delay budget. Answer
   `decision` from local state rather than a network request.
5. **Retry and escalation.** Treat every error as unfinished, retry it, and
   after a limit terminate the VM outside Fole, for example through its service
   manager. Then call `reconcile` to update manager state.
6. **Independent supervision.** Detect a dead or hung manager process and either
   restart it or terminate its VMs within the same budget.
7. **Suspend handling.** Rust does not specify whether `Instant` advances during
   system suspend. Require fresh grants on resume, or supply a `LeaseClock` that
   counts suspended time.

The worst-case delay is then the sum of wakeup lateness, the wait for manager
access, the calls made for VMs handled earlier, and the calls for the due VM. If
those calls fail, add retries and escalation. Only the host can bound these
terms, so Fole makes no numeric claim.

Revisit this if Fole gains a component that owns the manager and its threads, or
if stores, invalidators, and backends gain `Send` and deadline contracts.

### Phase 5 — host boot and operating-system preservation — planned

Keep boot-chain and installation operations in a platform integration
component, not the generic VM manager. Support a boot menu that preserves a
native host-OS entry and an independently selectable managed-host entry. If the
managed path cannot establish required trust, the native entry remains
available and managed guests remain blocked. Support installations where host
and guest storage use either one physical disk or separate disks.

Acceptance evidence includes boot-configuration round trips, recovery from
interrupted updates, and tests proving that the native entry is retained.
Destructive disk actions require explicit target validation and a recovery plan.

### Phase 6 — storage lifecycle — in progress

The manager now accepts consumer-owned stable volume IDs and guest device IDs,
distinguishes boot and data roles, and records read-only or read/write access.
Attachment sets are validated for unique identities and at most one boot volume.
They can be changed only while a VM is stopped. The manager persists attachment
metadata, rolls back in-memory changes after store failures, validates backend
support before resource reservation, and checks stored metadata during recovery.
The file store writes format v6. It migrates v1/v2 records with no attachments,
v3 records with no network attachments, v4 records with no device
assignments, and v1 to v5 records as `Headless` with their device assignments kept.
Earlier versions of Fole cannot read v6.
The QEMU adapter requires a matching launch disk for each attachment, checks
access-mode parity, and maps the boot role to QEMU boot order.

**A volume ID belongs to at most one VM per manager.** Assigning an ID that another
registered VM already has returns `VolumeAlreadyConfigured`, whatever the device ID,
role, or access mode. The owner can change its own attachment, and detaching releases
the ID. Snapshot validation applies the same rule, so the file store neither loads nor
saves a shared ID, and recovery fails before it contacts the backend. State files
written earlier with a shared ID, including older format versions, are refused as a
whole. Fole does not choose an owner; an operator must correct the saved state.

This compares only the numbers supplied by the consumer within one manager and its
snapshot. It does not detect two IDs that name the same storage, and it does not
coordinate other managers, processes, or hosts.

**Exact local storage aliases are checked across VMs.** Before changing attachment
metadata or starting a VM, the manager asks the backend to validate the complete
assignment set. QEMU compares existing regular-file targets by filesystem and
inode, block devices by `dev_t`, and open inherited descriptors by the same
identity. This detects hard links, symlinks resolving to the same file, identical
block devices, and path-to-descriptor aliases. A second VM using the exact same
identity is refused, including read-only attachments.

QEMU applies this cross-VM check only to guests with launch configurations.
An unconfigured stopped VM cannot start, but its storage metadata does not block
an independently configured guest. When its launch configuration is added, its
aliases join the same validation set before a later storage change or start.

This is an exact-target check. Distinct block partitions have different `dev_t`
values and remain distinct. It does not discover a partition's parent disk,
qcow2 backing chains, device-mapper relationships, or other overlapping ranges.
When a path does not resolve, only an identical configured path string can be
recognized. Closed inherited descriptors provide no observable identity and are
not compared. Identity can also change after validation, and this does not create
cross-process ownership or constrain privileged host software. Consumers still
need to coordinate storage outside this manager/backend instance.

#### Inherited disk descriptors

A launcher can open and claim a VM's disks, then start the manager as a child
with those descriptors. `QemuInheritedDiskConfig` binds one descriptor number to
a volume ID, device ID, role, and access mode. Path disks and inherited disks
together must match the persisted attachments one-to-one.

`parse_inherited_disk_map` builds these configurations from the version 1 text
format `v1;<fd>:<volume_id>:<device_id>:<role>:<access>[;...]`:

- Role is `boot` or `data`, and access is `RO` or `RW`. Numbers are decimal without
  a sign or leading zeros. Nothing is trimmed, and at least one entry is required.
- The version, every field, and the uniqueness, device ID, and single-boot-disk
  rules are checked before any descriptor is looked at. A map without a boot disk
  is accepted.
- The format has no storage kind, so the parser takes it from the open descriptor.
  It also refuses a descriptor whose access mode differs from the entry. An `O_PATH`
  descriptor allows no access, so the parser and the launch check refuse it for both
  modes with `InheritedFdAccessMismatch`.
- Errors are `QemuInheritedDiskMapError`, which gives the zero-based entry of a
  malformed field.

The parser takes text only. Reading it from an environment variable or elsewhere,
and mapping any other format, belongs to the consumer. Parsing does not replace the
launch check below, which still runs at every start.

QEMU receives each descriptor with `-add-fd` and opens it as `/dev/fdset/N` below
a raw node. Both block nodes carry the access mode, because QEMU accepts only a
descriptor with exactly the requested mode. Block devices need QEMU's
`host_device` driver and regular files need `file`, so the configuration states
the kind and the launch check compares it with the open descriptor.

The crate forbids unsafe code and does not change caller descriptors. It relies on
`Command` leaving inheritable descriptors open in the child, and reads
`/proc/self/fdinfo` before each launch to reject a descriptor that is closed,
close-on-exec, in the wrong mode, of the wrong kind, or open on the same storage
as another disk of the VM. For every VM, with or without inherited disks, it then
lists `/proc/self/fd` and rejects any other descriptor from 3 up that is not
close-on-exec, with `UnexpectedInheritedFd`. Descriptors 0 to 2 are exempt because
the backend redirects them. If the list cannot be read, the start fails with
`InheritedDisksUnsupported`. Other Unix systems, and architectures whose `O_CLOEXEC`
value is not known to match, return `InheritedDisksUnsupported`, so no VM starts
there, not even one with path disks only. The `qemu` module does not exist on non-Unix systems.

Limits:

- **No confidentiality.** This is a data path. The host, QEMU, and every process
  holding the descriptor can read the contents, and write them if it is writable.
- A child receives every inheritable descriptor of its parent. Starts are refused
  while a descriptor listed for another VM in the same backend would leak. Unlisted
  descriptors are rejected for every VM, so a manager whose launcher leaks an
  inheritable descriptor cannot start any VM until that is fixed. Children spawned by the consumer are not covered. One
  manager process per VM is the simplest safe arrangement.
- **No cross-process disk ownership.** Fole checks configured descriptors only
  within one backend process. The consumer must give a writable open file
  description to one VM and must not reuse it until that QEMU exits. Passing the
  same descriptor to a second process can start another QEMU against the same
  storage. A block device opened with `O_EXCL` keeps its kernel claim while any
  inherited reference remains and can refuse another `O_EXCL` open, but Fole
  cannot verify that flag and ordinary opens can still succeed. Regular-file
  `O_EXCL` does not provide this protection. QEMU image locks also do not stop
  multiple QEMU processes that share the same open file description. This is a
  cooperative single-host ownership rule and does not constrain privileged host
  software.
- The descriptor checks and the spawn are separate steps, and the list is not read
  atomically. Another thread can open an inheritable descriptor, clear
  close-on-exec, or replace a listed descriptor after it was checked, and QEMU then
  receives the result undetected. Fole cannot close this gap without unsafe code or
  changes to caller descriptors. No other thread may do any of these during a start.
- Fole takes no lock and does not verify that a descriptor is the volume its ID
  names. That remains with the launcher.
- Recovery and reattachment validate metadata only, since a running QEMU has its
  own copies. A new start needs open descriptors again.
- Integration tests use regular files. The `host_device` path has not been tested
  with a real block device, which needs host privileges.

Volume creation, deletion, snapshots, encryption, content inspection, and
hotplug remain consumer or adapter responsibilities. Persisted attachment IDs
are metadata and do not contain guest disk contents or credentials.

Acceptance evidence includes attach/detach ordering, persisted restart recovery,
read-only argument enforcement, unsupported-backend rejection before launch,
and failure-injection tests for persistence errors. Remaining work includes
runtime volume ownership and locking contracts, snapshot operations, and
backend-specific hotplug where supported.

#### Optional x86 UEFI firmware

`build_arguments_for_bindings_with_firmware` takes an optional
`QemuFirmwareConfig` with a `code` and a `vars` path. `build_arguments_for_bindings`
delegates to it with `None`. Without firmware the arguments are unchanged, and x86
PC machines use QEMU's default legacy BIOS.

With firmware, two raw `if=pflash` drives follow the base machine options and
precede all disks and devices: unit 0 is the code, read-only, and unit 1 is the
variable store, writable. Explicit unit numbers fix which image is which.

- Both paths must be absolute, UTF-8 without terminal-control or bidirectional-format characters and have a filename component. Fole
  does not check whether either file exists. QEMU would read
  some relative names, such as `nbd:host`, as protocols. Commas are escaped.
- The two paths must differ. This compares text and does not detect symbolic or
  hard links to the same file.
- Fole does not open, create, copy, or inspect the files, and does not check that
  the machine type has parallel flash. QEMU reports those errors at launch.
- The consumer supplies matching images, gives each VM its own `vars` file, and
  keeps that file between launches.
- **The variable store is not TPM protected.** It is an ordinary writable host
  file, with no encryption, integrity check, or rollback protection. This is not
  measured boot, and it is no evidence that Secure Boot is enforced.

`QemuBackend::set_firmware` keeps an optional `QemuFirmwareConfig` for each VM, and
every start passes it to this builder together with the VM's vhost-user devices and
inherited disks. `QemuLaunchConfig` is unchanged.

- The setting survives stops and restarts of the VM within one backend. It is not
  part of the state file, so a consumer sets it again on a new backend.
- `None` restores the default firmware.
- An unconfigured VM returns `UnknownVm`, and a VM whose process the backend
  tracks returns `AlreadyRunning`, as for `set_inherited_disks`. Invalid paths
  are refused when set and leave the earlier setting in place.
- Two VMs configured with the same `vars` file are not detected.

`tests/qemu_firmware_contract.rs` covers the unchanged default, argument order,
comma escaping, refused paths, and refused backend settings.
`tests/qemu_backend_contract.rs` covers refusal while running and, when
`FOLE_QEMU_BINARY`, `FOLE_QEMU_FIRMWARE_CODE`, and `FOLE_QEMU_FIRMWARE_VARS` are
set, a real QEMU start and stop. While that VM runs, the test sends `query-block`
over a second QMP monitor, which its launcher adds because the backend occupies the
first. The reply must show exactly two drives, attached to `system.flash0` and
`system.flash1`, with the configured code file read-only and the vars file writable.
This was run with QEMU 11.1.4 on `q35` only. It does not check that the guest boots
or that the two images match. CI does not set the firmware variables, so it skips
this test.
`tests/qemu_inherited_disk_contract.rs` compares the arguments an executable
receives with firmware, a vhost-user device, and inherited disks combined.

#### Display selection

`build_arguments_for_bindings_with_firmware_and_display` takes the same inputs as
`build_arguments_for_bindings_with_firmware` plus a `QemuDisplay`: `None`, `Gtk`,
`Sdl`, or `Curses`. It changes only the value after `-display`. All earlier builders
use `None`, so their arguments are unchanged.

- The builder adds no guest video device, and its `-nodefaults` option removes
  QEMU's default one. A window may therefore show no guest graphics.
- Fole does not check that the QEMU binary includes the display, or that a graphical
  session or terminal is available. QEMU reports those errors at launch.
- `QemuBackend` still launches with `-display none`. It also gives QEMU null standard
  streams, which `Curses` could not use.

`tests/qemu_display_contract.rs` compares complete command lines for every display,
with and without firmware, and for every earlier builder. It does not open a display.

#### Evdev inputs

`QemuBindings::inputs` lists Linux event devices, such as a keyboard and a mouse, as
`QemuEvdevInputConfig` values. The builder emits one QEMU `input-linux` object for
each, in order and before `-qmp`. The field is empty by default, and the arguments are
then unchanged.

- IDs start with a letter, as QEMU requires, and are unique across the VM's disks,
  network interfaces, vhost-user devices, VFIO functions, and inputs.
- Paths must be absolute, printable UTF-8 without `..`, and commas are escaped. Fole
  does not open them, resolve links, check that they are event devices, require them
  to be under `/dev/input`, or detect one device listed twice or used by two VMs.
- When QEMU successfully opens and grabs a device, the host stops receiving its
  events. Pressing the grab hotkey, both Ctrl keys by default, toggles the grab.
  `grab_all` makes that hotkey also toggle the VM's inputs that do not set `grab_all`,
  such as the mouse. The argument builder does not verify that QEMU opened or grabbed
  a device.
- Fole adds no guest input device. The guest needs one, such as the PS/2 devices of
  `q35`.
- The consumer grants QEMU access to the devices.

`QemuBackend::set_inputs` keeps a list of inputs for each VM, and every start passes it
to the builder together with the VM's other bindings.

- The setting survives stops and restarts of the VM within one backend. It is not part
  of the state file, so a consumer sets it again on a new backend. Recovery does not
  launch QEMU: a reattached process keeps the inputs it was launched with, and the
  setting applies from the next start.
- An empty list clears the selection.
- An unconfigured VM returns `UnknownVm`, and a VM whose process the backend tracks
  returns `AlreadyRunning`, as for `set_firmware`. Invalid IDs and paths, and IDs
  repeated within the list, are refused when set and leave the earlier list in place.
- An ID that repeats another device of the VM is refused at start, before QEMU is
  launched, because the other devices can still change after the inputs are set.
- A successful start does not show that QEMU grabbed the devices. A failed start
  reports the beginning of QEMU's standard error, for example that it could not open a
  device. Messages after a successful start are lost.
- `stop` of a VM with inputs does not give up while an owned process still holds them. Each
  ACPI powerdown request checks QMP status and wakes a suspended guest first, then sends
  `system_powerdown`. The request repeats at one-third intervals during the grace period,
  and an unanswered repeat does not extend that period. A failed request is followed by the rest of the grace period, QMP `quit`, and then a
  process kill. For a VM without inputs, a failed first request or an unconfirmed quit
  returns an error instead, and the process stays owned for a retry. If the first request
  fails because QMP closed, `stop` first waits up to one second for the exit. A
  reattached process cannot be killed, so its inputs stay grabbed if it ignores QMP.

`tests/qemu_evdev_input_contract.rs` covers the arguments and refused backend settings.
`tests/qemu_backend_contract.rs` covers refusal while running.
`tests/qemu_inherited_disk_contract.rs` compares the arguments an executable receives
with inputs, firmware, and inherited disks combined, and after manager recovery. QEMU 11.1.4 parsed the
object syntax and escaped comma with a nonexistent path. No physical input device,
grab, hotkey, or guest event was tested.

#### Desktop passthrough

`QemuDesktopPassthroughConfig` combines one or more VFIO groups, `displays`, with the
evdev `inputs` selected for the same VM.
`QemuBackend::configure_vm_with_desktop_passthrough` stores both with the launch
configuration. Consumers choose the VM, devices, and policy; Fole has no notion of a
particular product, seat, or user.

- Grabbing inputs requires a passed-through display. QEMU grabs every input at start,
  whatever its `grab_all` value, so the rule covers all inputs. An empty `displays` is
  refused with `NoDisplayGroup`, and each group must contain a function with PCI base
  class `0x03`, or planning returns `NoDisplayFunction`.
- The class comes from the live inventory at device validation and again before QEMU is
  launched. Recovery checks only the configuration, as for other VFIO groups.
- Invalid inputs, a PCI function configured for another VM, and an already configured
  VM are refused, and the call then configures nothing.
- The group rules are unchanged: each is a whole IOMMU group, bound to `vfio-pci`, on a
  Q35 machine, and matches one persisted device assignment. A function listed twice, in
  one group or in two, is refused. A display whose audio function is in another IOMMU
  group cannot include that second group here.
- `set_inputs` can later replace the inputs, because the display requirement stays.
- The rule applies to this contract only. `set_inputs` on a VM configured another way,
  and `QemuBindings::inputs`, still accept inputs without a display.
- A display controller may have no video output. Fole does not check for a connector,
  a monitor, or a guest driver.

`plan_vfio_display_groups` makes the display check for callers of the argument builders,
who pass its plan as `QemuBindings::vfio` next to `inputs`.

- `QemuBackend::with_start_timeout` sets how long a start waits for QMP, 5 seconds by
  default. QEMU answers only after pinning all guest memory for the physical functions.
  A start that takes longer is killed, which releases the devices, and fails. QEMU
  listens before it sets up devices and queues few connections, so a start waits for the
  greeting on one connection instead of retrying with new ones. The two commands after
  the greeting can add up to 2 seconds each.
- A display group stays configured for its VM in this backend after the VM stops. Handing
  it to another VM needs a new backend.

`tests/qemu_desktop_passthrough_contract.rs` covers planning, arguments, refused
configurations, stop escalation, and start errors. Unit tests in `src/qemu/backend.rs`
use a synthetic inventory and a stand-in executable, and take one desktop VM through
stop, restart, manager recovery, and a stop that the guest ignores. No physical display
or input device was used, so no real grab or release was observed.

### Phase 7 — network and gateway policy — in progress

The manager now stores consumer-owned network IDs and guest interface IDs,
allows multiple interfaces on one network, and permits changes only while the
VM is stopped. Backends validate attachments before launch and during recovery.
The QEMU adapter matches each configured interface and network ID to the
persisted attachment. User-mode networking and pre-existing tap interfaces
remain backend options. They do not imply gateway enforcement or isolation.
The QEMU adapter disables tap scripts and downscripts in its argument list,
leaving tap creation and bridge membership to the consumer's host adapter.

Bridge and interface setup remain host-adapter responsibilities. The core does
not yet model route policy, gateway-only egress, firewall enforcement, or
ingress policy. Consumers must not treat attachment identity as a security
boundary.

Acceptance evidence for this slice includes duplicate-interface rejection,
stopped-only mutation, persistence and restart migration, backend rejection
before launch, and QEMU ID matching. Completion still requires contracts for
route and gateway policy plus host-level tests that verify allowed and denied
routes.

### Phase 8 — device assignment and GPU scheduling — in progress

The device domain now accepts consumer-owned inventory identities and health
observations. Its ledger atomically assigns ready devices exclusively to VMs, rejects
duplicate host and guest IDs, and releases all assignments for a VM together.
Health changes do not silently discard ownership. Assignment is a local
contract and does not configure IOMMU groups, drivers, reset behavior, or a
hypervisor device backend. The manager persists device assignment metadata and
requires the backend to validate it before start and during recovery. QEMU
rejects non-empty device assignments unless the VM was configured with matching
vhost-user devices, described below.

Provider-created partitions may be represented by distinct inventory IDs when
the provider exposes those resources. The ledger does not implement mediated
sharing, simultaneous host use, GPU scheduling, or confidential GPU support. No
device is inferred safe to share from its model or health status.

The ledger also implements a host-priority preemption protocol for devices that
a guest owns:

1. `demand_for_host` fixes a monotonic checkpoint deadline of zero to five
   seconds. A longer grace is rejected. Repeating the demand returns the
   original identity and deadline, so it cannot extend the window.
2. `poll_host_demand` reports that the guest may still checkpoint. At or after
   the deadline it returns `StopGuest` once, then `AwaitQuiescence`.
   `report_checkpoint` makes that stop due earlier. It accepts the guest's first
   answer, `Saved` or `Refused`, strictly before the deadline and only for the current
   device, VM, and demand. Fole cannot verify the answer, which can only shorten
   the guest's own grace: it never makes the host ready or changes ownership.
   `checkpoint_outcome` returns it until the demand ends. `None` once the stop is
   due means that no answer arrived in time.
3. `cancel_host_demand` works only strictly before the deadline and before an
   accepted answer. It is refused
   once the stop is due, even if no poll has observed the deadline yet.
4. `confirm_quiesced` must name the device, the VM, and the demand identity. Only
   a matching confirmation makes the host ready. Elapsed time, a stop request, and
   ledger release never do. An adapter may confirm early and avoid the stop.
   If recovery recorded another live VM as the owner since, the confirmation is refused
   with `DeviceAssigned` until that VM is stopped and released.
5. `end_host_use` lifts the reservation. Until then the device cannot be
   assigned, even if its previous owner released it, except through
   `HypervisorManager::reserve_devices_from_host` or
   `DeviceAssignmentLedger::assign_from_host`, described below.

`demand_for_host` refuses a device that no VM owns with `DeviceNotAssigned`.
`reserve_idle_for_host` holds such a device for the host instead, so that no VM can
claim it while the owner needs it:

- It returns a demand identity and blocks assignment and starts at once. There is no
  guest, so there is no checkpoint, deadline, or stop, and `poll_host_demand` returns
  `AwaitQuiescence`. Repeating the call returns the same identity.
- Having no owner is not evidence of quiescence. Only `confirm_idle_quiesced`, with the
  device and the current identity, makes the host ready.
- `end_host_use`, `reserve_devices_from_host`, or `assign_from_host` ends it, and only after that
  confirmation. It does not expire and cannot be cancelled, because an adapter may
  already be preparing the device. Without a confirmation the device stays blocked.
- An owned device is refused with `DeviceAssigned`, and one that is already held by the
  other kind of demand with `AlreadyDemanded`. To hold a device in either case, choose
  between the two calls under one ledger lock.
- Recovery can still record a live VM as the owner of a held device. Confirmation is
  then refused with `DeviceAssigned`, and `enforce_host_demand` stops that VM without a
  checkpoint period. A confirmation given before recovery is not withdrawn, so after a
  restart confirm only once recovery has finished.

Each device has its own demand, and a demand for one does not change another.
If one VM owns several demanded devices, each demand issues its own stop action,
and stopping that VM necessarily affects all of its devices. Report such a VM's
checkpoint only when all of its work is saved.

The ledger protocol is in-memory bookkeeping, not a hardware operation. It provides no
GPU memory confidentiality, memory clearing, driver reset, PCI detach, guest
checkpointing, QEMU hot-unplug, or hardware safety. Provider adapters own those
operations and must confirm only after completing what their hardware requires.
The ledger trusts the confirmation and cannot verify it. A guest checkpoint or VM
exit alone is not sufficient evidence.

#### NVIDIA sharing with Leandro

Leandro is a concrete vhost-user provider for a host NVIDIA driver. Its backend
process is per VM and serves VirtIO device ID 60 with two queues of 256 entries.
The NVIDIA device stays attached to the host driver and is shared between the
backend and guest. This is a different ownership model from VFIO, which assigns a
complete IOMMU group to one guest. A consumer must not configure VFIO for the
same GPU while also starting a Leandro backend for it.

Fole can express the Leandro vhost-user PCI attachment through
`QemuVhostUserDeviceConfig`, including the VirtIO ID and queue geometry. The
current development revision of the Urupema QEMU fork now has a fixed
`vhost-user-nvrm-pci` device for this
contract. This does not provide the Leandro process supervisor, NVIDIA device
permissions, driver compatibility checks, guest driver installation, display
streaming, or safe GPU preemption. QEMU's generic `vhost-user-test-device-pci`
remains a development/prototyping model and is not needed for this Leandro
device.

Leandro's published security boundary does not establish containment of hostile
guests. Until that changes and is independently tested, this path is for trusted
guests only and does not authorize sensitive workloads. Two backend sockets are
required when both the owner VM and Talos use the same host GPU. The consumer
must also ensure each backend has the intended GPU access and that teardown is
confirmed before reassigning or resetting hardware.

The interactive owner-VM path may render to Leandro's virtual display and return
frames through a guest streaming service to a local or remote client. This can
avoid passing the physical GPU through to the owner VM, but it is not a physical
display-engine handoff. Local presentation still needs a host-side client and
display session. A headless host can instead leave presentation to a separate
client. Keyboard and pointer events then travel through that streaming session.
No such end-to-end display/input session is implemented or tested by Fole.

Consumers relay the checkpoint request and the guest's answer, poll after an answer and by the deadline, perform and retry
the stop (directly or through the manager, described below), and keep the host
off the device until it is ready. The ledger has no timer, so late polling delays
the stop. Demands do not survive a process restart,
after which consumers must treat the device state as unknown.

`HypervisorManager` can share the ledger as an
`Arc<Mutex<DeviceAssignmentLedger>>`. Without one, it checks only the backend's
device support, as before. With one, a VM that has device assignments starts only
if every device is known, `Ready`, owned by that VM, and free of host demands. A
demand blocks the start in every phase, including confirmed host use, until it
is cancelled, `end_host_use` is called, or `reserve_devices_from_host` or
`assign_from_host` takes the device over.

- The check runs after the consumer admission policy and before resource
  reservation, saved start intent, and backend effects. The manager keeps the
  lock until `VmBackend::start` returns. A concurrent demand is therefore either
  seen by the check or recorded after the start attempt has finished.
- A poisoned lock rejects the start with `DeviceLedgerPoisoned`. VMs without
  device assignments never use the ledger.
- `set_device_ledger` is refused with `DeviceBusy` while a VM with device
  assignments is starting, running, or stopping, because that VM was not checked.
- `with_store_and_device_ledger` installs the ledger before reconciling stored
  state. A live VM with device assignments that fails the check, or cannot be
  checked because the lock is poisoned, is stopped immediately. It becomes
  `Failed`, or stays `Stopping` with its resources reserved if the stop is not
  confirmed.
- The manager changes ledger state only in `reserve_devices`,
  `reserve_devices_from_host`, `release_devices`, when `enforce_host_demand` polls a demand,
  and during recovery, as described next. It never confirms a device. A VM stop, a recovery stop, or QMP `DEVICE_DELETED` does not end a
  demand or establish that a GPU is quiesced.
- The ledger rebuilt after a manager failure can lack devices recorded for a VM. Once the
  saved state is loaded and valid, and before any VM is checked, both recovery
  constructors record every VM not saved as `Stopped` as owner of its configured devices
  that are in the inventory and unowned. Another manager on the ledger cannot claim them
  while recovery runs. This is no evidence that such a VM is live, and it grants nothing:
  a live VM whose entries were missing is still stopped. A device the ledger gives to
  another VM is left there.
- If recovery fails on a liveness check, resource reservation, or state write, all those
  entries stay, also for VMs that were not checked or had exited. A later recovery with
  the same ledger finds these VMs as owners, so a live one can then be kept. If recovery
  succeeds, the entries added for VMs reported as exited are removed, and those of
  stopped VMs stay until `release_devices`. A load or validation error adds no entries,
  because the VMs are then unknown; the consumer must keep its devices unclaimed. Devices absent from the inventory cannot be assigned to a new
  VM through this ledger.
- Each requested inventory device must retain the same guest device ID recorded
  in the ledger. A mismatch rejects start and makes recovery stop the live VM.

`reserve_devices(vm_id)` and `release_devices(vm_id)` make ownership changes explicit:

| VM | `reserve_devices` | `release_devices` |
| --- | --- | --- |
| `Stopped`, backend confirms inactive | Claims the whole configured set or nothing | Releases every device of the VM |
| `Stopped`, still live or liveness unknown | Same as above | `StillRunning` or `Backend`; keeps all |
| `Starting`, `Running`, `Stopping`, `Failed` | `DeviceBusy` | `DeviceBusy`; keeps all |

- `Stopped` is not enough for a release, because a refused start ends in `Stopped`
  while an earlier process may still use the identity. A `Failed` VM needs
  `reset_failed` first.
- A stop or a failed start keeps the reservation, so the VM can start again without
  another VM taking its devices in between.
- A release keeps the configured assignments and any host demand. It is not evidence
  of a device reset, a driver change, or safe reuse.
- A QEMU VM without a launch record has unknown liveness, so its reservation cannot be
  released this way, even if it never started.
- `tests/desktop_ownership_contract.rs` covers a desktop VM with a display group and
  two inputs next to a headless VM, using a fake backend. `QemuBackend` refuses inputs
  as device assignments, so ledger ownership of evdev inputs is not available with QEMU.
- Ownership does not stop a consumer from giving desktop devices to a headless VM once
  they are released and detached. The device profile below does.

##### Handing preempted devices to a VM

`reserve_devices_from_host(vm_id, demands)` reserves the configured set of a stopped VM,
including devices that the host obtained through the listed demands. Calling
`end_host_use` for each device and then `reserve_devices` leaves a gap in which another
manager on the same ledger can claim part of the set. This call has no such gap.

For an owner who wants the GPU, display, or inputs that another VM holds:

1. Demand each device and keep the demand identities.
2. Call `enforce_host_demand` for each device until it returns `AwaitQuiescence`. For
   QEMU inputs outside the ledger, the end of the process ends the grab.
3. Call `release_devices` for the previous VM. If the same manager runs both VMs, also
   detach the devices from it and attach them to the new VM. `QemuBackend` has no call
   that moves a configured VFIO function to another VM.
4. Have the provider adapter reset or otherwise prepare each device, and then call
   `confirm_quiesced`.
5. Call `reserve_devices_from_host` with the demand identities, and then `start`.

| Requested device | Result |
| --- | --- |
| Demand listed and confirmed, previous VM released it | Claimed, demand ended |
| No demand, free, and `Ready` | Claimed |
| Demand not listed, or not confirmed | `ReservedForHost` |
| Still owned by a VM | `AlreadyAssigned`, or `VmAlreadyHasDevices` for the same VM |
| Not `Ready` | `DeviceNotReady` |

- One refused device refuses the whole set, and every demand stays as it was.
- Listing a demand states that the host stopped using that device. Fole cannot check
  this, nor the adapter's confirmation. An unlisted or newer demand is never ended, so a
  caller cannot end host use that it does not know about.
- The call starts no VM and touches no hardware. It is not evidence of a GPU reset or a
  working desktop.
- `tests/desktop_ownership_contract.rs` covers it with a fake backend.
  `tests/qemu_desktop_passthrough_contract.rs` covers preemption, takeover, and restart
  with `QemuBackend` and a stand-in process, without a real QEMU or device.

##### Handing devices over without a manager

A device-ownership broker that shares the ledger but has no `HypervisorManager` can call
`DeviceAssignmentLedger::assign_from_host(vm_id, devices, demands)` directly. It has the
same all-or-nothing results as the table above. The broker names the device set itself,
and takes on what the ledger cannot check:

- Listing a `HostDemandId` asserts that the host has stopped using that device. The
  ledger verifies only that the identity matches the current demand, that the demand was
  confirmed, that the device is `Ready`, and that its previous VM released it.
- VM IDs must be unique among all managers and brokers that share the ledger. The ledger
  cannot tell two VMs with the same ID apart.
- `DeviceAssignmentLedger::release` does not check that a VM exited, unlike the
  manager's `release_devices`. Confirm the exit before releasing.
- The call does not consult the VM's `DeviceProfile` or configured assignments. A manager
  that shares the ledger still checks both when it starts the VM.

`tests/device_preemption_contract.rs` covers this call. The next section describes a broker
that uses it.

##### Device broker for separate processes

A `HypervisorManager` and its ledger exist in one process. If each VM is started by its own
process, nothing in those ledgers stops two of them from using one GPU. On Linux, the
`broker` module provides one authority for them: a single `Broker` owns the ledger, and
`BrokerServer` offers it on a Unix socket.

**Identity.** The UID comes from `SO_PEERCRED`, which the kernel records when the peer
connects. Nothing in a message is an identity. `PeerPolicy` gives each UID its roles, and a
UID without a role is refused, including root:

| Role | Requests |
| --- | --- |
| `Launcher { vm_id }` | `reserve`, `release`, `abandon`, `lease`, `poll`, `checkpoint`, for that VM only |
| `HostDemand` | `demand`, `status` |
| `HostUse` | `end`, `allow-takeover`, `status` |
| `Adapter` | `confirm`, `status` |

`HostDemand` can take a device from a VM, but not give it back or to another VM, also not
after the adapter confirmed it. It can still withdraw an unused takeover by demanding again.
Roles add up: a UID with `HostDemand` and `HostUse` has the authority of both, and the policy
does not refuse that. Give them to separate UIDs to keep them apart.

One VM ID belongs to one UID. `BrokerClient` checks the listener's UID in the same way
before it sends anything. The socket has mode 0666, so access depends on the policy. The
directories of the socket and the state must belong to the broker's user and be writable by
nobody else. Their ancestors are not checked.

**Messages.** A connection carries one request and one reply. The client sends one ASCII
line of at most 4096 bytes and ends its side of the stream. Any other form is `malformed`
and has no effect, as is a request that is not complete within two seconds.

```text
fole-broker/1 reserve <vm> <key> <device>=<guest device>[,...]
fole-broker/1 release <vm> <key> <generation>
fole-broker/1 abandon <vm> <key> <generation>
fole-broker/1 lease <vm>
fole-broker/1 poll <vm> <generation>
fole-broker/1 checkpoint <vm> <device> <demand> saved|refused
fole-broker/1 demand <device> <grace in ms, at most 5000>
fole-broker/1 status <device>
fole-broker/1 confirm <device> <demand>
fole-broker/1 allow-takeover <device> <demand> <vm>
fole-broker/1 end <device> <demand>
```

Replies are `ok done`, `ok no-lease`, `ok lease <generation> <key> <devices>`,
`ok continue <generation>`, `ok checkpoint <generation> <device>:<demand>:<ms left>[,...]`,
`ok stop <generation>`, `ok demand <demand> <vm>|idle`, `ok free`, `ok assigned <vm>`,
`ok awaiting-vm <demand> <vm>`, `ok awaiting-quiescence <demand>`, `ok host-ready <demand>`,
`ok takeover-allowed <demand> <vm>`, or `error <code>`. The codes are listed by `Refusal`.
Only an `ok` reply permits anything. After a lost reply the outcome is unknown, and the
client repeats the same request.

The broker gives each launch attempt's lease a **generation** and each demand an identity. Both only
increase, are saved before they are answered, and are never reused, also not after a restart.
A message that names an old one is refused with `lease-mismatch` or `demand-mismatch`, or
with `no-lease` if the VM has no lease.

**Order of use.**

1. For **each new launch attempt**, the launcher creates a fresh random `LeaseKey` and
   reserves the whole device set. Retries within that attempt reuse the key. A restarted
   launcher begins a new attempt, so the key need not be stored. `poll`, `release`, and
   `abandon` must name the generation from the reply. If the VM has a lease already:

   | `reserve` with | Evidence now | Result |
   | --- | --- | --- |
   | Same key, same set | not asked | The same lease and generation |
   | New key, same set | `Exited` | New key and generation in one saved step. The devices and any demand on them stay |
   | New key, same set | `Running` | The existing lease with its old key, for adoption |
   | New key, same set | `Unknown` | `vm-may-be-running`. Nothing changes |
   | Any key, another set | not asked | `vm-busy` |

   `lease` never starts an attempt. It returns the lease only if the VM is `Running`,
   `no-lease` if it is `Exited` or has none, and `vm-may-be-running` if it is `Unknown`.
   `no-lease` therefore does not mean that the devices are free.
2. It starts the VM only after `ok lease` **with the key it sent**. Another key means that the
   VM already runs: the launcher adopts it with the key and generation from the reply. Before
   the start it polls once, because a new attempt keeps an earlier demand: on `stop` it
   abandons the lease instead, and on `lease-mismatch` another attempt has replaced it. It
   polls again while the VM runs. On `checkpoint` it
   asks the guest to save its work. On `stop` it stops the VM. `stop` is repeated until the
   lease is given up. At each `poll`, `release`, and `abandon` the broker asks its own
   `VmMonitor`, until it has seen the VM run under this lease. That is saved.
3. After the VM exited, it releases the lease. If the VM was never started, it abandons the
   lease, and thereby asserts that nothing will be started under it any more:

   | Evidence now | Seen running under this lease | `release` | `abandon` |
   | --- | --- | --- | --- |
   | `Running` or `Unknown` | either | `vm-may-be-running` | `vm-may-be-running` |
   | `Exited` | yes | `ok done` | `vm-was-observed` |
   | `Exited` | no | `vm-never-observed` | `ok done` |

   A VM that exited before the broker saw it is also given up with `abandon`, after the
   launcher reaped it. Poll soon after the start to avoid this.
4. The `HostDemand` peer demands a device in one step, whether or not a VM owns it. The
   adapter can confirm only after the lease is gone. This is stricter than the ledger, which
   accepts an earlier confirmation.
5. The `HostUse` peer ends the host's use with `end`, which frees the device, or with `allow-takeover`, after
   which only the named VM can reserve it and `status` is `takeover-allowed`, no longer
   `host-ready`. Both assert that the host has stopped using the device.
6. A new `demand` withdraws a takeover that was not used yet. If the device was confirmed
   already, it stays confirmed, but the demand gets a new identity, so that a late `end` or
   `allow-takeover` of the earlier use has no effect. The host must use the identity from the
   latest reply. Before the confirmation, a repeated demand keeps its identity.
   A `HostUse` peer that did not send the demand reads the identity from `status`. It must do
   so before it checks that the host stopped using the device, not after, so that a demand
   made in between is not ended by mistake.

**Confirmation and new reservations.** The `Broker` owns the order of the two: every request
holds its one lock from the checks until the change is saved. `BrokerServer` and the adapter
need no lock of their own.

| State of the demanded device | `confirm` | `reserve` |
| --- | --- | --- |
| A VM has the lease | `vm-may-be-running` | The same VM can start a new attempt; `device-busy` for others |
| Released, not confirmed (`awaiting-quiescence`) | Accepted | `host-reserved` for every VM |
| Confirmed (`host-ready`) | Accepted again, no effect | `host-reserved` for every VM |
| Takeover allowed by `HostUse` | Accepted again, no effect | Only the named VM |

Thus no VM can get the device between its release and the confirmation, and a confirmation
with the identity of an earlier demand is a `demand-mismatch`. The lock does not cover the
adapter's own examination of the device. The adapter must start it only after `status` is
`awaiting-quiescence`, and confirm the identity from that reply. An examination begun during
`awaiting-vm` is not valid, because that VM can run again before it releases the device.

**Failure.** Requests are decided one at a time, and each change is written, synced, and
renamed into place before its reply.

| Event | Result |
| --- | --- |
| Peer disconnects or its process dies | Its lease or demand stays |
| Broker restarts with `recover` | Leases stay. Demands stay under new identities with the stop due. Confirmations and takeovers are dropped and must be repeated |
| State is missing or damaged | `recover` fails. Only `initialize` starts empty, and it refuses an existing file |
| State cannot be saved, or the monitor panics | Every later request is `unavailable` until recovery |
| Second broker on the same state | `AlreadyRunning`, from a file lock |

**Limits.**

- The broker binds only software that asks it. A process with enough privileges can still
  open the device. `HypervisorManager` does not call the broker, so the launcher must.
- A UID is the smallest identity. Processes of one UID, or a process that received a
  connected descriptor from it, are not told apart. A lease key is not a secret. If all
  launchers run as one user, any of them can act for every VM of that user.
- In a user namespace, UIDs without a mapping appear as the overflow UID. The policy refuses
  the default, 65534. It does not read a changed `kernel.overflowuid`.
- Until a `VmMonitor` can prove an exit, devices stay held. A launcher that has a lease but
  has not spawned its VM yet looks the same as one whose VM exited before it was seen. Only
  `abandon` frees such a lease, and Fole cannot check its assertion that the VM will not be
  started later. A late `abandon` of an earlier attempt is harmless only if the new attempt
  used a fresh key.
- Run one launcher per VM at a time. Two that overlap before QEMU is visible can replace each
  other's lease, and the poll before the start narrows that window but does not close it. A
  very late `reserve` of a dead launcher can also replace the lease. The devices stay held for
  the VM, and the current launcher sees `lease-mismatch`; it then reserves again with its key,
  which adopts its VM if that runs already.
- After a launcher lost its lease, it must reserve the same device set, in the same order,
  before it can abandon it. Until then a changed set is `vm-busy`. A new attempt does not
  check the health of the devices again.
- `initialize` trusts its caller that no VM uses a device. If the state is on a file system
  that is cleared while VMs run, that must not be taken for a first boot.
- The broker stops no VM and has no timer. A launcher that does not poll delays the host
  indefinitely, but never causes sharing. A demand cannot be cancelled.
- After a restart the host may still be using a device that is no longer `host-ready`. VMs
  stay blocked from it.
- A released device without a demand is immediately free for the next VM, as in the ledger.
  Fole does not check that it was reset.
- A key that was released can be used again. A very late copy of an old `reserve` can thus
  take a free device, which stays held under a new generation until it is given up.
- Each UID can have eight connections at once; all UIDs without a role share eight. Further
  ones are closed. This does not limit how often a peer connects.
- CPU and memory reservations (`ResourceLedger`) remain separate in each process.

**Exit evidence from systemd units.** `CgroupVmMonitor` is a `VmMonitor` for VMs that each run
in their own systemd service or scope, on cgroup version 2. `watch` takes the VM ID, the unit's
`ControlGroup` path, and the QEMU binary. It refuses paths with `..`, empty or hidden
components, or characters that unit names do not have, paths that do not end in a service or
scope, a cgroup or VM that is already watched, and a binary that is a symlink or not ELF.

| Observation | Evidence |
| --- | --- |
| A member of the cgroup runs the binary, also if the file was moved, replaced, or deleted since | `Running` |
| The cgroup exists, every member was read, and none runs the binary | `Exited` |
| The cgroup is missing, has a child cgroup, or changed during the observation | `Unknown` |
| A listed process is gone, unreadable, malformed, or reports another cgroup, as after PID reuse | `Unknown` |
| A member runs another file that was deleted, or the configured binary is missing | `Unknown`, unless a member is known to run the binary |

Each process is read through one opened `/proc/<pid>`, which never refers to a later process
with the same PID. `cgroup.threads` is read besides `cgroup.procs`, so that a process whose main
thread ended first is not missed.

`Exited` means that QEMU is absent now. It is also the answer before the first start and
between fork and exec, and the monitor does not remember earlier answers. **Absence alone
therefore does not justify giving up a lease.** The broker refuses `release` until it saw QEMU
run under the lease. The launcher may request `release` or `abandon` only when it can no longer
start QEMU under that lease: after it reaped the QEMU process that it started, or after it gave
up starting one. Further limits:

- systemd removes the cgroup of a stopped unit, and the evidence is then `Unknown` for good.
  Release while the launcher, or another process of the unit, still runs there. If that was
  missed, the next launcher process in the same unit can reserve the same devices with a fresh
  key, and then start QEMU or abandon the new lease.
- Only the unit's own cgroup and the configured file count. QEMU in another unit, behind a
  wrapper that executes another file, as a copy, or moved away before the monitor was
  configured is not recognized, and `Exited` would then be wrong. So are helper processes
  that hold a device without running the binary.
- `/proc/<pid>/exe` of every process in the unit must be readable, usually as root or with
  `CAP_SYS_PTRACE`. The monitor must share the PID and cgroup namespaces of the unit.
- Processes and threads that come and go in the unit cause `Unknown`. Ask again.
- After an upgrade deleted the launcher's own running binary, the evidence is `Unknown` until
  the launcher is restarted.

Its tests in `src/broker/cgroup_monitor.rs` use a fake cgroup and `/proc`. One ignored test
follows a real process and must run in its own unit.

`tests/broker_contract.rs` covers these rules over the socket, and with several UIDs through
`Broker::handle`, because a test cannot change its UID. `tests/broker_process_contract.rs`
races clients in separate processes.

##### Device profiles

`DeviceProfile` states which `DeviceClass`es a VM may use, independently of the ledger
and of its isolation profile:

| Class | `Headless` (default) | `OwnerDesktop` |
| --- | --- | --- |
| `Display`, `Input`, `HostPci` | Refused | Permitted |
| `Unclassified` | Refused | Permitted |
| `Paravirtual` | Permitted | Permitted |

- The backend classifies devices from its own launch configuration, through
  `VmBackend::device_class` and `VmBackend::launch_device_classes`. No VM, device, or
  product name is consulted. A backend that does not classify its devices yields
  `Unclassified`, which a headless VM cannot use.
- `QemuBackend` reports a desktop display group as `Display`, other VFIO groups as
  `HostPci`, and evdev inputs as `Input`. A vhost-user device is `Display` or `Input` if
  its model or VirtIO ID (16 or 18) says so, and `Paravirtual` otherwise. A headless VM
  can therefore still use a device such as Leandro's, with VirtIO ID 60.
- `set_device_assignments` and `attach_device` check added devices only, so a stored
  device can always be removed. `reserve_devices` checks the whole configured set.
- `start` checks the assignments and the launch configuration right after the lifecycle
  check. A refusal reaches no backend validation, admission policy, ledger, reservation,
  store, or launch.
- `set_device_profile` needs a stopped VM and refuses a profile that its present devices
  violate. The change is saved, or left as it was if saving fails.
- Recovery does not apply the profile. A new backend's configuration does not describe
  the process already running, and stopping it would lose guest state after an upgrade.
- The profile binds callers of the manager only. Whoever can call `set_device_profile`
  can grant the devices, and code that starts a VM through `backend_mut` bypasses it. A
  backend that adds host devices outside the assignments must report them, and a wrapper
  must forward both methods.

`tests/device_policy_contract.rs` covers the policy with a fake backend and with
`QemuBackend` configurations. No physical device was used.

`HypervisorManager::enforce_host_demand(device_id, now)` polls one existing
demand and performs the stop when it is due:

| Demand state | Effect | Result |
| --- | --- | --- |
| Before the deadline, no accepted answer | None | `AwaitCheckpoint` |
| Due, VM `Running` or `Stopping` | Immediate stop, without guest shutdown grace | `AwaitQuiescence`, or an error |
| Due, VM `Failed` | Check liveness. Stop if live or unknown; do nothing only after confirmed exit | `AwaitQuiescence`, or an error |
| Due, VM `Stopped` | None | `AwaitQuiescence` |
| Confirmed | None, even if the VM is still running | `HostReady` |

- The ledger issues `StopGuest` once. Until the demand is confirmed, each later
  call retries the stop if the manager records the VM as `Running` or
  `Stopping`. A `Failed` state also triggers a backend liveness check and a stop
  attempt when liveness is live or unknown. A failed stop or failed save of the
  stop intent is retried by calling again. The manager performs `StopGuest` itself and never
  returns it.
- `AwaitQuiescence` means only that the manager records the VM as inactive. It is
  not evidence that a GPU is quiesced. Only `confirm_quiesced` makes the host
  ready.
- Inconsistent metadata does not suppress the host-priority stop. The manager
  stops the ledger owner and any other active registered VM whose metadata names
  the device. A known matching VM is still stopped if the ledger owner's VM is
  unregistered, after which the call returns `UnknownVm`.
- `DeviceLedgerNotConfigured`, `DeviceLedgerPoisoned`, and `DevicePreemption`
  (no such demand) report failures before any stop. A backend or store error is
  returned when a due stop cannot complete. Failed stops remain retryable.
- The ledger lock is released before any backend or store call. A confirmation
  that arrives after that does not prevent the stop.

Consumers that share a ledger must:

- assign devices in the ledger as well as in the manager's VM metadata, preferably
  with `reserve_devices`, and release them only when the VM no longer needs them,
  preferably with `release_devices`. `DeviceAssignmentLedger::release` does not check
  whether the VM is still running. The manager verifies both
  the inventory ID and the guest device ID for every requested assignment;
- never lock the ledger from a `VmBackend` or `ManagerStore` implementation, or
  start a VM or enforce a demand while holding the lock. Any of these can deadlock. An admission policy
  may lock it but must release it before returning;
- read `Instant::now` after acquiring the lock for a demand, because waiting for
  a start in progress would otherwise use up the checkpoint grace;
- call `enforce_host_demand` after an accepted checkpoint report, by each deadline, and again after any error. The
  manager has no timer, and `HypervisorManager::reconcile` does not consult the
  ledger.

After a restart, consumers must, in this order:

1. Rebuild the inventory from current health observations. Report a device whose
   state cannot be established as `Unknown`, not `Ready`.
2. Assign each `Ready` device to the VM recorded for it. A live VM is stopped if
   any of its devices is missing, not `Ready`, or not assigned to it.
3. Repeat any host demand or idle reservation that is still needed. Old demand
   identities are invalid.
   A live VM with a demanded device is stopped without a checkpoint period. To
   offer one, place the demand after recovery instead.
4. Call `with_store_and_device_ledger`, or `with_store_and_authorization` with the
   ledger if running VMs also need a valid authorization. If it returns an error, recovery may be
   incomplete and VMs may still be running unchecked. Fix the cause and retry
   before using any of the devices.
5. Retry the stop of every VM left in `Stopping`, and establish quiescence through
   the provider adapter before host use.

The QEMU adapter implements one step toward a provider adapter: paravirtual
vhost-user PCI devices and their runtime removal.

- `configure_vm_with_vhost_user_devices` registers devices beside the existing
  launch configuration. Each must match exactly one persisted assignment on both
  inventory and guest IDs. Models are limited to `vhost-user-*-pci` names, and
  sockets to distinct absolute paths. Optional VirtIO ID and queue geometry must
  be provided together with nonzero values. The QEMU test-device model requires
  those options and is used by the fork integration test. The machine must be
  `q35`, `pc-q35-*`, `virt`, `virt-*`, or `sbsa-ref`. The check uses the machine
  name only and does not verify that the emulator's architecture provides the
  machine or its `pcie.0` root bus. QEMU performs that validation at launch.
  Launches without vhost-user devices keep accepting other machines.
- The VM gets shared `memfd` memory, because the backend process maps guest
  memory. **That process can read and write all guest RAM** and must be trusted by
  the guest's owner. Each device gets its own PCI Express root port, because the
  root bus does not support unplug.
- `request_device_unplug` sends QMP `device_del` and succeeds only after both the
  command's own response and a `DEVICE_DELETED` event whose `device` field equals
  the guest device ID. Command acceptance alone is not removal. QEMU's events for
  internal child devices carry no ID and are ignored.
- QMP errors, guest rejection, malformed messages, disconnects, and timeouts are
  errors. A timed-out request stays pending in QEMU. If its event arrives later
  on the same session, repeating the request succeeds. If the session was lost,
  removal cannot be confirmed and the caller must treat it as unknown.

Whether a model can be unplugged is QEMU's decision. **QEMU 11.1.4 starts
`vhost-user-gpu-pci` but refuses to unplug it**, so host-priority preemption of
that model still requires stopping the VM.

Removal means only that QEMU deleted the guest device. It is not evidence of a
guest checkpoint, backend process shutdown, GPU memory clearing or reset, safe
host GPU reuse, or confidentiality. The operation does not touch the preemption
ledger or persisted assignments, and is not sufficient grounds for
`confirm_quiesced`.

`tests/qemu_device_contract.rs` covers configuration and mapping, and drives the
QMP protocol with a scripted peer. With real QEMU it confirms removal of a
`vhost-user-blk-pci` device by a small guest that acknowledges ejection, a
timeout with a halted guest, and start plus refused unplug for
`vhost-user-gpu-pci`. The custom QEMU fork test also confirms removal of its
`vhost-user-test-device-pci` model with explicit VirtIO ID and queue settings.
Those tests use `q35`. For aarch64, the suite checks generated arguments for
`virt`, versioned `virt`, and `sbsa-ref`. Manual QEMU 11.1.4 runs started `virt`,
`virt-9.2`, and `sbsa-ref` with a `vhost-user-blk-pci` device behind a root port
on `pcie.0`; aarch64 unplug was not tested. No physical GPU or full guest
operating system was tested.

The QEMU backend accepts physical PCI functions through VFIO on Linux and
rechecks host inventory before argument construction. Physical hardware launch
and host-driver handoff are not verified:

- `plan_vfio_groups` checks `QemuVfioGroupConfig` values against one
  `LinuxHostSnapshot` and returns an opaque `QemuVfioPlan`. The builder accepts
  only such a plan, in `QemuBindings::vfio`.
- One config is one whole IOMMU group and one inventory resource. The group is
  found from the functions' addresses, since group numbers can change between
  boots. Every group member must be listed, including members that are not PCI
  functions, so a group with such a member is always refused.
- A plan is refused if either host inventory is not `Present`, or if a function
  is unknown, duplicated, outside a listed group, reports other vendor or device
  IDs, or is not bound to `vfio-pci`.
- A group that contains any PCI bridge (base class `06`) is refused. This is
  stricter than the kernel, which can allow a group whose root port keeps its
  host driver.
- VFIO groups and vhost-user devices together must match the VM's assignments
  one-to-one on both inventory and guest IDs. A BDF cannot be configured for
  two VMs through the same backend instance.
- Groups and functions are ordered by PCI address. Each function gets the guest
  ID `<group id>-fn<index>` and its own PCI Express root port. Related functions
  therefore appear in separate guest slots, not as one multifunction device.
  The machine must be `q35` or `pc-q35-*`.

`QemuBackend::configure_vm_with_vfio_groups` stores the consumer's complete
IOMMU-group configuration. Device validation refreshes the Linux PCI/IOMMU
snapshot, and start refreshes it again immediately before building QEMU's
arguments. The backend checks that groups match the persisted assignments and
that every function is still bound to `vfio-pci`. Recovery checks persisted
configuration without depending on a transient host inventory read. This still
has a race before QEMU opens the device. Fole does not bind or unbind drivers,
reserve devices from host processes, write sysfs, or reset devices. It does not coordinate host GPU
ownership or display switching. A plan is not evidence of DMA or GPU isolation,
a working reset, cleared device memory, or confidentiality. Contract tests use
synthetic snapshots and verify a refusal against the live host. QEMU 11.1.4
parsed the generated device syntax with a nonexistent host address. No physical
device was tested.

Acceptance evidence for the assignment and ledger slice includes inventory validation, atomic
assignment, exclusivity, readiness, release, and ownership retention after a
health change. `tests/device_preemption_contract.rs` covers grace limits, the
deadline edge, repeated demands, mismatched and stale confirmations, the single
stop action, checkpoint reports, cancellation, device independence, reservation
until host use ends, and reservation of idle devices. `tests/manager_preemption_contract.rs` covers start admission, lock scope,
poisoning, late installation, recovery, and demand enforcement, including stop
retries, inconsistent records, and persistence failures, with a fake backend.
These tests use no hardware. Remaining work includes backend process supervision, a complete
provider adapter that can establish quiescence, reset and recovery, provider capability contracts, and scheduling. Hardware-specific claims
require integration reports for each supported path.

### Phase 9 — confidential execution and attestation — planned

Implement confidential launch only through a backend with validated SEV-SNP or
TDX and hardware-backed TPM 2.0 support. Bind attestation to the VM measurement, firmware, kernel, and
security-relevant launch configuration. Use TPM 2.0 for measured boot and
sealed secrets where appropriate. Reject plaintext-secret workloads when
attestation fails, is stale, or does not match the expected policy.

Acceptance evidence includes negative tests for tampered measurements,
unsupported hardware, stale attestations, and altered launch configuration,
plus review against vendor documentation and hardware test reports.

### Phase 10 — packaging, compatibility, and release — planned

Publish reproducible build inputs, signed release artifacts, upgrade and
rollback procedures, supported-platform matrices, and an SBOM. Keep signing
keys outside source control and make signature verification part of install or
upgrade. Document compatibility and security limitations for each backend and
hardware profile.

Acceptance evidence includes reproducible-build comparison, signature
verification tests, upgrade/rollback tests, and a release checklist with
hardware and software support evidence.

## Current implementation status

The implemented foundation includes phases 1 and 2, admission plus local
monotonic lease tracking and batch reconciliation from phase 4, the initial
capability-validation contract from phase 3, and device ownership and preemption
bookkeeping, manager start and recovery checks against the device ledger,
caller-driven enforcement of due host demands, plus QEMU vhost-user launch and unplug, and VFIO backend launch-argument integration, from phase 8. It has no background polling,
durable lease provider, boot integration, KVM capability ioctl verification,
capability attestation, gateway enforcement, verified physical VFIO handoff, GPU sharing,
or confidential-memory launch implementation. Those boundaries remain explicit
until their contracts and hardware evidence are implemented.
