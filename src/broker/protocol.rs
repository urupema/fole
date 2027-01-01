// SPDX-License-Identifier: BSD-3-Clause

//! Version 1 broker messages.
//!
//! A request is one ASCII line, `fole-broker/1 <verb> <arguments>`, followed by the
//! end of the stream. A reply is `ok ...` or `error <code>`. Fields are separated by
//! exactly one space and numbers are canonical decimal, so every message has one form.

use crate::device::{
    validate_device_assignments, validate_id, CheckpointOutcome, DeviceAssignment,
};

const VERSION: &str = "fole-broker/1";
/// Longest accepted request, including its line feed.
pub const MAX_REQUEST_BYTES: usize = 4096;

/// Names one launch attempt, so that a retry is told apart from a new attempt.
///
/// Create a fresh random key for each attempt to start the VM, also after a restart of the
/// launcher, and reuse it only to repeat that attempt's requests. A key that was reused for
/// another attempt would let a late [`Request::Abandon`] free the devices of a new VM.
///
/// It is an idempotency key, not a secret: authorization comes from the peer's UID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseKey(String);

impl LeaseKey {
    /// Creates a key from 128 bits of kernel randomness.
    pub fn random() -> std::io::Result<Self> {
        use std::io::Read;
        let mut bytes = [0; 16];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        Ok(Self(bytes.iter().map(|b| format!("{b:02x}")).collect()))
    }

    /// Accepts exactly 32 lowercase hexadecimal digits.
    pub fn parse(text: &str) -> Option<Self> {
        (text.len() == 32
            && text
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| Self(text.to_owned()))
    }
}

impl std::fmt::Display for LeaseKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// One operation. The role that may request it is given for each variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Launcher: claim the whole device set for a VM before starting it.
    ///
    /// With the key of the current lease, this is a retry and returns that lease. With
    /// another key and the same devices, it is a new launch attempt, and the broker asks
    /// its [`VmMonitor`](super::VmMonitor):
    ///
    /// - `Exited`: the new key and a new generation replace the old ones. The devices stay
    ///   held throughout, and messages of the earlier attempt no longer match.
    /// - `Running`: the lease of the running VM is returned, with *its* key. Adopt that VM
    ///   and start no other. **Start a VM only if the reply has the requested key.**
    /// - `Unknown`: refused with [`Refusal::VmMayBeRunning`].
    Reserve {
        vm_id: u64,
        key: LeaseKey,
        devices: Vec<DeviceAssignment>,
    },
    /// Launcher: give up the devices of a VM that ran and exited. Needs evidence of both.
    Release {
        vm_id: u64,
        key: LeaseKey,
        generation: u64,
    },
    /// Launcher: give up a lease under which the broker never saw the VM run.
    ///
    /// The launcher asserts that no process will be started under this lease any more.
    /// Needs evidence that none exists now.
    Abandon {
        vm_id: u64,
        key: LeaseKey,
        generation: u64,
    },
    /// Launcher: read the lease of the running VM, to adopt it after a restart.
    ///
    /// If the VM is absent, the reply is [`Reply::NoLease`] although its devices may still
    /// be held: reserve them with a fresh key. If that is uncertain, it is refused with
    /// [`Refusal::VmMayBeRunning`].
    Lease { vm_id: u64 },
    /// Launcher: ask whether the VM may continue. Repeat while the VM runs, because this
    /// is also how the broker observes that it runs.
    Poll { vm_id: u64, generation: u64 },
    /// Launcher: relay the guest's answer to a checkpoint request.
    Checkpoint {
        vm_id: u64,
        device_id: String,
        demand: u64,
        outcome: CheckpointOutcome,
    },
    /// Host demand: demand a device, whether or not a VM owns it.
    Demand { device_id: String, grace_ms: u64 },
    /// Host demand, host use, or adapter: read the state of a device.
    Status { device_id: String },
    /// Adapter: state that a demanded device is quiesced and safe for the host.
    ///
    /// Start examining the device only after [`Reply::AwaitingQuiescence`], and name the
    /// demand from that reply. No VM can get the device under that demand from then on.
    Confirm { device_id: String, demand: u64 },
    /// Host use: state that host use has ended and let one VM take the device.
    AllowTakeover {
        device_id: String,
        demand: u64,
        vm_id: u64,
    },
    /// Host use: state that host use has ended and free the device.
    End { device_id: String, demand: u64 },
}

