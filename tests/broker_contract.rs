// SPDX-License-Identifier: BSD-3-Clause

//! The device broker over its real socket, and its rules for several UIDs.
#![cfg(target_os = "linux")]

use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, Barrier, Mutex,
    },
    thread,
    time::Duration,
};

use fole::{
    broker::{
        Broker, BrokerClient, BrokerError, BrokerServer, ClientError, LeaseKey, PeerPolicy,
        PolicyError, Refusal, Reply, Request, Role, VmEvidence, VmMonitor,
    },
    device::{CheckpointOutcome, DeviceAssignment, DeviceDescriptor, DeviceHealth},
};

// UIDs of the simulated peers for `Broker::handle`.
const TRAINING: u32 = 2001;
const DESKTOP: u32 = 2002;
const HOST_DEMAND: u32 = 2003;
const ADAPTER: u32 = 2004;
const HOST_USE: u32 = 2005;
const TRAINING_VM: u64 = 1;
const DESKTOP_VM: u64 = 2;

/// What the broker's own observer knows about each VM. Absent means unknown.
#[derive(Clone, Default)]
struct Vms(Arc<Mutex<BTreeMap<u64, VmEvidence>>>);

impl Vms {
    fn set(&self, vm_id: u64, evidence: VmEvidence) {
        self.0.lock().unwrap().insert(vm_id, evidence);
    }
}

impl VmMonitor for Vms {
    fn evidence(&mut self, vm_id: u64) -> VmEvidence {
        let vms = self.0.lock().unwrap();
        vms.get(&vm_id).copied().unwrap_or(VmEvidence::Unknown)
    }
}

/// A private directory with the broker's files, removed on drop.
struct Host {
    root: PathBuf,
    vms: Vms,
}

impl Host {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("fole-broker-{}-{number}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            root,
            vms: Vms::default(),
        }
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn socket(&self) -> PathBuf {
        self.root.join("socket")
    }

    fn uid(&self) -> u32 {
        fs::metadata(&self.root).unwrap().uid()
    }

    fn initialize(&self, policy: PeerPolicy) -> Result<Broker, BrokerError> {
        let monitor = Box::new(self.vms.clone());
        Broker::initialize(self.state(), policy, inventory(), monitor)
    }

    fn recover(&self) -> Result<Broker, BrokerError> {
        let monitor = Box::new(self.vms.clone());
        Broker::recover(self.state(), separate_peers(), inventory(), monitor)
    }

    /// Gives this process every role, because a test cannot change its UID.
    fn serve(&self) -> BrokerServer {
        let mut policy = PeerPolicy::default();
        for role in [
            Role::Launcher { vm_id: TRAINING_VM },
            Role::Launcher { vm_id: DESKTOP_VM },
            Role::HostDemand,
            Role::HostUse,
            Role::Adapter,
        ] {
            policy = policy.allow(self.uid(), role).unwrap();
        }
        self.serve_with(policy)
    }

    fn serve_with(&self, policy: PeerPolicy) -> BrokerServer {
        BrokerServer::start(Arc::new(self.initialize(policy).unwrap()), self.socket()).unwrap()
    }

    fn client(&self) -> BrokerClient {
        BrokerClient::new(self.socket(), self.uid())
    }

