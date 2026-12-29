// SPDX-License-Identifier: BSD-3-Clause

//! Parsing of inherited disk maps, and checks of the descriptors before a launch.
//!
//! The crate forbids unsafe code, so descriptors are observed through `/proc`
//! and never changed.

use std::{collections::BTreeSet, os::fd::RawFd, path::Path};

use super::{
    validate_name, QemuConfigError, QemuInheritedDiskConfig, QemuInheritedDiskKind,
    QemuInheritedDiskMapError,
};
use crate::storage::{validate_storage_attachments, StorageAccess, StorageAttachment, StorageRole};

/// Parses a version 1 inherited disk map and looks up the kind of each open descriptor.
///
/// The format is `v1;<fd>:<volume_id>:<device_id>:<role>:<access>[;...]`, where role
/// is `boot` or `data` and access is `RO` or `RW`. Numbers are plain decimal without
/// a sign or leading zeros. Nothing is trimmed, and at least one entry is required.
/// The result keeps the order of the entries.
///
/// The whole map is validated before any descriptor is looked at. Each descriptor
/// must then be a block device or regular file, open in exactly the given access
/// mode. The kind is not part of the format, so it is taken from the descriptor.
///
/// The caller supplies the text; this reads no environment variable. Descriptors
/// are not changed, and this does not replace [`verify_inherited_disks`], which
/// also checks inheritance, shared storage, and unlisted descriptors.
pub fn parse_inherited_disk_map(
    map: &str,
) -> Result<Vec<QemuInheritedDiskConfig>, QemuInheritedDiskMapError> {
    let mut disks = map
        .strip_prefix("v1;")
        .ok_or(QemuInheritedDiskMapError::UnsupportedVersion)?
        .split(';')
        .enumerate()
        .map(|(entry, text)| parse_entry(entry, text))
        .collect::<Result<Vec<_>, _>>()?;
    validate_inherited_disks(&disks).map_err(QemuInheritedDiskMapError::InvalidDisks)?;
    for disk in &mut disks {
        let fd = disk.fd;
        let observed = observe(fd)
            .and_then(|observed| observed.ok_or(QemuConfigError::InheritedFdNotOpen(fd)))
            .map_err(QemuInheritedDiskMapError::InvalidDisks)?;
        disk.kind = observed
            .kind
            .ok_or(QemuInheritedDiskMapError::UnsupportedDescriptor(fd))?;
        if observed.access != Some(disk.access) {
            return Err(QemuInheritedDiskMapError::InvalidDisks(
                QemuConfigError::InheritedFdAccessMismatch(fd),
            ));
        }
    }
    Ok(disks)
}

fn parse_entry(
    entry: usize,
    text: &str,
) -> Result<QemuInheritedDiskConfig, QemuInheritedDiskMapError> {
    let fields: Vec<_> = text.split(':').collect();
    let [fd, volume_id, device_id, role, access] = fields[..] else {
        return Err(QemuInheritedDiskMapError::MalformedEntry { entry });
    };
    Ok(QemuInheritedDiskConfig {
        fd: parse_decimal(fd)
            .and_then(|fd| RawFd::try_from(fd).ok())
            .ok_or(QemuInheritedDiskMapError::InvalidFd { entry })?,
        volume_id: parse_decimal(volume_id)
            .ok_or(QemuInheritedDiskMapError::InvalidVolumeId { entry })?,
        device_id: device_id.to_owned(),
        role: match role {
            "boot" => StorageRole::Boot,
            "data" => StorageRole::Data,
            _ => return Err(QemuInheritedDiskMapError::InvalidRole { entry }),
        },
        access: match access {
            "RO" => StorageAccess::ReadOnly,
            "RW" => StorageAccess::ReadWrite,
            _ => return Err(QemuInheritedDiskMapError::InvalidAccess { entry }),
        },
        // Provisional. The caller replaces it with the kind of the open descriptor.
        kind: QemuInheritedDiskKind::BlockDevice,
    })
}

/// Accepts only the canonical form, so signs and leading zeros are refused.
fn parse_decimal(text: &str) -> Option<u64> {
    text.parse()
        .ok()
        .filter(|number: &u64| number.to_string() == text)
}

