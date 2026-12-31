// SPDX-License-Identifier: BSD-3-Clause

//! QEMU vhost-user PCI launch and runtime unplug contracts.

#![cfg(unix)]

use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use fole::{
    device::{DeviceAssignment, DeviceAssignmentError},
    manager::{HypervisorManager, VmBackend},
    qemu::{
        build_arguments_for_attachments, build_arguments_for_devices, DiskFormat, QemuAccelerator,
        QemuBackend, QemuBackendError, QemuConfigError, QemuDiskConfig, QemuLaunchConfig,
        QemuVhostUserDeviceConfig,
    },
    reservation::ResourceLedger,
    storage::{StorageAccess, StorageAttachment, StorageRole},
    VmConfig,
};

const VM: u64 = 7;
const RESOURCES: VmConfig = VmConfig {
    vcpus: 1,
    memory_mib: 64,
};
const SHORT: Duration = Duration::from_millis(200);
const LONG: Duration = Duration::from_secs(5);

fn launch() -> QemuLaunchConfig {
    QemuLaunchConfig {
        executable: PathBuf::from("qemu-system-x86_64"),
        machine: "q35".into(),
        cpu: "max".into(),
        accelerator: QemuAccelerator::Tcg,
        disks: vec![],
        networks: vec![],
    }
}

fn device(device_id: &str, id: &str) -> QemuVhostUserDeviceConfig {
    QemuVhostUserDeviceConfig {
        device_id: device_id.into(),
        id: id.into(),
        model: "vhost-user-gpu-pci".into(),
        socket: PathBuf::from(format!("/run/devices/{id}.sock")),
        virtio_device_id: None,
        queue_count: None,
        queue_size: None,
    }
}

fn assignment(device_id: &str, guest_device_id: &str) -> DeviceAssignment {
    DeviceAssignment {
        device_id: device_id.into(),
        guest_device_id: guest_device_id.into(),
    }
}

fn build(
    launch: &QemuLaunchConfig,
    configured: &[QemuVhostUserDeviceConfig],
    assigned: &[DeviceAssignment],
) -> Result<Vec<OsString>, QemuConfigError> {
    // Disks are matched against storage metadata, which these tests derive.
    let storage: Vec<_> = launch
        .disks
        .iter()
        .zip(1..)
        .map(|(disk, volume_id)| StorageAttachment {
            volume_id,
            device_id: disk.id.clone(),
            role: StorageRole::Data,
            access: StorageAccess::ReadWrite,
        })
        .collect();
    build_arguments_for_devices(
        launch,
        RESOURCES,
        "/tmp/qmp.sock",
        &storage,
        &[],
        configured,
        assigned,
    )
}

fn build_one(config: QemuVhostUserDeviceConfig) -> Result<Vec<OsString>, QemuConfigError> {
    let assigned = [assignment(&config.device_id, &config.id)];
    build(&launch(), &[config], &assigned)
}

fn has_pair(arguments: &[OsString], option: &str, value: &str) -> bool {
    arguments.windows(2).any(|pair| pair == [option, value])
}

// Launch configuration and assignment mapping.

#[test]
fn vhost_user_devices_get_shared_memory_and_their_own_hotpluggable_port() {
    let mut second = device("inventory-b", "render1");
    second.socket = PathBuf::from("/run/devices/a,b.sock");
    // Assignment order is not significant.
    let arguments = build(
        &launch(),
        &[device("inventory-a", "render0"), second],
        &[
            assignment("inventory-b", "render1"),
            assignment("inventory-a", "render0"),
        ],
    )
    .unwrap();

    assert!(has_pair(
        &arguments,
        "-object",
        "memory-backend-memfd,id=fole-shared-memory,size=64M,share=on"
    ));
    assert!(has_pair(
        &arguments,
        "-machine",
        "q35,memory-backend=fole-shared-memory"
    ));
    for (option, value) in [
        (
            "-chardev",
            "socket,id=render0-chardev,path=/run/devices/render0.sock",
        ),
        (
            "-device",
            "pcie-root-port,id=render0-port,bus=pcie.0,chassis=1",
        ),
        (
            "-device",
            "vhost-user-gpu-pci,chardev=render0-chardev,id=render0,bus=render0-port",
        ),
        (
            "-chardev",
            "socket,id=render1-chardev,path=/run/devices/a,,b.sock",
        ),
        (
            "-device",
            "pcie-root-port,id=render1-port,bus=pcie.0,chassis=2",
        ),
        (
            "-device",
            "vhost-user-gpu-pci,chardev=render1-chardev,id=render1,bus=render1-port",
        ),
    ] {
        assert!(has_pair(&arguments, option, value), "missing {value}");
    }
}

