// SPDX-License-Identifier: BSD-3-Clause

use std::{ffi::OsString, path::PathBuf};

use crate::{
    network::{validate_network_attachments, NetworkAttachment, NetworkAttachmentError},
    storage::{
        validate_storage_attachments, StorageAccess, StorageAttachment, StorageAttachmentError,
        StorageRole,
    },
    validate_vm, VmConfig, VmConfigError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskFormat {
    /// Raw sector image.
    Raw,
    /// Copy-on-write QEMU disk image.
    Qcow2,
}

/// Execution engine selected for a QEMU process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QemuAccelerator {
    /// QEMU's portable software translator.
    Tcg,
    /// Linux Kernel-based Virtual Machine acceleration.
    Kvm,
}

/// A disk image attached to the guest as a virtio block device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuDiskConfig {
    /// Stable device identifier unique across disks and network interfaces.
    pub id: String,
    /// Existing image file path.
    pub image: PathBuf,
    /// On-disk image format.
    pub format: DiskFormat,
    /// Whether the guest must receive read-only access.
    pub read_only: bool,
}

/// Host-side network transport used by one QEMU network device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QemuNetworkBackend {
    /// QEMU-managed user networking with its default NAT and DHCP behavior.
    User,
    /// Connects to an existing host tap interface. The consumer owns its setup.
    Tap { interface: String, vhost: bool },
}

/// A guest network interface and its host-side transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuNetworkConfig {
    /// Consumer-owned identity of the network represented by this backend.
    pub network_id: u64,
    /// Stable device identifier unique across disks and network interfaces.
    pub id: String,
    /// QEMU network device model, such as `virtio-net-pci`.
    pub model: String,
    /// User or pre-existing tap backend for the interface.
    pub backend: QemuNetworkBackend,
}

/// Immutable inputs used to construct one QEMU process command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuLaunchConfig {
    /// Path to the QEMU system emulator executable.
    pub executable: PathBuf,
    /// QEMU machine type, such as `q35`.
    pub machine: String,
    /// QEMU CPU model.
    pub cpu: String,
    /// Hardware or software execution engine.
    pub accelerator: QemuAccelerator,
    /// Block devices to attach to the guest.
    pub disks: Vec<QemuDiskConfig>,
    /// Network interfaces to attach to the guest.
    pub networks: Vec<QemuNetworkConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QemuConfigError {
    /// Disk path cannot be represented as UTF-8 for QEMU blockdev options.
    NonUtf8DiskPath,
    /// Disk path is empty or contains control characters.
    InvalidDiskPath,
    /// Machine type contains unsupported characters.
    InvalidMachine,
    /// CPU model contains unsupported characters.
    InvalidCpu,
    /// QMP socket path is empty or contains option delimiters/control characters.
    InvalidQmpPath,
    /// Device identifier is empty or contains unsupported characters.
    InvalidDeviceId(String),
    /// Device identifier appears on more than one configured device.
    DuplicateDeviceId(String),
    /// Network model contains unsupported characters.
    InvalidNetworkModel(String),
    /// Tap interface name is invalid or exceeds the Linux interface-name limit.
    InvalidTapInterface,
    /// VM resource request failed validation.
    InvalidResources(VmConfigError),
    /// Storage attachment identities or roles failed validation.
    InvalidStorageAttachments(StorageAttachmentError),
    /// Launch disks and persisted storage attachments do not match.
    StorageDeviceMismatch,
    /// Guest access mode differs from the configured QEMU block device.
    StorageAccessMismatch(String),
    /// Network attachment identities failed validation.
    InvalidNetworkAttachments(NetworkAttachmentError),
    /// Launch interfaces and persisted network attachments do not match.
    NetworkDeviceMismatch,
}

impl std::fmt::Display for QemuConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for QemuConfigError {}

pub fn build_arguments(
    launch: &QemuLaunchConfig,
    resources: VmConfig,
    qmp_path: &str,
) -> Result<Vec<OsString>, QemuConfigError> {
    build_arguments_inner(launch, resources, qmp_path, None, None)
}

/// Builds QEMU arguments and applies persisted storage roles and access policy.
pub fn build_arguments_for_storage(
    launch: &QemuLaunchConfig,
    resources: VmConfig,
    qmp_path: &str,
    storage: &[StorageAttachment],
) -> Result<Vec<OsString>, QemuConfigError> {
    build_arguments_inner(launch, resources, qmp_path, Some(storage), None)
}

/// Builds QEMU arguments and validates persisted storage and network bindings.
pub fn build_arguments_for_attachments(
    launch: &QemuLaunchConfig,
    resources: VmConfig,
    qmp_path: &str,
    storage: &[StorageAttachment],
    networks: &[NetworkAttachment],
) -> Result<Vec<OsString>, QemuConfigError> {
    build_arguments_inner(launch, resources, qmp_path, Some(storage), Some(networks))
}

