// SPDX-License-Identifier: BSD-3-Clause

//! A backend adopts only a QEMU process that was launched for its own VM.
//!
//! The owner desktop VM and a headless VM, such as a Talos node, can be run by
//! separate managers. A VM ID or a socket path alone must never let one of them take
//! over, stop, or replace the process of the other.
#![cfg(target_os = "linux")]

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use fole::{
    capabilities::IsolationProfile,
    lifecycle::VmState,
    manager::{BackendStartError, HypervisorError, HypervisorManager, VmBackend},
    qemu::{QemuAccelerator, QemuBackend, QemuBackendError, QemuLaunchConfig},
    reservation::ResourceLedger,
    VmConfig,
};

const DESKTOP: u64 = 1;
const HEADLESS: u64 = 2;
const REQUEST: VmConfig = VmConfig {
    vcpus: 1,
    memory_mib: 64,
};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("fole-own-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Listens on the socket of `vm_id` as a QEMU whose `query-name` result is `name`.
/// Returns every request that it receives.
fn named_peer(runtime: &Path, vm_id: u64, name: &'static str) -> Arc<Mutex<Vec<String>>> {
    let directory = runtime.join(format!("vm-{vm_id}"));
    std::fs::create_dir_all(&directory).unwrap();
    let listener = UnixListener::bind(directory.join("qmp.sock")).unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.write_all(b"{\"QMP\": {}}\r\n");
            for request in BufReader::new(stream.try_clone().unwrap()).lines() {
                let Ok(request) = request else { break };
                let id = request
                    .rsplit_once("\"id\":\"")
                    .and_then(|(_, rest)| rest.split('"').next())
                    .unwrap();
                let result = if request.contains("query-name") {
                    name
                } else {
                    "{}"
                };
                let reply = format!("{{\"return\": {result}, \"id\": \"{id}\"}}\r\n");
                log.lock().unwrap().push(request);
                if stream.write_all(reply.as_bytes()).is_err() {
                    break;
                }
            }
        }
    });
    requests
}

fn backend(runtime: &Path, owner: Option<&str>, vm_id: u64, executable: &Path) -> QemuBackend {
    let mut backend =
        QemuBackend::new(runtime.into()).with_shutdown_timeout(Duration::from_millis(100));
    if let Some(owner) = owner {
        backend = backend.with_owner(owner).unwrap();
    }
    backend
        .configure_vm(
            vm_id,
            QemuLaunchConfig {
                executable: executable.into(),
                machine: "q35".into(),
                cpu: "max".into(),
                accelerator: QemuAccelerator::Tcg,
                disks: vec![],
                networks: vec![],
            },
        )
        .unwrap();
    backend
}

fn start(backend: &mut QemuBackend, vm_id: u64) -> Result<(), BackendStartError> {
    backend.start_outcome(vm_id, REQUEST, IsolationProfile::Standard, &[], &[], &[])
}

fn assert_not_adopted(backend: &mut QemuBackend, vm_id: u64) {
    let foreign = QemuBackendError::ForeignProcess { vm_id };
    assert_eq!(backend.is_running(vm_id), Err(foreign.clone()));
    assert_eq!(backend.stop(vm_id), Err(foreign.to_string()));
    assert_eq!(backend.stop_immediately(vm_id), Err(foreign.to_string()));
    assert_eq!(
        start(backend, vm_id),
        Err(BackendStartError::Refused(foreign.to_string()))
    );
}

#[test]
fn a_process_named_for_another_vm_or_owner_is_never_controlled() {
    let cases = [
        ("other-vm", None, "{\"name\": \"fole:vm-1\"}"),
        (
            "other-owner",
            Some("talos"),
            "{\"name\": \"fole:desktop:vm-2\"}",
        ),
        ("owned", None, "{\"name\": \"fole:desktop:vm-2\"}"),
        ("not-owned", Some("talos"), "{\"name\": \"fole:vm-2\"}"),
        ("unnamed", Some("talos"), "{}"),
    ];
    for (case, owner, name) in cases {
        let directory = TestDirectory::new(case);
        let requests = named_peer(&directory.0, HEADLESS, name);
        let mut backend = backend(
            &directory.0,
            owner,
            HEADLESS,
            Path::new("/fole-test/must-not-launch"),
        );

        assert_not_adopted(&mut backend, HEADLESS);

        assert!(directory.0.join("vm-2/qmp.sock").exists(), "{case}");
        for request in requests.lock().unwrap().iter() {
            assert!(
                request.contains("qmp_capabilities") || request.contains("query-name"),
                "{case}: {request}"
            );
        }
    }
}