    fn send_raw(&self, bytes: &[u8]) -> String {
        let mut stream = UnixStream::connect(self.socket()).unwrap();
        stream.write_all(bytes).unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn inventory() -> Vec<DeviceDescriptor> {
    ["gpu0", "gpu1"]
        .map(|device_id| DeviceDescriptor {
            device_id: device_id.into(),
            health: DeviceHealth::Ready,
        })
        .into()
}

fn separate_peers() -> PeerPolicy {
    PeerPolicy::default()
        .allow(TRAINING, Role::Launcher { vm_id: TRAINING_VM })
        .and_then(|policy| policy.allow(DESKTOP, Role::Launcher { vm_id: DESKTOP_VM }))
        .and_then(|policy| policy.allow(HOST_DEMAND, Role::HostDemand))
        .and_then(|policy| policy.allow(HOST_USE, Role::HostUse))
        .and_then(|policy| policy.allow(ADAPTER, Role::Adapter))
        .unwrap()
}

fn key(digit: char) -> LeaseKey {
    LeaseKey::parse(&digit.to_string().repeat(32)).unwrap()
}

fn reserve(vm_id: u64, digit: char, devices: &[&str]) -> Request {
    Request::Reserve {
        vm_id,
        key: key(digit),
        devices: devices
            .iter()
            .map(|device| DeviceAssignment {
                device_id: (*device).into(),
                guest_device_id: format!("guest-{device}"),
            })
            .collect(),
    }
}

fn release(vm_id: u64, digit: char, generation: u64) -> Request {
    Request::Release {
        vm_id,
        key: key(digit),
        generation,
    }
}

fn abandon(vm_id: u64, digit: char, generation: u64) -> Request {
    Request::Abandon {
        vm_id,
        key: key(digit),
        generation,
    }
}

fn poll(vm_id: u64, generation: u64) -> Request {
    Request::Poll { vm_id, generation }
}

/// Reserves for the training VM and returns the generation of the lease.
fn train(broker: &Broker, digit: char) -> u64 {
    match broker.handle(TRAINING, &reserve(TRAINING_VM, digit, &["gpu0"])) {
        Ok(Reply::Lease { generation, .. }) => generation,
        other => panic!("no lease: {other:?}"),
    }
}

/// Lets the broker see the training VM run, and then exit.
fn run_and_exit(host: &Host, broker: &Broker, generation: u64) {
    host.vms.set(TRAINING_VM, VmEvidence::Running);
    broker
        .handle(TRAINING, &poll(TRAINING_VM, generation))
        .unwrap();
    host.vms.set(TRAINING_VM, VmEvidence::Exited);
}

/// Demands the idle gpu0 and has the adapter confirm it.
fn host_ready_gpu0(broker: &Broker) -> u64 {
    let demand = demand_gpu0(broker, 0);
    broker.handle(ADAPTER, &confirm(demand)).unwrap();
    demand
}

fn demand_gpu0(broker: &Broker, grace_ms: u64) -> u64 {
    let request = Request::Demand {
        device_id: "gpu0".into(),
        grace_ms,
    };
    match broker.handle(HOST_DEMAND, &request) {
        Ok(Reply::Demand { demand, .. }) => demand,
        other => panic!("no demand: {other:?}"),
    }
}

fn status(broker: &Broker, device: &str) -> Reply {
    let device_id = device.into();
    broker
        .handle(HOST_DEMAND, &Request::Status { device_id })
        .unwrap()
}

fn confirm(demand: u64) -> Request {
    Request::Confirm {
        device_id: "gpu0".into(),
        demand,
    }
}

fn allow_takeover(demand: u64, vm_id: u64) -> Request {
    Request::AllowTakeover {
        device_id: "gpu0".into(),
        demand,
        vm_id,
    }
}

fn end(demand: u64) -> Request {
    Request::End {
        device_id: "gpu0".into(),
        demand,
    }
}

fn is_lease(result: &Result<Reply, Refusal>) -> bool {
    matches!(result, Ok(Reply::Lease { .. }))
}

// --- Identity and roles ---

#[test]
fn a_peer_uid_without_a_role_is_refused_over_the_socket() {
    let host = Host::new();
    let other = PeerPolicy::default()
        .allow(host.uid() + 1, Role::Launcher { vm_id: TRAINING_VM })
        .unwrap();
    let _server = host.serve_with(other);

    let result = host.client().request(&reserve(TRAINING_VM, 'a', &["gpu0"]));

    assert!(matches!(
        result,
        Err(ClientError::Refused(Refusal::Unauthorized))
    ));
    assert!(!fs::read_to_string(host.state()).unwrap().contains("gpu0"));
}

#[test]
fn an_identity_claimed_in_the_request_is_not_accepted() {
    let host = Host::new();
    let _server = host.serve_with(separate_peers());

    let reply = host.send_raw(b"fole-broker/1 uid=2003 demand gpu0 0\n");

    assert_eq!(reply, "error unauthorized\n");
}

#[test]
fn a_role_is_enforced_for_the_kernel_reported_uid() {
    let host = Host::new();
    let launcher_only = PeerPolicy::default()
        .allow(host.uid(), Role::Launcher { vm_id: TRAINING_VM })
        .unwrap();
    let _server = host.serve_with(launcher_only);
    let client = host.client();

    let demand = client.request(&Request::Demand {
        device_id: "gpu0".into(),
        grace_ms: 0,
    });
    assert!(matches!(
        demand,
        Err(ClientError::Refused(Refusal::Forbidden))
    ));
    client
        .request(&reserve(TRAINING_VM, 'a', &["gpu0"]))
        .unwrap();
}

#[test]
fn every_operation_is_forbidden_to_every_other_role() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let device_id = || "gpu0".to_owned();
    let cases = [
        (reserve(TRAINING_VM, 'a', &["gpu0"]), vec![TRAINING]),
        (release(TRAINING_VM, 'a', 0), vec![TRAINING]),
        (abandon(TRAINING_VM, 'a', 0), vec![TRAINING]),
        (Request::Lease { vm_id: TRAINING_VM }, vec![TRAINING]),
        (poll(TRAINING_VM, 0), vec![TRAINING]),
        (
            Request::Checkpoint {
                vm_id: TRAINING_VM,
                device_id: device_id(),
                demand: 0,
                outcome: CheckpointOutcome::Saved,
            },
            vec![TRAINING],
        ),
        (
            Request::Demand {
                device_id: device_id(),
                grace_ms: 0,
            },
            vec![HOST_DEMAND],
        ),
        (
            Request::Status {
                device_id: device_id(),
            },
            vec![HOST_DEMAND, HOST_USE, ADAPTER],
        ),
        (confirm(0), vec![ADAPTER]),
        (allow_takeover(0, DESKTOP_VM), vec![HOST_USE]),
        (end(0), vec![HOST_USE]),
    ];
    for (request, allowed) in cases {
        for uid in [TRAINING, DESKTOP, HOST_DEMAND, HOST_USE, ADAPTER] {
            let refused = broker.handle(uid, &request) == Err(Refusal::Forbidden);
            assert_eq!(refused, !allowed.contains(&uid), "{uid}: {request:?}");
        }
        for uid in [0, 9999] {
            assert_eq!(broker.handle(uid, &request), Err(Refusal::Unauthorized));
        }
    }
}

/// Asserts that the demand principal can neither end the host's use of gpu0 nor give it
/// to a VM, and that trying leaves the device as it was.
fn assert_demand_role_cannot_finish(broker: &Broker, demand: u64) {
    let before = status(broker, "gpu0");
    for vm_id in [TRAINING_VM, DESKTOP_VM] {
        assert_eq!(
            broker.handle(HOST_DEMAND, &allow_takeover(demand, vm_id)),
            Err(Refusal::Forbidden)
        );
    }
    assert_eq!(
        broker.handle(HOST_DEMAND, &end(demand)),
        Err(Refusal::Forbidden)
    );
    assert_eq!(status(broker, "gpu0"), before);
}

#[test]
fn the_demand_role_cannot_end_host_use_or_allow_a_takeover() {
    for takeover in [false, true] {
        let host = Host::new();
        let broker = host.initialize(separate_peers()).unwrap();
        let demand = demand_gpu0(&broker, 0);
        assert_eq!(
            status(&broker, "gpu0"),
            Reply::AwaitingQuiescence { demand }
        );
        assert_demand_role_cannot_finish(&broker, demand);

        // Only the role protects a confirmed device: the ledger would now permit both.
        broker.handle(ADAPTER, &confirm(demand)).unwrap();
        assert_eq!(status(&broker, "gpu0"), Reply::HostReady { demand });
        assert_demand_role_cannot_finish(&broker, demand);

        let (request, after) = if takeover {
            let vm_id = DESKTOP_VM;
            (
                allow_takeover(demand, vm_id),
                Reply::TakeoverAllowed { demand, vm_id },
            )
        } else {
            (end(demand), Reply::Free)
        };
        assert_eq!(broker.handle(HOST_USE, &request), Ok(Reply::Done));
        assert_eq!(status(&broker, "gpu0"), after);
    }
}

#[test]
fn the_demand_role_is_enforced_for_the_kernel_reported_uid() {
    let host = Host::new();
    let policy = PeerPolicy::default()
        .allow(host.uid(), Role::HostDemand)
        .and_then(|policy| policy.allow(host.uid() + 1, Role::Adapter))
        .unwrap();
    let broker = Arc::new(host.initialize(policy).unwrap());
    let _server = BrokerServer::start(Arc::clone(&broker), host.socket()).unwrap();

    assert_eq!(
        host.send_raw(b"fole-broker/1 demand gpu0 0\n"),
        "ok demand 0 idle\n"
    );
    for state in ["awaiting-quiescence", "host-ready"] {
        for request in ["end gpu0 0", "allow-takeover gpu0 0 2", "confirm gpu0 0"] {
            assert_eq!(
                host.send_raw(format!("fole-broker/1 {request}\n").as_bytes()),
                "error forbidden\n",
                "{state}: {request}"
            );
        }
        assert_eq!(
            host.send_raw(b"fole-broker/1 status gpu0\n"),
            format!("ok {state} 0\n")
        );
        // A test cannot change its UID, so the adapter skips the socket.
        broker.handle(host.uid() + 1, &confirm(0)).unwrap();
    }
}

#[test]
fn the_host_use_role_is_enforced_for_the_kernel_reported_uid() {
    let host = Host::new();
    let other = host.uid() + 1;
    let policy = PeerPolicy::default()
        .allow(host.uid(), Role::HostUse)
        .and_then(|policy| policy.allow(other, Role::HostDemand))
        .and_then(|policy| policy.allow(other, Role::Adapter))
        .unwrap();
    let broker = Arc::new(host.initialize(policy).unwrap());
    let _server = BrokerServer::start(Arc::clone(&broker), host.socket()).unwrap();
    for request in ["demand gpu0 0", "confirm gpu0 0"] {
        assert_eq!(
            host.send_raw(format!("fole-broker/1 {request}\n").as_bytes()),
            "error forbidden\n"
        );
    }
    let demand = Request::Demand {
        device_id: "gpu0".into(),
        grace_ms: 0,
    };
    broker.handle(other, &demand).unwrap();
    broker.handle(other, &confirm(0)).unwrap();

    // It learns the identity from the status, since another peer sent the demand.
    for (request, reply) in [
        ("status gpu0", "ok host-ready 0\n"),
        ("allow-takeover gpu0 0 2", "ok done\n"),
        ("status gpu0", "ok takeover-allowed 0 2\n"),
        ("end gpu0 0", "ok done\n"),
        ("status gpu0", "ok free\n"),
    ] {
        assert_eq!(
            host.send_raw(format!("fole-broker/1 {request}\n").as_bytes()),
            reply
        );
    }
}

#[test]
fn a_policy_rejects_ambiguous_identities() {
    let launcher = Role::Launcher { vm_id: TRAINING_VM };
    // The kernel reports 65534 for every UID it cannot map.
    for uid in [65534, u32::MAX] {
        assert_eq!(
            PeerPolicy::default().allow(uid, launcher).unwrap_err(),
            PolicyError::UnmappedUid(uid)
        );
    }
    assert_eq!(
        separate_peers().allow(DESKTOP, launcher).unwrap_err(),
        PolicyError::VmAlreadyGranted(TRAINING_VM)
    );
}

#[test]
fn a_client_sends_nothing_to_a_broker_with_another_uid() {
    let host = Host::new();
    let listener = UnixListener::bind(host.socket()).unwrap();
    let received = thread::spawn(move || {
        let mut bytes = Vec::new();
        let (mut stream, _) = listener.accept().unwrap();
        stream.read_to_end(&mut bytes).unwrap();
        bytes
    });

    let result = BrokerClient::new(host.socket(), host.uid() + 1).request(&reserve(
        TRAINING_VM,
        'a',
        &["gpu0"],
    ));

    assert!(matches!(result, Err(ClientError::UntrustedBroker { uid }) if uid == host.uid()));
    assert_eq!(received.join().unwrap(), b"");
}

// --- Malformed requests ---

#[test]
fn malformed_requests_change_nothing() {
    let host = Host::new();
    let _server = host.serve();
    let before = fs::read_to_string(host.state()).unwrap();
    let hex = "a".repeat(32);
    let valid = format!("fole-broker/1 reserve 1 {hex} gpu0=g0\n");
    let mut cases: Vec<Vec<u8>> = [
        String::new(),
        "\n".into(),
        "fole-broker/1\n".into(),
        "fole-broker/1 \n".into(),
        "fole-broker/1 unknown\n".into(),
        valid.replace("/1", "/2"),
        valid.trim_end().into(),
        valid.replace('\n', "\r\n"),
        valid.replace(" reserve", "  reserve"),
        valid.replace('\n', " \n"),
        valid.replace('\n', " extra\n"),
        format!("{valid}{valid}"),
        valid.replace("reserve 1", "reserve 01"),
        valid.replace("reserve 1", "reserve +1"),
        valid.replace("reserve 1", "reserve -1"),
        valid.replace("reserve 1", "reserve 18446744073709551616"),
        valid.replace(&hex, &hex[1..]),
        valid.replace(&hex, &hex.to_uppercase()),
        valid.replace("gpu0=g0", ""),
        valid.replace("gpu0=g0", "gpu0"),
        valid.replace("gpu0=g0", "gpu0="),
        valid.replace("gpu0=g0", "gpu0=g0,"),
        valid.replace("gpu0=g0", "gpu0=g0=g1"),
        valid.replace("gpu0=g0", "gpu0=g0,gpu0=g1"),
        valid.replace("gpu0=g0", "gpu0=g0,gpu1=g0"),
        valid.replace("gpu0=g0", "../gpu0=g0"),
        format!("fole-broker/1 release 1 {hex}\n"),
        format!("fole-broker/1 abandon 1 {hex}\n"),
        "fole-broker/1 poll 1\n".into(),
        "fole-broker/1 demand gpu0\n".into(),
        "fole-broker/1 demand gpu0 1.5\n".into(),
        "fole-broker/1 checkpoint 1 gpu0 0 maybe\n".into(),
        format!("{}{}\n", valid.trim_end(), "x".repeat(4096)),
    ]
    .map(String::into_bytes)
    .into();
    cases.push(b"fole-broker/1 demand gpu\xff 0\n".to_vec());
    cases.push(b"fole-broker/1 demand gpu0\0 0\n".to_vec());

    for case in cases {
        let shown = String::from_utf8_lossy(&case).into_owned();
        assert_eq!(host.send_raw(&case), "error malformed\n", "{shown:?}");
    }
    assert_eq!(fs::read_to_string(host.state()).unwrap(), before);
    assert!(host.send_raw(valid.as_bytes()).starts_with("ok lease "));
}

#[test]
fn every_request_has_one_wire_form() {
    let device_id = || "gpu0".to_owned();
    for (request, wire) in [
        (
            reserve(1, 'a', &["gpu0", "gpu1"]),
            format!(
                "reserve 1 {} gpu0=guest-gpu0,gpu1=guest-gpu1",
                "a".repeat(32)
            ),
        ),
        (
            release(1, 'b', 5),
            format!("release 1 {} 5", "b".repeat(32)),
        ),
        (
            abandon(1, 'b', 5),
            format!("abandon 1 {} 5", "b".repeat(32)),
        ),
        (Request::Lease { vm_id: 1 }, "lease 1".into()),
        (poll(1, 5), "poll 1 5".into()),
        (
            Request::Checkpoint {
                vm_id: 1,
                device_id: device_id(),
                demand: 7,
                outcome: CheckpointOutcome::Refused,
            },
            "checkpoint 1 gpu0 7 refused".into(),
        ),
        (
            Request::Demand {
                device_id: device_id(),
                grace_ms: 5000,
            },
            "demand gpu0 5000".into(),
        ),
        (
            Request::Status {
                device_id: device_id(),
            },
            "status gpu0".into(),
        ),
        (confirm(7), "confirm gpu0 7".into()),
        (allow_takeover(7, 2), "allow-takeover gpu0 7 2".into()),
        (end(7), "end gpu0 7".into()),
    ] {
        let line = format!("fole-broker/1 {wire}\n");
        assert_eq!(request.encode(), line);
        assert_eq!(Request::parse(line.as_bytes()), Ok(request));
    }
}

#[test]
fn a_client_does_not_send_a_request_that_would_be_malformed() {
    let host = Host::new();
    let _server = host.serve();

    let result = host.client().request(&Request::Status {
        device_id: "gpu0\nfole-broker/1 end".into(),
    });

    assert!(matches!(result, Err(ClientError::InvalidRequest)));
}

// --- Reservation, duplicates, and atomicity ---

#[test]
fn a_reservation_is_all_or_nothing() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    assert!(is_lease(
        &broker.handle(TRAINING, &reserve(TRAINING_VM, 'a', &["gpu1"]))
    ));

