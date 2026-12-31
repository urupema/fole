# Fole

Fole is an open-source Rust library for virtual machine management. It
provides backend-neutral VM lifecycle and resource contracts, with a QEMU
adapter for Unix systems. The library is designed for independent use across
different projects. KVM acceleration requires a Linux host, while QEMU TCG can
run without KVM. The `capabilities` module defines ordinary and confidential
isolation requirements. Its validation is only as trustworthy as the capability
report supplied by an adapter and does not validate attestation. On Linux,
`LinuxHostProbe` records KVM and kernel-module settings, TPM versions, PCI
device identity and driver links, and IOMMU group membership reported by sysfs.
It marks TPM backing unverified, so
these observations cannot satisfy the confidential profile or authorize device
assignment on their own. The current QEMU backend accepts
only the `Standard` profile.

## Scope

Fole owns VM configuration, lifecycle state, resource reservations, and
coordination through the `VmBackend` interface. Backend adapters own
communication with hypervisors. Project-specific admission, workload policy,
network topology, and user interfaces belong to their consumers. The QEMU
adapter accepts user-mode networking or a tap interface already prepared by
the consumer. It does not create bridges or change host network configuration.
For TAP it passes `script=no` and `downscript=no`, so QEMU does not execute
host-side setup commands.

The library validates VM resource requests, tracks CPU and memory reservations
against caller-supplied capacity, and coordinates VM start and stop through a
replaceable backend interface. Consumers can install a `VmAdmissionPolicy` to
check every start request before it persists intent, reserves resources, or
contacts the backend. This hook is a preflight decision only. It does not
monitor authorization expiry. A consumer-provided `RuntimeAuthorizationController`
returns `Valid`, `Expired`, or `Revoked` decisions when the manager checks it.
`HypervisorManager::start_authorized` starts a VM only when that decision is
`Valid`. Calls to `start` do not consult a controller, so consumers that need this
check must use `start_authorized` for every start.
After a manager restart, `HypervisorManager::with_store_and_authorization` applies
the same rule to VMs that were active: without a `Valid` decision they are stopped
before the manager is returned. `with_store` does not consult a controller.
Expiry triggers immediate shutdown, and revocation invalidates consumer-owned
credentials before immediate shutdown. `LeaseAuthorizationController` keeps
an authenticated consumer-installed lease valid during an outage only until a
monotonic deadline. Missing leases expire by default, and a process restart
requires a fresh lease. Consumers must schedule `reconcile_all_authorization` or
`reconcile_authorization` to enforce deadlines and authenticate lease grants
before installing them. Unknown controller state triggers an immediate stop
attempt, and batch reconciliation continues checking other VMs after failures.
Fole has no built-in scheduler and does not bound the enforcement delay. The
[architecture document](docs/architecture.md) lists what the host runtime must
provide under phase 4.
The QEMU adapter owns child processes, creates a private per-VM QMP socket,
checks the QMP handshake, and starts headless guests. Normal stop checks whether
the guest is suspended, wakes it if needed, sends ACPI powerdown, and repeats the
request at one-third intervals during the configured grace period, which unanswered
repeats do not extend, before escalating
to QMP quit. If the VM has evdev inputs, an owned process that outlasts both is killed, so
that the host gets its keyboard and mouse back. Immediate stop sends QMP `quit`
without that grace period and kills an owned child if it remains alive after one
second. A detached QEMU process that
ignores QMP cannot be force-killed by this library. After a manager restart, the
backend can reattach to a live QEMU and send it stop requests. It confirms that
the process exited from an identity recorded at launch in the runtime directory,
which is safe against PID reuse. A lost QMP session or a closed or missing socket
alone is never taken as an exit. Without a usable record the result is
`LivenessUnknown`, and the VM stays `Stopping` with its resources reserved until
a later stop can be confirmed. A backend adopts only a QEMU process that was launched
for the same VM ID and the same optional `QemuBackend::with_owner` name; anything else
is reported as `ForeignProcess` and left alone. Give each manager its own owner name
when, for example, a desktop VM and a Talos VM are managed separately. A plain manager recovery
keeps an uncertain VM reserved and continues recovering other records. See
[the architecture notes](docs/architecture.md) before relying on restarts. For
processes it started itself, the manager can reconcile
backend process exits, release reservations, and mark unexpected exits as
failed. QEMU launch configuration supports multiple block devices and network
interfaces, with TCG or KVM acceleration.

