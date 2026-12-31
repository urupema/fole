// SPDX-License-Identifier: BSD-3-Clause

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    capabilities::IsolationProfile,
    device::DeviceAssignment,
    device_policy::DeviceProfile,
    lifecycle::VmState,
    network::NetworkAttachment,
    persistence::{ManagerSnapshot, ManagerStore, StoreError, VmSnapshot},
    storage::{StorageAccess, StorageAttachment, StorageRole},
    VmConfig,
};

const FORMAT_HEADER_V1: &str = "fole-manager-state-v1";
const FORMAT_HEADER_V2: &str = "fole-manager-state-v2";
const FORMAT_HEADER_V3: &str = "fole-manager-state-v3";
const FORMAT_HEADER_V4: &str = "fole-manager-state-v4";
const FORMAT_HEADER_V5: &str = "fole-manager-state-v5";
const FORMAT_HEADER: &str = "fole-manager-state-v6";
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Versioned local file store using atomic replacement and restrictive file permissions.
///
/// The store does not coordinate concurrent manager processes. A state path
/// should have one active writer at a time.
pub struct FileManagerStore {
    path: PathBuf,
}

impl FileManagerStore {
    /// Creates a file store at the supplied state-file path.
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Returns the configured state-file path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl ManagerStore for FileManagerStore {
    fn load(&mut self) -> Result<Option<ManagerSnapshot>, StoreError> {
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(StoreError::Io(error.to_string())),
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(StoreError::Io("state path must be a regular file".into()));
        }

        let mut contents = String::new();
        File::open(&self.path)
            .and_then(|mut file| file.read_to_string(&mut contents))
            .map_err(|error| StoreError::Io(error.to_string()))?;
        parse_snapshot(&contents).map(Some)
    }

    fn save(&mut self, snapshot: &ManagerSnapshot) -> Result<(), StoreError> {
        snapshot.validate()?;
        if self.path.file_name().is_none() {
            return Err(StoreError::Io("state path must name a file".into()));
        }
        let parent = parent_directory(&self.path);
        fs::create_dir_all(parent).map_err(|error| StoreError::Io(error.to_string()))?;
        if let Ok(metadata) = fs::symlink_metadata(&self.path) {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(StoreError::Io("state path must be a regular file".into()));
            }
        }

        let temporary = temporary_path(&self.path);
        let result = write_and_replace(&temporary, &self.path, snapshot);
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
}