#[test]
fn launch_without_vhost_user_devices_keeps_the_existing_arguments() {
    assert_eq!(
        build(&launch(), &[], &[]),
        build_arguments_for_attachments(&launch(), RESOURCES, "/tmp/qmp.sock", &[], &[])
    );
}

#[test]
fn vhost_user_devices_reject_unsupported_machines() {
    for machine in [
        "pc",
        "pc-i440fx-9.2",
        "microvm",
        "none",
        "Q35",
        "q35-9.2",
        "pc-q35",
        "pc-q35-",
        "x-pc-q35-9.2",
        "Virt",
        "virt-",
        "virt9.2",
        "x-virt-9.2",
        "amd-versal-virt",
    ] {
        let mut launch = launch();
        launch.machine = machine.into();
        assert_eq!(
            build(
                &launch,
                &[device("inventory-a", "render0")],
                &[assignment("inventory-a", "render0")],
            ),
            Err(QemuConfigError::UnsupportedVhostUserMachine(machine.into()))
        );
    }
}

#[test]
fn backend_validation_rejects_vhost_user_devices_on_unsupported_machines() {
    let mut launch = launch();
    launch.machine = "pc".into();
    let mut backend = QemuBackend::new(PathBuf::from("/tmp/fole-unused-runtime"));
    backend
        .configure_vm_with_vhost_user_devices(VM, launch, vec![device("inventory-a", "render0")])
        .unwrap();
    assert_eq!(
        backend.validate_devices(VM, &[assignment("inventory-a", "render0")]),
        Err("UnsupportedVhostUserMachine(\"pc\")".into())
    );
}

#[test]
fn vhost_user_devices_accept_versioned_q35_machines() {
    let mut launch = launch();
    launch.machine = "pc-q35-9.2".into();
    let arguments = build(
        &launch,
        &[device("inventory-a", "render0")],
        &[assignment("inventory-a", "render0")],
    )
    .unwrap();
    assert!(has_pair(
        &arguments,
        "-machine",
        "pc-q35-9.2,memory-backend=fole-shared-memory"
    ));
}

#[test]
fn vhost_user_devices_accept_the_virt_machine() {
    let mut launch = launch();
    launch.machine = "virt".into();
    let arguments = build(
        &launch,
        &[device("inventory-a", "render0")],
        &[assignment("inventory-a", "render0")],
    )
    .unwrap();
    assert!(has_pair(
        &arguments,
        "-machine",
        "virt,memory-backend=fole-shared-memory"
    ));
}

#[test]
fn vhost_user_devices_accept_versioned_virt_machines() {
    let mut launch = launch();
    launch.machine = "virt-9.2".into();
    let arguments = build(
        &launch,
        &[device("inventory-a", "render0")],
        &[assignment("inventory-a", "render0")],
    )
    .unwrap();
    assert!(has_pair(
        &arguments,
        "-machine",
        "virt-9.2,memory-backend=fole-shared-memory"
    ));
}

#[test]
fn vhost_user_devices_accept_sbsa_reference_machine() {
    let mut launch = launch();
    launch.machine = "sbsa-ref".into();
    let arguments = build(
        &launch,
        &[device("inventory-a", "render0")],
        &[assignment("inventory-a", "render0")],
    )
    .unwrap();
    assert!(has_pair(
        &arguments,
        "-machine",
        "sbsa-ref,memory-backend=fole-shared-memory"
    ));
}

#[test]
fn launch_without_vhost_user_devices_accepts_other_machines() {
    for machine in ["pc", "microvm", "sbsa-ref"] {
        let mut launch = launch();
        launch.machine = machine.into();
        let arguments = build(&launch, &[], &[]).unwrap();
        assert!(has_pair(&arguments, "-machine", machine));
    }
}

#[test]
fn rejects_device_models_other_than_vhost_user_pci() {
    for model in [
        "",
        "vfio-pci",
        "virtio-gpu-pci",
        "vhost-user-gpu",
        "vhost-user-pci",
        "vhost-user--pci",
        "vhost-user-gpu-pci,x=y",
    ] {
        let mut config = device("inventory-a", "render0");
        config.model = model.into();
        assert_eq!(
            build_one(config),
            Err(QemuConfigError::InvalidVhostUserModel(model.into()))
        );
    }
}

