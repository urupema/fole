// SPDX-License-Identifier: BSD-3-Clause

//! A host display group and evdev inputs handed to one desktop VM together, using
//! synthetic snapshots. No PCI function or input device is opened.
#![cfg(target_os = "linux")]

use fole::{
    capabilities::{
        IommuGroupInfo, KernelFeatureState, LinuxHostSnapshot, PciDeviceInfo, ProbeStatus,
    },
    device::DeviceAssignment,
    qemu::{
        build_arguments_for_bindings, plan_vfio_display_groups, plan_vfio_groups, QemuAccelerator,
        QemuBackend, QemuBackendError, QemuBindings, QemuConfigError, QemuDesktopPassthroughConfig,
        QemuEvdevInputConfig, QemuLaunchConfig, QemuVfioFunctionConfig, QemuVfioGroupConfig,
        QemuVfioPlanError,
    },
    VmConfig,
};

const GPU: &str = "0000:03:00.0";
const AUDIO: &str = "0000:03:00.1";
const VGA_CLASS: u32 = 0x03_0000;
const AUDIO_CLASS: u32 = 0x04_0300;

/// Group 14 holds both functions. The GPU reports `gpu_class`.
fn snapshot(gpu_class: u32) -> LinuxHostSnapshot {
    let pci = |bdf: &str, device_id, class| PciDeviceInfo {
        bdf: bdf.into(),
        vendor_id: 0x1002,
        device_id,
        class,
        driver: Some("vfio-pci".into()),
        iommu_group: Some("14".into()),
    };
    LinuxHostSnapshot {
        kvm_device: ProbeStatus::Present,
        sev: KernelFeatureState::NotReported,
        sev_snp: KernelFeatureState::NotReported,
        tdx: KernelFeatureState::NotReported,
        tpm_inventory: ProbeStatus::Unavailable,
        tpms: vec![],
        iommu_inventory: ProbeStatus::Present,
        iommu_groups: vec![IommuGroupInfo {
            id: "14".into(),
            devices: vec![GPU.into(), AUDIO.into()],
        }],
        pci_inventory: ProbeStatus::Present,
        pci_devices: vec![pci(GPU, 1, gpu_class), pci(AUDIO, 2, AUDIO_CLASS)],
    }
}

fn display_group() -> QemuVfioGroupConfig {
    let function = |bdf: &str, device_id| QemuVfioFunctionConfig {
        bdf: bdf.into(),
        vendor_id: 0x1002,
        device_id,
    };
    QemuVfioGroupConfig {
        device_id: "host-display".into(),
        id: "display0".into(),
        // The display need not be the first function listed.
        functions: vec![function(AUDIO, 2), function(GPU, 1)],
    }
}

fn input(id: &str, path: &str, grab_all: bool) -> QemuEvdevInputConfig {
    QemuEvdevInputConfig {
        id: id.into(),
        path: path.into(),
        grab_all,
    }
}

fn desktop() -> QemuDesktopPassthroughConfig {
    QemuDesktopPassthroughConfig {
        displays: vec![display_group()],
        inputs: vec![
            input("kbd0", "/dev/input/event3", true),
            input("mouse0", "/dev/input/event4", false),
        ],
    }
}

fn launch() -> QemuLaunchConfig {
    QemuLaunchConfig {
        executable: "qemu-system-x86_64".into(),
        machine: "q35".into(),
        cpu: "host".into(),
        accelerator: QemuAccelerator::Kvm,
        disks: vec![],
        networks: vec![],
    }
}

fn backend() -> QemuBackend {
    QemuBackend::new(std::env::temp_dir().join("fole-desktop-unused"))
}

#[test]
fn group_with_any_display_controller_is_planned_like_other_groups() {
    // VGA, XGA, 3D, and other display controllers.
    for class in [VGA_CLASS, 0x03_0100, 0x03_0200, 0x03_8000] {
        let host = snapshot(class);
        let plan = plan_vfio_display_groups(&[display_group()], &host);
        assert!(plan.is_ok(), "{class:#08x}: {plan:?}");
        assert_eq!(plan, plan_vfio_groups(&[display_group()], &host));
    }
}

#[test]
fn group_without_a_display_controller_is_refused() {
    // The last class has the display code in its subclass only.
    for class in [AUDIO_CLASS, 0x02_0000, 0x0c_0330, 0x00_0300] {
        assert_eq!(
            plan_vfio_display_groups(&[display_group()], &snapshot(class)),
            Err(QemuVfioPlanError::NoDisplayFunction("host-display".into())),
            "{class:#08x}"
        );
    }
}

#[test]
fn display_group_must_still_be_a_whole_bound_iommu_group() {
    let mut partial = display_group();
    partial.functions.remove(0);
    assert_eq!(
        plan_vfio_display_groups(&[partial], &snapshot(VGA_CLASS)),
        Err(QemuVfioPlanError::IncompleteGroup {
            iommu_group: "14".into(),
            member: AUDIO.into(),
        })
    );

    let mut host = snapshot(VGA_CLASS);
    host.pci_devices[0].driver = Some("amdgpu".into());
    assert_eq!(
        plan_vfio_display_groups(&[display_group()], &host),
        Err(QemuVfioPlanError::NotBoundToVfioPci {
            bdf: GPU.into(),
            driver: Some("amdgpu".into()),
        })
    );
}