    for (devices, refusal) in [
        (["gpu0", "gpu1"], Refusal::DeviceBusy),
        (["gpu0", "gpu9"], Refusal::UnknownDevice),
    ] {
        let result = broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'b', &devices));
        assert_eq!(result, Err(refusal));
        assert_eq!(status(&broker, "gpu0"), Reply::Free);
    }
    broker.set_health("gpu0", DeviceHealth::Unknown).unwrap();
    assert_eq!(
        broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'b', &["gpu0"])),
        Err(Refusal::DeviceNotReady)
    );
}

#[test]
fn a_retry_returns_the_same_lease_but_another_device_set_is_refused() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let request = reserve(TRAINING_VM, 'a', &["gpu0"]);
    let first = broker.handle(TRAINING, &request);
    assert!(is_lease(&first));

    for evidence in [VmEvidence::Unknown, VmEvidence::Exited, VmEvidence::Running] {
        host.vms.set(TRAINING_VM, evidence);
        assert_eq!(broker.handle(TRAINING, &request), first);
        for digit in ['a', 'b'] {
            let other = reserve(TRAINING_VM, digit, &["gpu0", "gpu1"]);
            assert_eq!(broker.handle(TRAINING, &other), Err(Refusal::VmBusy));
        }
    }
    assert_eq!(status(&broker, "gpu1"), Reply::Free);
}