fn parse_snapshot(contents: &str) -> Result<ManagerSnapshot, StoreError> {
    let mut lines = contents.lines();
    let header = lines.next().unwrap_or_default();
    let legacy_v1 = header == FORMAT_HEADER_V1;
    let legacy_v2 = header == FORMAT_HEADER_V2;
    let legacy_v3 = header == FORMAT_HEADER_V3;
    let legacy_v4 = header == FORMAT_HEADER_V4;
    let legacy_v5 = header == FORMAT_HEADER_V5;
    if !legacy_v1 && !legacy_v2 && !legacy_v3 && !legacy_v4 && !legacy_v5 && header != FORMAT_HEADER
    {
        if header.starts_with("fole-manager-state-") {
            return Err(StoreError::UnsupportedVersion(header.to_owned()));
        }
        return Err(StoreError::InvalidFormat {
            line: 1,
            reason: "missing format header".into(),
        });
    }

    let mut vms = Vec::new();
    for (index, line) in lines.enumerate() {
        if line.is_empty() {
            return Err(StoreError::InvalidFormat {
                line: index + 2,
                reason: "empty records are not allowed".into(),
            });
        }
        let fields: Vec<_> = line.split('\t').collect();
        let expected_fields = if legacy_v1 {
            5
        } else if legacy_v2 {
            6
        } else if legacy_v3 {
            7
        } else if legacy_v4 {
            8
        } else if legacy_v5 {
            9
        } else {
            10
        };
        if fields.len() != expected_fields || fields[0] != "vm" {
            return Err(StoreError::InvalidFormat {
                line: index + 2,
                reason: "record fields do not match the manager state version".into(),
            });
        }
        let parse_number = |field: &str, name: &str| {
            field.parse::<u64>().map_err(|_| StoreError::InvalidFormat {
                line: index + 2,
                reason: format!("invalid {name}"),
            })
        };
        let vm_id = parse_number(fields[1], "VM identity")?;
        let vcpus = u32::try_from(parse_number(fields[2], "vCPU count")?).map_err(|_| {
            StoreError::InvalidFormat {
                line: index + 2,
                reason: "vCPU count exceeds supported range".into(),
            }
        })?;
        let memory_mib = parse_number(fields[3], "memory allocation")?;
        let (profile, state_field) = if legacy_v1 {
            (IsolationProfile::Standard, fields[4])
        } else {
            let profile = match fields[4] {
                "standard" => IsolationProfile::Standard,
                "confidential" => IsolationProfile::Confidential,
                _ => {
                    return Err(StoreError::InvalidFormat {
                        line: index + 2,
                        reason: "unknown isolation profile".into(),
                    })
                }
            };
            (profile, fields[5])
        };
        let state = match state_field {
            "stopped" => VmState::Stopped,
            "starting" => VmState::Starting,
            "running" => VmState::Running,
            "stopping" => VmState::Stopping,
            "failed" => VmState::Failed,
            _ => {
                return Err(StoreError::InvalidFormat {
                    line: index + 2,
                    reason: "unknown lifecycle state".into(),
                })
            }
        };
        let storage_attachments = if legacy_v1 || legacy_v2 {
            Vec::new()
        } else {
            parse_storage_attachments(fields[6], index + 2)?
        };
        let network_attachments = if !legacy_v1 && !legacy_v2 && !legacy_v3 {
            parse_network_attachments(fields[7], index + 2)?
        } else {
            Vec::new()
        };
        let device_assignments = if !legacy_v1 && !legacy_v2 && !legacy_v3 && !legacy_v4 {
            parse_device_assignments(fields[8], index + 2)?
        } else {
            Vec::new()
        };
        // Older versions recorded no profile, so their VMs stay restricted until the
        // consumer chooses one. Any devices are kept for that decision.
        let device_profile = match fields.get(9) {
            None | Some(&"headless") => DeviceProfile::Headless,
            Some(&"owner-desktop") => DeviceProfile::OwnerDesktop,
            Some(_) => {
                return Err(StoreError::InvalidFormat {
                    line: index + 2,
                    reason: "unknown device profile".into(),
                })
            }
        };
        vms.push(VmSnapshot {
            vm_id,
            config: VmConfig { vcpus, memory_mib },
            profile,
            state,
            storage_attachments,
            network_attachments,
            device_assignments,
            device_profile,
        });
    }
    let snapshot = ManagerSnapshot { vms };
    snapshot.validate()?;
    Ok(snapshot)
}

fn parse_device_assignments(field: &str, line: usize) -> Result<Vec<DeviceAssignment>, StoreError> {
    if field.is_empty() {
        return Ok(Vec::new());
    }
    field
        .split(';')
        .map(|record| {
            let values: Vec<_> = record.split(':').collect();
            if values.len() != 2 {
                return Err(StoreError::InvalidFormat {
                    line,
                    reason: "invalid device assignment record".into(),
                });
            }
            Ok(DeviceAssignment {
                device_id: values[0].to_owned(),
                guest_device_id: values[1].to_owned(),
            })
        })
        .collect()
}

fn parse_network_attachments(
    field: &str,
    line: usize,
) -> Result<Vec<NetworkAttachment>, StoreError> {
    if field.is_empty() {
        return Ok(Vec::new());
    }
    field
        .split(';')
        .map(|record| {
            let values: Vec<_> = record.split(':').collect();
            if values.len() != 2 {
                return Err(StoreError::InvalidFormat {
                    line,
                    reason: "invalid network attachment record".into(),
                });
            }
            let network_id = values[0]
                .parse::<u64>()
                .map_err(|_| StoreError::InvalidFormat {
                    line,
                    reason: "invalid network identity".into(),
                })?;
            Ok(NetworkAttachment {
                network_id,
                device_id: values[1].to_owned(),
            })
        })
        .collect()
}