#[test]
fn test_device_model_requires_complete_nonzero_queue_configuration() {
    let mut config = device("inventory-a", "render0");
    config.model = "vhost-user-test-device-pci".into();
    assert_eq!(
        build_one(config.clone()),
        Err(QemuConfigError::InvalidVhostUserQueueConfig(
            "render0".into()
        ))
    );

    config.virtio_device_id = Some(60);
    config.queue_count = Some(2);
    config.queue_size = Some(256);
    let arguments = build_one(config).unwrap();
    assert!(has_pair(
        &arguments,
        "-device",
        "vhost-user-test-device-pci,chardev=render0-chardev,id=render0,bus=render0-port,virtio-id=60,num_vqs=2,vq_size=256"
    ));
}

#[test]
fn rejects_partial_or_zero_vhost_user_queue_configuration() {
    let mut config = device("inventory-a", "render0");
    config.virtio_device_id = Some(60);
    assert_eq!(
        build_one(config.clone()),
        Err(QemuConfigError::InvalidVhostUserQueueConfig(
            "render0".into()
        ))
    );
    config.queue_count = Some(0);
    config.queue_size = Some(256);
    assert_eq!(
        build_one(config),
        Err(QemuConfigError::InvalidVhostUserQueueConfig(
            "render0".into()
        ))
    );
}

#[test]
fn rejects_unsafe_vhost_user_socket_paths() {
    use std::os::unix::ffi::OsStringExt;
    for socket in [
        PathBuf::new(),
        PathBuf::from("relative.sock"),
        PathBuf::from("/run/line\nbreak.sock"),
        PathBuf::from(OsString::from_vec(vec![b'/', 0xff])),
    ] {
        let mut config = device("inventory-a", "render0");
        config.socket = socket;
        assert_eq!(
            build_one(config),
            Err(QemuConfigError::InvalidVhostUserSocket("render0".into()))
        );
    }
}

#[test]
fn rejects_invalid_and_ambiguous_vhost_user_identities() {
    assert_eq!(
        build_one(device("inventory-a", "render0,x=y")),
        Err(QemuConfigError::InvalidDeviceAssignments(
            DeviceAssignmentError::InvalidDeviceId("render0,x=y".into())
        ))
    );

    let assigned = [
        assignment("inventory-a", "render0"),
        assignment("inventory-b", "render1"),
    ];
    let mut shared_socket = device("inventory-b", "render1");
    shared_socket.socket = device("inventory-a", "render0").socket;
    assert_eq!(
        build(
            &launch(),
            &[device("inventory-a", "render0"), shared_socket],
            &assigned
        ),
        Err(QemuConfigError::DuplicateVhostUserSocket("render1".into()))
    );
}

#[test]
fn rejects_vhost_user_ids_that_collide_with_other_qemu_devices() {
    for (disk_id, collision) in [("render0", "render0"), ("render0-port", "render0-port")] {
        let mut launch = launch();
        launch.disks.push(QemuDiskConfig {
            id: disk_id.into(),
            image: PathBuf::from("/tmp/disk.raw"),
            format: DiskFormat::Raw,
            read_only: false,
        });
        assert_eq!(
            build(
                &launch,
                &[device("inventory-a", "render0")],
                &[assignment("inventory-a", "render0")]
            ),
            Err(QemuConfigError::DuplicateDeviceId(collision.into()))
        );
    }
}

#[test]
fn persisted_assignments_must_match_both_identities_one_to_one() {
    let configured = [
        device("inventory-a", "render0"),
        device("inventory-b", "render1"),
    ];
    for assigned in [
        vec![],
        vec![assignment("inventory-a", "render0")],
        vec![
            assignment("inventory-a", "render1"),
            assignment("inventory-b", "render0"),
        ],
        vec![
            assignment("inventory-a", "render0"),
            assignment("inventory-c", "render1"),
        ],
        vec![
            assignment("inventory-a", "render0"),
            assignment("inventory-b", "render1"),
            assignment("inventory-c", "render2"),
        ],
    ] {
        assert_eq!(
            build(&launch(), &configured, &assigned),
            Err(QemuConfigError::DeviceAssignmentMismatch),
            "accepted {assigned:?}"
        );
    }
}

#[test]
fn backend_accepts_only_assignments_backed_by_a_valid_device_configuration() {
    let mut backend = QemuBackend::new(PathBuf::from("/tmp/fole-unused-runtime"));
    let mut invalid = device("inventory-a", "render0");
    invalid.model = "vfio-pci".into();
    backend
        .configure_vm_with_vhost_user_devices(VM, launch(), vec![device("inventory-a", "render0")])
        .unwrap();
    backend
        .configure_vm_with_vhost_user_devices(8, launch(), vec![invalid])
        .unwrap();
    assert_eq!(
        backend.configure_vm(VM, launch()),
        Err(QemuBackendError::DuplicateVm { vm_id: VM })
    );
    let assigned = [assignment("inventory-a", "render0")];

    assert_eq!(backend.validate_devices(VM, &assigned), Ok(()));
    assert!(backend.validate_devices(VM, &[]).is_err());
    assert!(backend
        .validate_devices(VM, &[assignment("inventory-b", "render0")])
        .is_err());
    assert!(backend.validate_devices(8, &assigned).is_err());
    assert!(backend.validate_devices(9, &assigned).is_err());
}