// --- New launch attempts and adoption ---

#[test]
fn a_delayed_abandon_cannot_free_the_lease_of_a_new_launch_attempt() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let old = train(&broker, 'a');
    // The launcher sent this and died. The broker has not read it yet.
    let delayed = abandon(TRAINING_VM, 'a', old);
    let held = Reply::Assigned { vm_id: TRAINING_VM };

    // The restarted launcher sees no QEMU and reserves for a new attempt.
    host.vms.set(TRAINING_VM, VmEvidence::Exited);
    let new = train(&broker, 'b');
    assert!(new > old);

    // Its QEMU is not visible yet, so only the lease can refuse the old message.
    assert_eq!(
        broker.handle(TRAINING, &delayed),
        Err(Refusal::LeaseMismatch)
    );
    assert_eq!(status(&broker, "gpu0"), held);
    // A retry within the new attempt changes nothing.
    assert_eq!(train(&broker, 'b'), new);

    // The new lease was saved.
    drop(broker);
    let broker = host.recover().unwrap();
    assert_eq!(
        broker.handle(TRAINING, &delayed),
        Err(Refusal::LeaseMismatch)
    );
    assert_eq!(status(&broker, "gpu0"), held);
    run_and_exit(&host, &broker, new);
    assert_eq!(
        broker.handle(TRAINING, &release(TRAINING_VM, 'b', new)),
        Ok(Reply::Done)
    );
}

#[test]
fn a_new_attempt_does_not_inherit_that_the_vm_was_seen_running() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let old = train(&broker, 'a');
    run_and_exit(&host, &broker, old);

    let new = train(&broker, 'b');

    assert_eq!(
        broker.handle(TRAINING, &release(TRAINING_VM, 'a', old)),
        Err(Refusal::LeaseMismatch)
    );
    assert_eq!(
        broker.handle(TRAINING, &release(TRAINING_VM, 'b', new)),
        Err(Refusal::VmNeverObserved)
    );
    assert_eq!(
        broker.handle(TRAINING, &abandon(TRAINING_VM, 'b', new)),
        Ok(Reply::Done)
    );
}

#[test]
fn a_restarted_launcher_adopts_the_lease_of_a_running_vm() {
    for request in [
        Request::Lease { vm_id: TRAINING_VM },
        reserve(TRAINING_VM, 'b', &["gpu0"]),
    ] {
        let host = Host::new();
        let broker = host.initialize(separate_peers()).unwrap();
        let first = broker.handle(TRAINING, &reserve(TRAINING_VM, 'a', &["gpu0"]));
        assert!(is_lease(&first));
        host.vms.set(TRAINING_VM, VmEvidence::Running);

        // The key and generation of the running VM, not those of a new attempt.
        assert_eq!(broker.handle(TRAINING, &request), first);

        // The adoption itself is the observation that the release needs.
        host.vms.set(TRAINING_VM, VmEvidence::Exited);
        assert_eq!(
            broker.handle(TRAINING, &release(TRAINING_VM, 'a', 0)),
            Ok(Reply::Done)
        );
    }
}

#[test]
fn a_new_attempt_is_refused_while_the_vm_may_be_running() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let generation = train(&broker, 'a');
    host.vms.set(TRAINING_VM, VmEvidence::Unknown);
    let before = fs::read_to_string(host.state()).unwrap();

    for request in [
        reserve(TRAINING_VM, 'b', &["gpu0"]),
        Request::Lease { vm_id: TRAINING_VM },
    ] {
        assert_eq!(
            broker.handle(TRAINING, &request),
            Err(Refusal::VmMayBeRunning)
        );
    }

    assert_eq!(fs::read_to_string(host.state()).unwrap(), before);
    assert_eq!(train(&broker, 'a'), generation);
}

#[test]
fn the_lease_of_an_absent_vm_is_not_shown_but_stays_held() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let lease = Request::Lease { vm_id: TRAINING_VM };
    // Without a lease, there is nothing to be uncertain about.
    assert_eq!(broker.handle(TRAINING, &lease), Ok(Reply::NoLease));
    train(&broker, 'a');
    host.vms.set(TRAINING_VM, VmEvidence::Exited);

    assert_eq!(broker.handle(TRAINING, &lease), Ok(Reply::NoLease));

    assert_eq!(
        status(&broker, "gpu0"),
        Reply::Assigned { vm_id: TRAINING_VM }
    );
}

#[test]
fn a_new_attempt_does_not_lift_a_host_demand() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    train(&broker, 'a');
    let demand = demand_gpu0(&broker, 0);
    host.vms.set(TRAINING_VM, VmEvidence::Exited);

    let generation = train(&broker, 'b');

    // The launcher learns this before it starts QEMU, and can still give up the lease.
    assert_eq!(
        broker.handle(TRAINING, &poll(TRAINING_VM, generation)),
        Ok(Reply::Stop { generation })
    );
    broker
        .handle(TRAINING, &abandon(TRAINING_VM, 'b', generation))
        .unwrap();
    assert_eq!(
        status(&broker, "gpu0"),
        Reply::AwaitingQuiescence { demand }
    );
}

#[test]
fn a_late_release_or_abandon_cannot_free_a_newer_lease() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let first = train(&broker, 'a');
    run_and_exit(&host, &broker, first);
    let old = release(TRAINING_VM, 'a', first);
    assert_eq!(broker.handle(TRAINING, &old), Ok(Reply::Done));
    assert_eq!(broker.handle(TRAINING, &old), Err(Refusal::NoLease));

    // The same key again: only the generation tells the leases apart.
    let second = train(&broker, 'a');
    assert!(second > first);
    let stale = [
        old,
        abandon(TRAINING_VM, 'a', first),
        release(TRAINING_VM, 'b', second),
        abandon(TRAINING_VM, 'b', second),
        release(TRAINING_VM, 'a', second + 1),
        poll(TRAINING_VM, first),
    ];
    let refuse_all = || {
        for request in &stale {
            assert_eq!(
                broker.handle(TRAINING, request),
                Err(Refusal::LeaseMismatch),
                "{request:?}"
            );
        }
    };
    // Before the new VM was seen, and after it ran and exited.
    refuse_all();
    run_and_exit(&host, &broker, second);
    refuse_all();
    assert_eq!(
        status(&broker, "gpu0"),
        Reply::Assigned { vm_id: TRAINING_VM }
    );
}

