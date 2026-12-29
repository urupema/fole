// SPDX-License-Identifier: BSD-3-Clause

use std::path::PathBuf;

use super::{
    build_arguments_for_attachments, validate_network_for_launch, validate_storage_for_launch,
    QemuConfigError, QemuLaunchConfig,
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
}

struct ManagedProcess {
    child: Option<std::process::Child>,
    qmp: std::os::unix::net::UnixStream,
}

/// Owns QEMU launch configurations and QMP sessions.
///
/// Dropping the backend detaches its control sessions. Running QEMU processes
/// continue and can be reattached through their sockets by another backend.
pub struct QemuBackend {
    runtime_directory: PathBuf,
    configurations: std::collections::BTreeMap<u64, QemuLaunchConfig>,
    processes: std::collections::BTreeMap<u64, ManagedProcess>,
    shutdown_timeout: std::time::Duration,
}

impl QemuBackend {
    /// Creates a QEMU backend using a private runtime directory for QMP sockets.
    pub fn new(runtime_directory: PathBuf) -> Self {
        Self {
            runtime_directory,
            configurations: std::collections::BTreeMap::new(),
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
            return match qmp_execute(&mut process.qmp, "query-version") {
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
        match qmp_connect(&socket) {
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
        let arguments =
            build_arguments_for_attachments(launch, resources, socket_text, storage, networks)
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
            if let Ok(qmp) = qmp_connect(&socket) {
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
        qmp_execute(
            &mut self.processes.get_mut(&vm_id).unwrap().qmp,
            "system_powerdown",
        )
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
        let _ = qmp_execute(&mut managed.qmp, "quit");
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
        let quit_result = qmp_execute(&mut self.processes.get_mut(&vm_id).unwrap().qmp, "quit");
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

#[cfg(unix)]
fn qmp_connect(path: &std::path::Path) -> Result<std::os::unix::net::UnixStream, QmpConnectError> {
    use std::{os::unix::net::UnixStream, time::Duration};

    let mut stream = UnixStream::connect(path).map_err(|error| {
        if matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
        ) {
            QmpConnectError::NotListening
        } else {
            QmpConnectError::Other(error.to_string())
        }
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|error| QmpConnectError::Other(error.to_string()))?;
    let greeting =
        qmp_read_line(&mut stream).map_err(|error| QmpConnectError::Other(error.to_string()))?;
    if !greeting.contains("\"QMP\"") {
        return Err(QmpConnectError::Other("invalid QMP greeting".into()));
    }
    qmp_execute(&mut stream, "qmp_capabilities")
        .map_err(|error| QmpConnectError::Other(error.to_string()))?;
    Ok(stream)
}

#[derive(Debug)]
enum QmpConnectError {
    NotListening,
    Other(String),
}

#[derive(Debug)]
enum QmpError {
    Io(std::io::ErrorKind, String),
    InvalidUtf8(String),
    Response(String),
}

impl QmpError {
    fn is_disconnect(&self) -> bool {
        matches!(
            self,
            Self::Io(
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::NotConnected,
                _
            )
        )
    }
}

impl std::fmt::Display for QmpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(_, message) | Self::InvalidUtf8(message) | Self::Response(message) => {
                formatter.write_str(message)
            }
        }
    }
}

#[cfg(unix)]
fn qmp_wait_for_return(stream: &mut std::os::unix::net::UnixStream) -> Result<(), QmpError> {
    loop {
        let response = qmp_read_line(stream)?;
        if response.contains("\"error\"") {
            return Err(QmpError::Response(response));
        }
        if response.contains("\"return\"") {
            return Ok(());
        }
    }
}

#[cfg(unix)]
fn qmp_execute(stream: &mut std::os::unix::net::UnixStream, command: &str) -> Result<(), QmpError> {
    use std::io::Write;

    let request = format!("{{\"execute\":\"{command}\"}}\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|error| QmpError::Io(error.kind(), error.to_string()))?;
    qmp_wait_for_return(stream)
}

fn process_exited(process: &mut ManagedProcess) -> Result<bool, QemuBackendError> {
    if let Some(child) = process.child.as_mut() {
        child
            .try_wait()
            .map(|status| status.is_some())
            .map_err(|error| QemuBackendError::Process(error.to_string()))
    } else {
        match qmp_execute(&mut process.qmp, "query-version") {
            Ok(()) => Ok(false),
            Err(error) if error.is_disconnect() => Ok(true),
            Err(error) => Err(QemuBackendError::Qmp(error.to_string())),
        }
    }
}

#[cfg(unix)]
fn qmp_read_line(stream: &mut std::os::unix::net::UnixStream) -> Result<String, QmpError> {
    use std::io::Read;

    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        stream
            .read_exact(&mut byte)
            .map_err(|error| QmpError::Io(error.kind(), error.to_string()))?;
        if byte[0] == b'\n' {
            return String::from_utf8(line)
                .map_err(|error| QmpError::InvalidUtf8(error.to_string()));
        }
        line.push(byte[0]);
    }
}

impl std::fmt::Display for QemuBackendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for QemuBackendError {}