// Runtime unplug against a scripted QMP peer on the real socket path.

struct FakeQemu {
    root: PathBuf,
    requests: Arc<Mutex<Vec<String>>>,
}

impl FakeQemu {
    /// `respond` returns raw bytes for each request. `$ID` becomes its command ID.
    fn start(name: &str, mut respond: impl FnMut(&str) -> String + Send + 'static) -> Self {
        let root = test_directory(name);
        let directory = root.join(format!("vm-{VM}"));
        std::fs::create_dir_all(&directory).unwrap();
        let listener = UnixListener::bind(directory.join("qmp.sock")).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[\"oob\"]}}\r\n")
                .unwrap();
            for request in BufReader::new(stream.try_clone().unwrap()).lines() {
                let Ok(request) = request else { return };
                let id = request
                    .rsplit_once("\"id\":\"")
                    .and_then(|(_, rest)| rest.split('"').next())
                    .unwrap_or_default();
                let reply = if request.contains("qmp_capabilities") {
                    RETURN.into()
                } else {
                    respond(&request)
                };
                log.lock().unwrap().push(request.clone());
                if reply == HANG_UP
                    || stream
                        .write_all(reply.replace("$ID", id).as_bytes())
                        .is_err()
                {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    return;
                }
            }
        });
        Self { root, requests }
    }

    /// Answers `device_del` with fixed bytes and every other command with success.
    fn answering(name: &str, reply: impl Into<String>) -> Self {
        let reply = reply.into();
        Self::start(name, move |request| {
            if request.contains("device_del") {
                reply.clone()
            } else {
                RETURN.into()
            }
        })
    }

    fn backend(&self) -> QemuBackend {
        let mut backend = QemuBackend::new(self.root.clone());
        let mut config = launch();
        config.disks.push(QemuDiskConfig {
            id: "disk0".into(),
            image: PathBuf::from("/tmp/disk.raw"),
            format: DiskFormat::Raw,
            read_only: false,
        });
        backend
            .configure_vm_with_vhost_user_devices(
                VM,
                config,
                vec![device("inventory-a", "render0")],
            )
            .unwrap();
        backend
    }

    fn unplug_requests(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|request| request.contains("device_del"))
            .cloned()
            .collect()
    }
}

impl Drop for FakeQemu {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const HANG_UP: &str = "hang up";
const RETURN: &str = "{\"return\": {}, \"id\": \"$ID\"}\r\n";
const DELETED: &str = "{\"timestamp\": {\"seconds\": 1, \"microseconds\": 2}, \"event\": \"DEVICE_DELETED\", \"data\": {\"device\": \"render0\", \"path\": \"/machine/peripheral/render0\"}}\r\n";

fn test_directory(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("fole-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn timed_out() -> Result<(), QemuBackendError> {
    Err(QemuBackendError::DeviceUnplugTimeout {
        vm_id: VM,
        guest_device_id: "render0".into(),
    })
}

#[test]
fn unplug_sends_the_device_command_and_waits_through_interleaved_messages() {
    let reply = [
        "{\"event\": \"NIC_RX_FILTER_CHANGED\", \"data\": {\"name\": \"render0\", \"list\": [1, -2.5e3, true, null, []]}}\r\n",
        "{\"error\": {\"class\": \"GenericError\", \"desc\": \"other\"}, \"id\": \"another-command\"}\r\n",
        RETURN,
        "{\"event\": \"DEVICE_DELETED\", \"data\": {\"path\": \"/machine/peripheral/render0/virtio-backend\"}}\r\n",
        "{\"event\": \"DEVICE_DELETED\", \"data\": {\"device\": \"other\", \"path\": \"/machine/peripheral/other\"}}\r\n",
        DELETED,
    ]
    .concat();
    let qemu = FakeQemu::answering("unplug-interleaved", reply);

    assert_eq!(
        qemu.backend().request_device_unplug(VM, "render0", LONG),
        Ok(())
    );
    let requests = qemu.unplug_requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].starts_with(
            "{\"execute\":\"device_del\",\"arguments\":{\"id\":\"render0\"},\"id\":\""
        ),
        "{requests:?}"
    );
}