fn build_arguments_inner(
    launch: &QemuLaunchConfig,
    resources: VmConfig,
    qmp_path: &str,
    storage: Option<&[StorageAttachment]>,
    networks: Option<&[NetworkAttachment]>,
) -> Result<Vec<OsString>, QemuConfigError> {
    validate_vm(&resources).map_err(QemuConfigError::InvalidResources)?;
    if let Some(storage) = storage {
        validate_storage_for_launch(launch, storage)?;
    }
    if let Some(networks) = networks {
        validate_network_for_launch(launch, networks)?;
    }
    validate_name(&launch.machine).map_err(|_| QemuConfigError::InvalidMachine)?;
    validate_name(&launch.cpu).map_err(|_| QemuConfigError::InvalidCpu)?;
    if qmp_path.is_empty() || qmp_path.chars().any(|c| c == ',' || c.is_control()) {
        return Err(QemuConfigError::InvalidQmpPath);
    }
    let mut ids = std::collections::BTreeSet::new();
    for disk in &launch.disks {
        validate_device_id(&disk.id)?;
        if !ids.insert(disk.id.as_str()) {
            return Err(QemuConfigError::DuplicateDeviceId(disk.id.clone()));
        }
        let disk_path = disk
            .image
            .to_str()
            .ok_or(QemuConfigError::NonUtf8DiskPath)?;
        if disk_path.is_empty() || disk_path.chars().any(char::is_control) {
            return Err(QemuConfigError::InvalidDiskPath);
        }
    }
    for network in &launch.networks {
        validate_device_id(&network.id)?;
        if !ids.insert(network.id.as_str()) {
            return Err(QemuConfigError::DuplicateDeviceId(network.id.clone()));
        }
        validate_name(&network.model)
            .map_err(|_| QemuConfigError::InvalidNetworkModel(network.model.clone()))?;
        if let QemuNetworkBackend::Tap { interface, .. } = &network.backend {
            if interface.is_empty()
                || interface.len() > 15
                || !interface
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            {
                return Err(QemuConfigError::InvalidTapInterface);
            }
        }
    }

    let mut arguments: Vec<OsString> = vec![
        "-no-user-config".into(),
        "-nodefaults".into(),
        "-machine".into(),
        launch.machine.clone().into(),
        "-accel".into(),
        match launch.accelerator {
            QemuAccelerator::Tcg => "tcg".into(),
            QemuAccelerator::Kvm => "kvm".into(),
        },
        "-cpu".into(),
        launch.cpu.clone().into(),
        "-smp".into(),
        resources.vcpus.to_string().into(),
        "-m".into(),
        format!("{}M", resources.memory_mib).into(),
        "-display".into(),
        "none".into(),
    ];
    for disk in &launch.disks {
        let disk_path = disk
            .image
            .to_str()
            .ok_or(QemuConfigError::NonUtf8DiskPath)?;
        let format = match disk.format {
            DiskFormat::Raw => "raw",
            DiskFormat::Qcow2 => "qcow2",
        };
        let file_node = format!(
            "driver=file,node-name={}-file,filename={}",
            disk.id,
            disk_path.replace(',', ",,")
        );
        let read_only = if disk.read_only { ",read-only=on" } else { "" };
        let disk_node = format!(
            "driver={format},node-name={}-disk,file={}-file{read_only}",
            disk.id, disk.id
        );
        let boot_index = storage
            .and_then(|attachments| attachments.iter().find(|item| item.device_id == disk.id))
            .filter(|attachment| attachment.role == StorageRole::Boot)
            .map(|_| ",bootindex=1")
            .unwrap_or_default();
        arguments.extend([
            "-blockdev".into(),
            file_node.into(),
            "-blockdev".into(),
            disk_node.into(),
            "-device".into(),
            format!(
                "virtio-blk-pci,drive={}-disk,id={}{}",
                disk.id, disk.id, boot_index
            )
            .into(),
        ]);
    }
    for network in &launch.networks {
        let netdev = match &network.backend {
            QemuNetworkBackend::User => format!("user,id={}", network.id),
            QemuNetworkBackend::Tap { interface, vhost } => format!(
                "tap,id={},ifname={interface},script=/dev/null,downscript=/dev/null,vhost={}",
                network.id,
                if *vhost { "on" } else { "off" }
            ),
        };
        arguments.extend([
            "-netdev".into(),
            netdev.into(),
            "-device".into(),
            format!("{},netdev={},id={}", network.model, network.id, network.id).into(),
        ]);
    }
    arguments.extend([
        "-qmp".into(),
        format!("unix:{qmp_path},server=on,wait=off").into(),
    ]);
    Ok(arguments)
}

fn validate_storage_for_launch(
    launch: &QemuLaunchConfig,
    storage: &[StorageAttachment],
) -> Result<(), QemuConfigError> {
    validate_storage_attachments(storage).map_err(QemuConfigError::InvalidStorageAttachments)?;
    if launch.disks.len() != storage.len() {
        return Err(QemuConfigError::StorageDeviceMismatch);
    }
    for disk in &launch.disks {
        let Some(attachment) = storage.iter().find(|item| item.device_id == disk.id) else {
            return Err(QemuConfigError::StorageDeviceMismatch);
        };
        let read_only = attachment.access == StorageAccess::ReadOnly;
        if disk.read_only != read_only {
            return Err(QemuConfigError::StorageAccessMismatch(disk.id.clone()));
        }
    }
    Ok(())
}

fn validate_network_for_launch(
    launch: &QemuLaunchConfig,
    networks: &[NetworkAttachment],
) -> Result<(), QemuConfigError> {
    validate_network_attachments(networks).map_err(QemuConfigError::InvalidNetworkAttachments)?;
    if launch.networks.len() != networks.len() {
        return Err(QemuConfigError::NetworkDeviceMismatch);
    }
    for network in &launch.networks {
        let Some(attachment) = networks.iter().find(|item| item.device_id == network.id) else {
            return Err(QemuConfigError::NetworkDeviceMismatch);
        };
        if network.network_id != attachment.network_id {
            return Err(QemuConfigError::NetworkDeviceMismatch);
        }
    }
    Ok(())
}

fn validate_device_id(id: &str) -> Result<(), QemuConfigError> {
    validate_name(id).map_err(|_| QemuConfigError::InvalidDeviceId(id.to_owned()))
}

fn validate_name(value: &str) -> Result<(), ()> {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        Ok(())
    } else {
        Err(())
    }
}

mod backend;
pub use backend::{QemuBackend, QemuBackendError};