#[test]
fn a_restart_does_not_reuse_a_generation() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let first = train(&broker, 'a');
    run_and_exit(&host, &broker, first);
    broker
        .handle(TRAINING, &release(TRAINING_VM, 'a', first))
        .unwrap();
    drop(broker);

    let broker = host.recover().unwrap();

    assert!(train(&broker, 'a') > first);
}

// --- A VM that may live keeps its devices ---

#[test]
fn a_release_needs_evidence_that_the_vm_exited() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    broker
        .handle(TRAINING, &reserve(TRAINING_VM, 'a', &["gpu0"]))
        .unwrap();

    for evidence in [VmEvidence::Unknown, VmEvidence::Running] {
        host.vms.set(TRAINING_VM, evidence);
        assert_eq!(
            broker.handle(TRAINING, &release(TRAINING_VM, 'a', 0)),
            Err(Refusal::VmMayBeRunning)
        );
        assert_eq!(
            broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'b', &["gpu0"])),
            Err(Refusal::DeviceBusy)
        );
    }
    host.vms.set(TRAINING_VM, VmEvidence::Exited);
    broker
        .handle(TRAINING, &release(TRAINING_VM, 'a', 0))
        .unwrap();
    assert!(is_lease(
        &broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'b', &["gpu0"]))
    ));
}

#[test]
fn a_vm_that_was_never_seen_running_cannot_be_released_but_abandoned() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let generation = train(&broker, 'a');
    // QEMU is absent before it starts, too.
    host.vms.set(TRAINING_VM, VmEvidence::Exited);
    let polled = broker.handle(TRAINING, &poll(TRAINING_VM, generation));
    assert_eq!(polled, Ok(Reply::Continue { generation }));

    assert_eq!(
        broker.handle(TRAINING, &release(TRAINING_VM, 'a', generation)),
        Err(Refusal::VmNeverObserved)
    );
    assert_eq!(
        status(&broker, "gpu0"),
        Reply::Assigned { vm_id: TRAINING_VM }
    );
    let abandon = abandon(TRAINING_VM, 'a', generation);
    assert_eq!(broker.handle(TRAINING, &abandon), Ok(Reply::Done));
    assert_eq!(status(&broker, "gpu0"), Reply::Free);
    assert_eq!(broker.handle(TRAINING, &abandon), Err(Refusal::NoLease));
}

#[test]
fn an_uncertain_or_started_launch_cannot_be_abandoned() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let generation = train(&broker, 'a');
    let abandon = abandon(TRAINING_VM, 'a', generation);

    for (evidence, refusal) in [
        (VmEvidence::Unknown, Refusal::VmMayBeRunning),
        (VmEvidence::Running, Refusal::VmMayBeRunning),
        // The refused request already showed the broker that the VM ran.
        (VmEvidence::Exited, Refusal::VmWasObserved),
    ] {
        host.vms.set(TRAINING_VM, evidence);
        assert_eq!(broker.handle(TRAINING, &abandon), Err(refusal));
        assert_eq!(
            status(&broker, "gpu0"),
            Reply::Assigned { vm_id: TRAINING_VM }
        );
    }
    broker
        .handle(TRAINING, &release(TRAINING_VM, 'a', generation))
        .unwrap();
}

#[test]
fn an_observed_run_counts_for_its_own_lease_only_and_survives_a_restart() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let first = train(&broker, 'a');
    run_and_exit(&host, &broker, first);
    drop(broker);

    let broker = host.recover().unwrap();
    assert_eq!(
        broker.handle(TRAINING, &abandon(TRAINING_VM, 'a', first)),
        Err(Refusal::VmWasObserved)
    );
    broker
        .handle(TRAINING, &release(TRAINING_VM, 'a', first))
        .unwrap();

    let second = train(&broker, 'b');
    assert_eq!(
        broker.handle(TRAINING, &release(TRAINING_VM, 'b', second)),
        Err(Refusal::VmNeverObserved)
    );
}

#[test]
fn an_abandoned_launch_does_not_lift_a_host_demand() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let generation = train(&broker, 'a');
    let demand = demand_gpu0(&broker, 0);
    host.vms.set(TRAINING_VM, VmEvidence::Exited);

    broker
        .handle(TRAINING, &abandon(TRAINING_VM, 'a', generation))
        .unwrap();

    assert_eq!(
        status(&broker, "gpu0"),
        Reply::AwaitingQuiescence { demand }
    );
}