A guest that powers off or exits without a stop request becomes `Failed` at the
next `HypervisorManager::reconcile`. A failed backend start is checked for a live
process before its resource reservation is released. If liveness is unknown, or
an immediate stop cannot be confirmed, the VM stays `Stopping` and keeps its
reservation for retry. Authorization enforcement and manager recovery also
recheck persisted `Failed` records and stop any live process. Call `reset_failed`
to make a confirmed inactive VM `Stopped`, then start it again. A reset starts
nothing and grants no authorization, so restart with `start_authorized` where a
lease is required.

Backends that can prove a start was refused before process creation return
`BackendStartError::Refused` from `start_outcome`. The manager releases only
that start attempt's reservation and leaves an already-running process alone.
Backends that cannot prove this use `MayHaveStarted`, retaining the conservative
liveness check and cleanup behavior.

## Persistence and recovery

`ManagerStore` is the persistence boundary. The included `FileManagerStore`
writes a versioned state file with atomic replacement and mode `0600` on Unix.
It stores VM identities, resource requests, isolation profiles, and lifecycle
intents. Backend launch configuration and host capacity remain with the consuming
application.
At startup, the manager reconciles persisted active states against the backend
before reserving resources. A QEMU backend can reconnect through its per-VM QMP
socket after the manager process restarts. Dropping the backend detaches from
QEMU. Call `stop` when a VM should be terminated. The file store uses atomic
replacement but does not lock across processes, so each state path and QEMU
runtime directory should have a single active manager.

The store contains lifecycle metadata, not guest disks or secrets. A consumer
must configure backend-specific launch data before passing the backend to
`HypervisorManager::with_store` or `with_store_and_authorization`. The second one
returns the manager together with `failures`, which names every VM whose liveness,
authorization, credential invalidation, or stop could not be confirmed. Check it
before treating recovery as complete. Storage attachments use consumer-owned volume
IDs and guest device IDs. Configure attachments while a VM is stopped. One
manager refuses to assign a volume ID to two VMs, even read-only. At
launch, adapters verify that their configured devices match the manager's
attachment metadata. The QEMU adapter enforces the declared read-only mode and
uses the boot role to select the guest boot device. Fole does not create or
manage volume contents, snapshots, encryption keys, or host storage policy.

Cross-VM path alias checks include only VMs that have QEMU launch configurations.
An unconfigured stopped guest therefore does not prevent a configured owner guest
from starting. That unconfigured guest cannot start until its own launch data is
installed. Its storage aliases are checked as soon as the backend configuration
exists.

On Linux, a QEMU disk can also be an open descriptor that the manager process
inherited from its launcher. Describe each one with a `QemuInheritedDiskConfig`
and register the list with `QemuBackend::set_inherited_disks`. The volume ID,
device ID, role, and access must equal one persisted attachment.

- The launcher must pass each descriptor as number 3 or higher, not
  close-on-exec, and open with exactly the configured access mode. Fole checks
  this at each start and never changes, duplicates, or closes a descriptor.
- Contents are always raw. Set `kind` to `BlockDevice` or `RegularFile`.
- Keep descriptors open until the start returns, and supply open ones again
  before the next start.
- A start is refused while another configured VM's listed descriptor is open and
  inheritable, because QEMU would receive that one too.
- Every start, including that of a VM without inherited disks, is also refused
  while the process holds any other descriptor from 3 up without close-on-exec.
  Where descriptors cannot be checked, which needs Linux with `/proc`, no VM
  starts.