fn parse_storage_attachments(
    field: &str,
    line: usize,
) -> Result<Vec<StorageAttachment>, StoreError> {
    if field.is_empty() {
        return Ok(Vec::new());
    }
    field
        .split(';')
        .map(|record| {
            let values: Vec<_> = record.split(':').collect();
            if values.len() != 4 {
                return Err(StoreError::InvalidFormat {
                    line,
                    reason: "invalid storage attachment record".into(),
                });
            }
            let volume_id = values[0]
                .parse::<u64>()
                .map_err(|_| StoreError::InvalidFormat {
                    line,
                    reason: "invalid storage volume identity".into(),
                })?;
            let role = match values[2] {
                "boot" => StorageRole::Boot,
                "data" => StorageRole::Data,
                _ => {
                    return Err(StoreError::InvalidFormat {
                        line,
                        reason: "unknown storage role".into(),
                    })
                }
            };
            let access = match values[3] {
                "ro" => StorageAccess::ReadOnly,
                "rw" => StorageAccess::ReadWrite,
                _ => {
                    return Err(StoreError::InvalidFormat {
                        line,
                        reason: "unknown storage access mode".into(),
                    })
                }
            };
            Ok(StorageAttachment {
                volume_id,
                device_id: values[1].to_owned(),
                role,
                access,
            })
        })
        .collect()
}

fn encode_storage_attachments(attachments: &[StorageAttachment]) -> String {
    attachments
        .iter()
        .map(|attachment| {
            let role = match attachment.role {
                StorageRole::Boot => "boot",
                StorageRole::Data => "data",
            };
            let access = match attachment.access {
                StorageAccess::ReadOnly => "ro",
                StorageAccess::ReadWrite => "rw",
            };
            format!(
                "{}:{}:{role}:{access}",
                attachment.volume_id, attachment.device_id
            )
        })
        .collect::<Vec<_>>()
        .join(";")
}

fn encode_network_attachments(attachments: &[NetworkAttachment]) -> String {
    attachments
        .iter()
        .map(|attachment| format!("{}:{}", attachment.network_id, attachment.device_id))
        .collect::<Vec<_>>()
        .join(";")
}

fn encode_device_assignments(assignments: &[DeviceAssignment]) -> String {
    assignments
        .iter()
        .map(|item| format!("{}:{}", item.device_id, item.guest_device_id))
        .collect::<Vec<_>>()
        .join(";")
}

fn temporary_path(path: &Path) -> PathBuf {
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        sequence
    ))
}

fn write_and_replace(
    temporary: &Path,
    destination: &Path,
    snapshot: &ManagerSnapshot,
) -> Result<(), StoreError> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)
        .map_err(|error| StoreError::Io(error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| StoreError::Io(error.to_string()))?;
    }
    let mut writer = std::io::BufWriter::new(file);
    writeln!(writer, "{FORMAT_HEADER}").map_err(|error| StoreError::Io(error.to_string()))?;
    let mut vms = snapshot.vms.clone();
    vms.sort_by_key(|vm| vm.vm_id);
    for vm in vms {
        writeln!(
            writer,
            "vm\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            vm.vm_id,
            vm.config.vcpus,
            vm.config.memory_mib,
            profile_name(vm.profile),
            state_name(vm.state),
            encode_storage_attachments(&vm.storage_attachments),
            encode_network_attachments(&vm.network_attachments),
            encode_device_assignments(&vm.device_assignments),
            device_profile_name(vm.device_profile)
        )
        .map_err(|error| StoreError::Io(error.to_string()))?;
    }
    writer
        .flush()
        .map_err(|error| StoreError::Io(error.to_string()))?;
    writer
        .get_ref()
        .sync_all()
        .map_err(|error| StoreError::Io(error.to_string()))?;
    drop(writer);
    fs::rename(temporary, destination).map_err(|error| StoreError::Io(error.to_string()))?;
    #[cfg(unix)]
    File::open(parent_directory(destination))
        .and_then(|directory| directory.sync_all())
        .map_err(|error| StoreError::Io(error.to_string()))?;
    Ok(())
}

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn state_name(state: VmState) -> &'static str {
    match state {
        VmState::Stopped => "stopped",
        VmState::Starting => "starting",
        VmState::Running => "running",
        VmState::Stopping => "stopping",
        VmState::Failed => "failed",
    }
}

fn profile_name(profile: IsolationProfile) -> &'static str {
    match profile {
        IsolationProfile::Standard => "standard",
        IsolationProfile::Confidential => "confidential",
    }
}

fn device_profile_name(profile: DeviceProfile) -> &'static str {
    match profile {
        DeviceProfile::Headless => "headless",
        DeviceProfile::OwnerDesktop => "owner-desktop",
    }
}