#[test]
fn a_disconnected_launcher_keeps_its_lease() {
    let host = Host::new();
    let _server = host.serve();
    // The launcher dies without reading the reply.
    let mut stream = UnixStream::connect(host.socket()).unwrap();
    stream
        .write_all(reserve(TRAINING_VM, 'a', &["gpu0"]).encode().as_bytes())
        .unwrap();
    drop(stream);
    let client = host.client();
    let status = Request::Status {
        device_id: "gpu0".into(),
    };
    for _ in 0..100 {
        if client.request(&status).unwrap() != Reply::Free {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let other = client.request(&reserve(DESKTOP_VM, 'b', &["gpu0"]));
    assert!(matches!(
        other,
        Err(ClientError::Refused(Refusal::DeviceBusy))
    ));
    // A retry of the same attempt still gets it.
    assert!(matches!(
        client.request(&reserve(TRAINING_VM, 'a', &["gpu0"])),
        Ok(Reply::Lease { .. })
    ));
}

#[test]
fn a_silent_peer_does_not_block_others() {
    let host = Host::new();
    let _server = host.serve();
    let mut silent = UnixStream::connect(host.socket()).unwrap();
    silent.write_all(b"fole-broker/1 reserve 1 ").unwrap();

    assert!(host
        .client()
        .request(&reserve(DESKTOP_VM, 'b', &["gpu0"]))
        .is_ok());

    // Its unfinished request ends as malformed at the broker's deadline.
    let mut reply = String::new();
    silent
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    silent.read_to_string(&mut reply).unwrap();
    assert_eq!(reply, "error malformed\n");
}

#[test]
fn a_peer_can_hold_only_a_limited_number_of_connections() {
    let host = Host::new();
    let _server = host.serve();
    let client = host.client();
    let silent: Vec<_> = (0..8)
        .map(|_| UnixStream::connect(host.socket()).unwrap())
        .collect();

    let request = Request::Lease { vm_id: TRAINING_VM };
    assert!(matches!(
        client.request(&request),
        Err(ClientError::Transport(_) | ClientError::InvalidReply)
    ));

    drop(silent);
    let recovered = (0..100).any(|_| {
        thread::sleep(Duration::from_millis(10));
        client.request(&request).is_ok()
    });
    assert!(recovered);
}

// --- Host demand and takeover ---

#[test]
fn a_demand_blocks_the_device_until_exit_and_quiescence() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    broker
        .handle(TRAINING, &reserve(TRAINING_VM, 'a', &["gpu0"]))
        .unwrap();
    host.vms.set(TRAINING_VM, VmEvidence::Running);
    let poll = poll(TRAINING_VM, 0);
    assert_eq!(
        broker.handle(TRAINING, &poll),
        Ok(Reply::Continue { generation: 0 })
    );

    let demand = demand_gpu0(&broker, 0);
    // The stop is repeated, because a reply can be lost.
    assert_eq!(
        broker.handle(TRAINING, &poll),
        Ok(Reply::Stop { generation: 0 })
    );
    assert_eq!(
        broker.handle(TRAINING, &poll),
        Ok(Reply::Stop { generation: 0 })
    );
    let awaiting_vm = Reply::AwaitingVm {
        demand,
        vm_id: TRAINING_VM,
    };
    assert_eq!(status(&broker, "gpu0"), awaiting_vm);
    // An adapter cannot vouch for a device that a VM may still use.
    assert_eq!(
        broker.handle(ADAPTER, &confirm(demand)),
        Err(Refusal::VmMayBeRunning)
    );
    assert_eq!(
        broker.handle(HOST_USE, &end(demand)),
        Err(Refusal::HostNotReady)
    );

    host.vms.set(TRAINING_VM, VmEvidence::Exited);
    broker
        .handle(TRAINING, &release(TRAINING_VM, 'a', 0))
        .unwrap();
    assert_eq!(
        status(&broker, "gpu0"),
        Reply::AwaitingQuiescence { demand }
    );
    assert_eq!(
        broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'b', &["gpu0"])),
        Err(Refusal::HostReserved)
    );
    assert_eq!(
        broker.handle(ADAPTER, &confirm(demand + 1)),
        Err(Refusal::DemandMismatch)
    );
    assert_eq!(broker.handle(ADAPTER, &confirm(demand)), Ok(Reply::Done));
    assert_eq!(status(&broker, "gpu0"), Reply::HostReady { demand });
    assert_eq!(
        broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'b', &["gpu0"])),
        Err(Refusal::HostReserved)
    );
    assert_eq!(broker.handle(HOST_USE, &end(demand)), Ok(Reply::Done));
    assert_eq!(status(&broker, "gpu0"), Reply::Free);
}

#[test]
fn a_repeated_demand_keeps_its_identity_and_deadline() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    broker
        .handle(TRAINING, &reserve(TRAINING_VM, 'a', &["gpu0"]))
        .unwrap();
    let demand = demand_gpu0(&broker, 0);

    assert_eq!(demand_gpu0(&broker, 5000), demand);

    let poll = poll(TRAINING_VM, 0);
    assert_eq!(
        broker.handle(TRAINING, &poll),
        Ok(Reply::Stop { generation: 0 })
    );
    let too_long = Request::Demand {
        device_id: "gpu1".into(),
        grace_ms: 5001,
    };
    assert_eq!(
        broker.handle(HOST_DEMAND, &too_long),
        Err(Refusal::GraceTooLong)
    );
    assert_eq!(status(&broker, "gpu1"), Reply::Free);
}

#[test]
fn a_checkpoint_answer_ends_the_grace_once() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    broker
        .handle(TRAINING, &reserve(TRAINING_VM, 'a', &["gpu0"]))
        .unwrap();
    let demand = demand_gpu0(&broker, 5000);
    let poll = poll(TRAINING_VM, 0);
    let Ok(Reply::Checkpoint { requests, .. }) = broker.handle(TRAINING, &poll) else {
        panic!("no checkpoint request");
    };
    assert_eq!(requests.len(), 1);
    assert_eq!(
        (requests[0].device_id.as_str(), requests[0].demand),
        ("gpu0", demand)
    );
    assert!(requests[0].remaining_ms <= 5000);

    let answer = |demand| Request::Checkpoint {
        vm_id: TRAINING_VM,
        device_id: "gpu0".into(),
        demand,
        outcome: CheckpointOutcome::Saved,
    };
    assert_eq!(
        broker.handle(TRAINING, &answer(demand + 1)),
        Err(Refusal::DemandMismatch)
    );
    assert_eq!(broker.handle(TRAINING, &answer(demand)), Ok(Reply::Done));
    assert_eq!(
        broker.handle(TRAINING, &answer(demand)),
        Err(Refusal::CheckpointClosed)
    );
    assert_eq!(
        broker.handle(TRAINING, &poll),
        Ok(Reply::Stop { generation: 0 })
    );
}

#[test]
fn only_the_vm_named_by_the_host_can_take_over() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let demand = demand_gpu0(&broker, 0);
    let allow = allow_takeover(demand, DESKTOP_VM);
    assert_eq!(broker.handle(HOST_USE, &allow), Err(Refusal::HostNotReady));
    broker.handle(ADAPTER, &confirm(demand)).unwrap();
    assert_eq!(
        broker.handle(HOST_USE, &allow_takeover(demand + 1, DESKTOP_VM)),
        Err(Refusal::DemandMismatch)
    );
    assert_eq!(broker.handle(HOST_USE, &allow), Ok(Reply::Done));

    assert_eq!(
        broker.handle(TRAINING, &reserve(TRAINING_VM, 'a', &["gpu0"])),
        Err(Refusal::HostReserved)
    );
    // A set that cannot be claimed completely leaves the takeover unused.
    assert_eq!(
        broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'b', &["gpu0", "gpu9"])),
        Err(Refusal::UnknownDevice)
    );
    let vm_id = DESKTOP_VM;
    assert_eq!(
        status(&broker, "gpu0"),
        Reply::TakeoverAllowed { demand, vm_id }
    );
    assert!(is_lease(
        &broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'b', &["gpu0", "gpu1"]))
    ));

    // The authorization is used up: a later demand needs a new one.
    host.vms.set(DESKTOP_VM, VmEvidence::Exited);
    let next = demand_gpu0(&broker, 0);
    assert_ne!(next, demand);
    broker
        .handle(DESKTOP, &abandon(DESKTOP_VM, 'b', 0))
        .unwrap();
    broker.handle(ADAPTER, &confirm(next)).unwrap();
    assert_eq!(
        broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'c', &["gpu0"])),
        Err(Refusal::HostReserved)
    );
}

#[test]
fn a_new_demand_withdraws_an_unused_takeover() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let demand = demand_gpu0(&broker, 0);
    broker.handle(ADAPTER, &confirm(demand)).unwrap();
    broker
        .handle(HOST_USE, &allow_takeover(demand, DESKTOP_VM))
        .unwrap();

    let next = demand_gpu0(&broker, 0);

    assert_eq!(status(&broker, "gpu0"), Reply::HostReady { demand: next });
    assert_eq!(
        broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'b', &["gpu0"])),
        Err(Refusal::HostReserved)
    );
}

