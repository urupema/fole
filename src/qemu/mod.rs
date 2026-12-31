// SPDX-License-Identifier: BSD-3-Clause

use std::{
    ffi::OsString,
    os::fd::RawFd,
    path::{Component, Path, PathBuf},
};

use crate::{
    device::{validate_device_assignments, DeviceAssignment, DeviceAssignmentError},
    network::{validate_network_attachments, NetworkAttachment, NetworkAttachmentError},
    storage::{
        validate_storage_attachments, StorageAccess, StorageAttachment, StorageAttachmentError,
        StorageRole,
    },
    validate_vm, VmConfig, VmConfigError,
};

const SHARED_MEMORY_ID: &str = "fole-shared-memory";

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

/// What an inherited disk descriptor refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QemuInheritedDiskKind {
    /// Host block device, such as a disk partition.
    BlockDevice,
    /// Regular file with raw contents.
    RegularFile,
}

/// A raw disk whose open descriptor this process inherited from its launcher.
///
/// Every field except `fd` and `kind` must equal the persisted
/// [`StorageAttachment`] with the same `device_id`.
///
/// The launcher or consumer owns the descriptor. It must stay open, must not be
/// close-on-exec, and must have exactly the access mode in `access` when the VM
/// starts. Fole never changes, duplicates, or closes it. See
/// [`QemuBackend::set_inherited_disks`] for the launch rules.
///
/// Fole checks for conflicting descriptors only inside one backend process. The
/// consumer must not hand the same open file description to more than one QEMU.
/// That applies even when the descriptor was opened with `O_EXCL`, since that
/// protects against some new block-device opens, not reuse of this descriptor.
///
/// This is a data path only. It gives no confidentiality: the host, QEMU, and
/// every other process holding the descriptor can access the disk contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuInheritedDiskConfig {
    /// Descriptor number in this process and in QEMU. Must be 3 or higher.
    pub fd: RawFd,
    /// Consumer-owned volume identity. All `u64` values are valid.
    pub volume_id: u64,
    /// Stable guest device identifier. QEMU requires it to start with a letter.
    pub device_id: String,
    /// Whether the guest boots from this disk.
    pub role: StorageRole,
    /// Guest access, equal to the access mode of the open descriptor.
    pub access: StorageAccess,
    /// Selects the QEMU driver, which differs for block devices and files.
    pub kind: QemuInheritedDiskKind,
}

/// Persisted attachments and QEMU-specific devices bound to one launch.
///
/// Set the needed fields and take the rest from [`Default`].
#[derive(Debug, Clone, Copy, Default)]
pub struct QemuBindings<'a> {
    /// Persisted attachments for all path-based and inherited disks.
    pub storage: &'a [StorageAttachment],
    /// Persisted attachments for the launch network interfaces.
    pub networks: &'a [NetworkAttachment],
    /// Vhost-user devices, matched to `devices`.
    pub vhost_user_devices: &'a [QemuVhostUserDeviceConfig],
    /// Persisted device assignments.
    pub devices: &'a [DeviceAssignment],
    /// Inherited disks, matched to `storage` with `QemuLaunchConfig::disks`.
    pub inherited_disks: &'a [QemuInheritedDiskConfig],
    /// Planned physical PCI functions. Each group is matched to `devices`.
    pub vfio: Option<&'a QemuVfioPlan>,
    /// Host evdev inputs forwarded to the guest. They have no persisted identity.
    pub inputs: &'a [QemuEvdevInputConfig],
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

/// A paravirtual PCI device served by an existing vhost-user backend process.
///
/// This is not physical PCI passthrough. The consumer starts, supervises, and
/// stops the backend process and controls access to its socket. Models that need
/// options other than a chardev, such as `vhost-user-fs-pci`, are not supported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuVhostUserDeviceConfig {
    /// Consumer-owned inventory identity, equal to `DeviceAssignment::device_id`.
    pub device_id: String,
    /// Stable guest device identity, equal to `DeviceAssignment::guest_device_id`.
    pub id: String,
    /// QEMU device model of the form `vhost-user-*-pci`, such as `vhost-user-gpu-pci`.
    pub model: String,
    /// Absolute path of the backend's listening Unix socket.
    pub socket: PathBuf,
    /// VirtIO device identifier required by some vhost-user device models.
    pub virtio_device_id: Option<u16>,
    /// Number of virtqueues for models that require an explicit queue layout.
    pub queue_count: Option<u16>,
    /// Queue size for models that require an explicit queue layout.
    pub queue_size: Option<u16>,
}

