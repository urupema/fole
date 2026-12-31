// SPDX-License-Identifier: BSD-3-Clause

//! The device broker with clients in separate processes.
//!
//! This has its own test binary because a child holds copies of the parent's
//! descriptors, including a broker's state lock, until it executes its program.
#![cfg(target_os = "linux")]

use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::PathBuf,
    process::{Command, Stdio},
    sync::Arc,
};

use fole::{
    broker::{
        Broker, BrokerClient, BrokerServer, ClientError, LeaseKey, PeerPolicy, Refusal, Reply,
        Request, Role, VmEvidence, VmMonitor,
    },
    device::{DeviceAssignment, DeviceDescriptor, DeviceHealth},
};

struct NoEvidence;

impl VmMonitor for NoEvidence {
    fn evidence(&mut self, _vm_id: u64) -> VmEvidence {
        VmEvidence::Unknown
    }
}

/// Not a test by itself: `separate_processes_cannot_share_a_device` runs it.
#[test]
fn client_process() {
    let Ok(arguments) = std::env::var("FOLE_BROKER_TEST_CLIENT") else {
        return;
    };
    let mut fields = arguments.split(' ');
    let socket = PathBuf::from(fields.next().unwrap());
    let uid = fields.next().unwrap().parse().unwrap();
    let vm_id = fields.next().unwrap().parse().unwrap();
    // Start together, once the parent has spawned every client.
    std::io::stdin().read_exact(&mut [0]).unwrap();
    let request = Request::Reserve {
        vm_id,
        key: LeaseKey::random().unwrap(),
        devices: vec![
            DeviceAssignment {
                device_id: "gpu0".into(),
                guest_device_id: "g0".into(),
            },
            DeviceAssignment {
                device_id: "gpu1".into(),
                guest_device_id: "g1".into(),
            },
        ],
    };
    match BrokerClient::new(socket, uid).request(&request) {
        Ok(Reply::Lease { .. }) => println!("CLIENT-GRANTED"),
        Err(ClientError::Refused(Refusal::DeviceBusy | Refusal::VmMayBeRunning)) => {
            println!("CLIENT-REFUSED");
        }
        other => panic!("unexpected result: {other:?}"),
    }
}

#[test]
fn separate_processes_cannot_share_a_device() {
    let root = std::env::temp_dir().join(format!("fole-broker-processes-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let uid = fs::metadata(&root).unwrap().uid();
    let policy = PeerPolicy::default()
        .allow(uid, Role::Launcher { vm_id: 1 })
        .and_then(|policy| policy.allow(uid, Role::Launcher { vm_id: 2 }))
        .unwrap();
    let inventory = ["gpu0", "gpu1"].map(|device_id| DeviceDescriptor {
        device_id: device_id.into(),
        health: DeviceHealth::Ready,
    });
    let broker = Broker::initialize(
        root.join("state"),
        policy,
        inventory.into(),
        Box::new(NoEvidence),
    )
    .unwrap();
    let socket = root.join("socket");
    let server = BrokerServer::start(Arc::new(broker), socket.clone()).unwrap();
    let mut clients: Vec<_> = (0..6)
        .map(|number| {
            let vm_id = number % 2 + 1;
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "client_process", "--nocapture"])
                .env(
                    "FOLE_BROKER_TEST_CLIENT",
                    format!("{} {} {vm_id}", socket.display(), uid),
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for client in &mut clients {
        client.stdin.as_mut().unwrap().write_all(b"x").unwrap();
    }

    let (mut granted, mut refused) = (0, 0);
    for client in clients {
        let output = String::from_utf8(client.wait_with_output().unwrap().stdout).unwrap();
        granted += output.matches("CLIENT-GRANTED").count();
        refused += output.matches("CLIENT-REFUSED").count();
    }

    drop(server);
    fs::remove_dir_all(&root).unwrap();
    // The clients of one VM share a UID here, so only their keys tell them apart. The
    // monitor cannot rule out that the first one started the VM.
    assert_eq!((granted, refused), (1, 5));
}
