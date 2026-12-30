// SPDX-License-Identifier: BSD-3-Clause

use std::path::PathBuf;
use std::{
    collections::BTreeMap,
    os::unix::fs::{FileTypeExt, MetadataExt},
};

#[cfg(target_os = "linux")]
use super::plan_vfio_groups;
use super::{
    build_arguments_for_bindings_with_firmware, firmware_arguments,
    inherited_disk::{any_would_be_inherited, validate_inherited_disks},
    input_arguments,
    qmp::{QmpConnectError, QmpError, QmpSession},
    validate_devices_for_launch, validate_network_for_launch, validate_storage_for_launch,
    verify_inherited_disks, QemuBindings, QemuConfigError, QemuEvdevInputConfig,
    QemuFirmwareConfig, QemuInheritedDiskConfig, QemuLaunchConfig, QemuVfioGroupConfig,
    QemuVfioPlan, QemuVhostUserDeviceConfig,
};
#[cfg(target_os = "linux")]
use crate::capabilities::LinuxHostProbe;
#[cfg(all(test, target_os = "linux"))]
use crate::capabilities::LinuxHostSnapshot;
use crate::network::NetworkAttachment;
use crate::{
    capabilities::IsolationProfile, device::DeviceAssignment, storage::StorageAttachment, VmConfig,
};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum StorageIdentity {
    BlockDevice(u64),
    RegularFile { filesystem: u64, inode: u64 },
    UnresolvedPath(PathBuf),
}

fn metadata_storage_identity(metadata: std::fs::Metadata) -> Option<StorageIdentity> {
    let file_type = metadata.file_type();
    if file_type.is_block_device() {
        Some(StorageIdentity::BlockDevice(metadata.rdev()))
    } else if file_type.is_file() {
        Some(StorageIdentity::RegularFile {
            filesystem: metadata.dev(),
            inode: metadata.ino(),
        })
    } else {
        None
    }
}

fn path_storage_identity(path: &std::path::Path) -> StorageIdentity {
    std::fs::metadata(path).map_or_else(
        |_| StorageIdentity::UnresolvedPath(path.to_owned()),
        |metadata| {
            metadata_storage_identity(metadata)
                .unwrap_or_else(|| StorageIdentity::UnresolvedPath(path.to_owned()))
        },
    )
}

fn inherited_storage_identity(fd: std::os::fd::RawFd) -> Option<StorageIdentity> {
    std::fs::metadata(format!("/proc/self/fd/{fd}"))
        .ok()
        .and_then(metadata_storage_identity)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QemuBackendError {
    /// A launch configuration already exists for this VM identity.
    DuplicateVm { vm_id: u64 },
    /// No launch configuration exists for this VM identity.
    UnknownVm { vm_id: u64 },
    /// A live QEMU process already owns this VM identity.
    AlreadyRunning { vm_id: u64 },
    /// A physical PCI function is already configured for another VM.
    VfioFunctionAlreadyConfigured { bdf: String, owner_vm_id: u64 },
    /// A QMP socket path is occupied by an unexpected filesystem entry.
    RuntimePathExists(PathBuf),
    /// A runtime path is not a safe directory or socket location.
    InvalidRuntimePath(PathBuf),
    /// QEMU launch arguments failed validation.
    Config(QemuConfigError),
    /// Starting `vm_id` would also pass it an open disk descriptor of `owner_vm_id`.
    InheritedDiskExposed { vm_id: u64, owner_vm_id: u64 },
    /// QEMU could not be started.
    Spawn(String),
    /// QMP connection or command failed.
    Qmp(String),
    /// QEMU process lifecycle operation failed.
    Process(String),
    /// No live QEMU process was found for this VM identity.
    NotRunning { vm_id: u64 },
    /// Nothing shows whether this VM's process is alive or has exited.
    ///
    /// The backend holds no process handle for it and cannot reach its QMP
    /// socket. Treat the VM as possibly running: keep its resources reserved and
    /// do not start it again.
    LivenessUnknown { vm_id: u64 },
    /// The VM has no vhost-user device with this guest device identity.
    DeviceNotConfigured { vm_id: u64, guest_device_id: String },
    /// QEMU reported that the guest rejected the unplug request.
    DeviceUnplugRejected { vm_id: u64, guest_device_id: String },
    /// Removal was not confirmed in time. The guest may still complete it later.
    DeviceUnplugTimeout { vm_id: u64, guest_device_id: String },
}

struct ManagedProcess {
    child: Option<std::process::Child>,
    qmp: QmpSession,
    /// The socket file seen just before `qmp` connected. `None` is never removed.
    socket: Option<SocketIdentity>,
}

/// Identifies one Unix socket file, independently of its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SocketIdentity {
    device: u64,
    inode: u64,
    /// Filesystems can reuse an inode number as soon as a socket is unlinked.
    /// `None` when the filesystem does not record creation times.
    created: Option<std::time::SystemTime>,
}

/// What the backend can show about a VM process without guessing.
enum Observation {
    Running,
    /// This backend reaped the process as its own child.
    Exited,
    /// No process is on record and no socket exists. A VM that never started
    /// looks the same as a detached one whose socket was removed.
    NoRecord,
}

/// Owns QEMU launch configurations and QMP sessions.
///
/// No start launches QEMU while this process holds an open descriptor from 3 up that
/// is inheritable and not an inherited disk of that VM. Where descriptors cannot be
/// checked, which needs Linux with `/proc`, every start fails. See
/// [`QemuBackend::set_inherited_disks`].
///
/// Dropping the backend detaches its control sessions. Running QEMU processes
/// continue and can be reattached through their sockets by another backend.
///
/// Only a process this backend started can be confirmed as exited. A reattached
/// process can be observed alive and asked to quit, but its exit is reported as
/// [`QemuBackendError::LivenessUnknown`], so its stop is never confirmed.
pub struct QemuBackend {
    runtime_directory: PathBuf,
    configurations: std::collections::BTreeMap<u64, QemuLaunchConfig>,
    vhost_user_devices: std::collections::BTreeMap<u64, Vec<QemuVhostUserDeviceConfig>>,
    vfio_groups: std::collections::BTreeMap<u64, Vec<QemuVfioGroupConfig>>,
    #[cfg(all(test, target_os = "linux"))]
    vfio_test_snapshot: Option<LinuxHostSnapshot>,
    inherited_disks: std::collections::BTreeMap<u64, Vec<QemuInheritedDiskConfig>>,
    firmware: std::collections::BTreeMap<u64, QemuFirmwareConfig>,
    inputs: std::collections::BTreeMap<u64, Vec<QemuEvdevInputConfig>>,
    processes: std::collections::BTreeMap<u64, ManagedProcess>,
    /// VMs whose latest process was reaped by this backend.
    reaped: std::collections::BTreeSet<u64>,
    shutdown_timeout: std::time::Duration,
}