/// Split x86 UEFI firmware images, mapped into the guest as parallel flash.
///
/// Both images are raw, and their contents must suit the configured machine. The
/// consumer supplies both files, gives each VM its own `vars` file, and keeps it
/// between launches. Fole does not create, copy, or inspect either file.
///
/// `vars` is an ordinary writable host file. Nothing here encrypts it, binds it to
/// a TPM, or detects changes to it, so its contents, including any Secure Boot
/// keys, are only as trustworthy as the host's control over the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuFirmwareConfig {
    /// Absolute path of the firmware code image. The guest cannot write to it.
    pub code: PathBuf,
    /// Absolute path of this VM's UEFI variable store. The guest can write to it.
    pub vars: PathBuf,
}

/// A Linux evdev device, such as a keyboard or mouse, that QEMU reads for the guest.
///
/// QEMU opens the device itself. When it successfully grabs the device, the host
/// stops receiving its events until the grab is released. The consumer selects the
/// device and gives QEMU access to it. Fole does not open or inspect it, and adds no
/// guest input device: the guest needs one, such as the PS/2 devices of `q35`.
/// [`QemuBackend::set_inputs`] selects the inputs that a backend launches with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuEvdevInputConfig {
    /// QEMU object identifier, unique across all devices. It must start with a letter.
    pub id: String,
    /// Absolute path of the event device, such as `/dev/input/by-id/*-event-kbd`.
    pub path: PathBuf,
    /// Whether QEMU's grab hotkey on this device also toggles the VM's inputs that
    /// do not set this. Usually set on the keyboard only.
    pub grab_all: bool,
}

/// Host display devices and the inputs that go with them, handed to one desktop VM.
///
/// QEMU grabs each input when it starts, whatever its `grab_all` value, so the host
/// loses that keyboard or mouse. A configuration without a display group is therefore
/// refused, and every start checks that each group contains a display controller.
/// [`QemuBackend::configure_vm_with_desktop_passthrough`] uses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuDesktopPassthroughConfig {
    /// Whole IOMMU group of each display device, including functions such as its audio.
    /// At least one is required.
    pub displays: Vec<QemuVfioGroupConfig>,
    /// Inputs selected for the VM. An empty list leaves all inputs with the host.
    pub inputs: Vec<QemuEvdevInputConfig>,
}

/// Host display that QEMU opens for a guest, passed as its `-display` value.
///
/// This selects a host interface only and adds no guest video device. The QEMU
/// binary must include the chosen display, and Fole does not check that it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QemuDisplay {
    /// No display. Every builder without a display parameter uses this.
    None,
    /// GTK window, which needs access to a graphical session.
    Gtk,
    /// SDL window, which needs access to a graphical session.
    Sdl,
    /// Text mode display drawn in the terminal QEMU runs in.
    Curses,
}