#[test]
fn display_plan_and_inputs_build_one_command_line() {
    let desktop = desktop();
    let plan = plan_vfio_display_groups(&desktop.displays, &snapshot(VGA_CLASS)).unwrap();
    let arguments: Vec<_> = build_arguments_for_bindings(
        &launch(),
        VmConfig {
            vcpus: 1,
            memory_mib: 64,
        },
        "/tmp/qmp.sock",
        &QemuBindings {
            devices: &[DeviceAssignment {
                device_id: "host-display".into(),
                guest_device_id: "display0".into(),
            }],
            vfio: Some(&plan),
            inputs: &desktop.inputs,
            ..QemuBindings::default()
        },
    )
    .unwrap()
    .into_iter()
    .map(|argument| argument.into_string().unwrap())
    .collect();
    let qmp = arguments.len() - 2;
    assert_eq!(
        arguments[qmp - 12..qmp],
        [
            "-device",
            "pcie-root-port,id=display0-fn0-port,bus=pcie.0,chassis=1",
            "-device",
            "vfio-pci,host=0000:03:00.0,id=display0-fn0,bus=display0-fn0-port",
            "-device",
            "pcie-root-port,id=display0-fn1-port,bus=pcie.0,chassis=2",
            "-device",
            "vfio-pci,host=0000:03:00.1,id=display0-fn1,bus=display0-fn1-port",
            "-object",
            "input-linux,id=kbd0,evdev=/dev/input/event3,grab_all=on",
            "-object",
            "input-linux,id=mouse0,evdev=/dev/input/event4,grab_all=off",
        ]
    );
}

#[test]
fn refused_inputs_leave_the_vm_and_its_display_unconfigured() {
    let mut backend = backend();
    let mut invalid = desktop();
    invalid.inputs[1].path = "event4".into();
    assert_eq!(
        backend.configure_vm_with_desktop_passthrough(1, launch(), invalid),
        Err(QemuBackendError::Config(QemuConfigError::InvalidEvdevPath(
            "event4".into()
        )))
    );
    // Neither the VM ID nor the PCI functions were claimed by the refused call.
    assert_eq!(
        backend.configure_vm_with_desktop_passthrough(2, launch(), desktop()),
        Ok(())
    );
    assert_eq!(backend.configure_vm(1, launch()), Ok(()));
}

#[test]
fn display_can_be_configured_for_one_vm_only() {
    let mut backend = backend();
    backend
        .configure_vm_with_desktop_passthrough(1, launch(), desktop())
        .unwrap();
    assert_eq!(
        backend.configure_vm_with_desktop_passthrough(2, launch(), desktop()),
        Err(QemuBackendError::VfioFunctionAlreadyConfigured {
            bdf: AUDIO.into(),
            owner_vm_id: 1,
        })
    );
}

const SECOND_GPU: &str = "0000:04:00.0";

/// A second display in its own IOMMU group. The GPU reports `class`.
fn with_second_display(mut host: LinuxHostSnapshot, class: u32) -> LinuxHostSnapshot {
    host.iommu_groups.push(IommuGroupInfo {
        id: "15".into(),
        devices: vec![SECOND_GPU.into()],
    });
    host.pci_devices.push(PciDeviceInfo {
        bdf: SECOND_GPU.into(),
        vendor_id: 0x10de,
        device_id: 3,
        class,
        driver: Some("vfio-pci".into()),
        iommu_group: Some("15".into()),
    });
    host
}

fn second_display_group() -> QemuVfioGroupConfig {
    QemuVfioGroupConfig {
        device_id: "host-display-2".into(),
        id: "display1".into(),
        functions: vec![QemuVfioFunctionConfig {
            bdf: SECOND_GPU.into(),
            vendor_id: 0x10de,
            device_id: 3,
        }],
    }
}

#[test]
fn several_displays_are_planned_together_and_each_must_be_a_display() {
    let groups = [display_group(), second_display_group()];
    let host = with_second_display(snapshot(VGA_CLASS), VGA_CLASS);
    let plan = plan_vfio_display_groups(&groups, &host);
    assert!(plan.is_ok(), "{plan:?}");
    assert_eq!(plan, plan_vfio_groups(&groups, &host));

    let host = with_second_display(snapshot(VGA_CLASS), 0x02_0000);
    assert_eq!(
        plan_vfio_display_groups(&groups, &host),
        Err(QemuVfioPlanError::NoDisplayFunction(
            "host-display-2".into()
        ))
    );
}

#[test]
fn display_listed_twice_is_refused() {
    let mut again = display_group();
    again.device_id = "another-name".into();
    again.id = "display1".into();
    assert_eq!(
        plan_vfio_display_groups(&[display_group(), again], &snapshot(VGA_CLASS)),
        Err(QemuVfioPlanError::DuplicateFunction(AUDIO.into()))
    );
}

#[test]
fn inputs_without_any_display_group_configure_nothing() {
    let mut backend = backend();
    let mut headless = desktop();
    headless.displays.clear();
    assert_eq!(
        backend.configure_vm_with_desktop_passthrough(1, launch(), headless),
        Err(QemuBackendError::NoDisplayGroup { vm_id: 1 })
    );
    assert_eq!(backend.configure_vm(1, launch()), Ok(()));
}