#[test]
fn late_messages_for_a_host_ready_demand_do_not_act_on_the_next_one() {
    for takeover in [false, true] {
        let host = Host::new();
        let broker = host.initialize(separate_peers()).unwrap();
        let old = host_ready_gpu0(&broker);
        if takeover {
            broker
                .handle(HOST_USE, &allow_takeover(old, DESKTOP_VM))
                .unwrap();
        }

        let new = demand_gpu0(&broker, 0);

        assert!(new > old);
        for late in [end(old), allow_takeover(old, DESKTOP_VM)] {
            assert_eq!(broker.handle(HOST_USE, &late), Err(Refusal::DemandMismatch));
            assert_eq!(status(&broker, "gpu0"), Reply::HostReady { demand: new });
        }
        assert_eq!(broker.handle(HOST_USE, &end(new)), Ok(Reply::Done));
        assert_eq!(status(&broker, "gpu0"), Reply::Free);
    }
}

#[test]
fn the_identity_of_a_renewed_demand_is_saved_before_it_is_answered() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    host_ready_gpu0(&broker);
    let renewed = demand_gpu0(&broker, 0);
    drop(broker);
    let broker = host.recover().unwrap();
    let recovered = demand_gpu0(&broker, 0);
    assert!(recovered > renewed);

    broker.handle(ADAPTER, &confirm(recovered)).unwrap();
    fs::create_dir(host.root.join("state.tmp")).unwrap();
    let request = Request::Demand {
        device_id: "gpu0".into(),
        grace_ms: 0,
    };
    assert_eq!(
        broker.handle(HOST_DEMAND, &request),
        Err(Refusal::Unavailable)
    );
}

#[test]
fn a_new_demand_holds_the_device_in_every_order_with_a_late_end_or_takeover() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    for round in 0..40 {
        let old = host_ready_gpu0(&broker);
        let late = if round % 2 == 0 {
            end(old)
        } else {
            allow_takeover(old, DESKTOP_VM)
        };
        let start = Barrier::new(2);

        let new = thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                // Done if it was first, refused if the new demand was.
                let result = broker.handle(HOST_USE, &late);
                assert!(matches!(
                    result,
                    Ok(Reply::Done) | Err(Refusal::DemandMismatch)
                ));
            });
            start.wait();
            demand_gpu0(&broker, 0)
        });

        assert!(new > old);
        // After an earlier end, the adapter must confirm the device again.
        let held = status(&broker, "gpu0");
        assert!(
            held == Reply::HostReady { demand: new }
                || held == Reply::AwaitingQuiescence { demand: new },
            "{held:?}"
        );
        assert_eq!(
            broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'b', &["gpu0"])),
            Err(Refusal::HostReserved)
        );
        broker.handle(ADAPTER, &confirm(new)).unwrap();
        broker.handle(HOST_USE, &end(new)).unwrap();
    }
}

#[test]
fn no_vm_can_reserve_between_the_release_and_the_end_of_host_use() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    train(&broker, 'a');
    let demand = demand_gpu0(&broker, 0);
    host.vms.set(TRAINING_VM, VmEvidence::Exited);
    // The previous VM may start another attempt until it gives the device up. The
    // adapter cannot confirm meanwhile, although no process of the VM exists.
    let generation = train(&broker, 'b');
    assert_eq!(
        broker.handle(ADAPTER, &confirm(demand)),
        Err(Refusal::VmMayBeRunning)
    );
    broker
        .handle(TRAINING, &abandon(TRAINING_VM, 'b', generation))
        .unwrap();

    // From here on the adapter can examine the device: nobody gets it under this demand.
    let assert_held = || {
        for (uid, vm_id) in [(TRAINING, TRAINING_VM), (DESKTOP, DESKTOP_VM)] {
            assert_eq!(
                broker.handle(uid, &reserve(vm_id, 'c', &["gpu0"])),
                Err(Refusal::HostReserved)
            );
        }
    };
    assert_held();
    assert_eq!(
        broker.handle(HOST_USE, &end(demand)),
        Err(Refusal::HostNotReady)
    );
    broker.handle(ADAPTER, &confirm(demand)).unwrap();
    assert_held();
    broker.handle(HOST_USE, &end(demand)).unwrap();

    // A confirmation of the earlier demand says nothing about a later VM.
    let generation = train(&broker, 'c');
    let next = demand_gpu0(&broker, 0);
    broker
        .handle(TRAINING, &abandon(TRAINING_VM, 'c', generation))
        .unwrap();
    assert_eq!(
        broker.handle(ADAPTER, &confirm(demand)),
        Err(Refusal::DemandMismatch)
    );
    assert_eq!(
        status(&broker, "gpu0"),
        Reply::AwaitingQuiescence { demand: next }
    );
}

/// The broker's lock decides the order. A confirmation is accepted only after the release,
/// and no reservation succeeds after that.
#[test]
fn a_confirmation_racing_with_a_new_reservation_never_shares_the_device() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    host.vms.set(TRAINING_VM, VmEvidence::Exited);
    for _ in 0..40 {
        train(&broker, 'a');
        let demand = demand_gpu0(&broker, 0);
        let start = Barrier::new(3);

        thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                let generation = train(&broker, 'b');
                broker
                    .handle(TRAINING, &abandon(TRAINING_VM, 'b', generation))
                    .unwrap();
                assert_eq!(
                    broker.handle(TRAINING, &reserve(TRAINING_VM, 'c', &["gpu0"])),
                    Err(Refusal::HostReserved)
                );
            });
            scope.spawn(|| {
                start.wait();
                // Busy before the release, and reserved for the host after it.
                let result = broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'd', &["gpu0"]));
                assert!(!is_lease(&result), "{result:?}");
            });
            start.wait();
            match broker.handle(ADAPTER, &confirm(demand)) {
                Ok(Reply::Done) => {
                    assert_eq!(status(&broker, "gpu0"), Reply::HostReady { demand });
                }
                refused => {
                    assert_eq!(refused, Err(Refusal::VmMayBeRunning));
                }
            }
        });

        broker.handle(ADAPTER, &confirm(demand)).unwrap();
        assert_eq!(status(&broker, "gpu0"), Reply::HostReady { demand });
        broker.handle(HOST_USE, &end(demand)).unwrap();
    }
}

// --- Broker restart and failure ---

#[test]
fn a_restarted_broker_keeps_leases_and_demands() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    broker
        .handle(TRAINING, &reserve(TRAINING_VM, 'a', &["gpu0"]))
        .unwrap();
    let old = demand_gpu0(&broker, 5000);
    drop(broker);

    let broker = host.recover().unwrap();
    let demand = demand_gpu0(&broker, 5000);
    assert_ne!(demand, old);
    host.vms.set(TRAINING_VM, VmEvidence::Running);
    // The old deadline is unknown, so the stop is due at once.
    assert_eq!(
        broker.handle(TRAINING, &poll(TRAINING_VM, 0)),
        Ok(Reply::Stop { generation: 0 })
    );
    assert_eq!(
        broker.handle(TRAINING, &release(TRAINING_VM, 'a', 0)),
        Err(Refusal::VmMayBeRunning)
    );
    host.vms.set(TRAINING_VM, VmEvidence::Exited);
    broker
        .handle(TRAINING, &release(TRAINING_VM, 'a', 0))
        .unwrap();
    assert_eq!(
        broker.handle(ADAPTER, &confirm(old)),
        Err(Refusal::DemandMismatch)
    );
    assert_eq!(broker.handle(ADAPTER, &confirm(demand)), Ok(Reply::Done));
}