/// A device under host demand that the guest may still checkpoint for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointRequest {
    pub device_id: String,
    pub demand: u64,
    /// Time left when the broker answered.
    pub remaining_ms: u64,
}

/// The answer to an accepted request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The change is recorded durably.
    Done,
    /// The VM has no lease, or it is not running and its lease cannot be adopted.
    NoLease,
    /// The VM holds these devices.
    Lease {
        /// Unique to this lease, unlike a key. A later lease has a larger one.
        generation: u64,
        /// Differs from the requested key if a running VM is to be adopted.
        key: LeaseKey,
        devices: Vec<DeviceAssignment>,
    },
    /// No device of the VM is demanded.
    Continue { generation: u64 },
    /// Ask the guest to save its work for these demands, then poll again.
    Checkpoint {
        generation: u64,
        requests: Vec<CheckpointRequest>,
    },
    /// Stop the VM of this lease now. Repeated until the lease is given up.
    Stop { generation: u64 },
    /// The host holds the device. `vm_id` is the VM that must exit first, if any.
    Demand { demand: u64, vm_id: Option<u64> },
    /// No VM or host holds the device.
    Free,
    /// A VM holds the device and the host has not demanded it.
    Assigned { vm_id: u64 },
    /// The host demanded the device and the VM still holds it.
    AwaitingVm { demand: u64, vm_id: u64 },
    /// No VM holds the demanded device. The adapter must confirm it.
    AwaitingQuiescence { demand: u64 },
    /// The host may use the device.
    HostReady { demand: u64 },
    /// The host ended its use and must not use the device. Only `vm_id` may reserve it.
    TakeoverAllowed { demand: u64, vm_id: u64 },
}

/// Why a request changed nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The request is not one well-formed version 1 message.
    Malformed,
    /// The peer's UID has no role.
    Unauthorized,
    /// The peer's roles do not allow this operation or this VM.
    Forbidden,
    /// The broker failed or could not save its state. A change may have been saved;
    /// no permission follows from the request.
    Unavailable,
    /// The device is not in the broker's inventory.
    UnknownDevice,
    /// The device is not reported as ready.
    DeviceNotReady,
    /// Another VM holds a requested device.
    DeviceBusy,
    /// The host holds a requested device and did not allow this takeover.
    HostReserved,
    /// The VM already has a lease with another device set.
    VmBusy,
    /// The VM has no lease.
    NoLease,
    /// The VM's lease has another key or generation.
    LeaseMismatch,
    /// Nothing proves that the VM exited, so its devices and its lease stay as they are.
    VmMayBeRunning,
    /// The broker never saw the VM run under this lease, so its absence proves no exit.
    /// Use [`Request::Abandon`] if it will not be started any more.
    VmNeverObserved,
    /// The broker saw the VM run under this lease. Use [`Request::Release`].
    VmWasObserved,
    /// The grace exceeds [`crate::device::MAX_CHECKPOINT_GRACE`].
    GraceTooLong,
    /// The device has no host demand, or a different one.
    DemandMismatch,
    /// The checkpoint window is over.
    CheckpointClosed,
    /// The adapter has not confirmed the device.
    HostNotReady,
}

impl Request {
    /// Parses one complete request, rejecting anything [`Self::encode`] would not produce.
    pub fn parse(bytes: &[u8]) -> Result<Self, Refusal> {
        Self::parse_fields(bytes)
            .filter(|request| request.encode().as_bytes() == bytes)
            .ok_or(Refusal::Malformed)
    }

