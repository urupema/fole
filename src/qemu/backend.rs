// SPDX-License-Identifier: BSD-3-Clause

use std::path::PathBuf;

use super::{
    build_arguments_for_devices,
    qmp::{QmpConnectError, QmpError, QmpSession},
    validate_devices_for_launch, validate_network_for_launch, validate_storage_for_launch,
    QemuConfigError, QemuLaunchConfig, QemuVhostUserDeviceConfig,
};
use crate::network::NetworkAttachment;
use crate::{
    capabilities::IsolationProfile, device::DeviceAssignment, storage::StorageAttachment, VmConfig,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QemuBackendError {
    /// A launch configuration already exists for this VM identity.
    DuplicateVm { vm_id: u64 },
    /// No launch configuration exists for this VM identity.
    UnknownVm { vm_id: u64 },
    /// A live QEMU process already owns this VM identity.
    AlreadyRunning { vm_id: u64 },
    /// A QMP socket path is occupied by an unexpected filesystem entry.
    RuntimePathExists(PathBuf),
    /// A runtime path is not a safe directory or socket location.
    InvalidRuntimePath(PathBuf),
    /// QEMU launch arguments failed validation.
    Config(QemuConfigError),
    /// QEMU could not be started.
    Spawn(String),
    /// QMP connection or command failed.
    Qmp(String),
    /// QEMU process lifecycle operation failed.
    Process(String),
    /// No live QEMU process was found for this VM identity.
    NotRunning { vm_id: u64 },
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
}

/// Owns QEMU launch configurations and QMP sessions.
///
/// Dropping the backend detaches its control sessions. Running QEMU processes
/// continue and can be reattached through their sockets by another backend.
pub struct QemuBackend {
    runtime_directory: PathBuf,
    configurations: std::collections::BTreeMap<u64, QemuLaunchConfig>,
    vhost_user_devices: std::collections::BTreeMap<u64, Vec<QemuVhostUserDeviceConfig>>,
    processes: std::collections::BTreeMap<u64, ManagedProcess>,
    shutdown_timeout: std::time::Duration,
}

impl QemuBackend {
    /// Creates a QEMU backend using a private runtime directory for QMP sockets.
    pub fn new(runtime_directory: PathBuf) -> Self {
        Self {
            runtime_directory,
            configurations: std::collections::BTreeMap::new(),
            vhost_user_devices: std::collections::BTreeMap::new(),
            processes: std::collections::BTreeMap::new(),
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
        if !self.is_running(vm_id)? {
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

    /// Checks process liveness and removes stale process and socket records.
    pub fn is_running(&mut self, vm_id: u64) -> Result<bool, QemuBackendError> {
        self.check_runtime_directory()?;
        if let Some(process) = self.processes.get_mut(&vm_id) {
            if let Some(child) = process.child.as_mut() {
                match child.try_wait() {
                    Ok(None) => return Ok(true),
                    Ok(Some(_)) => {
                        self.processes.remove(&vm_id);
                        let _ = std::fs::remove_file(self.socket_path(vm_id));
                        return Ok(false);
                    }
                    Err(error) => return Err(QemuBackendError::Process(error.to_string())),
                }
            }
            return match process.qmp.execute("query-version") {
                Ok(()) => Ok(true),
                Err(error) if error.is_disconnect() => {
                    self.processes.remove(&vm_id);
                    let _ = std::fs::remove_file(self.socket_path(vm_id));
                    Ok(false)
                }
                Err(error) => Err(QemuBackendError::Qmp(error.to_string())),
            };
        }

        let socket = self.socket_path(vm_id);
        if !is_socket_file(&socket)
            .map_err(|_| QemuBackendError::InvalidRuntimePath(socket.clone()))?
        {
            return Ok(false);
        }
        match QmpSession::connect(&socket) {
            Ok(qmp) => {
                self.processes
                    .insert(vm_id, ManagedProcess { child: None, qmp });
                Ok(true)
            }
            Err(QmpConnectError::NotListening) => {
                let _ = std::fs::remove_file(socket);
                Ok(false)
            }
            Err(QmpConnectError::Other(error)) => Err(QemuBackendError::Qmp(error)),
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

#[cfg(unix)]
fn is_socket_file(path: &std::path::Path) -> Result<bool, std::io::Error> {
    use std::os::unix::fs::FileTypeExt;

    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => Ok(true),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "QMP path is not a Unix socket",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

impl crate::manager::VmBackend for QemuBackend {
    fn validate_storage(&self, vm_id: u64, storage: &[StorageAttachment]) -> Result<(), String> {
        let launch = self
            .configurations
            .get(&vm_id)
            .ok_or_else(|| QemuBackendError::UnknownVm { vm_id }.to_string())?;
        validate_storage_for_launch(launch, storage).map_err(|error| error.to_string())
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
        if !configured.is_empty() {
            let launch = self
                .configurations
                .get(&vm_id)
                .ok_or_else(|| QemuBackendError::UnknownVm { vm_id }.to_string())?;
            return validate_devices_for_launch(launch, configured, devices)
                .map_err(|error| error.to_string());
        }
        if devices.is_empty() {
            return Ok(());
        }
        if !self.configurations.contains_key(&vm_id) {
            return Err(QemuBackendError::UnknownVm { vm_id }.to_string());
        }
        Err("QEMU device assignment is not configured by this backend".into())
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
        self.validate_devices(vm_id, devices)?;

        if self.is_running(vm_id).map_err(|error| error.to_string())? {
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
        let arguments = build_arguments_for_devices(
            launch,
            resources,
            socket_text,
            storage,
            networks,
            self.vhost_user_devices_for(vm_id),
            devices,
        )
        .map_err(|error| QemuBackendError::Config(error).to_string())?;
        let mut process = Command::new(&launch.executable)
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| QemuBackendError::Spawn(error.to_string()).to_string())?;

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = process
                .try_wait()
                .map_err(|error| QemuBackendError::Process(error.to_string()).to_string())?
            {
                let _ = std::fs::remove_file(&socket);
                return Err(QemuBackendError::Process(format!(
                    "QEMU exited before QMP became ready with {status}"
                ))
                .to_string());
            }
            if let Ok(qmp) = QmpSession::connect(&socket) {
                self.processes.insert(
                    vm_id,
                    ManagedProcess {
                        child: Some(process),
                        qmp,
                    },
                );
                return Ok(());
            }
            if Instant::now() >= deadline {
                let _ = process.kill();
                let _ = process.wait();
                let _ = std::fs::remove_file(&socket);
                return Err(QemuBackendError::Qmp("QMP did not become ready".into()).to_string());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Requests ACPI shutdown, then escalates to QMP quit after the configured grace period.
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
            if process_exited(managed).map_err(|error| error.to_string())? {
                self.processes.remove(&vm_id);
                let _ = std::fs::remove_file(&socket);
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
            if process_exited(managed).map_err(|error| error.to_string())? {
                self.processes.remove(&vm_id);
                let _ = std::fs::remove_file(socket);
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
                self.processes.remove(&vm_id);
                let _ = std::fs::remove_file(socket);
                return Ok(());
            }
            return Err(QemuBackendError::Qmp(error.to_string()).to_string());
        }

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let managed = self.processes.get_mut(&vm_id).unwrap();
            if process_exited(managed).map_err(|error| error.to_string())? {
                self.processes.remove(&vm_id);
                let _ = std::fs::remove_file(&socket);
                return Ok(());
            }
            if Instant::now() >= deadline {
                let managed = self.processes.get_mut(&vm_id).unwrap();
                if let Some(child) = managed.child.as_mut() {
                    let _ = child.kill();
                    child.wait().map_err(|error| {
                        QemuBackendError::Process(error.to_string()).to_string()
                    })?;
                    self.processes.remove(&vm_id);
                    let _ = std::fs::remove_file(&socket);
                    return Ok(());
                }
                return Err(QemuBackendError::Process(
                    "detached QEMU process did not exit after immediate QMP quit".into(),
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

fn process_exited(process: &mut ManagedProcess) -> Result<bool, QemuBackendError> {
    if let Some(child) = process.child.as_mut() {
        child
            .try_wait()
            .map(|status| status.is_some())
            .map_err(|error| QemuBackendError::Process(error.to_string()))
    } else {
        match process.qmp.execute("query-version") {
            Ok(()) => Ok(false),
            Err(error) if error.is_disconnect() => Ok(true),
            Err(error) => Err(QemuBackendError::Qmp(error.to_string())),
        }
    }
}

impl std::fmt::Display for QemuBackendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for QemuBackendError {}