#[test]
fn every_display_of_a_vm_is_kept_from_other_vms() {
    let mut backend = backend();
    let mut both = desktop();
    both.displays.push(second_display_group());
    backend
        .configure_vm_with_desktop_passthrough(1, launch(), both)
        .unwrap();
    let mut second = desktop();
    second.displays = vec![second_display_group()];
    assert_eq!(
        backend.configure_vm_with_desktop_passthrough(2, launch(), second),
        Err(QemuBackendError::VfioFunctionAlreadyConfigured {
            bdf: SECOND_GPU.into(),
            owner_vm_id: 1,
        })
    );
}

#[test]
fn configured_vm_cannot_be_configured_again() {
    let mut backend = backend();
    backend.configure_vm(1, launch()).unwrap();
    assert_eq!(
        backend.configure_vm_with_desktop_passthrough(1, launch(), desktop()),
        Err(QemuBackendError::DuplicateVm { vm_id: 1 })
    );
}

/// Launches of a stand-in QEMU that sleeps and holds whatever a real one would grab.
/// None uses a display group, which needs a live VFIO device. Unit tests in
/// `src/qemu/backend.rs` cover a group together with inputs.
mod process {
    use super::*;
    use fole::{
        capabilities::IsolationProfile,
        device::{
            DeviceAssignmentError, DeviceAssignmentLedger, DeviceDescriptor, DeviceHealth,
            PreemptionAction,
        },
        device_policy::DeviceProfile,
        lifecycle::VmState,
        manager::{HypervisorError, HypervisorManager, VmBackend},
        persistence::{ManagerSnapshot, ManagerStore, StoreError},
        qemu::QemuVhostUserDeviceConfig,
        reservation::ResourceLedger,
    };
    use std::{
        io::{BufRead, BufReader, Write},
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    const VM: u64 = 1;

    fn start(backend: &mut QemuBackend) -> Result<(), String> {
        let resources = VmConfig {
            vcpus: 1,
            memory_mib: 64,
        };
        backend.start(VM, resources, IsolationProfile::Standard, &[], &[], &[])
    }

    /// Runs the closure and fails instead of saving a running VM.
    struct StoreFailingOnceRunning<F>(F);

    impl<F: FnMut()> ManagerStore for StoreFailingOnceRunning<F> {
        fn load(&mut self) -> Result<Option<ManagerSnapshot>, StoreError> {
            Ok(None)
        }

        fn save(&mut self, snapshot: &ManagerSnapshot) -> Result<(), StoreError> {
            if snapshot.vms.iter().any(|vm| vm.state == VmState::Running) {
                (self.0)();
                return Err(StoreError::Io("injected write failure".into()));
            }
            Ok(())
        }
    }

    /// Manages a VM with inputs that ignores `quit`. `on_failure` gets the runtime
    /// directory once its process is running and just before the save fails.
    fn manager_with_failing_store(
        name: &str,
        on_failure: impl Fn(&Path) + 'static,
    ) -> (HypervisorManager<QemuBackend>, PathBuf) {
        let (backend, runtime) = backend_running(name, SLEEP, true);
        serve(&runtime, |_, _| ACCEPTED);
        let directory = runtime.clone();
        let store = StoreFailingOnceRunning(move || {
            assert!(is_alive(&pid(&directory)), "the start did not succeed");
            on_failure(&directory);
        });
        let resources = VmConfig {
            vcpus: 1,
            memory_mib: 64,
        };
        let capacity = ResourceLedger::new(resources);
        let mut manager =
            HypervisorManager::with_store(backend, capacity, Box::new(store)).unwrap();
        manager.register(VM, resources).unwrap();
        manager
            .set_device_profile(VM, DeviceProfile::OwnerDesktop)
            .unwrap();
        (manager, runtime)
    }

    /// Returns a backend whose VM runs `script`, and its runtime directory.
    fn backend_running(name: &str, script: &str, inputs: bool) -> (QemuBackend, PathBuf) {
        let runtime = std::env::temp_dir().join(format!("fole-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&runtime).unwrap();
        let executable = runtime.join("fake-qemu");
        // Written by another process, so no parallel test can inherit a writable
        // descriptor and make the launch fail with ETXTBSY.
        let written = std::process::Command::new("sh")
            .args(["-c", r#"printf '%s\n' "$2" > "$1" && chmod +x "$1""#, "sh"])
            .arg(&executable)
            .arg(format!("#!/bin/sh\n{script}"))
            .status()
            .unwrap();
        assert!(written.success());
        let mut backend = QemuBackend::new(runtime.clone());
        let config = QemuLaunchConfig {
            executable,
            ..launch()
        };
        backend.configure_vm(VM, config).unwrap();
        if inputs {
            backend.set_inputs(VM, desktop().inputs).unwrap();
        }
        (backend, runtime)
    }

    const SLEEP: &str = r#"echo $$ > "$0.tmp"; mv "$0.tmp" "$0.pid"; exec sleep 60"#;

    fn pid(runtime: &Path) -> String {
        let file = runtime.join("fake-qemu.pid");
        while !file.exists() {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::fs::read_to_string(file).unwrap().trim().into()
    }

    fn is_alive(pid: &str) -> bool {
        Path::new("/proc").join(pid).exists()
    }

    fn kill(pid: &str) {
        let _ = std::process::Command::new("kill")
            .args(["-9", pid])
            .status();
    }

    /// Serves one QMP session for the sleeping process. `answer` gets each command
    /// and the PID, and returns the response member, [`SILENT`], or [`DISCONNECT`].
    /// Returns the commands received.
    fn serve(
        runtime: &Path,
        answer: impl Fn(&str, &str) -> &'static str + Send + 'static,
    ) -> Arc<Mutex<Vec<String>>> {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let (received, runtime) = (commands.clone(), runtime.to_owned());
        std::thread::spawn(move || {
            let pid = pid(&runtime);
            let socket = runtime.join(format!("vm-{VM}")).join("qmp.sock");
            let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            // This thread can outlive the process, but a real QEMU's listener cannot.
            drop(listener);
            stream.write_all(b"{\"QMP\": {}}\r\n").unwrap();
            for request in BufReader::new(stream.try_clone().unwrap()).lines() {
                let Ok(request) = request else { return };
                let field = |name: &str| {
                    let (_, rest) = request.split_once(&format!("\"{name}\":\"")).unwrap();
                    rest.split('"').next().unwrap().to_owned()
                };
                let command = field("execute");
                let member = if ["qmp_capabilities", "query-name"].contains(&command.as_str()) {
                    r#""return": {}"#
                } else {
                    answer(&command, &pid)
                };
                received.lock().unwrap().push(command);
                match member {
                    SILENT => continue,
                    DISCONNECT => return,
                    _ => {}
                }
                let reply = format!("{{{member}, \"id\": \"{}\"}}\r\n", field("id"));
                if stream.write_all(reply.as_bytes()).is_err() {
                    return;
                }
            }
        });
        commands
    }

    const ACCEPTED: &str = r#""return": {}"#;
    /// Leaves the command without a response.
    const SILENT: &str = "silent";
    /// Closes the session instead of responding.
    const DISCONNECT: &str = "disconnect";
    const REFUSED: &str = r#""error": {"class": "GenericError", "desc": "refused"}"#;

    fn assert_stop_ends_the_process(name: &str, answer: &'static str) {
        let (backend, runtime) = backend_running(name, SLEEP, true);
        let mut backend = backend.with_shutdown_timeout(Duration::from_millis(100));
        serve(&runtime, move |_, _| answer);
        start(&mut backend).unwrap();
        let pid = pid(&runtime);
        assert!(is_alive(&pid));

        let stopped = backend.stop(VM);

        let alive = is_alive(&pid);
        kill(&pid);
        assert!(!alive, "the inputs are still held after {stopped:?}");
        assert_eq!(stopped, Ok(()));
        assert_eq!(backend.is_running(VM), Ok(false));
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn stop_ends_a_vm_with_inputs_that_ignores_accepted_requests() {
        assert_stop_ends_the_process("desktop-stop-ignored", ACCEPTED);
    }

    #[test]
    fn stop_ends_a_vm_with_inputs_that_refuses_every_request() {
        assert_stop_ends_the_process("desktop-stop-refused", REFUSED);
    }

    #[test]
    fn failed_powerdown_request_still_leaves_the_guest_its_grace_period() {
        let (backend, runtime) = backend_running("desktop-stop-grace", SLEEP, true);
        let mut backend = backend.with_shutdown_timeout(Duration::from_secs(20));
        // The guest shuts down although QEMU reported an error for the request.
        let commands = serve(&runtime, |command, pid| {
            assert_ne!(command, "quit", "the grace period was cut short");
            let pid = pid.to_owned();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                kill(&pid);
            });
            REFUSED
        });
        start(&mut backend).unwrap();

        let stopped = backend.stop(VM);

        kill(&pid(&runtime));
        assert_eq!(stopped, Ok(()));
        assert_eq!(
            *commands.lock().unwrap(),
            [
                "qmp_capabilities",
                "query-name",
                "query-status",
                "system_powerdown"
            ]
        );
        std::fs::remove_dir_all(runtime).unwrap();
    }

    const SUSPENDED: &str = r#""return": {"status": "suspended", "running": false}"#;
    const RUNNING: &str = r#""return": {"status": "running", "running": true}"#;

    /// Stops a VM without inputs and returns the commands sent for the stop. The
    /// peer answers through `answer`, which gets each command and how many times it
    /// was sent, and ends the process if it returns `None`.
    fn commands_of_stop(
        name: &str,
        grace: Duration,
        answer: impl Fn(&str, usize) -> Option<&'static str> + Send + 'static,
    ) -> (Result<(), String>, Vec<String>) {
        let (backend, runtime) = backend_running(name, SLEEP, false);
        let mut backend = backend.with_shutdown_timeout(grace);
        let sent = Mutex::new(Vec::<String>::new());
        let commands = serve(&runtime, move |command, pid| {
            let mut sent = sent.lock().unwrap();
            sent.push(command.into());
            let count = sent.iter().filter(|earlier| *earlier == command).count();
            answer(command, count).unwrap_or_else(|| {
                kill(pid);
                ACCEPTED
            })
        });
        start(&mut backend).unwrap();

        let stopped = backend.stop(VM);

        if is_alive(&pid(&runtime)) {
            backend.stop_immediately(VM).unwrap();
        }
        std::fs::remove_dir_all(runtime).unwrap();
        let commands = commands.lock().unwrap()[2..].to_vec();
        (stopped, commands)
    }

    #[test]
    fn stop_wakes_a_suspended_guest_before_it_requests_powerdown() {
        let (stopped, commands) = commands_of_stop(
            "desktop-stop-suspended",
            Duration::from_secs(20),
            |command, _| match command {
                "query-status" => Some(SUSPENDED),
                "system_wakeup" => Some(ACCEPTED),
                _ => None,
            },
        );
        assert_eq!(stopped, Ok(()));
        assert_eq!(
            commands,
            ["query-status", "system_wakeup", "system_powerdown"]
        );
    }

    #[test]
    fn stop_requests_powerdown_although_the_guest_cannot_be_woken() {
        let (stopped, commands) = commands_of_stop(
            "desktop-stop-no-wakeup",
            Duration::from_secs(20),
            |command, _| match command {
                "query-status" => Some(SUSPENDED),
                "system_wakeup" => Some(REFUSED),
                _ => None,
            },
        );
        assert_eq!(stopped, Ok(()));
        assert_eq!(
            commands,
            ["query-status", "system_wakeup", "system_powerdown"]
        );
    }

    #[test]
    fn stop_repeats_a_powerdown_request_that_the_guest_ignored() {
        let (stopped, commands) = commands_of_stop(
            "desktop-stop-repeat",
            Duration::from_secs(3),
            |command, count| match (command, count) {
                ("query-status", _) => Some(RUNNING),
                ("system_powerdown", 1) => Some(ACCEPTED),
                _ => None,
            },
        );
        assert_eq!(stopped, Ok(()));
        assert_eq!(
            commands,
            [
                "query-status",
                "system_powerdown",
                "query-status",
                "system_powerdown"
            ]
        );
    }

    /// Manages a started VM without inputs whose QMP peer answers through `answer`.
    fn started_manager(
        name: &str,
        grace: Duration,
        answer: impl Fn(&str, &str) -> &'static str + Send + 'static,
    ) -> (
        HypervisorManager<QemuBackend>,
        Arc<Mutex<Vec<String>>>,
        PathBuf,
    ) {
        let (backend, runtime) = backend_running(name, SLEEP, false);
        let commands = serve(&runtime, answer);
        let resources = VmConfig {
            vcpus: 1,
            memory_mib: 64,
        };
        let mut manager = HypervisorManager::new(
            backend.with_shutdown_timeout(grace),
            ResourceLedger::new(resources),
        );
        manager.register(VM, resources).unwrap();
        manager.start(VM).unwrap();
        assert_eq!(manager.resources().available().vcpus, 0);
        (manager, commands, runtime)
    }

    #[test]
    fn manager_stop_wakes_a_suspended_guest_and_repeats_until_it_powers_off() {
        let requests = Mutex::new(0);
        let (mut manager, commands, runtime) = started_manager(
            "manager-stop-suspended",
            Duration::from_secs(3),
            move |command, pid| match command {
                "query-status" => SUSPENDED,
                "system_powerdown" => {
                    let mut requests = requests.lock().unwrap();
                    *requests += 1;
                    // The guest misses the first request while it wakes up.
                    if *requests == 2 {
                        kill(pid);
                    }
                    ACCEPTED
                }
                _ => ACCEPTED,
            },
        );

        let stopped = manager.stop(VM);

        kill(&pid(&runtime));
        std::fs::remove_dir_all(runtime).unwrap();
        assert_eq!(stopped, Ok(()));
        assert_eq!(manager.state(VM), Some(VmState::Stopped));
        assert_eq!(manager.resources().available().vcpus, 1);
        assert_eq!(
            commands.lock().unwrap()[2..],
            [
                "query-status",
                "system_wakeup",
                "system_powerdown",
                "query-status",
                "system_wakeup",
                "system_powerdown"
            ]
        );
    }

    #[test]
    fn manager_stop_sends_nothing_to_a_guest_that_already_stopped() {
        let (mut manager, commands, runtime) = started_manager(
            "manager-stop-already-stopped",
            Duration::from_secs(20),
            |_, _| ACCEPTED,
        );
        let pid = pid(&runtime);
        kill(&pid);
        // The backend has not reaped its child yet, so the exit shows as a zombie.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap()
            .contains(") Z ")
        {
            assert!(Instant::now() < deadline, "the process did not exit");
            std::thread::sleep(Duration::from_millis(1));
        }

        let stopped = manager.stop(VM);
        let repeated = manager.stop(VM);

        std::fs::remove_dir_all(runtime).unwrap();
        assert_eq!(stopped, Ok(()));
        assert!(
            matches!(repeated, Err(HypervisorError::Lifecycle(_))),
            "{repeated:?}"
        );
        assert_eq!(manager.state(VM), Some(VmState::Stopped));
        assert_eq!(manager.resources().available().vcpus, 1);
        assert_eq!(
            *commands.lock().unwrap(),
            ["qmp_capabilities", "query-name"]
        );
    }

    /// For example a guest whose power button is configured to suspend it.
    #[test]
    fn stop_wakes_a_guest_that_suspended_after_the_first_request() {
        let (stopped, commands) = commands_of_stop(
            "desktop-stop-late-suspend",
            Duration::from_secs(3),
            |command, count| match (command, count) {
                ("query-status", 1) => Some(RUNNING),
                ("query-status", _) => Some(SUSPENDED),
                ("system_powerdown", 1) | ("system_wakeup", _) => Some(ACCEPTED),
                _ => None,
            },
        );
        assert_eq!(stopped, Ok(()));
        assert_eq!(
            commands,
            [
                "query-status",
                "system_powerdown",
                "query-status",
                "system_wakeup",
                "system_powerdown"
            ]
        );
    }

    #[test]
    fn stop_limits_powerdown_requests_and_still_quits_after_the_grace_period() {
        let begun = Instant::now();
        let (stopped, commands) = commands_of_stop(
            "desktop-stop-bounded",
            Duration::from_millis(1500),
            |command, count| match (command, count) {
                ("quit", _) => None,
                // Failed repeats must not end the stop early.
                ("system_powerdown", 2..) => Some(REFUSED),
                _ => Some(ACCEPTED),
            },
        );
        assert_eq!(stopped, Ok(()));
        assert!(begun.elapsed() >= Duration::from_millis(1500));
        let sent = |name: &str| commands.iter().filter(|command| *command == name).count();
        assert_eq!(sent("system_powerdown"), 3, "{commands:?}");
        assert_eq!(sent("system_wakeup"), 0, "{commands:?}");
        assert_eq!(commands.last().unwrap(), "quit");
    }

    /// Each command can wait two seconds, so repeats could outlast the grace period.
    #[test]
    fn stop_quits_on_time_although_qmp_stops_answering() {
        for unanswered in ["query-status", "system_wakeup", "system_powerdown"] {
            let begun = Instant::now();
            let (stopped, commands) = commands_of_stop(
                &format!("desktop-stop-silent-{unanswered}"),
                Duration::from_millis(600),
                move |command, count| match command {
                    "quit" => None,
                    _ if command == unanswered && count > 1 => Some(SILENT),
                    "query-status" => Some(SUSPENDED),
                    _ => Some(ACCEPTED),
                },
            );
            let elapsed = begun.elapsed();
            assert_eq!(stopped, Ok(()), "{unanswered}");
            assert_eq!(commands.last().unwrap(), "quit", "{unanswered}");
            assert!(elapsed >= Duration::from_millis(600), "{elapsed:?}");
            assert!(
                elapsed < Duration::from_millis(1900),
                "{unanswered}: quit was delayed to {elapsed:?}"
            );
        }
    }

    /// QEMU closes QMP shortly before its process can be reaped.
    #[test]
    fn stop_confirms_an_exit_that_interrupts_the_first_request() {
        for interrupted in ["query-status", "system_powerdown"] {
            let name = format!("desktop-stop-exiting-{interrupted}");
            let (backend, runtime) = backend_running(&name, SLEEP, false);
            let mut backend = backend.with_shutdown_timeout(Duration::from_secs(20));
            serve(&runtime, move |command, pid| {
                if command != interrupted {
                    return RUNNING;
                }
                let pid = pid.to_owned();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(200));
                    kill(&pid);
                });
                DISCONNECT
            });
            start(&mut backend).unwrap();

            let stopped = backend.stop(VM);

            let running = backend.is_running(VM);
            backend.stop_immediately(VM).unwrap();
            std::fs::remove_dir_all(runtime).unwrap();
            assert_eq!(stopped, Ok(()), "{interrupted}");
            assert_eq!(running, Ok(false), "{interrupted}");
        }
    }

    /// Without QMP nothing can ask the guest to shut down, so waiting out the grace
    /// period would only block the manager.
    #[test]
    fn stop_that_loses_qmp_to_a_live_process_fails_soon_and_keeps_owning_it() {
        let (backend, runtime) = backend_running("desktop-stop-lost-qmp", SLEEP, false);
        let mut backend = backend.with_shutdown_timeout(Duration::from_secs(20));
        serve(&runtime, |_, _| DISCONNECT);
        start(&mut backend).unwrap();
        let pid = pid(&runtime);
        let begun = Instant::now();

        let stopped = backend.stop(VM);

        let elapsed = begun.elapsed();
        let alive = is_alive(&pid);
        let running = backend.is_running(VM);
        let retried = backend.stop_immediately(VM);
        let alive_after_retry = is_alive(&pid);
        kill(&pid);
        std::fs::remove_dir_all(runtime).unwrap();
        assert!(stopped.is_err());
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert!(alive);
        assert_eq!(running, Ok(true));
        assert_eq!(retried, Ok(()));
        assert!(!alive_after_retry);
    }

    #[test]
    fn stop_of_a_vm_without_inputs_still_does_not_kill_it() {
        let (backend, runtime) = backend_running("desktop-stop-no-inputs", SLEEP, false);
        let mut backend = backend.with_shutdown_timeout(Duration::from_millis(100));
        serve(&runtime, |_, _| ACCEPTED);
        start(&mut backend).unwrap();
        let pid = pid(&runtime);

        let stopped = backend.stop(VM);

        let alive = is_alive(&pid);
        backend.stop_immediately(VM).unwrap();
        assert!(stopped.is_err());
        assert!(alive);
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn start_that_cannot_be_saved_releases_the_inputs() {
        let (mut manager, runtime) = manager_with_failing_store("desktop-unsaved", |_| {});

        let started = manager.start(VM);

        let pid = pid(&runtime);
        let alive = is_alive(&pid);
        kill(&pid);
        assert!(!alive, "the inputs are still held after {started:?}");
        assert!(matches!(started, Err(HypervisorError::Store(_))));
        assert_eq!(manager.state(VM), Some(VmState::Stopped));
        assert_eq!(manager.backend_mut().is_running(VM), Ok(false));
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn unsaved_start_that_cannot_be_stopped_stays_owned_until_a_retry() {
        // The backend refuses to act while its runtime directory is not a directory.
        let moved = |runtime: &Path| runtime.with_extension("moved");
        let (mut manager, runtime) =
            manager_with_failing_store("desktop-unsaved-stuck", move |runtime| {
                std::fs::rename(runtime, moved(runtime)).unwrap();
                std::fs::write(runtime, "").unwrap();
            });

        let started = manager.start(VM);

        std::fs::remove_file(&runtime).unwrap();
        std::fs::rename(moved(&runtime), &runtime).unwrap();
        let pid = pid(&runtime);
        let alive = is_alive(&pid);
        let state = manager.state(VM);
        let retried = manager.stop_immediately(VM);
        let alive_after_retry = is_alive(&pid);
        kill(&pid);
        assert!(alive);
        assert!(
            matches!(&started, Err(HypervisorError::Backend(message))
                if message.contains("VM 1 may still be running")
                    && message.contains("injected write failure")),
            "{started:?}"
        );
        assert_eq!(state, Some(VmState::Stopping));
        assert_eq!(retried, Ok(()));
        assert!(!alive_after_retry, "the inputs are still held");
        assert_eq!(manager.state(VM), Some(VmState::Stopped));
        std::fs::remove_dir_all(runtime).unwrap();
    }

    /// The ledger tracks a paravirtual display here. The inputs are not in the ledger
    /// and depend on the end of the process alone.
    #[test]
    fn preempted_desktop_process_ends_before_its_devices_can_be_taken_over() {
        const DISPLAY: &str = "shared-display";
        let (_, runtime) = backend_running("desktop-takeover", SLEEP, false);
        let mut backend = QemuBackend::new(runtime.clone());
        let config = QemuLaunchConfig {
            executable: runtime.join("fake-qemu"),
            ..launch()
        };
        let display = QemuVhostUserDeviceConfig {
            device_id: DISPLAY.into(),
            id: "display0".into(),
            model: "vhost-user-gpu-pci".into(),
            socket: runtime.join("display.sock"),
            virtio_device_id: None,
            queue_count: None,
            queue_size: None,
        };
        backend
            .configure_vm_with_vhost_user_devices(VM, config, vec![display])
            .unwrap();
        backend.set_inputs(VM, desktop().inputs).unwrap();
        let resources = VmConfig {
            vcpus: 1,
            memory_mib: 64,
        };
        let inventory = vec![DeviceDescriptor {
            device_id: DISPLAY.into(),
            health: DeviceHealth::Ready,
        }];
        let ledger = Arc::new(Mutex::new(DeviceAssignmentLedger::new(inventory).unwrap()));
        let mut manager = HypervisorManager::new(backend, ResourceLedger::new(resources));
        manager.register(VM, resources).unwrap();
        manager
            .set_device_profile(VM, DeviceProfile::OwnerDesktop)
            .unwrap();
        let assignment = DeviceAssignment {
            device_id: DISPLAY.into(),
            guest_device_id: "display0".into(),
        };
        manager.attach_device(VM, assignment).unwrap();
        manager.set_device_ledger(ledger.clone()).unwrap();
        manager.reserve_devices(VM).unwrap();
        // The guest ignores `quit`, so only a kill ends it.
        serve(&runtime, |_, _| ACCEPTED);
        manager.start(VM).unwrap();
        let first = pid(&runtime);
        let demand = ledger
            .lock()
            .unwrap()
            .demand_for_host(DISPLAY, Duration::ZERO, Instant::now())
            .unwrap();

        let enforced = manager.enforce_host_demand(DISPLAY, Instant::now());

        let alive = is_alive(&first);
        kill(&first);
        assert!(!alive, "the inputs are still held after {enforced:?}");
        assert_eq!(enforced, Ok(PreemptionAction::AwaitQuiescence));
        manager.release_devices(VM).unwrap();
        assert_eq!(
            manager.reserve_devices_from_host(VM, &[demand.id]),
            Err(HypervisorError::DeviceAssignment(
                DeviceAssignmentError::ReservedForHost(DISPLAY.into())
            ))
        );
        ledger
            .lock()
            .unwrap()
            .confirm_quiesced(DISPLAY, VM, demand.id)
            .unwrap();
        assert_eq!(manager.reserve_devices_from_host(VM, &[demand.id]), Ok(()));

        std::fs::remove_file(runtime.join("fake-qemu.pid")).unwrap();
        serve(&runtime, |_, _| ACCEPTED);
        let restarted = manager.start(VM);

        let second = pid(&runtime);
        let alive = is_alive(&second);
        let stopped = manager.stop_immediately(VM);
        kill(&second);
        assert_eq!(restarted, Ok(()));
        assert!(alive);
        assert_ne!(first, second);
        assert_eq!(stopped, Ok(()));
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn start_error_reports_why_qemu_exited() {
        let (mut backend, runtime) = backend_running(
            "desktop-start-reason",
            r#"printf "Could not open '/dev/input/event3':\033[2J Permission denied\n" >&2; exit 1"#,
            true,
        );

        let error = start(&mut backend).unwrap_err();

        assert!(error.contains("exited before QMP"), "{error}");
        assert!(error.contains("/dev/input/event3"), "{error}");
        assert!(error.contains("Permission denied"), "{error}");
        assert!(!error.contains('\u{1b}'), "{error:?}");
        assert_eq!(backend.is_running(VM), Ok(false));
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn start_error_is_bounded_and_does_not_wait_for_a_leftover_writer() {
        let (mut backend, runtime) = backend_running(
            "desktop-start-noise",
            r#"sleep 4 & head -c 50000 /dev/zero | tr '\0' x >&2; exit 1"#,
            true,
        );
        let begun = Instant::now();

        let error = start(&mut backend).unwrap_err();

        assert!(begun.elapsed() < Duration::from_secs(3));
        assert!(error.contains("xxxx"), "{error}");
        assert!(error.len() < 5000, "{} bytes", error.len());
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn start_timeout_is_configurable_and_ends_the_process() {
        // Pinning all guest memory for a physical device can outlast the default.
        let (backend, runtime) = backend_running("desktop-start-timeout", SLEEP, true);
        let mut backend = backend.with_start_timeout(Duration::from_millis(300));
        let begun = Instant::now();

        let error = start(&mut backend).unwrap_err();

        assert!(begun.elapsed() < Duration::from_secs(3));
        assert!(error.contains("QMP did not become ready"), "{error}");
        assert!(!is_alive(&pid(&runtime)), "the inputs are still held");
        assert_eq!(backend.is_running(VM), Ok(false));
        std::fs::remove_dir_all(runtime).unwrap();
    }

    /// Binds the QMP socket of the sleeping process, as QEMU does before it sets up
    /// its devices, and hands the listener over without accepting anything.
    fn bind_only(runtime: &Path) -> std::thread::JoinHandle<std::os::unix::net::UnixListener> {
        let runtime = runtime.to_owned();
        std::thread::spawn(move || {
            pid(&runtime);
            let socket = runtime.join(format!("vm-{VM}")).join("qmp.sock");
            std::os::unix::net::UnixListener::bind(socket).unwrap()
        })
    }

    #[test]
    fn start_timeout_also_bounds_a_qemu_that_listens_but_never_answers() {
        let (backend, runtime) = backend_running("desktop-silent-timeout", SLEEP, true);
        let mut backend = backend.with_start_timeout(Duration::from_millis(300));
        let listener = bind_only(&runtime);
        let begun = Instant::now();

        let error = start(&mut backend).unwrap_err();

        assert!(
            begun.elapsed() < Duration::from_millis(1500),
            "{:?}",
            begun.elapsed()
        );
        assert!(error.contains("QMP did not become ready"), "{error}");
        assert!(!is_alive(&pid(&runtime)), "the inputs are still held");
        drop(listener.join().unwrap());
        std::fs::remove_dir_all(runtime).unwrap();
    }

    /// QEMU queues only a few connections that it has not accepted. One dropped after
    /// each short wait would fill that queue, and the next connect would block.
    #[test]
    fn slow_start_waits_on_its_first_connection() {
        let (backend, runtime) = backend_running("desktop-slow-start", SLEEP, true);
        let mut backend = backend.with_start_timeout(Duration::from_secs(20));
        let listener = bind_only(&runtime);
        let peer = std::thread::spawn(move || {
            let listener = listener.join().unwrap();
            std::thread::sleep(Duration::from_millis(2500));
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"{\"QMP\": {}}\r\n").unwrap();
            let mut answered = 0;
            for request in BufReader::new(stream.try_clone().unwrap()).lines().take(2) {
                let request = request.unwrap();
                let (_, id) = request.rsplit_once("\"id\":\"").unwrap();
                let id = id.split('"').next().unwrap();
                write!(stream, "{{\"return\": {{}}, \"id\": \"{id}\"}}\r\n").unwrap();
                answered += 1;
            }
            // Refuse later connections, so that a failed start ends soon.
            drop(listener);
            answered
        });

        let started = start(&mut backend);

        kill(&pid(&runtime));
        assert_eq!(peer.join().unwrap(), 2, "{started:?}");
        assert_eq!(started, Ok(()));
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn real_qemu_reports_an_input_that_it_cannot_open() {
        let Ok(executable) = std::env::var("FOLE_QEMU_BINARY") else {
            return;
        };
        let runtime =
            std::env::temp_dir().join(format!("fole-desktop-real-{}", std::process::id()));
        let mut backend = QemuBackend::new(runtime.clone());
        let config = QemuLaunchConfig {
            executable: executable.into(),
            cpu: "max".into(),
            accelerator: QemuAccelerator::Tcg,
            ..launch()
        };
        backend.configure_vm(VM, config).unwrap();
        let missing = "/dev/input/fole-no-such-device";
        backend
            .set_inputs(VM, vec![input("kbd0", missing, true)])
            .unwrap();

        let error = start(&mut backend).unwrap_err();

        assert!(error.contains(missing), "{error}");
        assert_eq!(backend.is_running(VM), Ok(false));
        std::fs::remove_dir_all(runtime).unwrap();
    }
}