/// Immutable inputs used to construct one QEMU process command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuLaunchConfig {
    /// Path to the QEMU system emulator executable.
    pub executable: PathBuf,
    /// QEMU machine type, such as `q35`. Vhost-user devices accept Q35, `virt`,
    /// and `sbsa-ref` machine names.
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
    /// Persisted volume identity of this guest device differs from its disk.
    StorageVolumeMismatch(String),
    /// Persisted role of this guest device differs from its disk.
    StorageRoleMismatch(String),
    /// Inherited descriptor is negative or a standard stream.
    InvalidInheritedFd(RawFd),
    /// Inherited descriptor is used by more than one disk.
    DuplicateInheritedFd(RawFd),
    /// Inherited descriptor is not open in this process.
    InheritedFdNotOpen(RawFd),
    /// Inherited descriptor is close-on-exec, so QEMU would not receive it.
    InheritedFdNotInheritable(RawFd),
    /// Descriptor's access mode is not exactly the configured one. An `O_PATH`
    /// descriptor allows no access, so it never matches.
    InheritedFdAccessMismatch(RawFd),
    /// Descriptor does not refer to the configured kind of storage.
    InheritedFdKindMismatch(RawFd),
    /// Descriptor refers to the same storage as an earlier disk of this VM.
    DuplicateInheritedFdTarget(RawFd),
    /// QEMU would receive this open descriptor, but no inherited disk of the VM lists it.
    UnexpectedInheritedFd(RawFd),
    /// Descriptors cannot be checked here. This needs Linux with `/proc` mounted.
    InheritedDisksUnsupported,
    /// Network attachment identities failed validation.
    InvalidNetworkAttachments(NetworkAttachmentError),
    /// Launch interfaces and persisted network attachments do not match.
    NetworkDeviceMismatch,
    /// Device assignment identities failed validation.
    InvalidDeviceAssignments(DeviceAssignmentError),
    /// Launch devices and persisted device assignments do not match.
    DeviceAssignmentMismatch,
    /// Device model is not a plain `vhost-user-*-pci` name.
    InvalidVhostUserModel(String),
    /// Machine type is outside the currently supported vhost-user PCI families.
    UnsupportedVhostUserMachine(String),
    /// Backend socket of this guest device is not an absolute, printable UTF-8 path.
    InvalidVhostUserSocket(String),
    /// Backend socket of this guest device already serves another device.
    DuplicateVhostUserSocket(String),
    /// Machine type is not a Q35 machine, which VFIO devices need.
    UnsupportedVfioMachine(String),
    /// VirtIO ID and queue settings must be supplied together and be nonzero.
    InvalidVhostUserQueueConfig(String),
    /// Firmware path is not absolute UTF-8, contains control/bidi characters, or has no filename component.
    InvalidFirmwarePath(PathBuf),
    /// Firmware code and variables use the same path.
    SharedFirmwarePath(PathBuf),
    /// Evdev path is not absolute UTF-8, contains control/bidi characters or `..`, or has no filename component.
    InvalidEvdevPath(PathBuf),
}

/// An inherited disk map was refused. Entries are counted from zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QemuInheritedDiskMapError {
    /// The map does not start with `v1;`.
    UnsupportedVersion,
    /// An entry is empty or does not have exactly five fields.
    MalformedEntry { entry: usize },
    /// The descriptor is not a canonical decimal number that fits [`RawFd`].
    InvalidFd { entry: usize },
    /// The volume ID is not a canonical decimal `u64`.
    InvalidVolumeId { entry: usize },
    /// The role is not `boot` or `data`.
    InvalidRole { entry: usize },
    /// The access mode is not `RO` or `RW`.
    InvalidAccess { entry: usize },
    /// The open descriptor is neither a block device nor a regular file.
    UnsupportedDescriptor(RawFd),
    /// The entries are well formed, but the disks they describe are not valid.
    InvalidDisks(QemuConfigError),
}

impl std::fmt::Display for QemuInheritedDiskMapError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "invalid inherited disk map: {self:?}")
    }
}

impl std::error::Error for QemuInheritedDiskMapError {}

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
    build_arguments_inner(
        launch,
        resources,
        qmp_path,
        None,
        None,
        &[],
        &[],
        &[],
        None,
        QemuDisplay::None,
        &[],
    )
}

/// Builds QEMU arguments and applies persisted storage roles and access policy.
pub fn build_arguments_for_storage(
    launch: &QemuLaunchConfig,
    resources: VmConfig,
    qmp_path: &str,
    storage: &[StorageAttachment],
) -> Result<Vec<OsString>, QemuConfigError> {
    build_arguments_inner(
        launch,
        resources,
        qmp_path,
        Some(storage),
        None,
        &[],
        &[],
        &[],
        None,
        QemuDisplay::None,
        &[],
    )
}