    fn parse_fields(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_REQUEST_BYTES {
            return None;
        }
        let line = std::str::from_utf8(bytes).ok()?.strip_suffix('\n')?;
        let fields: Vec<&str> = line.strip_prefix(VERSION)?.split(' ').skip(1).collect();
        Some(match fields[..] {
            ["reserve", vm_id, key, devices] => Self::Reserve {
                vm_id: vm_id.parse().ok()?,
                key: LeaseKey::parse(key)?,
                devices: parse_devices(devices)?,
            },
            ["release", vm_id, key, generation] => Self::Release {
                vm_id: vm_id.parse().ok()?,
                key: LeaseKey::parse(key)?,
                generation: generation.parse().ok()?,
            },
            ["abandon", vm_id, key, generation] => Self::Abandon {
                vm_id: vm_id.parse().ok()?,
                key: LeaseKey::parse(key)?,
                generation: generation.parse().ok()?,
            },
            ["lease", vm_id] => Self::Lease {
                vm_id: vm_id.parse().ok()?,
            },
            ["poll", vm_id, generation] => Self::Poll {
                vm_id: vm_id.parse().ok()?,
                generation: generation.parse().ok()?,
            },
            ["checkpoint", vm_id, device_id, demand, outcome] => Self::Checkpoint {
                vm_id: vm_id.parse().ok()?,
                device_id: parse_id(device_id)?,
                demand: demand.parse().ok()?,
                outcome: match outcome {
                    "saved" => CheckpointOutcome::Saved,
                    "refused" => CheckpointOutcome::Refused,
                    _ => return None,
                },
            },
            ["demand", device_id, grace_ms] => Self::Demand {
                device_id: parse_id(device_id)?,
                grace_ms: grace_ms.parse().ok()?,
            },
            ["status", device_id] => Self::Status {
                device_id: parse_id(device_id)?,
            },
            ["confirm", device_id, demand] => Self::Confirm {
                device_id: parse_id(device_id)?,
                demand: demand.parse().ok()?,
            },
            ["allow-takeover", device_id, demand, vm_id] => Self::AllowTakeover {
                device_id: parse_id(device_id)?,
                demand: demand.parse().ok()?,
                vm_id: vm_id.parse().ok()?,
            },
            ["end", device_id, demand] => Self::End {
                device_id: parse_id(device_id)?,
                demand: demand.parse().ok()?,
            },
            _ => return None,
        })
    }

    /// Returns the wire form.
    pub fn encode(&self) -> String {
        let body = match self {
            Self::Reserve {
                vm_id,
                key,
                devices,
            } => format!("reserve {vm_id} {key} {}", encode_devices(devices)),
            Self::Release {
                vm_id,
                key,
                generation,
            } => format!("release {vm_id} {key} {generation}"),
            Self::Abandon {
                vm_id,
                key,
                generation,
            } => format!("abandon {vm_id} {key} {generation}"),
            Self::Lease { vm_id } => format!("lease {vm_id}"),
            Self::Poll { vm_id, generation } => format!("poll {vm_id} {generation}"),
            Self::Checkpoint {
                vm_id,
                device_id,
                demand,
                outcome,
            } => {
                let outcome = match outcome {
                    CheckpointOutcome::Saved => "saved",
                    CheckpointOutcome::Refused => "refused",
                };
                format!("checkpoint {vm_id} {device_id} {demand} {outcome}")
            }
            Self::Demand {
                device_id,
                grace_ms,
            } => format!("demand {device_id} {grace_ms}"),
            Self::Status { device_id } => format!("status {device_id}"),
            Self::Confirm { device_id, demand } => format!("confirm {device_id} {demand}"),
            Self::AllowTakeover {
                device_id,
                demand,
                vm_id,
            } => format!("allow-takeover {device_id} {demand} {vm_id}"),
            Self::End { device_id, demand } => format!("end {device_id} {demand}"),
        };
        format!("{VERSION} {body}\n")
    }
}

impl Reply {
    pub(super) fn encode_result(result: &Result<Self, Refusal>) -> String {
        match result {
            Ok(reply) => format!("ok {}\n", reply.encode()),
            Err(refusal) => format!("error {}\n", refusal.code()),
        }
    }