impl QemuBackend {
    /// Creates a QEMU backend using a private runtime directory for QMP sockets.
    pub fn new(runtime_directory: PathBuf) -> Self {
        Self {
            runtime_directory,
            configurations: std::collections::BTreeMap::new(),
            vhost_user_devices: std::collections::BTreeMap::new(),
            vfio_groups: std::collections::BTreeMap::new(),
            #[cfg(all(test, target_os = "linux"))]
            vfio_test_snapshot: None,
            inherited_disks: std::collections::BTreeMap::new(),
            firmware: std::collections::BTreeMap::new(),
            inputs: std::collections::BTreeMap::new(),
            processes: std::collections::BTreeMap::new(),
            reaped: std::collections::BTreeSet::new(),
            shutdown_timeout: std::time::Duration::from_secs(30),
        }
    }

    /// Sets the grace period between an ACPI powerdown request and QMP quit.
    pub fn with_shutdown_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }

    /// Associates a VM identity with its QEMU-specific launch configuration.
    pub fn configure_vm(
        &mut self,
        vm_id: u64,
        config: QemuLaunchConfig,
    ) -> Result<(), QemuBackendError> {
        if self.configurations.contains_key(&vm_id) {
            return Err(QemuBackendError::DuplicateVm { vm_id });
        }
        self.configurations.insert(vm_id, config);
        Ok(())
    }

    /// Associates a VM identity with a launch configuration and vhost-user PCI devices.
    ///
    /// Each device must match one persisted [`DeviceAssignment`] on both its
    /// inventory and guest identities, or validation and start fail. Devices
    /// require a Linux host and a `q35`, `pc-q35-*`, `virt`, or `virt-*`
    /// machine; other machines also fail validation and start. Their backend
    /// processes must already be listening when the VM starts.
    pub fn configure_vm_with_vhost_user_devices(
        &mut self,
        vm_id: u64,
        config: QemuLaunchConfig,
        devices: Vec<QemuVhostUserDeviceConfig>,
    ) -> Result<(), QemuBackendError> {
        self.configure_vm(vm_id, config)?;
        self.vhost_user_devices.insert(vm_id, devices);
        Ok(())
    }

    /// Associates a VM with host PCI functions to pass through as complete IOMMU groups.
    ///
    /// Every start re-reads the live Linux PCI and IOMMU inventory, checks that each
    /// configured group is complete and bound to `vfio-pci`, and matches each group
    /// to the persisted device assignment before constructing QEMU arguments. This
    /// does not bind or detach a driver, reserve the device from other host processes,
    /// or prove DMA isolation. The consumer must safely prepare the device before
    /// launch and restore it after confirmed guest shutdown.
    pub fn configure_vm_with_vfio_groups(
        &mut self,
        vm_id: u64,
        config: QemuLaunchConfig,
        groups: Vec<QemuVfioGroupConfig>,
    ) -> Result<(), QemuBackendError> {
        for group in &groups {
            for function in &group.functions {
                if let Some((&owner_vm_id, _)) =
                    self.vfio_groups.iter().find(|(owner_vm_id, assigned)| {
                        **owner_vm_id != vm_id
                            && assigned.iter().any(|group| {
                                group
                                    .functions
                                    .iter()
                                    .any(|assigned| assigned.bdf == function.bdf)
                            })
                    })
                {
                    return Err(QemuBackendError::VfioFunctionAlreadyConfigured {
                        bdf: function.bdf.clone(),
                        owner_vm_id,
                    });
                }
            }
        }
        self.configure_vm(vm_id, config)?;
        self.vfio_groups.insert(vm_id, groups);
        Ok(())
    }

    /// Sets the inherited disks of a configured VM, replacing any earlier list.
    ///
    /// Together with [`QemuLaunchConfig::disks`], the list must match the persisted
    /// storage attachments one-to-one. Descriptors need not be open yet, so that a
    /// restarted manager can recover a VM that is still running. A VM whose
    /// process this backend already tracks is refused.
    ///
    /// Each start runs [`verify_inherited_disks`] first. The descriptors must stay
    /// open until the start returns. QEMU then has its own copies, so the consumer
    /// may close them, but must supply open ones for the next start.
    ///
    /// A child process receives every inheritable descriptor of its parent. Fole
    /// cannot restrict that without changing the caller's descriptors, so a start
    /// fails with [`QemuBackendError::InheritedDiskExposed`] while a descriptor
    /// number listed for another VM is open and inheritable. Use one manager
    /// process per VM, or close one VM's descriptors before starting the next and
    /// do not reuse their numbers.
    ///
    /// Every start, including that of a VM without inherited disks, also fails with
    /// [`QemuConfigError::UnexpectedInheritedFd`] while any other descriptor from 3
    /// up is open and inheritable. The check and the spawn are separate steps, so no
    /// other thread may open an inheritable descriptor or change descriptor flags
    /// during a start. Fole does not control other processes that the consumer
    /// spawns.
    ///
    /// This check is local to this backend process. It does not prevent a different
    /// process from receiving the same open file description and starting another
    /// QEMU with it. The consumer must give a writable disk description to one VM
    /// only, and must not reuse it until that VM has exited. A block descriptor
    /// opened with `O_EXCL` can keep the kernel's exclusive claim alive across
    /// inheritance and refuse another `O_EXCL` open, but Fole cannot verify that
    /// flag and it does not prevent ordinary opens or reuse of the same descriptor.
    /// QEMU's image locks do not prevent two processes from sharing one inherited
    /// open file description. This is cooperative single-host ownership, not a
    /// defense against a privileged host.
    ///
    /// This is a data path only and gives no confidentiality.
    pub fn set_inherited_disks(
        &mut self,
        vm_id: u64,
        disks: Vec<QemuInheritedDiskConfig>,
    ) -> Result<(), QemuBackendError> {
        if !self.configurations.contains_key(&vm_id) {
            return Err(QemuBackendError::UnknownVm { vm_id });
        }
        if self.processes.contains_key(&vm_id) {
            return Err(QemuBackendError::AlreadyRunning { vm_id });
        }
        validate_inherited_disks(&disks).map_err(QemuBackendError::Config)?;
        self.inherited_disks.insert(vm_id, disks);
        Ok(())
    }

    /// Sets the UEFI firmware of a configured VM, replacing any earlier setting.
    ///
    /// `None` restores QEMU's default firmware, which is legacy BIOS on x86 PCs.
    /// The setting applies to every later start by this backend. It is not saved
    /// to disk, so set it again on a new backend. A VM whose process this backend
    /// already tracks is refused.
    ///
    /// Paths are checked as text only, as in
    /// [`build_arguments_for_bindings_with_firmware`]. Missing or unsuitable files
    /// make the start fail or the guest not boot. Fole does not detect two VMs
    /// configured with the same `vars` file.
    ///
    /// This is a boot option, not a security control. See [`QemuFirmwareConfig`].
    pub fn set_firmware(
        &mut self,
        vm_id: u64,
        firmware: Option<QemuFirmwareConfig>,
    ) -> Result<(), QemuBackendError> {
        if !self.configurations.contains_key(&vm_id) {
            return Err(QemuBackendError::UnknownVm { vm_id });
        }
        if self.processes.contains_key(&vm_id) {
            return Err(QemuBackendError::AlreadyRunning { vm_id });
        }
        if let Some(firmware) = firmware {
            // Building the arguments is what validates the paths.
            firmware_arguments(&firmware).map_err(QemuBackendError::Config)?;
            self.firmware.insert(vm_id, firmware);
        } else {
            self.firmware.remove(&vm_id);
        }
        Ok(())
    }

    /// Sets the evdev inputs of a configured VM, replacing any earlier list.
    ///
    /// An empty list clears the selection. The setting applies to every later start
    /// by this backend. It is not saved to disk, so set it again on a new backend.
    /// A reattached QEMU process keeps the inputs it was launched with. A VM whose
    /// process this backend already tracks is refused.
    ///
    /// IDs and paths are checked as text only, and a refused list leaves the earlier
    /// one in place. An ID that repeats another device of the VM is refused at start.
    /// The devices are not opened, and a successful start does not show that QEMU
    /// grabbed them. Fole does not detect one device listed twice or selected for
    /// two VMs.
    ///
    /// See [`QemuEvdevInputConfig`] for the effect on the host.
    pub fn set_inputs(
        &mut self,
        vm_id: u64,
        inputs: Vec<QemuEvdevInputConfig>,
    ) -> Result<(), QemuBackendError> {
        if !self.configurations.contains_key(&vm_id) {
            return Err(QemuBackendError::UnknownVm { vm_id });
        }
        if self.processes.contains_key(&vm_id) {
            return Err(QemuBackendError::AlreadyRunning { vm_id });
        }
        // Building the arguments is what validates the inputs.
        input_arguments(&inputs, &mut Default::default()).map_err(QemuBackendError::Config)?;
        self.inputs.insert(vm_id, inputs);
        Ok(())
    }

    fn inherited_disks_for(&self, vm_id: u64) -> &[QemuInheritedDiskConfig] {
        self.inherited_disks.get(&vm_id).map_or(&[], Vec::as_slice)
    }

    fn vfio_plan_for(&self, vm_id: u64) -> Result<Option<QemuVfioPlan>, String> {
        let groups = self.vfio_groups.get(&vm_id).map_or(&[][..], Vec::as_slice);
        if groups.is_empty() {
            return Ok(None);
        }
        #[cfg(target_os = "linux")]
        {
            #[cfg(test)]
            let snapshot = self
                .vfio_test_snapshot
                .clone()
                .unwrap_or_else(|| LinuxHostProbe::system().inspect());
            #[cfg(not(test))]
            let snapshot = LinuxHostProbe::system().inspect();
            plan_vfio_groups(groups, &snapshot)
                .map(Some)
                .map_err(|error| error.to_string())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("physical PCI assignment requires a Linux host".into())
        }
    }

    /// Checks that QEMU would receive this VM's disk descriptors and no other VM's.
    fn check_inherited_disks(&self, vm_id: u64) -> Result<(), QemuBackendError> {
        // First, because it names the VM that owns the descriptor. The check below
        // would report only the number.
        for (&owner_vm_id, disks) in &self.inherited_disks {
            if owner_vm_id != vm_id
                && any_would_be_inherited(disks).map_err(QemuBackendError::Config)?
            {
                return Err(QemuBackendError::InheritedDiskExposed { vm_id, owner_vm_id });
            }
        }
        verify_inherited_disks(self.inherited_disks_for(vm_id)).map_err(QemuBackendError::Config)
    }

    /// Requests hot-unplug of one configured vhost-user device and waits for removal.
    ///
    /// Success means that QEMU emitted `DEVICE_DELETED` for exactly this guest
    /// device ID on the current QMP session. Repeating a confirmed request
    /// succeeds without contacting QEMU again. The guest must cooperate, and a
    /// timed-out request stays pending, so the device may still be removed later.
    /// An event delivered while no session was attached cannot be recovered.
    ///
    /// QEMU decides which models can be unplugged. QEMU 11.1.4 refuses
    /// `vhost-user-gpu-pci`, which is returned as [`QemuBackendError::Qmp`]. Stop
    /// the VM to detach a device that cannot be unplugged.
    ///
    /// Success says only that QEMU removed the guest device. It does not mean that
    /// the guest checkpointed, that the vhost-user backend process stopped, that
    /// GPU memory was cleared or reset, or that the host can safely or privately
    /// reuse the GPU. It is not sufficient grounds for
    /// [`confirm_quiesced`](crate::device::DeviceAssignmentLedger::confirm_quiesced).
    /// Persisted assignments and launch configuration are unchanged, so the next
    /// start attaches the device again.
    ///
    /// This call blocks for up to `timeout`, plus a short liveness check.
    pub fn request_device_unplug(
        &mut self,
        vm_id: u64,
        guest_device_id: &str,
        timeout: std::time::Duration,
    ) -> Result<(), QemuBackendError> {
        if !self.configurations.contains_key(&vm_id) {
            return Err(QemuBackendError::UnknownVm { vm_id });
        }
        if !self
            .vhost_user_devices_for(vm_id)
            .iter()
            .any(|device| device.id == guest_device_id)
        {
            return Err(QemuBackendError::DeviceNotConfigured {
                vm_id,
                guest_device_id: guest_device_id.to_owned(),
            });
        }
        if !matches!(self.observe(vm_id)?, Observation::Running) {
            return Err(QemuBackendError::NotRunning { vm_id });
        }
        let process = self
            .processes
            .get_mut(&vm_id)
            .ok_or(QemuBackendError::NotRunning { vm_id })?;
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| QemuBackendError::Qmp("unplug timeout is out of range".into()))?;
        process
            .qmp
            .unplug(guest_device_id, deadline)
            .map_err(|error| match error {
                QmpError::Timeout => QemuBackendError::DeviceUnplugTimeout {
                    vm_id,
                    guest_device_id: guest_device_id.to_owned(),
                },
                QmpError::UnplugRejected => QemuBackendError::DeviceUnplugRejected {
                    vm_id,
                    guest_device_id: guest_device_id.to_owned(),
                },
                error => QemuBackendError::Qmp(error.to_string()),
            })
    }

    fn vhost_user_devices_for(&self, vm_id: u64) -> &[QemuVhostUserDeviceConfig] {
        self.vhost_user_devices
            .get(&vm_id)
            .map_or(&[], Vec::as_slice)
    }

    /// Reports whether the VM process is alive.
    ///
    /// `Ok(false)` means that this backend reaped the process as its own child.
    /// A reattached process that loses its QMP session is reconnected while its
    /// socket still answers.
    ///
    /// Returns [`QemuBackendError::LivenessUnknown`] when the backend has no
    /// process handle and the socket is closed or missing, because neither
    /// proves an exit. This includes a VM that this backend never started.
    /// Unconfirmed sockets are left in place.
    pub fn is_running(&mut self, vm_id: u64) -> Result<bool, QemuBackendError> {
        match self.observe(vm_id)? {
            Observation::Running => Ok(true),
            Observation::Exited => Ok(false),
            Observation::NoRecord => Err(QemuBackendError::LivenessUnknown { vm_id }),
        }
    }

    fn observe(&mut self, vm_id: u64) -> Result<Observation, QemuBackendError> {
        self.check_runtime_directory()?;
        let socket = self.socket_path(vm_id);
        if let Some(process) = self.processes.get_mut(&vm_id) {
            if process_exited(process, vm_id, &socket)? {
                self.forget_reaped(vm_id);
                return Ok(Observation::Exited);
            }
            return Ok(Observation::Running);
        }

        let identity = socket_identity(&socket)
            .map_err(|_| QemuBackendError::InvalidRuntimePath(socket.clone()))?;
        if identity.is_none() {
            return Ok(if self.reaped.contains(&vm_id) {
                Observation::Exited
            } else {
                Observation::NoRecord
            });
        }
        let qmp = QmpSession::connect(&socket).map_err(|error| match error {
            QmpConnectError::NotListening => QemuBackendError::LivenessUnknown { vm_id },
            QmpConnectError::Other(error) => QemuBackendError::Qmp(error),
        })?;
        self.reaped.remove(&vm_id);
        self.processes.insert(
            vm_id,
            ManagedProcess {
                child: None,
                qmp,
                socket: identity,
            },
        );
        Ok(Observation::Running)
    }

    /// Drops the record of a child that this backend has reaped, and its socket
    /// unless something else now occupies the path or still listens on it.
    fn forget_reaped(&mut self, vm_id: u64) {
        let socket = self
            .processes
            .remove(&vm_id)
            .and_then(|process| process.socket);
        self.record_reaped(vm_id, socket);
    }

    /// Records a confirmed exit and removes the socket path only while it still
    /// names `socket` and refuses connections. Another process can hold the same
    /// listener after the child exits, for example by inheriting it.
    ///
    /// The checks and the removal are separate system calls. Only a runtime
    /// directory private to one manager prevents a replacement between them.
    fn record_reaped(&mut self, vm_id: u64, socket: Option<SocketIdentity>) {
        self.reaped.insert(vm_id);
        let path = self.socket_path(vm_id);
        // Check identity first, so that a replacement is never probed.
        if socket.is_some()
            && socket_identity(&path).ok().flatten() == socket
            && refuses_connections(&path)
        {
            let _ = std::fs::remove_file(path);
        }
    }

    fn socket_path(&self, vm_id: u64) -> PathBuf {
        self.runtime_directory
            .join(format!("vm-{vm_id}"))
            .join("qmp.sock")
    }

    fn prepare_socket_directory(&self, vm_id: u64) -> Result<PathBuf, QemuBackendError> {
        self.check_runtime_directory()?;
        if !self.runtime_directory.exists() {
            std::fs::create_dir_all(&self.runtime_directory).map_err(|_| {
                QemuBackendError::InvalidRuntimePath(self.runtime_directory.clone())
            })?;
            self.check_runtime_directory()?;
        }
        let directory = self.runtime_directory.join(format!("vm-{vm_id}"));
        if directory.exists() {
            let metadata = std::fs::symlink_metadata(&directory)
                .map_err(|_| QemuBackendError::InvalidRuntimePath(directory.clone()))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(QemuBackendError::InvalidRuntimePath(directory));
            }
        } else {
            std::fs::create_dir_all(&directory)
                .map_err(|_| QemuBackendError::InvalidRuntimePath(directory.clone()))?;
        }
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| QemuBackendError::InvalidRuntimePath(directory.clone()))?;
        let socket = directory.join("qmp.sock");
        match std::fs::symlink_metadata(&socket) {
            Ok(_) => return Err(QemuBackendError::RuntimePathExists(socket)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(QemuBackendError::InvalidRuntimePath(socket)),
        }
        Ok(socket)
    }

    fn check_runtime_directory(&self) -> Result<(), QemuBackendError> {
        match std::fs::symlink_metadata(&self.runtime_directory) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => Err(
                QemuBackendError::InvalidRuntimePath(self.runtime_directory.clone()),
            ),
            Ok(_) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(QemuBackendError::InvalidRuntimePath(
                self.runtime_directory.clone(),
            )),
        }
    }
}

