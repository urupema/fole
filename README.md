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
checks the QMP handshake, and starts headless guests. Normal stop first sends
ACPI powerdown, waits for the configured grace period, then escalates to QMP
quit. Immediate stop sends QMP `quit` without that grace period and kills an
owned child if it remains alive after one second. A detached QEMU process that
ignores QMP cannot be force-killed by this library. After a manager restart, the
backend can reattach to a live QEMU and send it stop requests, but it cannot
confirm that the process exited: a lost QMP session or a closed or missing
socket is reported as `LivenessUnknown`. The VM then stays `Stopping` with its
resources reserved, and the library has no way to resolve that state yet. See
[the architecture notes](docs/architecture.md) before relying on restarts. For
processes it started itself, the manager can reconcile
backend process exits, release reservations, and mark unexpected exits as
failed. QEMU launch configuration supports multiple block devices and network
interfaces, with TCG or KVM acceleration.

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
one-time stop action. Repeated demands do not extend the monotonic deadline,
and host use stays blocked until the provider confirms that the device is
quiesced. This state is in memory and the ledger trusts, but cannot verify, the
provider's confirmation. It does not checkpoint a guest, stop a VM, detach or
reset a device, clear GPU memory, or make an assignment safe. Consumers must
integrate those operations.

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
manager never assigns, releases, or confirms devices.

Call `HypervisorManager::enforce_host_demand` by a demand's deadline to stop the
ledger owner and any other active registered VM whose metadata names the device.
Before the deadline it does nothing. Call it again after an error to retry a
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