#[test]
fn a_restart_drops_confirmations_and_takeovers() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    let demand = demand_gpu0(&broker, 0);
    broker.handle(ADAPTER, &confirm(demand)).unwrap();
    broker
        .handle(HOST_USE, &allow_takeover(demand, DESKTOP_VM))
        .unwrap();
    drop(broker);

    let broker = host.recover().unwrap();

    assert!(matches!(
        status(&broker, "gpu0"),
        Reply::AwaitingQuiescence { .. }
    ));
    assert_eq!(
        broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'b', &["gpu0"])),
        Err(Refusal::HostReserved)
    );
}

#[test]
fn a_restart_keeps_the_lease_of_an_unhealthy_device() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    broker
        .handle(TRAINING, &reserve(TRAINING_VM, 'a', &["gpu0"]))
        .unwrap();
    drop(broker);
    let mut devices = inventory();
    devices[0].health = DeviceHealth::Unknown;
    let monitor = || Box::new(host.vms.clone());

    let broker = Broker::recover(host.state(), separate_peers(), devices, monitor()).unwrap();
    assert_eq!(
        status(&broker, "gpu0"),
        Reply::Assigned { vm_id: TRAINING_VM }
    );
    drop(broker);

    // A device that vanished from the inventory cannot be forgotten silently.
    let missing = Broker::recover(
        host.state(),
        separate_peers(),
        inventory()[1..].to_vec(),
        monitor(),
    );
    assert!(matches!(missing, Err(BrokerError::InvalidState)));
}

#[test]
fn missing_or_damaged_state_is_never_treated_as_empty() {
    let host = Host::new();
    assert!(matches!(host.recover(), Err(BrokerError::StateMissing)));
    let broker = host.initialize(separate_peers()).unwrap();
    broker
        .handle(TRAINING, &reserve(TRAINING_VM, 'a', &["gpu0"]))
        .unwrap();
    demand_gpu0(&broker, 0);
    drop(broker);
    assert!(matches!(
        host.initialize(separate_peers()),
        Err(BrokerError::StateExists)
    ));

    let saved = fs::read_to_string(host.state()).unwrap();
    for length in 0..saved.len() {
        fs::write(host.state(), &saved[..length]).unwrap();
        let error = host.recover().err();
        assert!(
            matches!(error, Some(BrokerError::InvalidState)),
            "{error:?} for {:?}",
            &saved[..length]
        );
    }
    let lease = saved
        .lines()
        .find(|line| line.starts_with("lease"))
        .unwrap();
    for damaged in [
        saved.replacen(" 2\n", " 3\n", 1),
        saved.replacen(" 2\n", " 1\n", 1),
        // A lease from a generation that was not handed out yet.
        saved.replace("next_generation 1", "next_generation 0"),
        saved.replace(" unobserved ", " maybe "),
        saved.replace(lease, &format!("{lease}\n{lease}")),
        saved.replace(
            lease,
            &format!("{lease}\n{}", lease.replace("e 1 ", "e 2 ")),
        ),
        format!("{saved}\n"),
    ] {
        assert_ne!(damaged, saved);
        fs::write(host.state(), &damaged).unwrap();
        assert!(
            matches!(host.recover(), Err(BrokerError::InvalidState)),
            "accepted {damaged:?}"
        );
    }
    fs::write(host.state(), saved).unwrap();
    host.recover().unwrap();
}

#[test]
fn two_brokers_cannot_use_one_state() {
    let host = Host::new();
    let _broker = host.initialize(separate_peers()).unwrap();

    assert!(matches!(host.recover(), Err(BrokerError::AlreadyRunning)));
}

#[test]
fn a_broker_that_cannot_save_grants_nothing_any_more() {
    let host = Host::new();
    let broker = host.initialize(separate_peers()).unwrap();
    // A directory in place of the temporary file makes every save fail.
    let blocker = host.root.join("state.tmp");
    fs::create_dir(&blocker).unwrap();

    let request = reserve(TRAINING_VM, 'a', &["gpu0"]);
    assert_eq!(broker.handle(TRAINING, &request), Err(Refusal::Unavailable));
    fs::remove_dir(&blocker).unwrap();
    // The retry must not report the unsaved lease as granted.
    assert_eq!(broker.handle(TRAINING, &request), Err(Refusal::Unavailable));
    drop(broker);
    assert_eq!(status(&host.recover().unwrap(), "gpu0"), Reply::Free);
}

#[test]
fn a_failing_exit_check_stops_the_broker_instead_of_releasing() {
    struct Failing;
    impl VmMonitor for Failing {
        fn evidence(&mut self, _vm_id: u64) -> VmEvidence {
            panic!("expected by this test")
        }
    }
    let host = Host::new();
    let broker = Broker::initialize(
        host.state(),
        separate_peers(),
        inventory(),
        Box::new(Failing),
    )
    .unwrap();
    broker
        .handle(TRAINING, &reserve(TRAINING_VM, 'a', &["gpu0"]))
        .unwrap();

    let request = release(TRAINING_VM, 'a', 0);
    thread::scope(|scope| {
        let release = scope.spawn(|| broker.handle(TRAINING, &request));
        assert!(release.join().is_err());
    });

    assert_eq!(
        broker.handle(DESKTOP, &reserve(DESKTOP_VM, 'b', &["gpu0"])),
        Err(Refusal::Unavailable)
    );
}

#[test]
fn files_that_others_could_replace_are_refused() {
    let host = Host::new();
    let broker = Arc::new(host.initialize(separate_peers()).unwrap());
    let shared = host.root.join("shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o770)).unwrap();

    assert!(matches!(
        BrokerServer::start(Arc::clone(&broker), shared.join("socket")),
        Err(BrokerError::UnsafeDirectory(_))
    ));
    let state = Broker::initialize(
        shared.join("state"),
        separate_peers(),
        inventory(),
        Box::new(host.vms.clone()),
    );
    assert!(matches!(state, Err(BrokerError::UnsafeDirectory(_))));
}

#[test]
fn a_server_replaces_only_a_dead_socket() {
    let host = Host::new();
    let server = host.serve();
    let second = Host::new();
    let other = Arc::new(second.initialize(separate_peers()).unwrap());
    assert!(BrokerServer::start(Arc::clone(&other), host.socket()).is_err());
    assert!(host.client().request(&Request::Lease { vm_id: 1 }).is_ok());

    drop(server);
    assert!(BrokerServer::start(Arc::clone(&other), host.socket()).is_ok());

    fs::write(second.socket(), "keep").unwrap();
    assert!(BrokerServer::start(other, second.socket()).is_err());
    assert_eq!(fs::read_to_string(second.socket()).unwrap(), "keep");
}