/// Builds QEMU arguments and validates persisted storage and network bindings.
pub fn build_arguments_for_attachments(
    launch: &QemuLaunchConfig,
    resources: VmConfig,
    qmp_path: &str,
    storage: &[StorageAttachment],
    networks: &[NetworkAttachment],
) -> Result<Vec<OsString>, QemuConfigError> {
    build_arguments_for_devices(launch, resources, qmp_path, storage, networks, &[], &[])
}

/// Builds QEMU arguments with vhost-user devices bound to persisted assignments.
pub fn build_arguments_for_devices(
    launch: &QemuLaunchConfig,
    resources: VmConfig,
    qmp_path: &str,
    storage: &[StorageAttachment],
    networks: &[NetworkAttachment],
    vhost_user_devices: &[QemuVhostUserDeviceConfig],
    devices: &[DeviceAssignment],
) -> Result<Vec<OsString>, QemuConfigError> {
    build_arguments_for_bindings(
        launch,
        resources,
        qmp_path,
        &QemuBindings {
            storage,
            networks,
            vhost_user_devices,
            devices,
            inherited_disks: &[],
            vfio: None,
            inputs: &[],
        },
    )
}

/// Builds QEMU arguments for all supported bindings, including inherited disks.
///
/// This does not look at the descriptors themselves. [`verify_inherited_disks`]
/// does, and [`QemuBackend`] runs it before each launch.
pub fn build_arguments_for_bindings(
    launch: &QemuLaunchConfig,
    resources: VmConfig,
    qmp_path: &str,
    bindings: &QemuBindings<'_>,
) -> Result<Vec<OsString>, QemuConfigError> {
    build_arguments_for_bindings_with_firmware(launch, resources, qmp_path, bindings, None)
}

/// Builds QEMU arguments for all supported bindings and optional UEFI firmware.
///
/// With `None` the arguments equal those of [`build_arguments_for_bindings`], and
/// the machine uses QEMU's default firmware, which is legacy BIOS on x86 PCs.
///
/// Firmware paths are checked as text only. This does not open the files, resolve
/// symbolic links, or check that the machine type has parallel flash.
/// [`QemuBackend::set_firmware`] selects the firmware that a backend launches with.
pub fn build_arguments_for_bindings_with_firmware(
    launch: &QemuLaunchConfig,
    resources: VmConfig,
    qmp_path: &str,
    bindings: &QemuBindings<'_>,
    firmware: Option<&QemuFirmwareConfig>,
) -> Result<Vec<OsString>, QemuConfigError> {
    build_arguments_for_bindings_with_firmware_and_display(
        launch,
        resources,
        qmp_path,
        bindings,
        firmware,
        QemuDisplay::None,
    )
}