    /// Returns `None` for anything `encode_result` would not produce.
    pub(super) fn parse_result(bytes: &[u8]) -> Option<Result<Self, Refusal>> {
        let line = std::str::from_utf8(bytes).ok()?.strip_suffix('\n')?;
        let result = match line.split_once(' ')? {
            ("ok", reply) => Ok(Self::parse(reply)?),
            ("error", code) => Err(*Refusal::ALL.iter().find(|refusal| refusal.code() == code)?),
            _ => return None,
        };
        (Self::encode_result(&result).as_bytes() == bytes).then_some(result)
    }

    fn encode(&self) -> String {
        match self {
            Self::Done => "done".into(),
            Self::NoLease => "no-lease".into(),
            Self::Lease {
                generation,
                key,
                devices,
            } => format!("lease {generation} {key} {}", encode_devices(devices)),
            Self::Continue { generation } => format!("continue {generation}"),
            Self::Checkpoint {
                generation,
                requests,
            } => {
                let requests: Vec<String> = requests
                    .iter()
                    .map(|request| {
                        format!(
                            "{}:{}:{}",
                            request.device_id, request.demand, request.remaining_ms
                        )
                    })
                    .collect();
                format!("checkpoint {generation} {}", requests.join(","))
            }
            Self::Stop { generation } => format!("stop {generation}"),
            Self::Demand {
                demand,
                vm_id: Some(vm_id),
            } => format!("demand {demand} {vm_id}"),
            Self::Demand {
                demand,
                vm_id: None,
            } => format!("demand {demand} idle"),
            Self::Free => "free".into(),
            Self::Assigned { vm_id } => format!("assigned {vm_id}"),
            Self::AwaitingVm { demand, vm_id } => format!("awaiting-vm {demand} {vm_id}"),
            Self::AwaitingQuiescence { demand } => format!("awaiting-quiescence {demand}"),
            Self::HostReady { demand } => format!("host-ready {demand}"),
            Self::TakeoverAllowed { demand, vm_id } => {
                format!("takeover-allowed {demand} {vm_id}")
            }
        }
    }

    fn parse(text: &str) -> Option<Self> {
        let fields: Vec<&str> = text.split(' ').collect();
        Some(match fields[..] {
            ["done"] => Self::Done,
            ["no-lease"] => Self::NoLease,
            ["lease", generation, key, devices] => Self::Lease {
                generation: generation.parse().ok()?,
                key: LeaseKey::parse(key)?,
                devices: parse_devices(devices)?,
            },
            ["continue", generation] => Self::Continue {
                generation: generation.parse().ok()?,
            },
            ["checkpoint", generation, requests] => Self::Checkpoint {
                generation: generation.parse().ok()?,
                requests: requests
                    .split(',')
                    .map(|request| {
                        let mut fields = request.splitn(3, ':');
                        Some(CheckpointRequest {
                            device_id: parse_id(fields.next()?)?,
                            demand: fields.next()?.parse().ok()?,
                            remaining_ms: fields.next()?.parse().ok()?,
                        })
                    })
                    .collect::<Option<_>>()?,
            },
            ["stop", generation] => Self::Stop {
                generation: generation.parse().ok()?,
            },
            ["demand", demand, "idle"] => Self::Demand {
                demand: demand.parse().ok()?,
                vm_id: None,
            },
            ["demand", demand, vm_id] => Self::Demand {
                demand: demand.parse().ok()?,
                vm_id: Some(vm_id.parse().ok()?),
            },
            ["free"] => Self::Free,
            ["assigned", vm_id] => Self::Assigned {
                vm_id: vm_id.parse().ok()?,
            },
            ["awaiting-vm", demand, vm_id] => Self::AwaitingVm {
                demand: demand.parse().ok()?,
                vm_id: vm_id.parse().ok()?,
            },
            ["awaiting-quiescence", demand] => Self::AwaitingQuiescence {
                demand: demand.parse().ok()?,
            },
            ["host-ready", demand] => Self::HostReady {
                demand: demand.parse().ok()?,
            },
            ["takeover-allowed", demand, vm_id] => Self::TakeoverAllowed {
                demand: demand.parse().ok()?,
                vm_id: vm_id.parse().ok()?,
            },
            _ => return None,
        })
    }
}