- These checks and the launch are separate steps. No other thread may open an
  inheritable descriptor or change descriptor flags during a start.

This is a data path only. It provides no confidentiality: the host, QEMU, and any
other process holding the descriptor can access the disk contents.

A consumer can fill in these values itself or pass a launcher's version 1 map,
`v1;<fd>:<volume_id>:<device_id>:<role>:<access>[;...]`, to
`parse_inherited_disk_map`. The role is `boot` or `data`, and access is `RO` or
`RW`. The kind comes from the open descriptor. Fole does not read environment
variables, so the consumer supplies the text.

x86 guests use QEMU's default legacy BIOS. To launch a UEFI guest, pass
a `QemuFirmwareConfig` with absolute `code` and `vars` paths to
`QemuBackend::set_firmware` while the VM is stopped. `None` restores the default.
The setting applies to every later start by that backend but is not saved in the
state file, so set it again after a manager restart. To build arguments without a
backend, use `build_arguments_for_bindings_with_firmware`.

The guest gets the code image read-only and the variable store writable. Give each
VM its own `vars` file; Fole neither creates it nor detects sharing. It is an
ordinary host file, neither encrypted nor protected by a TPM, and using UEFI
firmware does not mean that Secure Boot is enforced.

To build arguments with a visible display, pass a `QemuDisplay` (`None`, `Gtk`,
`Sdl`, or `Curses`) to `build_arguments_for_bindings_with_firmware_and_display`. The
other builders and `QemuBackend` always use `-display none`. This selects the host
display only: Fole adds no guest video device for it, and the QEMU binary must
support the chosen display.

To forward host keyboards and mice, pass a list of `QemuEvdevInputConfig` values to
`QemuBackend::set_inputs` while the VM is stopped. An empty list clears the selection.
Like firmware, the setting applies to every later start by that backend and is not
saved in the state file. To build arguments without a backend, use
`QemuBindings::inputs`. Each input needs a unique ID, the absolute path of a Linux event
device, and `grab_all`, which lets that device's grab hotkey also toggle the VM's
other inputs. When QEMU successfully opens and grabs a device, the host stops
receiving its events until the grab is released. The argument builder does not
verify that this succeeded. The consumer selects the devices and grants access.
Fole does not detect one device selected for two VMs. Forwarding has not been
tested with a physical input device.

Network attachments similarly record consumer-owned network IDs and stable
guest interface IDs. The same network may be attached to more than one guest
interface. The QEMU adapter verifies that the configured interface and network
IDs match before launch. These identities do not establish gateway routing,
firewall rules, isolation, or host-side interface ownership. Those policies
remain explicit adapter and consumer responsibilities.

The `device` module provides a consumer-supplied device inventory and an
exclusive assignment ledger with explicit health states. It validates a whole
assignment before changing ownership, and retains assignments when health
changes so consumers can coordinate safe release. It does not discover devices
or configure passthrough. Provider-created partitions can be listed as separate
resources, but the ledger does not implement simultaneous sharing or establish
confidential GPU processing.

The ledger also models host-priority preemption for a guest-owned device. A
consumer can grant the guest up to five seconds to checkpoint, then receives a
one-time stop action. If the guest answers earlier, relay it with
`DeviceAssignmentLedger::report_checkpoint` as `Saved` or `Refused`, and the stop is
due at once instead of at the deadline. `checkpoint_outcome` returns the answer, or
`None` if none arrived in time. Repeated demands do not extend the monotonic deadline,
and host use stays blocked until the provider confirms that the device is
quiesced. This state is in memory and the ledger trusts, but cannot verify, the
provider's confirmation. It does not checkpoint a guest, stop a VM, detach or
reset a device, clear GPU memory, or make an assignment safe. Consumers must
integrate those operations.