/// Checks that this process can pass the disks' open descriptors to QEMU.
///
/// Each descriptor must be open, inheritable across `exec`, open with exactly the
/// configured access mode, and refer to the configured kind of storage. No two
/// may refer to the same storage. QEMU also needs the exact access mode, so a
/// writable descriptor is refused for a read-only disk.
///
/// Every other open descriptor from 3 up must be close-on-exec, because QEMU would
/// receive it too. This also holds for an empty list. Descriptors 0 to 2 are exempt
/// because [`QemuBackend`] redirects them.
///
/// The result describes one moment. Another thread can open a descriptor or change
/// its flags during the check, or between it and a later spawn. Where descriptors
/// cannot be checked or listed, this returns
/// [`QemuConfigError::InheritedDisksUnsupported`].
///
/// [`QemuBackend`]: super::QemuBackend
pub fn verify_inherited_disks(disks: &[QemuInheritedDiskConfig]) -> Result<(), QemuConfigError> {
    validate_inherited_disks(disks)?;
    let mut targets = BTreeSet::new();
    for disk in disks {
        let fd = disk.fd;
        let observed = observe(fd)?.ok_or(QemuConfigError::InheritedFdNotOpen(fd))?;
        if observed.close_on_exec {
            return Err(QemuConfigError::InheritedFdNotInheritable(fd));
        }
        if observed.access != Some(disk.access) {
            return Err(QemuConfigError::InheritedFdAccessMismatch(fd));
        }
        if observed.kind != Some(disk.kind) {
            return Err(QemuConfigError::InheritedFdKindMismatch(fd));
        }
        if !targets.insert(observed.target) {
            return Err(QemuConfigError::DuplicateInheritedFdTarget(fd));
        }
    }
    reject_unexpected_descriptors(disks)
}

/// Fails if a child spawned now would receive a descriptor that `disks` does not list.
fn reject_unexpected_descriptors(disks: &[QemuInheritedDiskConfig]) -> Result<(), QemuConfigError> {
    for fd in list_descriptors(Path::new("/proc/self/fd"))? {
        if fd <= 2 || disks.iter().any(|disk| disk.fd == fd) {
            continue;
        }
        // The descriptor used for the listing itself is closed by now.
        if descriptor_flags(fd)?.is_some_and(|flags| flags & O_CLOEXEC == 0) {
            return Err(QemuConfigError::UnexpectedInheritedFd(fd));
        }
    }
    Ok(())
}

/// Lists the descriptor numbers named by the entries of `directory`.
fn list_descriptors(directory: &Path) -> Result<BTreeSet<RawFd>, QemuConfigError> {
    std::fs::read_dir(directory)
        .map_err(|_| QemuConfigError::InheritedDisksUnsupported)?
        .map(|entry| {
            entry
                .ok()
                .and_then(|entry| entry.file_name().to_str()?.parse().ok())
                .ok_or(QemuConfigError::InheritedDisksUnsupported)
        })
        .collect()
}

/// Checks everything that does not depend on the descriptors being open.
pub(super) fn validate_inherited_disks(
    disks: &[QemuInheritedDiskConfig],
) -> Result<(), QemuConfigError> {
    let mut descriptors = BTreeSet::new();
    for disk in disks {
        if disk.fd <= 2 {
            return Err(QemuConfigError::InvalidInheritedFd(disk.fd));
        }
        if !descriptors.insert(disk.fd) {
            return Err(QemuConfigError::DuplicateInheritedFd(disk.fd));
        }
    }
    let attachments: Vec<_> = disks
        .iter()
        .map(|disk| StorageAttachment {
            volume_id: disk.volume_id,
            device_id: disk.device_id.clone(),
            role: disk.role,
            access: disk.access,
        })
        .collect();
    validate_storage_attachments(&attachments)
        .map_err(QemuConfigError::InvalidStorageAttachments)?;
    for disk in disks {
        let id = &disk.device_id;
        if validate_name(id).is_err() || !id.starts_with(|first: char| first.is_ascii_alphabetic())
        {
            return Err(QemuConfigError::InvalidDeviceId(id.clone()));
        }
    }
    Ok(())
}

