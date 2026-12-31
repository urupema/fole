// SPDX-License-Identifier: BSD-3-Clause

//! Durable broker state, so that a restarted broker does not take a held device for free.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File, OpenOptions, TryLockError},
    io::{ErrorKind, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use super::{
    protocol::{encode_devices, parse_devices},
    BrokerError, Lease, LeaseKey,
};
use crate::device::DeviceAssignment;

const HEADER: &str = "fole-broker-state 2";
const OBSERVED: &str = "observed";
const UNOBSERVED: &str = "unobserved";

/// What must survive a restart. Confirmations and takeovers deliberately do not.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Snapshot {
    /// Never reused, so an old message cannot name a newer demand.
    pub(super) next_demand: u64,
    /// Never reused, so an old message cannot name a newer lease.
    pub(super) next_generation: u64,
    pub(super) leases: BTreeMap<u64, (Lease, Vec<DeviceAssignment>)>,
    pub(super) demanded: BTreeSet<String>,
}

/// The state file, locked against other brokers for the lifetime of this value.
pub(super) struct StateFile {
    path: PathBuf,
    _lock: File,
}

impl StateFile {
    pub(super) fn lock(path: PathBuf) -> Result<Self, BrokerError> {
        check_directory(&path)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(with_suffix(&path, ".lock"))?;
        match lock.try_lock() {
            Ok(()) => Ok(Self { path, _lock: lock }),
            Err(TryLockError::WouldBlock) => Err(BrokerError::AlreadyRunning),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    pub(super) fn exists(&self) -> Result<bool, BrokerError> {
        match fs::symlink_metadata(&self.path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn load(&self) -> Result<Snapshot, BrokerError> {
        let bytes = fs::read(&self.path).map_err(|error| match error.kind() {
            ErrorKind::NotFound => BrokerError::StateMissing,
            _ => error.into(),
        })?;
        String::from_utf8(bytes)
            .ok()
            .and_then(|text| Snapshot::parse(&text))
            .ok_or(BrokerError::InvalidState)
    }

    /// Replaces the file atomically. After an error, the old or the new state is stored.
    pub(super) fn save(&self, snapshot: &Snapshot) -> std::io::Result<()> {
        let temporary = with_suffix(&self.path, ".tmp");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(snapshot.to_text().as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, &self.path)?;
        File::open(directory(&self.path))?.sync_all()
    }
}

impl Snapshot {
    fn to_text(&self) -> String {
        let mut text = format!(
            "{HEADER}\nnext_demand {}\nnext_generation {}\n",
            self.next_demand, self.next_generation
        );
        for (vm_id, (lease, devices)) in &self.leases {
            let Lease {
                generation, key, ..
            } = lease;
            let observed = if lease.observed { OBSERVED } else { UNOBSERVED };
            let devices = encode_devices(devices);
            text += &format!("lease {vm_id} {generation} {observed} {key} {devices}\n");
        }
        for device_id in &self.demanded {
            text += &format!("demanded {device_id}\n");
        }
        // Shows that no line is missing.
        text + "end\n"
    }

    fn parse(text: &str) -> Option<Self> {
        let mut snapshot = Self::default();
        for line in text.lines().skip(1) {
            match line.split(' ').collect::<Vec<_>>()[..] {
                ["next_demand", next] => snapshot.next_demand = next.parse().ok()?,
                ["next_generation", next] => snapshot.next_generation = next.parse().ok()?,
                ["lease", vm_id, generation, observed, key, devices] => {
                    let lease = Lease {
                        generation: generation.parse().ok()?,
                        key: LeaseKey::parse(key)?,
                        // The comparison below rejects any third word.
                        observed: observed == OBSERVED,
                    };
                    if lease.generation >= snapshot.next_generation {
                        return None;
                    }
                    let devices = parse_devices(devices)?;
                    snapshot
                        .leases
                        .insert(vm_id.parse().ok()?, (lease, devices));
                }
                ["demanded", device_id] => {
                    snapshot.demanded.insert(device_id.to_owned());
                }
                ["end"] => {}
                _ => return None,
            }
        }
        // Rejects truncation, repeated records, and anything else `save` never writes.
        (snapshot.to_text() == text).then_some(snapshot)
    }
}

/// Requires a directory in which no other unprivileged user can replace a file.
///
/// Its ancestors are not checked.
pub(super) fn check_directory(path: &Path) -> Result<(), BrokerError> {
    let directory = directory(path);
    let metadata = fs::symlink_metadata(directory)?;
    if metadata.is_dir()
        && metadata.uid() == nix::unistd::geteuid().as_raw()
        && metadata.mode() & 0o022 == 0
    {
        Ok(())
    } else {
        Err(BrokerError::UnsafeDirectory(directory.to_owned()))
    }
}

fn directory(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.into();
    name.push(suffix);
    name.into()
}