impl Refusal {
    const ALL: [Self; 18] = [
        Self::Malformed,
        Self::Unauthorized,
        Self::Forbidden,
        Self::Unavailable,
        Self::UnknownDevice,
        Self::DeviceNotReady,
        Self::DeviceBusy,
        Self::HostReserved,
        Self::VmBusy,
        Self::NoLease,
        Self::LeaseMismatch,
        Self::VmMayBeRunning,
        Self::VmNeverObserved,
        Self::VmWasObserved,
        Self::GraceTooLong,
        Self::DemandMismatch,
        Self::CheckpointClosed,
        Self::HostNotReady,
    ];

    /// Returns the wire code.
    pub fn code(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::Unavailable => "unavailable",
            Self::UnknownDevice => "unknown-device",
            Self::DeviceNotReady => "device-not-ready",
            Self::DeviceBusy => "device-busy",
            Self::HostReserved => "host-reserved",
            Self::VmBusy => "vm-busy",
            Self::NoLease => "no-lease",
            Self::LeaseMismatch => "lease-mismatch",
            Self::VmMayBeRunning => "vm-may-be-running",
            Self::VmNeverObserved => "vm-never-observed",
            Self::VmWasObserved => "vm-was-observed",
            Self::GraceTooLong => "grace-too-long",
            Self::DemandMismatch => "demand-mismatch",
            Self::CheckpointClosed => "checkpoint-closed",
            Self::HostNotReady => "host-not-ready",
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for Refusal {}

fn parse_id(text: &str) -> Option<String> {
    validate_id(text).ok()?;
    Some(text.to_owned())
}

/// Parses `<device>=<guest device>[,...]` with at least one device.
pub(super) fn parse_devices(text: &str) -> Option<Vec<DeviceAssignment>> {
    let devices: Vec<DeviceAssignment> = text
        .split(',')
        .map(|entry| {
            let (device_id, guest_device_id) = entry.split_once('=')?;
            Some(DeviceAssignment {
                device_id: device_id.to_owned(),
                guest_device_id: guest_device_id.to_owned(),
            })
        })
        .collect::<Option<_>>()?;
    validate_device_assignments(&devices).ok()?;
    Some(devices)
}

pub(super) fn encode_devices(devices: &[DeviceAssignment]) -> String {
    let devices: Vec<String> = devices
        .iter()
        .map(|device| format!("{}={}", device.device_id, device.guest_device_id))
        .collect();
    devices.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reply_and_refusal_has_one_wire_form() {
        let mut results: Vec<Result<Reply, Refusal>> = Refusal::ALL.into_iter().map(Err).collect();
        for reply in [
            "done",
            "no-lease",
            "lease 4 0123456789abcdef0123456789abcdef gpu0=g0,gpu1=g1",
            "continue 4",
            "checkpoint 4 gpu0:1:5000,gpu1:2:0",
            "stop 4",
            "demand 3 idle",
            "demand 3 1",
            "free",
            "assigned 1",
            "awaiting-vm 3 1",
            "awaiting-quiescence 3",
            "host-ready 3",
            "takeover-allowed 3 1",
        ] {
            let result = Reply::parse_result(format!("ok {reply}\n").as_bytes());
            results.push(result.unwrap_or_else(|| panic!("rejected {reply:?}")));
        }
        for result in results {
            let line = Reply::encode_result(&result);
            assert_eq!(Reply::parse_result(line.as_bytes()), Some(result));
        }
        for damaged in [
            "",
            "ok done",
            "ok  done\n",
            "ok granted\n",
            "error x\n",
            "ok host-ready 03\n",
            "ok takeover-allowed 3\n",
            "ok stop\n",
        ] {
            assert_eq!(Reply::parse_result(damaged.as_bytes()), None);
        }
    }
}