/// Reports whether a child spawned now would receive one of these descriptors.
pub(super) fn any_would_be_inherited(
    disks: &[QemuInheritedDiskConfig],
) -> Result<bool, QemuConfigError> {
    for disk in disks {
        if observe(disk.fd)?.is_some_and(|observed| !observed.close_on_exec) {
            return Ok(true);
        }
    }
    Ok(false)
}

struct Observed {
    close_on_exec: bool,
    /// `None` for a write-only or `O_PATH` descriptor.
    access: Option<StorageAccess>,
    /// `None` for anything that cannot hold a raw disk.
    kind: Option<QemuInheritedDiskKind>,
    /// Device number of a block device, or filesystem and inode of a file.
    target: (u64, Option<u64>),
}

/// Reads the state of a descriptor. Returns `None` if it is not open.
fn observe(fd: RawFd) -> Result<Option<Observed>, QemuConfigError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    const O_ACCMODE: u32 = 0o3;
    // Has this value on every architecture that `descriptor_flags` supports. Such a
    // descriptor cannot be read or written, but its access bits look read-only.
    const O_PATH: u32 = 0o10000000;
    let Some(flags) = descriptor_flags(fd)? else {
        return Ok(None);
    };
    // Follows the link to the open file itself, even if its path was replaced.
    let metadata = std::fs::metadata(format!("/proc/self/fd/{fd}"))
        .map_err(|_| QemuConfigError::InheritedDisksUnsupported)?;
    let file_type = metadata.file_type();
    let (kind, target) = if file_type.is_block_device() {
        (
            Some(QemuInheritedDiskKind::BlockDevice),
            (metadata.rdev(), None),
        )
    } else {
        (
            file_type
                .is_file()
                .then_some(QemuInheritedDiskKind::RegularFile),
            (metadata.dev(), Some(metadata.ino())),
        )
    };
    Ok(Some(Observed {
        close_on_exec: flags & O_CLOEXEC != 0,
        access: match flags & (O_ACCMODE | O_PATH) {
            0 => Some(StorageAccess::ReadOnly),
            2 => Some(StorageAccess::ReadWrite),
            _ => None,
        },
        kind,
        target,
    }))
}

/// The value on every architecture that [`descriptor_flags`] supports.
const O_CLOEXEC: u32 = 0o2000000;

/// Reads the open flags of a descriptor. Returns `None` if it is not open.
///
/// Limited to architectures where Linux defines `O_CLOEXEC` as `0o2000000`.
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "powerpc64",
        target_arch = "s390x",
        target_arch = "loongarch64"
    )
))]
fn descriptor_flags(fd: RawFd) -> Result<Option<u32>, QemuConfigError> {
    let info = match std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")) {
        Ok(info) => info,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Without /proc, a missing entry says nothing about the descriptor.
            std::fs::metadata("/proc/self/fdinfo")
                .map_err(|_| QemuConfigError::InheritedDisksUnsupported)?;
            return Ok(None);
        }
        Err(_) => return Err(QemuConfigError::InheritedDisksUnsupported),
    };
    info.lines()
        .find_map(|line| line.strip_prefix("flags:"))
        .and_then(|flags| u32::from_str_radix(flags.trim(), 8).ok())
        .map(Some)
        .ok_or(QemuConfigError::InheritedDisksUnsupported)
}

#[cfg(not(all(
    target_os = "linux",
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "powerpc64",
        target_arch = "s390x",
        target_arch = "loongarch64"
    )
)))]
fn descriptor_flags(_fd: RawFd) -> Result<Option<u32>, QemuConfigError> {
    Err(QemuConfigError::InheritedDisksUnsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_descriptors_fails_closed() {
        let directory = std::env::temp_dir().join(format!("fole-fd-list-{}", std::process::id()));
        assert_eq!(
            list_descriptors(&directory),
            Err(QemuConfigError::InheritedDisksUnsupported)
        );

        std::fs::create_dir(&directory).unwrap();
        for name in ["0", "12"] {
            std::fs::write(directory.join(name), "").unwrap();
        }
        let numeric = list_descriptors(&directory);
        std::fs::write(directory.join("unknown"), "").unwrap();
        let unknown = list_descriptors(&directory);
        std::fs::remove_dir_all(&directory).unwrap();
        assert_eq!(numeric, Ok(BTreeSet::from([0, 12])));
        assert_eq!(unknown, Err(QemuConfigError::InheritedDisksUnsupported));
    }
}