/// VMs launched before processes were named stay reachable after an upgrade.
#[test]
fn a_matching_name_or_an_unnamed_process_without_an_owner_is_adopted() {
    for (case, owner, name) in [
        ("legacy", None, "{}"),
        ("same-vm", None, "{\"name\": \"fole:vm-2\"}"),
        (
            "same-owner",
            Some("talos"),
            "{\"name\": \"fole:talos:vm-2\"}",
        ),
    ] {
        let directory = TestDirectory::new(case);
        named_peer(&directory.0, HEADLESS, name);
        let mut backend = backend(&directory.0, owner, HEADLESS, Path::new("unused"));
        assert_eq!(backend.is_running(HEADLESS), Ok(true), "{case}");
    }
}

#[test]
fn an_owner_that_could_be_confused_with_another_name_is_refused() {
    for owner in ["", "a:vm-1", "a,process=x", "a b", "a\n"] {
        assert_eq!(
            QemuBackend::new("/unused".into()).with_owner(owner).err(),
            Some(QemuBackendError::InvalidOwner(owner.into()))
        );
    }
}

/// Both managers use the same VM ID and, by mistake, the same runtime directory.
#[test]
fn a_real_desktop_vm_survives_another_manager_with_the_same_vm_id() {
    let Some(qemu) = std::env::var_os("FOLE_QEMU_BINARY").map(PathBuf::from) else {
        return;
    };
    let directory = TestDirectory::new("real-owner");
    let manager = |owner| {
        let mut manager = HypervisorManager::new(
            backend(&directory.0, Some(owner), DESKTOP, &qemu),
            ResourceLedger::new(REQUEST),
        );
        manager.register(DESKTOP, REQUEST).unwrap();
        manager
    };
    let mut desktop = manager("desktop");
    desktop.start(DESKTOP).unwrap();
    // Dropping the manager detaches QEMU, whose monitor serves one client at a time.
    drop(desktop);

    let mut talos = manager("talos");
    let foreign = QemuBackendError::ForeignProcess { vm_id: DESKTOP }.to_string();
    assert_eq!(talos.start(DESKTOP), Err(HypervisorError::Backend(foreign)));
    // Nothing was launched, so the manager neither stops anything nor keeps capacity.
    assert_eq!(talos.state(DESKTOP), Some(VmState::Stopped));
    assert_eq!(talos.resources().available(), REQUEST);
    assert_not_adopted(talos.backend_mut(), DESKTOP);
    drop(talos);

    let mut desktop = backend(&directory.0, Some("desktop"), DESKTOP, &qemu);
    let survived = desktop.is_running(DESKTOP);
    let stopped = desktop.stop_immediately(DESKTOP);
    assert_eq!(survived, Ok(true));
    assert_eq!(stopped, Ok(()));
}

#[test]
fn a_real_vm_found_under_the_path_of_another_vm_is_not_stopped() {
    let Some(qemu) = std::env::var_os("FOLE_QEMU_BINARY").map(PathBuf::from) else {
        return;
    };
    let directory = TestDirectory::new("real-path");
    let mut desktop = backend(&directory.0, None, DESKTOP, &qemu);
    start(&mut desktop, DESKTOP).unwrap();
    drop(desktop);
    let path = |vm_id| directory.0.join(format!("vm-{vm_id}"));
    std::fs::rename(path(DESKTOP), path(HEADLESS)).unwrap();

    let mut headless = backend(&directory.0, None, HEADLESS, &qemu);
    assert_not_adopted(&mut headless, HEADLESS);
    drop(headless);

    std::fs::rename(path(HEADLESS), path(DESKTOP)).unwrap();
    let mut desktop = backend(&directory.0, None, DESKTOP, &qemu);
    let survived = desktop.is_running(DESKTOP);
    let stopped = desktop.stop_immediately(DESKTOP);
    assert_eq!(survived, Ok(true));
    assert_eq!(stopped, Ok(()));
}