#[test]
fn unplug_accepts_the_event_before_the_command_response() {
    let qemu = FakeQemu::answering("unplug-early-event", [DELETED, RETURN].concat());
    assert_eq!(
        qemu.backend().request_device_unplug(VM, "render0", LONG),
        Ok(())
    );
}

#[test]
fn unplug_compares_decoded_device_ids() {
    let event = DELETED.replace("\"render0\"", "\"r\\u0065nder0\"");
    let qemu = FakeQemu::answering("unplug-decoded", [RETURN, &event].concat());
    assert_eq!(
        qemu.backend().request_device_unplug(VM, "render0", LONG),
        Ok(())
    );
}

#[test]
fn unplug_never_treats_similar_events_as_completion() {
    let similar = [
        RETURN,
        &DELETED.replace("\"render0\"", "\"render00\""),
        &DELETED.replace("\"render0\"", "\"Render0\""),
        &DELETED.replace("\"render0\"", "\"render0-port\""),
        &DELETED.replace("\"device\": \"render0\"", "\"device\": [\"render0\"]"),
        &DELETED.replace("DEVICE_DELETED", "DEVICE_DELETED_SOON"),
        "{\"event\": \"X\", \"data\": {\"event\": \"DEVICE_DELETED\", \"data\": {\"device\": \"render0\"}, \"device\": \"render0\"}}\r\n",
        "{\"event\": \"DEVICE_DELETED\", \"device\": \"render0\"}\r\n",
        "{\"return\": {\"event\": \"DEVICE_DELETED\", \"data\": {\"device\": \"render0\"}}, \"id\": \"old\"}\r\n",
    ]
    .concat();
    let qemu = FakeQemu::answering("unplug-similar", similar);
    assert_eq!(
        qemu.backend().request_device_unplug(VM, "render0", SHORT),
        timed_out()
    );
}