If the owner's desktop needs a device that no VM owns, hold it with
`DeviceAssignmentLedger::reserve_idle_for_host`, so that a training VM cannot claim it
during a game or session. Being idle does not count as quiesced: the host may use the
device only after `confirm_idle_quiesced`. VMs stay blocked until `end_host_use`, or
until `reserve_devices_from_host` hands the device to the desktop VM. Fole does not
detect that the owner needs a device.

A ledger covers one process only. If VMs are started by separate processes, run one
`broker::Broker` (Linux) and have every launcher reserve its devices there with
`BrokerClient` before it starts a VM. Peers are identified by the UID that the kernel
records for their Unix socket connection. A VM's devices are freed only by a request for the
current lease generation that the broker's own `VmMonitor` backs with evidence of the VM's
absence, never by a disconnect or restart: `Release` if the broker saw the VM run under that
lease, `Abandon` if it did not. Each new launch attempt creates a fresh random `LeaseKey`, and
only its retries reuse it. The broker then replaces the generation of an exited VM's lease, so a
late `Abandon` of an earlier attempt has no effect. A reply with another key is the lease of a
VM that already runs: adopt it and start no other. For VMs in systemd units, `broker::CgroupVmMonitor` provides that evidence. It reports
that QEMU is absent now, which is also true before QEMU first starts, so a launcher must
request either only when it can no longer start it. The managers do not call the broker themselves, and the broker does not
coordinate CPUs or memory. See
[the protocol and its limits](docs/architecture.md#device-broker-for-separate-processes).

Share the ledger with the manager as an `Arc<Mutex<DeviceAssignmentLedger>>` to
block starts while a device is demanded or in host use. Without a configured
ledger, the manager does not check device readiness, ownership, or demands.

- `HypervisorManager::set_device_ledger` gates every later start of a VM that has
  device assignments. Each device must be known, `Ready`, owned by that VM, and
  free of host demands. It is refused while such a VM is active.
- `HypervisorManager::with_store_and_device_ledger` restores durable state with
  the ledger in place. A live VM with devices that the ledger does not grant is
  stopped immediately. The ledger is not persisted, so rebuild its inventory,
  ownership, and any outstanding demands first.

The manager holds the ledger lock until the backend start returns, so a host
demand waits for a start in progress. A poisoned lock rejects those starts. The
manager never confirms devices, and no start or stop assigns or releases them, with one
exception: before recovery checks any VM, every VM not saved as `Stopped` becomes the
owner of its devices that the rebuilt ledger lists without one, so that no other manager
can claim them. They stay owned if recovery then fails for any reason, or if the VM had
to be stopped. A successful recovery removes the entries it added for VMs that had
exited. Existing owners are never replaced. If the saved state cannot be loaded or is
invalid, nothing is added.

Three explicit calls change ownership, for example to keep a visible desktop VM's
display and inputs away from a separate headless VM:

- `HypervisorManager::reserve_devices` claims every device configured for a stopped
  VM, or none of them. Until release, no other VM can reserve one or start with it,
  even from another manager that shares the ledger.
- `HypervisorManager::release_devices` returns them after the VM is `Stopped` and the
  backend confirms that it is inactive. With QEMU, a VM without a launch record cannot
  be confirmed, so its release is refused.
- `HypervisorManager::reserve_devices_from_host` does the same as `reserve_devices`, and
  also takes over devices that the host obtained through the demands listed by the
  caller. It hands preempted devices to the owner's desktop VM in one step, so another
  manager cannot claim one in between. Every demanded device must have been released by
  its previous VM and confirmed as quiesced. Otherwise nothing changes. Fole does not
  verify that confirmation or reset any device.

The configured assignments survive a release, so another VM of the same manager still
cannot use the devices until they are detached. `QemuBackend` accepts only vhost-user
devices and VFIO groups as assignments. It refuses to start a VM that also lists evdev
inputs as assignments, so inputs set with `set_inputs` are not covered by the ledger.

Ownership does not decide which VMs may have a device at all. That is the saved
`DeviceProfile` of each VM, set with `HypervisorManager::set_device_profile` while the
VM is stopped:

- `Headless`, the default, permits only paravirtual devices that are neither displays
  nor inputs. Displays, inputs, physical PCI functions, and devices that the backend
  cannot classify are refused with `HypervisorError::DeviceClassForbidden`, even if they
  are free or the ledger grants them.
- `OwnerDesktop` permits every class. **A VM that uses such devices must be given this
  profile before they are attached.**

The manager checks the profile when a device is attached or reserved, and again at every
start before anything is reserved, saved, or launched. The backend supplies the classes
from its launch configuration, so names do not matter, and evdev inputs set with
`set_inputs` are covered although they are not assignments. Configure the backend before
attaching a device to a headless VM. VMs saved by an earlier version are restored as
`Headless`. A running one is kept, but its next start needs the right profile.

Call `HypervisorManager::enforce_host_demand` after an accepted checkpoint report, and
at the latest by a demand's deadline, to stop the
ledger owner and any other registered VM whose metadata names the device. A
`Failed` state is not treated as proof of exit. The manager checks liveness and
attempts a stop when the process is live or its status is unknown.
Before the stop is due it does nothing. Call it again after an error to retry a
stop that did not complete. The manager has no timer. A stopped VM does not mean
that the device is quiesced, so the host must still wait for the provider's
confirmation. See
[phase 8](docs/architecture.md) for the full consumer responsibilities.

The manager persists device assignment metadata and asks the backend to
validate it before start and during recovery. By default QEMU rejects non-empty
device assignments. Hardware discovery, IOMMU configuration, device reset,
mediated sharing, and scheduling require provider-specific implementations and
evidence.

`QemuBackend::configure_vm_with_vhost_user_devices` adds paravirtual vhost-user
PCI devices to a QEMU VM. Each `QemuVhostUserDeviceConfig` must match one
persisted assignment on both its inventory and guest device IDs. This needs a
Linux host, a supported machine type, and a vhost-user backend process that the
consumer starts and supervises. The machine-name check accepts `q35` and
`pc-q35-*`, `virt` and `virt-*`, and `sbsa-ref`. Other machine names are rejected
with `QemuConfigError::UnsupportedVhostUserMachine`. QEMU still determines
whether the selected executable and machine expose the required PCIe bus.
Confirmed unplug has been tested only on `q35`. It is not physical PCI
passthrough. Models that need a VirtIO ID and queue geometry can set
`virtio_device_id`, `queue_count`, and
`queue_size` together. Those values must be nonzero. QEMU's
`vhost-user-test-device-pci` model requires all three.

`QemuBackend::request_device_unplug` asks QEMU to remove such a device and
succeeds only after the `DEVICE_DELETED` event for that exact guest device ID.
The guest must cooperate, so callers need a fallback such as stopping the VM.
QEMU 11.1.4 refuses to unplug `vhost-user-gpu-pci`, so stopping the VM is the
only way to detach that model. Successful removal says nothing about guest
checkpoints, backend process shutdown, GPU memory clearing or reset, safe host
reuse, or confidentiality. It does not update persisted assignments or the
preemption ledger, and is not enough to call `confirm_quiesced`.

On Linux, `qemu::plan_vfio_groups` checks physical PCI functions against a
`LinuxHostProbe` snapshot, and `QemuBindings::vfio` adds the plan to the
generated QEMU arguments. `QemuBackend` rechecks the live inventory at device
validation and immediately before constructing launch arguments. Each
`QemuVfioGroupConfig` represents one whole IOMMU group and matches one device
assignment. It lists every function's PCI address and expected vendor and
device IDs. Planning refuses partial inventories, unlisted group members,
groups that contain a PCI bridge, unexpected identities, and functions not
already bound to `vfio-pci`. Only `q35` and `pc-q35-*` machines are accepted.

`QemuBackend::configure_vm_with_vfio_groups` accepts the consumer's complete
group configuration. Device validation reads the live Linux PCI/IOMMU inventory
and checks every function and its `vfio-pci` binding. The start path checks the
inventory again immediately before argument construction. Each group must match
one persisted device assignment. Fole does not bind or unbind drivers, reserve
devices from other host processes, or reset devices. Its manager assignment is
separate from Linux driver ownership. These checks prove no DMA isolation, GPU
isolation, working reset, cleared device memory, or confidentiality. Contract
tests use synthetic snapshots and verify the launch path with a live host probe.
No physical device was passed through, and the recheck still has a race before
QEMU opens it.

To hand a host display and selected inputs to one desktop VM, pass a
`QemuDesktopPassthroughConfig` to
`QemuBackend::configure_vm_with_desktop_passthrough`. It holds one or more `displays`
groups, for example one per GPU, and a list of `inputs`, which may be empty. A
configuration without a display group is refused, and every start refuses to launch
QEMU unless the live inventory shows a PCI display controller in each group. This keeps the host from losing its
keyboard to a VM that has no display device. It does not show that a monitor is
connected or that the guest drives it. `qemu::plan_vfio_display_groups` makes the
same check without a backend. `set_inputs` and `QemuBindings::inputs` remain
independent of any display when used on their own.

A guest with a physical device can need more than the default 5 seconds to answer QMP,
because QEMU first pins all guest memory. Raise the limit with
`QemuBackend::with_start_timeout`. The limit also holds for a QEMU that already listens
but has not answered yet. A failed start includes what QEMU wrote to standard
error, such as an input device that it may not open.

## Basic use

See [`examples/qemu_manager.rs`](examples/qemu_manager.rs) for a compiling
example that restores durable state, registers on first use, and starts a
stopped VM.

See [the architecture and implementation plan](docs/architecture.md) for
security boundaries, planned phases, and acceptance evidence.

## Development

Run the checks from the repository root.

```sh
cargo fmt --check
cargo test --locked
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo doc --locked --no-deps
```

Most contract tests need no hypervisor or host privileges. Real QEMU lifecycle
tests run when `FOLE_QEMU_BINARY` points to a system emulator executable. The
test suite uses no external Rust crates.
KVM integration runs when `/dev/kvm` is accessible. The vhost-user tests also need
`qemu-storage-daemon` beside the emulator, and the GPU model test needs QEMU's
`vhost-user-gpu` program. Tests skip when those programs are absent.

```sh
FOLE_QEMU_BINARY=/usr/bin/qemu-system-x86_64 cargo test --locked
```

With either `FOLE_QEMU_BINARY` or `FOLE_QEMU_FORK_BINARY` set, an x86 guest also
boots from a read-only inherited descriptor and writes through a writable one,
using temporary regular files.

The UEFI launch test also needs OVMF code and variable images that match each
other. It copies the variable image and is skipped unless all three variables are
set. It confirms that QEMU starts, attaches the code image read-only and the variable
copy writable as its two flash devices, and stops. It does not check that the guest
boots.

```sh
FOLE_QEMU_BINARY=/usr/bin/qemu-system-x86_64 \
FOLE_QEMU_FIRMWARE_CODE=/path/to/OVMF_CODE.fd \
FOLE_QEMU_FIRMWARE_VARS=/path/to/OVMF_VARS.fd \
  cargo test --locked --test qemu_backend_contract \
  qemu_backend_starts_and_stops_a_vm_with_uefi_firmware
```

The QEMU fork test-device integration can be run separately.

```sh
FOLE_QEMU_FORK_BINARY=/path/to/qemu-system-x86_64 \
  cargo test --locked --offline --test qemu_device_contract \
  real_qemu_fork_test_device_can_be_confirmed_unplugged
```

## License

Fole is licensed under BSD-3-Clause. See [LICENSE](LICENSE).

On Linux, run `cargo run --example linux_host_probe` to inspect the kernel and
sysfs observations used by the diagnostic capability probe. Its output is not
attestation and does not authorize confidential launch or device assignment.