/// Builds QEMU arguments for all supported bindings, optional UEFI firmware, and
/// the selected display.
///
/// With [`QemuDisplay::None`] the arguments equal those of
/// [`build_arguments_for_bindings_with_firmware`]. Other displays change only the
/// `-display` value. [`QemuBackend`] always launches with [`QemuDisplay::None`].
pub fn build_arguments_for_bindings_with_firmware_and_display(
    launch: &QemuLaunchConfig,
    resources: VmConfig,
    qmp_path: &str,
    bindings: &QemuBindings<'_>,
    firmware: Option<&QemuFirmwareConfig>,
    display: QemuDisplay,
) -> Result<Vec<OsString>, QemuConfigError> {
    let vfio_groups = bindings.vfio.map_or(&[][..], |plan| &plan.groups);
    validate_devices_for_launch(
        launch,
        bindings.vhost_user_devices,
        vfio_groups,
        bindings.devices,
    )?;
    build_arguments_inner(
        launch,
        resources,
        qmp_path,
        Some(bindings.storage),
        Some(bindings.networks),
        bindings.vhost_user_devices,
        vfio_groups,
        bindings.inherited_disks,
        firmware,
        display,
        bindings.inputs,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_arguments_inner(
    launch: &QemuLaunchConfig,
    resources: VmConfig,
    qmp_path: &str,
    storage: Option<&[StorageAttachment]>,
    networks: Option<&[NetworkAttachment]>,
    vhost_user_devices: &[QemuVhostUserDeviceConfig],
    vfio_groups: &[QemuVfioGroupConfig],
    inherited_disks: &[QemuInheritedDiskConfig],
    firmware: Option<&QemuFirmwareConfig>,
    display: QemuDisplay,
    inputs: &[QemuEvdevInputConfig],
) -> Result<Vec<OsString>, QemuConfigError> {
    validate_vm(&resources).map_err(QemuConfigError::InvalidResources)?;
    if let Some(storage) = storage {
        validate_storage_for_launch(launch, inherited_disks, storage)?;
    }
    if let Some(networks) = networks {
        validate_network_for_launch(launch, networks)?;
    }
    validate_name(&launch.machine).map_err(|_| QemuConfigError::InvalidMachine)?;
    validate_name(&launch.cpu).map_err(|_| QemuConfigError::InvalidCpu)?;
    // QEMU's `unix:` address parser also accepts option syntax such as
    // `path=/socket`. Refuse '=' so the value remains the literal path that
    // consumers validate before handing it to QEMU.
    if qmp_path.is_empty()
        || qmp_path
            .chars()
            .any(|character| character == ',' || character == '=' || character.is_control())
    {
        return Err(QemuConfigError::InvalidQmpPath);
    }
    let mut ids = std::collections::BTreeSet::new();
    for disk in &launch.disks {
        validate_device_id(&disk.id)?;
        if !ids.insert(disk.id.clone()) {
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
    for disk in inherited_disks {
        if !ids.insert(disk.device_id.clone()) {
            return Err(QemuConfigError::DuplicateDeviceId(disk.device_id.clone()));
        }
    }
    for network in &launch.networks {
        validate_device_id(&network.id)?;
        if !ids.insert(network.id.clone()) {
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

    for device in vhost_user_devices {
        for id in [device.id.clone(), format!("{}-port", device.id)] {
            if ids.contains(&id) {
                return Err(QemuConfigError::DuplicateDeviceId(id));
            }
            ids.insert(id);
        }
    }

    for group in vfio_groups {
        for index in 0..group.functions.len() {
            let id = vfio_function_id(group, index);
            for id in [id.clone(), format!("{id}-port")] {
                if !ids.insert(id.clone()) {
                    return Err(QemuConfigError::DuplicateDeviceId(id));
                }
            }
        }
    }

    if !vhost_user_devices.is_empty() {
        // Inputs are QEMU objects, like the shared memory added below.
        ids.insert(SHARED_MEMORY_ID.into());
    }
    let input_arguments = input_arguments(inputs, &mut ids)?;

    // A vhost-user backend maps guest memory, so that memory must be shareable.
    let machine = if vhost_user_devices.is_empty() {
        launch.machine.clone()
    } else {
        format!("{},memory-backend={SHARED_MEMORY_ID}", launch.machine)
    };
    let mut arguments: Vec<OsString> = vec![
        "-no-user-config".into(),
        "-nodefaults".into(),
        "-machine".into(),
        machine.into(),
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
        match display {
            QemuDisplay::None => "none".into(),
            QemuDisplay::Gtk => "gtk".into(),
            QemuDisplay::Sdl => "sdl".into(),
            QemuDisplay::Curses => "curses".into(),
        },
    ];
    if let Some(firmware) = firmware {
        arguments.extend(firmware_arguments(firmware)?);
    }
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
    for disk in inherited_disks {
        let QemuInheritedDiskConfig { fd, device_id, .. } = disk;
        // QEMU limits node names to 31 bytes, so they use the descriptor number
        // instead of the device ID.
        let node = format!("fole-fd{fd}");
        let driver = match disk.kind {
            QemuInheritedDiskKind::BlockDevice => "host_device",
            QemuInheritedDiskKind::RegularFile => "file",
        };
        // Both nodes need the mode: QEMU looks for a descriptor in the set whose
        // access mode is exactly the one that the protocol node requests.
        let read_only = match disk.access {
            StorageAccess::ReadOnly => "on",
            StorageAccess::ReadWrite => "off",
        };
        let boot_index = match disk.role {
            StorageRole::Boot => ",bootindex=1",
            StorageRole::Data => "",
        };
        arguments.extend([
            "-add-fd".into(),
            format!("fd={fd},set={fd}").into(),
            "-blockdev".into(),
            format!("driver={driver},node-name={node}-file,filename=/dev/fdset/{fd},read-only={read_only}").into(),
            "-blockdev".into(),
            format!("driver=raw,node-name={node}-disk,file={node}-file,read-only={read_only}").into(),
            "-device".into(),
            format!("virtio-blk-pci,drive={node}-disk,id={device_id}{boot_index}").into(),
        ]);
    }
    for network in &launch.networks {
        let netdev = match &network.backend {
            QemuNetworkBackend::User => format!("user,id={}", network.id),
            QemuNetworkBackend::Tap { interface, vhost } => format!(
                "tap,id={},ifname={interface},script=no,downscript=no,vhost={}",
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
    if !vhost_user_devices.is_empty() {
        arguments.extend([
            "-object".into(),
            format!(
                "memory-backend-memfd,id={SHARED_MEMORY_ID},size={}M,share=on",
                resources.memory_mib
            )
            .into(),
        ]);
    }
    for (index, device) in vhost_user_devices.iter().enumerate() {
        let QemuVhostUserDeviceConfig { id, model, .. } = device;
        let socket = vhost_user_socket(device)?.replace(',', ",,");
        let queue_options = match (
            device.virtio_device_id,
            device.queue_count,
            device.queue_size,
        ) {
            (None, None, None) => String::new(),
            (Some(virtio_id), Some(queue_count), Some(queue_size))
                if virtio_id != 0 && queue_count != 0 && queue_size != 0 =>
            {
                format!(",virtio-id={virtio_id},num_vqs={queue_count},vq_size={queue_size}")
            }
            _ => return Err(QemuConfigError::InvalidVhostUserQueueConfig(id.clone())),
        };
        // The root bus of PCI Express machines does not support unplug, so each
        // device sits behind its own root port.
        arguments.extend([
            "-chardev".into(),
            format!("socket,id={id}-chardev,path={socket}").into(),
            "-device".into(),
            format!(
                "pcie-root-port,id={id}-port,bus=pcie.0,chassis={}",
                index + 1
            )
            .into(),
            "-device".into(),
            format!("{model},chardev={id}-chardev,id={id},bus={id}-port{queue_options}").into(),
        ]);
    }
    // Root port chassis numbers continue after those of the vhost-user devices.
    let mut chassis = vhost_user_devices.len();
    for group in vfio_groups {
        for (index, function) in group.functions.iter().enumerate() {
            let id = vfio_function_id(group, index);
            let bdf = &function.bdf;
            chassis += 1;
            arguments.extend([
                "-device".into(),
                format!("pcie-root-port,id={id}-port,bus=pcie.0,chassis={chassis}").into(),
                "-device".into(),
                format!("vfio-pci,host={bdf},id={id},bus={id}-port").into(),
            ]);
        }
    }
    arguments.extend(input_arguments);
    arguments.extend([
        "-qmp".into(),
        format!("unix:{qmp_path},server=on,wait=off").into(),
    ]);
    Ok(arguments)
}

/// Names one planned function by its position in the address-ordered group.
fn vfio_function_id(group: &QemuVfioGroupConfig, index: usize) -> String {
    format!("{}-fn{index}", group.id)
}

/// The guest maps unit 0, the code, at the reset vector and unit 1 below it.
fn firmware_arguments(firmware: &QemuFirmwareConfig) -> Result<[OsString; 4], QemuConfigError> {
    let code = firmware_path(&firmware.code)?.replace(',', ",,");
    let vars = firmware_path(&firmware.vars)?.replace(',', ",,");
    if firmware.code == firmware.vars {
        return Err(QemuConfigError::SharedFirmwarePath(firmware.vars.clone()));
    }
    Ok([
        "-drive".into(),
        format!("if=pflash,format=raw,unit=0,readonly=on,file={code}").into(),
        "-drive".into(),
        format!("if=pflash,format=raw,unit=1,readonly=off,file={vars}").into(),
    ])
}

/// Adds each input ID to `ids`, the identifiers that the VM already uses.
fn input_arguments(
    inputs: &[QemuEvdevInputConfig],
    ids: &mut std::collections::BTreeSet<String>,
) -> Result<Vec<OsString>, QemuConfigError> {
    let mut arguments = Vec::new();
    for QemuEvdevInputConfig { id, path, grab_all } in inputs {
        validate_device_id(id)?;
        if !id.starts_with(|first: char| first.is_ascii_alphabetic()) {
            return Err(QemuConfigError::InvalidDeviceId(id.clone()));
        }
        if !ids.insert(id.clone()) {
            return Err(QemuConfigError::DuplicateDeviceId(id.clone()));
        }
        let path = evdev_path(path)?.replace(',', ",,");
        let grab_all = if *grab_all { "on" } else { "off" };
        arguments.extend([
            "-object".into(),
            format!("input-linux,id={id},evdev={path},grab_all={grab_all}").into(),
        ]);
    }
    Ok(arguments)
}

/// Requires an absolute path, since QEMU reads others such as `nbd:host` as protocols.
fn firmware_path(path: &Path) -> Result<&str, QemuConfigError> {
    printable_absolute_path(path)
        .ok_or_else(|| QemuConfigError::InvalidFirmwarePath(path.to_owned()))
}

/// Also refuses `..`, which can lead out of the directory that the path appears to name.
fn evdev_path(path: &Path) -> Result<&str, QemuConfigError> {
    printable_absolute_path(path)
        .filter(|_| !path.components().any(|part| part == Component::ParentDir))
        .ok_or_else(|| QemuConfigError::InvalidEvdevPath(path.to_owned()))
}

fn printable_absolute_path(path: &Path) -> Option<&str> {
    path.to_str().filter(|text| {
        text.starts_with('/')
            && path.file_name().is_some()
            && !text.chars().any(is_unsafe_path_char)
    })
}

/// Reject terminal controls and Unicode direction controls that can disguise a path.
fn is_unsafe_path_char(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

fn validate_storage_for_launch(
    launch: &QemuLaunchConfig,
    inherited_disks: &[QemuInheritedDiskConfig],
    storage: &[StorageAttachment],
) -> Result<(), QemuConfigError> {
    validate_inherited_disks(inherited_disks)?;
    validate_storage_attachments(storage).map_err(QemuConfigError::InvalidStorageAttachments)?;
    // Attachment IDs are unique, so equal counts and full coverage make this
    // one-to-one, even when a path disk and an inherited disk share an ID.
    let all_configured = storage.iter().all(|item| {
        launch.disks.iter().any(|disk| disk.id == item.device_id)
            || inherited_disks
                .iter()
                .any(|disk| disk.device_id == item.device_id)
    });
    if launch.disks.len() + inherited_disks.len() != storage.len() || !all_configured {
        return Err(QemuConfigError::StorageDeviceMismatch);
    }
    for disk in inherited_disks {
        let id = &disk.device_id;
        let Some(attachment) = storage.iter().find(|item| item.device_id == *id) else {
            return Err(QemuConfigError::StorageDeviceMismatch);
        };
        if disk.volume_id != attachment.volume_id {
            return Err(QemuConfigError::StorageVolumeMismatch(id.clone()));
        }
        if disk.role != attachment.role {
            return Err(QemuConfigError::StorageRoleMismatch(id.clone()));
        }
        if disk.access != attachment.access {
            return Err(QemuConfigError::StorageAccessMismatch(id.clone()));
        }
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

fn validate_devices_for_launch(
    launch: &QemuLaunchConfig,
    configured: &[QemuVhostUserDeviceConfig],
    vfio_groups: &[QemuVfioGroupConfig],
    assignments: &[DeviceAssignment],
) -> Result<(), QemuConfigError> {
    validate_device_assignments(assignments).map_err(QemuConfigError::InvalidDeviceAssignments)?;
    // Assignment identities are unique, so equal lengths make this one-to-one.
    let all_configured = assignments.iter().all(|assignment| {
        configured.iter().any(|device| {
            device.device_id == assignment.device_id && device.id == assignment.guest_device_id
        }) || vfio_groups.iter().any(|group| {
            group.device_id == assignment.device_id && group.id == assignment.guest_device_id
        })
    });
    if configured.len() + vfio_groups.len() != assignments.len() || !all_configured {
        return Err(QemuConfigError::DeviceAssignmentMismatch);
    }
    let mut sockets = std::collections::BTreeSet::new();
    for device in configured {
        let is_vhost_user_pci = device
            .model
            .strip_prefix("vhost-user-")
            .and_then(|rest| rest.strip_suffix("-pci"))
            .is_some_and(|kind| validate_name(kind).is_ok());
        if !is_vhost_user_pci {
            return Err(QemuConfigError::InvalidVhostUserModel(device.model.clone()));
        }
        let requires_queue_config = device.model == "vhost-user-test-device-pci";
        let has_queue_config = device.virtio_device_id.is_some()
            || device.queue_count.is_some()
            || device.queue_size.is_some();
        let valid_queue_config = matches!(
            (
                device.virtio_device_id,
                device.queue_count,
                device.queue_size
            ),
            (Some(virtio_id), Some(queue_count), Some(queue_size))
                if virtio_id != 0 && queue_count != 0 && queue_size != 0
        );
        if (requires_queue_config && !valid_queue_config)
            || (has_queue_config && !valid_queue_config)
        {
            return Err(QemuConfigError::InvalidVhostUserQueueConfig(
                device.id.clone(),
            ));
        }
        // One backend connection serves one device.
        if !sockets.insert(vhost_user_socket(device)?) {
            return Err(QemuConfigError::DuplicateVhostUserSocket(device.id.clone()));
        }
    }
    // Device root ports attach to `pcie.0` on supported machine families.
    if !configured.is_empty() {
        validate_name(&launch.machine).map_err(|_| QemuConfigError::InvalidMachine)?;
        if !supports_vhost_user_devices(&launch.machine) {
            return Err(QemuConfigError::UnsupportedVhostUserMachine(
                launch.machine.clone(),
            ));
        }
    }
    if !vfio_groups.is_empty() {
        validate_name(&launch.machine).map_err(|_| QemuConfigError::InvalidMachine)?;
        if !is_q35(&launch.machine) {
            return Err(QemuConfigError::UnsupportedVfioMachine(
                launch.machine.clone(),
            ));
        }
    }
    Ok(())
}

fn is_q35(machine: &str) -> bool {
    machine == "q35"
        || machine
            .strip_prefix("pc-q35-")
            .is_some_and(|version| !version.is_empty())
}

fn supports_vhost_user_devices(machine: &str) -> bool {
    is_q35(machine)
        || matches!(machine, "virt" | "sbsa-ref")
        || machine
            .strip_prefix("virt-")
            .is_some_and(|version| !version.is_empty())
}

fn vhost_user_socket(device: &QemuVhostUserDeviceConfig) -> Result<&str, QemuConfigError> {
    device
        .socket
        .to_str()
        .filter(|path| path.starts_with('/') && !path.chars().any(char::is_control))
        .ok_or_else(|| QemuConfigError::InvalidVhostUserSocket(device.id.clone()))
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
mod inherited_disk;
mod process_identity;
mod qmp;
mod vfio;
pub use backend::{QemuBackend, QemuBackendError};
use inherited_disk::validate_inherited_disks;
pub use inherited_disk::{parse_inherited_disk_map, verify_inherited_disks};
#[cfg(target_os = "linux")]
pub use vfio::{plan_vfio_display_groups, plan_vfio_groups};
pub use vfio::{QemuVfioFunctionConfig, QemuVfioGroupConfig, QemuVfioPlan, QemuVfioPlanError};