#[test]
fn unplug_requires_both_command_response_and_event() {
    for (name, reply) in [
        ("unplug-only-event", DELETED),
        ("unplug-only-return", RETURN),
        ("unplug-silent", ""),
    ] {
        let qemu = FakeQemu::answering(name, reply);
        let started = Instant::now();
        assert_eq!(
            qemu.backend().request_device_unplug(VM, "render0", SHORT),
            timed_out(),
            "{name}"
        );
        assert!(started.elapsed() >= SHORT);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

#[test]
fn unrelated_event_traffic_cannot_extend_the_unplug_deadline() {
    let noise = "{\"event\": \"RTC_CHANGE\", \"data\": {}}\r\n";
    let root = test_directory("unplug-noise");
    std::fs::create_dir_all(root.join(format!("vm-{VM}"))).unwrap();
    let listener = UnixListener::bind(root.join(format!("vm-{VM}/qmp.sock"))).unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.write_all(b"{\"QMP\": {}}\r\n").unwrap();
        let requests = BufReader::new(stream.try_clone().unwrap()).lines();
        // `qmp_capabilities` and `query-name`.
        for request in requests.take(2) {
            let request = request.unwrap();
            let id = request.rsplit_once("\"id\":\"").unwrap().1;
            let reply = RETURN.replace("$ID", id.split('"').next().unwrap());
            stream.write_all(reply.as_bytes()).unwrap();
        }
        while stream.write_all(noise.as_bytes()).is_ok() {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let mut backend = QemuBackend::new(root.clone());
    backend
        .configure_vm_with_vhost_user_devices(VM, launch(), vec![device("inventory-a", "render0")])
        .unwrap();

    let started = Instant::now();
    assert_eq!(
        backend.request_device_unplug(VM, "render0", SHORT),
        timed_out()
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn unplug_reports_the_qmp_error_for_its_own_command() {
    let qemu = FakeQemu::answering(
        "unplug-error",
        "{\"id\": \"$ID\", \"error\": {\"class\": \"GenericError\", \"desc\": \"Bus 'pcie.0' does not support hotplugging\"}}\r\n",
    );
    let error = qemu
        .backend()
        .request_device_unplug(VM, "render0", LONG)
        .unwrap_err();
    assert!(
        matches!(&error, QemuBackendError::Qmp(message) if message.contains("does not support hotplugging")),
        "{error:?}"
    );
}

#[test]
fn unplug_reports_a_guest_rejection_for_the_same_device_only() {
    let rejection = DELETED.replace("DEVICE_DELETED", "DEVICE_UNPLUG_GUEST_ERROR");
    let other = rejection.replace("\"render0\"", "\"other\"");
    let qemu = FakeQemu::answering("unplug-rejected", [RETURN, &rejection].concat());
    assert_eq!(
        qemu.backend().request_device_unplug(VM, "render0", LONG),
        Err(QemuBackendError::DeviceUnplugRejected {
            vm_id: VM,
            guest_device_id: "render0".into(),
        })
    );

    let qemu = FakeQemu::answering("unplug-other-rejected", [RETURN, &other, DELETED].concat());
    assert_eq!(
        qemu.backend().request_device_unplug(VM, "render0", LONG),
        Ok(())
    );
}

#[test]
fn unplug_fails_closed_on_malformed_messages_and_disconnect() {
    for (name, reply) in [
        ("unplug-garbage", "not json\r\n"),
        ("unplug-truncated", "{\"event\": \"DEVICE_DELETED\"\r\n"),
        ("unplug-trailing", "{\"return\": {}} {}\r\n"),
        ("unplug-disconnect", HANG_UP),
    ] {
        let qemu = FakeQemu::answering(name, reply);
        assert!(
            matches!(
                qemu.backend().request_device_unplug(VM, "render0", LONG),
                Err(QemuBackendError::Qmp(_))
            ),
            "{name}"
        );
    }
    let nested = format!("{}\r\n", "[".repeat(100_000));
    let qemu = FakeQemu::answering("unplug-nested", nested);
    assert!(matches!(
        qemu.backend().request_device_unplug(VM, "render0", LONG),
        Err(QemuBackendError::Qmp(_))
    ));
}

#[test]
fn unplug_refuses_unconfigured_devices_without_contacting_qemu() {
    let qemu = FakeQemu::answering("unplug-unconfigured", [RETURN, DELETED].concat());
    let mut backend = qemu.backend();
    for id in [
        "",
        "disk0",
        "inventory-a",
        "render0-port",
        "render0\",\"x\":\"",
    ] {
        assert_eq!(
            backend.request_device_unplug(VM, id, SHORT),
            Err(QemuBackendError::DeviceNotConfigured {
                vm_id: VM,
                guest_device_id: id.into(),
            })
        );
    }
    assert_eq!(
        backend.request_device_unplug(99, "render0", SHORT),
        Err(QemuBackendError::UnknownVm { vm_id: 99 })
    );
    assert!(qemu.requests.lock().unwrap().is_empty());
}

#[test]
fn unplug_requires_a_running_vm() {
    let mut backend = QemuBackend::new(std::env::temp_dir().join("fole-missing-runtime"));
    backend
        .configure_vm_with_vhost_user_devices(VM, launch(), vec![device("inventory-a", "render0")])
        .unwrap();
    assert_eq!(
        backend.request_device_unplug(VM, "render0", SHORT),
        Err(QemuBackendError::NotRunning { vm_id: VM })
    );
}

#[test]
fn late_event_split_across_a_timeout_completes_the_next_request() {
    let (first_half, second_half) = DELETED.split_at(60);
    let mut unplug_requested = false;
    let qemu = FakeQemu::start("unplug-late", move |request| {
        if request.contains("device_del") {
            unplug_requested = true;
            [RETURN, first_half].concat()
        } else if std::mem::take(&mut unplug_requested) {
            [second_half, RETURN].concat()
        } else {
            RETURN.into()
        }
    });
    let mut backend = qemu.backend();

    assert_eq!(
        backend.request_device_unplug(VM, "render0", SHORT),
        timed_out()
    );
    assert_eq!(backend.request_device_unplug(VM, "render0", LONG), Ok(()));
    assert_eq!(qemu.unplug_requests().len(), 1);
}

// Real QEMU with a real vhost-user backend process.

/// Boot sector that either halts or acknowledges q35 ACPI PCI ejection requests.
fn guest_image(acknowledge_unplug: bool) -> Vec<u8> {
    let code: &[u8] = if acknowledge_unplug {
        &[
            0xfa, // cli
            0x66, 0x31, 0xdb, // xor ebx, ebx
            0xba, 0xd0, 0x0c, // next: mov dx, 0x0cd0 (bus selector)
            0x66, 0x89, 0xd8, // mov eax, ebx
            0x66, 0xef, // out dx, eax
            0xba, 0xc4, 0x0c, // mov dx, 0x0cc4 (pending removals)
            0x66, 0xed, // in eax, dx
            0x66, 0x85, 0xc0, // test eax, eax
            0x74, 0x05, // jz advance
            0xba, 0xc8, 0x0c, // mov dx, 0x0cc8 (eject)
            0x66, 0xef, // out dx, eax
            0x66, 0x43, // advance: inc ebx
            0x83, 0xe3, 0x0f, // and bx, 15
            0xeb, 0xe2, // jmp next
        ]
    } else {
        &[0xfa, 0xf4, 0xeb, 0xfd] // cli; hlt; jmp hlt
    };
    let mut image = vec![0; 1024 * 1024];
    image[..code.len()].copy_from_slice(code);
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    image
}

/// A vhost-user backend process owned by the test.
struct DeviceBackend(Child);

impl DeviceBackend {
    fn storage(executable: &Path, image: &Path, socket: &Path) -> Self {
        let mut command = Command::new(executable);
        command
            .arg("--blockdev")
            .arg(format!(
                "driver=file,node-name=data,filename={}",
                image.display()
            ))
            .arg("--export")
            .arg(format!(
                "type=vhost-user-blk,id=export,node-name=data,addr.type=unix,addr.path={}",
                socket.display()
            ));
        Self::start(command, socket)
    }

    fn gpu(executable: &Path, socket: &Path) -> Self {
        let mut command = Command::new(executable);
        command.arg("--socket-path").arg(socket);
        Self::start(command, socket)
    }

    fn start(mut command: Command, socket: &Path) -> Self {
        let backend = Self(command.spawn().unwrap());
        let deadline = Instant::now() + LONG;
        while !socket.exists() {
            assert!(Instant::now() < deadline, "device backend did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        backend
    }
}

impl Drop for DeviceBackend {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct RealVm {
    root: PathBuf,
    device_backend: DeviceBackend,
    manager: HypervisorManager<QemuBackend>,
}

impl Drop for RealVm {
    fn drop(&mut self) {
        let _ = self.manager.stop_immediately(VM);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Starts a managed VM, or returns `None` when the required programs are absent.
fn start_real_vm(name: &str, model: &str, acknowledge_unplug: bool) -> Option<RealVm> {
    let executable = PathBuf::from(std::env::var_os("FOLE_QEMU_BINARY")?);
    start_real_vm_with_executable(name, model, acknowledge_unplug, executable)
}

fn start_real_vm_with_executable(
    name: &str,
    model: &str,
    acknowledge_unplug: bool,
    executable: PathBuf,
) -> Option<RealVm> {
    let candidates = if model == "vhost-user-gpu-pci" {
        vec![
            PathBuf::from("/usr/lib/qemu/vhost-user-gpu"),
            PathBuf::from("/usr/libexec/vhost-user-gpu"),
        ]
    } else {
        vec![
            executable.with_file_name("qemu-storage-daemon"),
            PathBuf::from("/usr/bin/qemu-storage-daemon"),
        ]
    };
    let Some(program) = candidates.iter().find(|path| path.exists()) else {
        eprintln!("Skipping {model} integration because its backend program is unavailable");
        return None;
    };
    let root = test_directory(name);
    let (boot, data, socket) = (
        root.join("boot.raw"),
        root.join("data.raw"),
        root.join("device.sock"),
    );
    std::fs::write(&boot, guest_image(acknowledge_unplug)).unwrap();
    std::fs::write(&data, vec![0; 1024 * 1024]).unwrap();
    let device_backend = if model == "vhost-user-gpu-pci" {
        DeviceBackend::gpu(program, &socket)
    } else {
        DeviceBackend::storage(program, &data, &socket)
    };

    let mut backend =
        QemuBackend::new(root.join("runtime")).with_shutdown_timeout(Duration::from_millis(100));
    let mut config = launch();
    config.executable = executable;
    config.disks.push(QemuDiskConfig {
        id: "boot0".into(),
        image: boot,
        format: DiskFormat::Raw,
        read_only: false,
    });
    backend
        .configure_vm_with_vhost_user_devices(
            VM,
            config,
            vec![QemuVhostUserDeviceConfig {
                device_id: "inventory-a".into(),
                id: "render0".into(),
                model: model.into(),
                socket,
                virtio_device_id: (model == "vhost-user-test-device-pci").then_some(60),
                queue_count: (model == "vhost-user-test-device-pci").then_some(1),
                queue_size: (model == "vhost-user-test-device-pci").then_some(128),
            }],
        )
        .unwrap();
    let mut vm = RealVm {
        root,
        device_backend,
        manager: HypervisorManager::new(backend, ResourceLedger::new(RESOURCES)),
    };
    let manager = &mut vm.manager;
    manager.register(VM, RESOURCES).unwrap();
    // The model can be a GPU, which a headless VM may not use.
    manager
        .set_device_profile(VM, fole::device_policy::DeviceProfile::OwnerDesktop)
        .unwrap();
    manager
        .attach_storage(
            VM,
            StorageAttachment {
                volume_id: 1,
                device_id: "boot0".into(),
                role: StorageRole::Boot,
                access: StorageAccess::ReadWrite,
            },
        )
        .unwrap();
    assert!(
        manager.start(VM).is_err(),
        "a configured device without persisted metadata must not launch"
    );
    manager
        .set_device_assignments(VM, vec![assignment("inventory-a", "render0")])
        .unwrap();
    manager.start(VM).unwrap();
    Some(vm)
}

#[test]
fn real_qemu_fork_test_device_can_be_confirmed_unplugged() {
    let Some(qemu) = std::env::var_os("FOLE_QEMU_FORK_BINARY").map(PathBuf::from) else {
        return;
    };
    let devices = Command::new(&qemu)
        .arg("-device")
        .arg("help")
        .output()
        .unwrap();
    let devices = String::from_utf8_lossy(&devices.stdout);
    if !devices.contains("vhost-user-test-device-pci") {
        eprintln!("Skipping QEMU fork hot-unplug test because the device is unavailable");
        return;
    }

    // Local build-tree QEMU needs its BIOS data directory supplied explicitly.
    let wrapper_root = test_directory("qemu-fork-wrapper");
    let wrapper = wrapper_root.join("qemu-system-x86_64");
    let quoted_qemu = qemu.display().to_string().replace('\'', "'\\''");
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\nexec '{quoted_qemu}' -L /usr/share/qemu \"$@\"\n"),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();

    let Some(mut vm) = start_real_vm_with_executable(
        "vhost-user-test-device",
        "vhost-user-test-device-pci",
        true,
        wrapper,
    ) else {
        let _ = std::fs::remove_dir_all(wrapper_root);
        return;
    };
    vm.manager
        .backend_mut()
        .request_device_unplug(VM, "render0", Duration::from_secs(20))
        .unwrap();
    assert!(vm.manager.backend_mut().is_running(VM).unwrap());
    assert_eq!(vm.manager.device_assignments(VM).unwrap().len(), 1);
    vm.manager.stop_immediately(VM).unwrap();
    drop(vm);
    std::fs::remove_dir_all(wrapper_root).unwrap();
}

#[test]
fn real_qemu_confirms_unplug_only_after_the_guest_acknowledges() {
    let Some(mut vm) = start_real_vm("vhost-user-ack", "vhost-user-blk-pci", true) else {
        return;
    };
    // The guest needs time to boot far enough to answer the request.
    vm.manager
        .backend_mut()
        .request_device_unplug(VM, "render0", Duration::from_secs(20))
        .unwrap();

    assert!(vm.manager.backend_mut().is_running(VM).unwrap());
    // Removal from the guest does not end the device's backend process, and the
    // assignment metadata remains for the consumer to update.
    assert!(vm.device_backend.0.try_wait().unwrap().is_none());
    assert!(UnixStream::connect(vm.root.join("device.sock")).is_ok());
    assert_eq!(vm.manager.device_assignments(VM).unwrap().len(), 1);
    vm.manager.stop_immediately(VM).unwrap();
}

#[test]
fn real_qemu_unplug_times_out_when_the_guest_does_not_cooperate() {
    let Some(mut vm) = start_real_vm("vhost-user-halted", "vhost-user-blk-pci", false) else {
        return;
    };
    assert_eq!(
        vm.manager
            .backend_mut()
            .request_device_unplug(VM, "render0", Duration::from_secs(1)),
        timed_out()
    );
    assert!(vm.manager.backend_mut().is_running(VM).unwrap());
    vm.manager.stop_immediately(VM).unwrap();
    assert!(!vm.manager.backend_mut().is_running(VM).unwrap());
}

/// QEMU 11.1.4 starts this model but refuses to unplug it, so releasing a GPU
/// attached this way requires stopping the VM.
#[test]
fn real_qemu_gpu_model_starts_but_its_unplug_is_never_reported_as_success() {
    let Some(mut vm) = start_real_vm("vhost-user-gpu", "vhost-user-gpu-pci", false) else {
        return;
    };
    let error = vm
        .manager
        .backend_mut()
        .request_device_unplug(VM, "render0", Duration::from_secs(1))
        .unwrap_err();
    eprintln!("vhost-user-gpu-pci unplug: {error}");
    assert!(vm.manager.backend_mut().is_running(VM).unwrap());
    vm.manager.stop_immediately(VM).unwrap();
    assert!(!vm.manager.backend_mut().is_running(VM).unwrap());
}