/// Identifies the socket at `path` without following symlinks. Returns `None` if
/// the path is absent, and an error if it is not a socket.
fn socket_identity(path: &std::path::Path) -> Result<Option<SocketIdentity>, std::io::Error> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => Ok(Some(SocketIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
            created: metadata.created().ok(),
        })),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "QMP path is not a Unix socket",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Identifies the socket at `path` only if nothing is listening on it.
fn refusing_socket_identity(path: &std::path::Path) -> Option<SocketIdentity> {
    let identity = socket_identity(path).ok().flatten()?;
    refuses_connections(path).then_some(identity)
}

/// Any other failure is inconclusive and counts as a possible listener.
fn refuses_connections(path: &std::path::Path) -> bool {
    matches!(
        std::os::unix::net::UnixStream::connect(path),
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused
    )
}

impl crate::manager::VmBackend for QemuBackend {
    fn validate_storage(&self, vm_id: u64, storage: &[StorageAttachment]) -> Result<(), String> {
        let launch = self
            .configurations
            .get(&vm_id)
            .ok_or_else(|| QemuBackendError::UnknownVm { vm_id }.to_string())?;
        validate_storage_for_launch(launch, self.inherited_disks_for(vm_id), storage)
            .map_err(|error| error.to_string())
    }

    fn validate_storage_configuration(
        &self,
        assignments: &[(u64, Vec<StorageAttachment>)],
    ) -> Result<(), String> {
        for (vm_id, storage) in assignments {
            if !storage.is_empty() {
                self.validate_storage(*vm_id, storage)?;
            }
        }

        let mut owners = BTreeMap::new();
        for (vm_id, storage) in assignments
            .iter()
            .filter(|(_, storage)| !storage.is_empty())
        {
            let launch = self
                .configurations
                .get(vm_id)
                .ok_or_else(|| QemuBackendError::UnknownVm { vm_id: *vm_id }.to_string())?;
            for attachment in storage {
                if let Some(disk) = launch
                    .disks
                    .iter()
                    .find(|disk| disk.id == attachment.device_id)
                {
                    let identity = path_storage_identity(&disk.image);
                    if let Some(previous_vm) = owners.insert(identity, *vm_id) {
                        if previous_vm != *vm_id {
                            return Err(format!(
                                "storage configured for VM {vm_id} aliases storage assigned to VM {previous_vm}"
                            ));
                        }
                    }
                }
                if let Some(disk) = self
                    .inherited_disks_for(*vm_id)
                    .iter()
                    .find(|disk| disk.device_id == attachment.device_id)
                {
                    if let Some(identity) = inherited_storage_identity(disk.fd) {
                        if let Some(previous_vm) = owners.insert(identity, *vm_id) {
                            if previous_vm != *vm_id {
                                return Err(format!(
                                    "storage configured for VM {vm_id} aliases storage assigned to VM {previous_vm}"
                                ));
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_network(&self, vm_id: u64, networks: &[NetworkAttachment]) -> Result<(), String> {
        let launch = self
            .configurations
            .get(&vm_id)
            .ok_or_else(|| QemuBackendError::UnknownVm { vm_id }.to_string())?;
        validate_network_for_launch(launch, networks).map_err(|error| error.to_string())
    }

    fn validate_devices(&self, vm_id: u64, devices: &[DeviceAssignment]) -> Result<(), String> {
        let configured = self.vhost_user_devices_for(vm_id);
        let groups = self.vfio_groups.get(&vm_id).map_or(&[][..], Vec::as_slice);
        let plan = self.vfio_plan_for(vm_id)?;
        let planned_groups = plan.as_ref().map_or(&[][..], |plan| &plan.groups);
        if !configured.is_empty() || !groups.is_empty() {
            let launch = self
                .configurations
                .get(&vm_id)
                .ok_or_else(|| QemuBackendError::UnknownVm { vm_id }.to_string())?;
            validate_devices_for_launch(launch, configured, planned_groups, devices)
                .map_err(|error| error.to_string())?;
            return Ok(());
        }
        if devices.is_empty() {
            return Ok(());
        }
        if !self.configurations.contains_key(&vm_id) {
            return Err(QemuBackendError::UnknownVm { vm_id }.to_string());
        }
        Err("QEMU device assignment is not configured by this backend".into())
    }

    fn validate_device_configuration(
        &self,
        vm_id: u64,
        devices: &[DeviceAssignment],
    ) -> Result<(), String> {
        let configured = self.vhost_user_devices_for(vm_id);
        let groups = self.vfio_groups.get(&vm_id).map_or(&[][..], Vec::as_slice);
        if configured.is_empty() && groups.is_empty() {
            return if devices.is_empty() {
                Ok(())
            } else {
                Err("QEMU device assignment is not configured by this backend".into())
            };
        }
        let launch = self
            .configurations
            .get(&vm_id)
            .ok_or_else(|| QemuBackendError::UnknownVm { vm_id }.to_string())?;
        validate_devices_for_launch(launch, configured, groups, devices)
            .map_err(|error| error.to_string())
    }

    fn start(
        &mut self,
        vm_id: u64,
        resources: VmConfig,
        profile: IsolationProfile,
        storage: &[StorageAttachment],
        networks: &[NetworkAttachment],
        devices: &[DeviceAssignment],
    ) -> Result<(), String> {
        use std::{
            process::{Command, Stdio},
            time::{Duration, Instant},
        };

        self.validate_profile(profile)?;
        self.validate_storage(vm_id, storage)?;
        self.validate_network(vm_id, networks)?;
        self.validate_device_configuration(vm_id, devices)?;

        if matches!(
            self.observe(vm_id).map_err(|error| error.to_string())?,
            Observation::Running
        ) {
            return Err(QemuBackendError::AlreadyRunning { vm_id }.to_string());
        }
        let launch = self
            .configurations
            .get(&vm_id)
            .ok_or_else(|| QemuBackendError::UnknownVm { vm_id }.to_string())?;
        let socket = self
            .prepare_socket_directory(vm_id)
            .map_err(|error| error.to_string())?;
        let socket_text = socket
            .to_str()
            .ok_or_else(|| QemuBackendError::InvalidRuntimePath(socket.clone()).to_string())?;
        // Check the live host immediately before constructing the QEMU command.
        // The host may still change before QEMU opens the physical functions.
        let vfio_plan = self.vfio_plan_for(vm_id)?;
        let groups = vfio_plan.as_ref().map_or(&[][..], |plan| &plan.groups);
        validate_devices_for_launch(launch, self.vhost_user_devices_for(vm_id), groups, devices)
            .map_err(|error| error.to_string())?;
        let arguments = build_arguments_for_bindings_with_firmware(
            launch,
            resources,
            socket_text,
            &QemuBindings {
                storage,
                networks,
                vhost_user_devices: self.vhost_user_devices_for(vm_id),
                devices,
                inherited_disks: self.inherited_disks_for(vm_id),
                vfio: vfio_plan.as_ref(),
                inputs: self.inputs.get(&vm_id).map_or(&[], Vec::as_slice),
            },
            self.firmware.get(&vm_id),
        )
        .map_err(|error| QemuBackendError::Config(error).to_string())?;
        // Checked last, so that little can change before the descriptors are used.
        self.check_inherited_disks(vm_id)
            .map_err(|error| error.to_string())?;
        let mut process = Command::new(&launch.executable)
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| QemuBackendError::Spawn(error.to_string()).to_string())?;

        let deadline = Instant::now() + Duration::from_secs(5);
        // The path was free before the launch, so the first socket seen there
        // while the child is alive is taken as the child's.
        let mut created = None;
        loop {
            let observed = socket_identity(&socket).ok().flatten();
            if let Some(status) = process
                .try_wait()
                .map_err(|error| QemuBackendError::Process(error.to_string()).to_string())?
            {
                // The child can bind its socket and exit between two polls. Its
                // leftover refuses connections; a live replacement does not.
                let socket = created.or_else(|| refusing_socket_identity(&socket));
                self.record_reaped(vm_id, socket);
                return Err(QemuBackendError::Process(format!(
                    "QEMU exited before QMP became ready with {status}"
                ))
                .to_string());
            }
            created = created.or(observed);
            if created.is_some() {
                if let Ok(qmp) = QmpSession::connect(&socket) {
                    self.processes.insert(
                        vm_id,
                        ManagedProcess {
                            child: Some(process),
                            qmp,
                            socket: created,
                        },
                    );
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                let _ = process.kill();
                process
                    .wait()
                    .map_err(|error| QemuBackendError::Process(error.to_string()).to_string())?;
                self.record_reaped(vm_id, created);
                return Err(QemuBackendError::Qmp("QMP did not become ready".into()).to_string());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Requests ACPI shutdown, then escalates to QMP quit after the configured grace period.
    ///
    /// Only an owned process can be confirmed as stopped. A reattached process
    /// receives the same requests, but this always returns an error for it.
    fn stop(&mut self, vm_id: u64) -> Result<(), String> {
        use std::time::{Duration, Instant};

        let socket = self.socket_path(vm_id);
        if !self.is_running(vm_id).map_err(|error| error.to_string())? {
            return Ok(());
        }
        self.processes
            .get_mut(&vm_id)
            .unwrap()
            .qmp
            .execute("system_powerdown")
            .map_err(|error| QemuBackendError::Qmp(error.to_string()).to_string())?;
        let deadline = Instant::now() + self.shutdown_timeout;
        loop {
            let managed = self
                .processes
                .get_mut(&vm_id)
                .expect("process remains registered during stop");
            if process_exited(managed, vm_id, &socket).map_err(|error| error.to_string())? {
                self.forget_reaped(vm_id);
                return Ok(());
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        let managed = self.processes.get_mut(&vm_id).unwrap();
        let _ = managed.qmp.execute("quit");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let managed = self
                .processes
                .get_mut(&vm_id)
                .expect("process remains registered during stop");
            if process_exited(managed, vm_id, &socket).map_err(|error| error.to_string())? {
                self.forget_reaped(vm_id);
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(QemuBackendError::Process(
                    "QEMU did not exit after the QMP quit escalation".into(),
                )
                .to_string());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Sends QMP `quit` immediately, then kills an owned process if it does not exit.
    ///
    /// A reattached process receives `quit`, but this always returns an error for
    /// it because its exit cannot be confirmed.
    fn stop_immediately(&mut self, vm_id: u64) -> Result<(), String> {
        use std::time::{Duration, Instant};

        let socket = self.socket_path(vm_id);
        if !self.is_running(vm_id).map_err(|error| error.to_string())? {
            return Ok(());
        }
        let quit_result = self.processes.get_mut(&vm_id).unwrap().qmp.execute("quit");
        if let Err(error) = quit_result {
            let process = self.processes.get_mut(&vm_id).unwrap();
            if let Some(child) = process.child.as_mut() {
                let _ = child.kill();
                child.wait().map_err(|wait_error| {
                    QemuBackendError::Process(wait_error.to_string()).to_string()
                })?;
                self.forget_reaped(vm_id);
                return Ok(());
            }
            return Err(QemuBackendError::Qmp(error.to_string()).to_string());
        }

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let managed = self.processes.get_mut(&vm_id).unwrap();
            if process_exited(managed, vm_id, &socket).map_err(|error| error.to_string())? {
                self.forget_reaped(vm_id);
                return Ok(());
            }
            if Instant::now() >= deadline {
                let managed = self.processes.get_mut(&vm_id).unwrap();
                if let Some(child) = managed.child.as_mut() {
                    let _ = child.kill();
                    child.wait().map_err(|error| {
                        QemuBackendError::Process(error.to_string()).to_string()
                    })?;
                    self.forget_reaped(vm_id);
                    return Ok(());
                }
                return Err(QemuBackendError::Process(
                    "detached QEMU process still answers QMP after immediate quit".into(),
                )
                .to_string());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn check_running(&mut self, vm_id: u64) -> Result<bool, String> {
        self.is_running(vm_id).map_err(|error| error.to_string())
    }
}

/// Returns `true` only for an owned child that was reaped. A detached process is
/// either reachable or an error, never exited.
fn process_exited(
    process: &mut ManagedProcess,
    vm_id: u64,
    socket: &std::path::Path,
) -> Result<bool, QemuBackendError> {
    if let Some(child) = process.child.as_mut() {
        return child
            .try_wait()
            .map(|status| status.is_some())
            .map_err(|error| QemuBackendError::Process(error.to_string()));
    }
    match process.qmp.execute("query-version") {
        Ok(()) => {}
        // Any reconnect failure is inconclusive: an exiting process can refuse
        // the connection or reset it, and so can a live one.
        Err(error) if error.is_disconnect() => {
            let identity = socket_identity(socket).ok().flatten();
            process.qmp = QmpSession::connect(socket)
                .map_err(|_| QemuBackendError::LivenessUnknown { vm_id })?;
            process.socket = identity;
        }
        Err(error) => return Err(QemuBackendError::Qmp(error.to_string())),
    }
    Ok(false)
}

impl std::fmt::Display for QemuBackendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for QemuBackendError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        capabilities::{IommuGroupInfo, KernelFeatureState, PciDeviceInfo, ProbeStatus},
        manager::VmBackend,
        qemu::{DiskFormat, QemuAccelerator, QemuDiskConfig},
        storage::{StorageAccess, StorageRole},
    };
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::{UnixListener, UnixStream},
        path::Path,
        process::Command,
        time::Duration,
    };

    const VM: u64 = 1;

    #[cfg(target_os = "linux")]
    fn vfio_snapshot(pci_inventory: ProbeStatus) -> LinuxHostSnapshot {
        LinuxHostSnapshot {
            kvm_device: ProbeStatus::Present,
            sev: KernelFeatureState::NotReported,
            sev_snp: KernelFeatureState::NotReported,
            tdx: KernelFeatureState::NotReported,
            tpm_inventory: ProbeStatus::Unavailable,
            tpms: Vec::new(),
            iommu_inventory: ProbeStatus::Present,
            iommu_groups: vec![IommuGroupInfo {
                id: "7".into(),
                devices: vec!["0000:03:00.0".into()],
            }],
            pci_inventory,
            pci_devices: if pci_inventory == ProbeStatus::Present {
                vec![PciDeviceInfo {
                    bdf: "0000:03:00.0".into(),
                    vendor_id: 0x10de,
                    device_id: 0x2684,
                    class: 0x03_0000,
                    driver: Some("vfio-pci".into()),
                    iommu_group: Some("7".into()),
                }]
            } else {
                Vec::new()
            },
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vfio_validation_rechecks_live_inventory_but_recovery_uses_only_configuration() {
        let runtime = std::env::temp_dir().join(format!("fole-vfio-plan-{}", std::process::id()));
        let mut backend = QemuBackend::new(runtime);
        backend
            .configure_vm_with_vfio_groups(
                VM,
                QemuLaunchConfig {
                    executable: PathBuf::from("qemu-system-x86_64"),
                    machine: "q35".into(),
                    cpu: "host".into(),
                    accelerator: QemuAccelerator::Kvm,
                    disks: Vec::new(),
                    networks: Vec::new(),
                },
                vec![QemuVfioGroupConfig {
                    device_id: "host-gpu".into(),
                    id: "gpu0".into(),
                    functions: vec![super::super::QemuVfioFunctionConfig {
                        bdf: "0000:03:00.0".into(),
                        vendor_id: 0x10de,
                        device_id: 0x2684,
                    }],
                }],
            )
            .unwrap();
        let devices = [DeviceAssignment {
            device_id: "host-gpu".into(),
            guest_device_id: "gpu0".into(),
        }];

        backend.vfio_test_snapshot = Some(vfio_snapshot(ProbeStatus::Present));
        assert_eq!(backend.validate_devices(VM, &devices), Ok(()));

        backend.vfio_test_snapshot = Some(vfio_snapshot(ProbeStatus::Unreadable));
        assert_eq!(backend.validate_device_configuration(VM, &devices), Ok(()));
        assert!(backend.validate_devices(VM, &devices).is_err());
    }

    fn shell(script: &str, argument: &str) {
        let status = Command::new("sh")
            .args(["-c", script, "sh", argument])
            .status()
            .unwrap();
        assert!(status.success(), "{script}");
    }

    /// Starts a VM whose child only sleeps. `serve` receives the listener bound
    /// at the VM's QMP path while that child is alive, the path, and the child PID.
    fn start_with_peer(
        name: &str,
        serve: impl FnOnce(UnixListener, &Path, &str) + Send + 'static,
    ) -> (QemuBackend, PathBuf, Result<(), String>) {
        let runtime = std::env::temp_dir().join(format!("fole-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&runtime).unwrap();
        let executable = runtime.join("fake-qemu");
        // Written by another process, so no parallel test can inherit a writable
        // descriptor and make the launch fail with ETXTBSY.
        shell(
            r#"printf '%s\n' '#!/bin/sh' 'echo $$ > "$0.tmp"' 'mv "$0.tmp" "$0.pid"' 'exec sleep 30' > "$1" && chmod +x "$1""#,
            executable.to_str().unwrap(),
        );
        let mut backend = QemuBackend::new(runtime.clone());
        backend
            .configure_vm(
                VM,
                QemuLaunchConfig {
                    executable,
                    machine: "q35".into(),
                    cpu: "max".into(),
                    accelerator: QemuAccelerator::Tcg,
                    disks: vec![QemuDiskConfig {
                        id: "disk0".into(),
                        image: PathBuf::from("/tmp/guest.raw"),
                        format: DiskFormat::Raw,
                        read_only: false,
                    }],
                    networks: vec![],
                },
            )
            .unwrap();
        let socket = backend.socket_path(VM);
        let pid_file = runtime.join("fake-qemu.pid");
        let peer = std::thread::spawn(move || {
            while !pid_file.exists() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let pid = std::fs::read_to_string(pid_file).unwrap();
            serve(UnixListener::bind(&socket).unwrap(), &socket, pid.trim());
        });
        let started = backend.start(
            VM,
            VmConfig {
                vcpus: 1,
                memory_mib: 64,
            },
            IsolationProfile::Standard,
            &[StorageAttachment {
                volume_id: 1,
                device_id: "disk0".into(),
                role: StorageRole::Boot,
                access: StorageAccess::ReadWrite,
            }],
            &[],
            &[],
        );
        peer.join().unwrap();
        (backend, runtime, started)
    }

    /// Starts a VM over a working QMP session, then kills and reaps its child
    /// without letting the backend clean up. Nothing listens on its socket.
    fn reaped_vm(name: &str) -> (QemuBackend, PathBuf, PathBuf) {
        let vm = reaped_vm_with_listener(name, drop);
        wait_until_refusing(&vm.2);
        vm
    }

    /// Like `reaped_vm`, but hands over the listener behind the VM's socket.
    fn reaped_vm_with_listener(
        name: &str,
        hand_over: impl FnOnce(UnixListener) + Send + 'static,
    ) -> (QemuBackend, PathBuf, PathBuf) {
        let (mut backend, runtime, started) = start_with_peer(name, |listener, _, _| {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"{\"QMP\": {}}\r\n").unwrap();
            let mut request = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut request)
                .unwrap();
            let id = request
                .rsplit_once("\"id\":\"")
                .and_then(|(_, rest)| rest.split('"').next())
                .unwrap();
            write!(stream, "{{\"return\": {{}}, \"id\": \"{id}\"}}\r\n").unwrap();
            hand_over(listener);
        });
        started.unwrap();
        let child = backend.processes.get_mut(&VM).unwrap().child.as_mut();
        let child = child.expect("the backend owns the child");
        child.kill().unwrap();
        child.wait().unwrap();
        let socket = backend.socket_path(VM);
        assert!(socket.exists(), "a killed process leaves its socket");
        (backend, runtime, socket)
    }

    /// A child forked by a parallel test can hold a dropped listener until it execs.
    fn wait_until_refusing(socket: &Path) {
        while UnixStream::connect(socket).is_ok() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn replace_socket(socket: &Path) -> UnixListener {
        std::fs::remove_file(socket).unwrap();
        UnixListener::bind(socket).unwrap()
    }

    fn assert_reachable(socket: &Path, listener: &UnixListener) {
        assert!(socket.exists(), "the replacement path was deleted");
        let mut client = UnixStream::connect(socket).unwrap();
        client.write_all(b"ping\n").unwrap();
        let mut received = String::new();
        BufReader::new(listener.accept().unwrap().0)
            .read_line(&mut received)
            .unwrap();
        assert_eq!(received, "ping\n");
    }

    #[test]
    fn forget_reaped_keeps_a_replacement_socket() {
        let (mut backend, runtime, socket) = reaped_vm("forget-replaced");
        let replacement = replace_socket(&socket);

        backend.forget_reaped(VM);

        assert_reachable(&socket, &replacement);
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn forget_reaped_keeps_its_own_socket_while_another_process_listens() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let (mut backend, runtime, socket) =
            reaped_vm_with_listener("forget-inherited", move |listener| {
                // The holder inherits the listener as stdin; this process keeps no copy.
                let holder = Command::new("sleep")
                    .arg("30")
                    .stdin(std::os::fd::OwnedFd::from(listener))
                    .spawn();
                sender.send(holder.unwrap()).unwrap();
            });
        let mut holder = receiver.recv().unwrap();
        let recorded = backend.processes[&VM].socket;
        assert!(recorded.is_some());

        backend.forget_reaped(VM);

        let identity = socket_identity(&socket).unwrap();
        let connected = UnixStream::connect(&socket);
        holder.kill().unwrap();
        holder.wait().unwrap();
        assert_eq!(identity, recorded, "the live listener's path was deleted");
        connected.expect("the inherited listener must stay reachable");
        // Only the holder kept the socket alive.
        wait_until_refusing(&socket);
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn exit_check_after_reaping_keeps_a_replacement_socket() {
        let (mut backend, runtime, socket) = reaped_vm("exit-check-replaced");
        let replacement = replace_socket(&socket);

        assert_eq!(backend.is_running(VM), Ok(false), "the child was reaped");

        assert_reachable(&socket, &replacement);
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn failed_start_keeps_a_replacement_socket() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let (_, runtime, started) =
            start_with_peer("start-replaced", move |listener, path, pid| {
                // The backend is waiting for a greeting, so it has seen this socket.
                let (stream, _) = listener.accept().unwrap();
                shell(r#"kill -9 "$1""#, pid);
                sender.send(replace_socket(path)).unwrap();
                drop(stream);
            });

        assert!(started.unwrap_err().contains("exited before QMP"));
        let socket = runtime.join(format!("vm-{VM}")).join("qmp.sock");
        assert_reachable(&socket, &receiver.recv().unwrap());
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn forget_reaped_keeps_a_non_socket_replacement() {
        let (mut backend, runtime, socket) = reaped_vm("forget-file");
        std::fs::remove_file(&socket).unwrap();
        std::fs::write(&socket, b"keep").unwrap();

        backend.forget_reaped(VM);

        assert_eq!(std::fs::read(&socket).unwrap(), b"keep");
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn forget_reaped_keeps_a_replacement_that_reuses_the_inode_number() {
        let (mut backend, runtime, socket) = reaped_vm("forget-inode-reuse");
        // Inode reuse cannot be forced portably, so age the recorded identity.
        let process = backend.processes.get_mut(&VM).unwrap();
        process.socket.as_mut().unwrap().created = Some(std::time::UNIX_EPOCH);

        backend.forget_reaped(VM);

        assert!(socket.exists(), "a newer socket is not the recorded one");
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn only_a_refusing_socket_is_treated_as_left_by_an_unobserved_child() {
        let runtime = std::env::temp_dir().join(format!("fole-refusing-{}", std::process::id()));
        std::fs::create_dir_all(&runtime).unwrap();
        let socket = runtime.join("qmp.sock");
        assert_eq!(refusing_socket_identity(&socket), None, "missing");

        let listener = UnixListener::bind(&socket).unwrap();
        assert_eq!(refusing_socket_identity(&socket), None, "live");

        drop(listener);
        wait_until_refusing(&socket);
        let identity = socket_identity(&socket).unwrap();
        assert!(identity.is_some());
        assert_eq!(refusing_socket_identity(&socket), identity, "refusing");
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn forget_reaped_removes_its_own_socket() {
        let (mut backend, runtime, socket) = reaped_vm("forget-own");

        backend.forget_reaped(VM);

        assert!(!socket.exists(), "a confirmed exit removes its own socket");
        std::fs::remove_dir_all(runtime).unwrap();
    }
}
