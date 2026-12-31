// SPDX-License-Identifier: BSD-3-Clause

//! Device classes that a VM's profile permits, whatever the ledger says and whatever
//! the devices and VMs are called. No device is opened and no guest is launched.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
    sync::{Arc, Mutex},
};

use fole::{
    capabilities::IsolationProfile,
    device::{DeviceAssignment, DeviceAssignmentLedger, DeviceDescriptor, DeviceHealth},
    device_policy::{DeviceClass, DeviceProfile},
    lifecycle::VmState,
    manager::{HypervisorError, HypervisorManager, VmAdmissionPolicy, VmBackend},
    network::NetworkAttachment,
    persistence::{ManagerSnapshot, ManagerStore, StoreError, VmSnapshot},
    reservation::ResourceLedger,
    storage::StorageAttachment,
    VmConfig,
};

const VM: u64 = 1;
const OTHER_VM: u64 = 2;
const REQUEST: VmConfig = VmConfig {
    vcpus: 1,
    memory_mib: 512,
};
const HOST_CLASSES: [DeviceClass; 3] = [
    DeviceClass::Display,
    DeviceClass::Input,
    DeviceClass::HostPci,
];

#[derive(Default)]
struct Backend {
    /// Class by inventory ID. Other devices are unclassified.
    classes: BTreeMap<String, DeviceClass>,
    /// Host devices in the launch configuration that are not assignments.
    launch_only: Vec<DeviceClass>,
    /// Device validations and starts, in order.
    calls: Rc<RefCell<Vec<&'static str>>>,
    running: bool,
}

impl VmBackend for Backend {
    fn validate_devices(&self, _vm_id: u64, _devices: &[DeviceAssignment]) -> Result<(), String> {
        self.calls.borrow_mut().push("validate");
        Ok(())
    }

    fn device_class(&self, _vm_id: u64, assignment: &DeviceAssignment) -> DeviceClass {
        self.classes
            .get(&assignment.device_id)
            .copied()
            .unwrap_or(DeviceClass::Unclassified)
    }

    fn launch_device_classes(&self, _vm_id: u64) -> Vec<DeviceClass> {
        self.launch_only.clone()
    }

    fn start(
        &mut self,
        _vm_id: u64,
        _config: VmConfig,
        _profile: IsolationProfile,
        _storage: &[StorageAttachment],
        _networks: &[NetworkAttachment],
        _devices: &[DeviceAssignment],
    ) -> Result<(), String> {
        self.calls.borrow_mut().push("start");
        self.running = true;
        Ok(())
    }

    fn stop(&mut self, _vm_id: u64) -> Result<(), String> {
        self.running = false;
        Ok(())
    }

    fn stop_immediately(&mut self, vm_id: u64) -> Result<(), String> {
        self.stop(vm_id)
    }

    fn check_running(&mut self, _vm_id: u64) -> Result<bool, String> {
        Ok(self.running)
    }
}

#[derive(Clone, Default)]
struct Store {
    snapshot: Rc<RefCell<Option<ManagerSnapshot>>>,
    fail_save: Rc<Cell<bool>>,
}

impl ManagerStore for Store {
    fn load(&mut self) -> Result<Option<ManagerSnapshot>, StoreError> {
        Ok(self.snapshot.borrow().clone())
    }

    fn save(&mut self, snapshot: &ManagerSnapshot) -> Result<(), StoreError> {
        if self.fail_save.get() {
            return Err(StoreError::Io("injected write failure".into()));
        }
        *self.snapshot.borrow_mut() = Some(snapshot.clone());
        Ok(())
    }
}

fn assignment(device_id: &str) -> DeviceAssignment {
    DeviceAssignment {
        device_id: device_id.into(),
        guest_device_id: format!("guest-{device_id}"),
    }
}

fn capacity() -> ResourceLedger {
    ResourceLedger::new(REQUEST)
}

/// A backend that knows one device, called `resource`.
fn backend(class: DeviceClass) -> Backend {
    Backend {
        classes: BTreeMap::from([("resource".into(), class)]),
        ..Backend::default()
    }
}

/// `VM` is registered without a device profile.
fn manager(backend: Backend) -> HypervisorManager<Backend> {
    let mut manager = HypervisorManager::new(backend, capacity());
    manager.register(VM, REQUEST).unwrap();
    manager
}

fn forbidden<T>(class: DeviceClass) -> Result<T, HypervisorError> {
    Err(HypervisorError::DeviceClassForbidden { vm_id: VM, class })
}

/// A stored headless VM that already has the device, such as one saved by a version
/// without device profiles.
fn stored_headless_vm_with_device(state: VmState) -> Store {
    let store = Store::default();
    *store.snapshot.borrow_mut() = Some(ManagerSnapshot {
        vms: vec![VmSnapshot {
            vm_id: VM,
            config: REQUEST,
            profile: IsolationProfile::Standard,
            state,
            storage_attachments: Vec::new(),
            network_attachments: Vec::new(),
            device_assignments: vec![assignment("resource")],
            device_profile: DeviceProfile::Headless,
        }],
    });
    store
}

/// A ledger in which `VM` owns the device.
fn granting_ledger() -> Arc<Mutex<DeviceAssignmentLedger>> {
    let mut ledger = DeviceAssignmentLedger::new(vec![DeviceDescriptor {
        device_id: "resource".into(),
        health: DeviceHealth::Ready,
    }])
    .unwrap();
    ledger.assign(VM, vec![assignment("resource")]).unwrap();
    Arc::new(Mutex::new(ledger))
}

#[test]
fn headless_profile_permits_only_paravirtual_devices() {
    for class in HOST_CLASSES
        .into_iter()
        .chain([DeviceClass::Unclassified, DeviceClass::Paravirtual])
    {
        assert_eq!(
            DeviceProfile::Headless.permits(class),
            class == DeviceClass::Paravirtual,
            "{class:?}"
        );
        assert!(DeviceProfile::OwnerDesktop.permits(class), "{class:?}");
    }
}

#[test]
fn vm_is_headless_until_configured_otherwise() {
    let mut manager = manager(Backend::default());
    assert_eq!(manager.device_profile(VM), Some(DeviceProfile::Headless));

    manager
        .set_device_profile(VM, DeviceProfile::OwnerDesktop)
        .unwrap();
    assert_eq!(
        manager.device_profile(VM),
        Some(DeviceProfile::OwnerDesktop)
    );
    assert_eq!(manager.device_profile(99), None);
}

#[test]
fn headless_vm_cannot_be_configured_with_a_free_host_device() {
    for class in HOST_CLASSES {
        let mut manager = manager(backend(class));

        assert_eq!(
            manager.attach_device(VM, assignment("resource")),
            forbidden(class)
        );
        assert_eq!(
            manager.set_device_assignments(VM, vec![assignment("resource")]),
            forbidden(class)
        );
        assert_eq!(manager.device_assignments(VM), Some(&[][..]));
    }
}

/// The hole that ledger ownership and exclusive configuration leave open.
#[test]
fn headless_vm_cannot_take_devices_that_a_desktop_released_and_detached() {
    for class in HOST_CLASSES {
        let mut manager = manager(backend(class));
        manager.register(OTHER_VM, REQUEST).unwrap();
        manager
            .set_device_profile(OTHER_VM, DeviceProfile::OwnerDesktop)
            .unwrap();
        manager
            .attach_device(OTHER_VM, assignment("resource"))
            .unwrap();
        let ledger = Arc::new(Mutex::new(
            DeviceAssignmentLedger::new(vec![DeviceDescriptor {
                device_id: "resource".into(),
                health: DeviceHealth::Ready,
            }])
            .unwrap(),
        ));
        manager.set_device_ledger(Arc::clone(&ledger)).unwrap();
        manager.reserve_devices(OTHER_VM).unwrap();
        manager.release_devices(OTHER_VM).unwrap();
        manager.detach_device(OTHER_VM, "resource").unwrap();
        assert_eq!(ledger.lock().unwrap().owner("resource"), None);

        assert_eq!(
            manager.attach_device(VM, assignment("resource")),
            forbidden(class)
        );
    }
}

#[test]
fn headless_vm_cannot_be_configured_with_an_unclassified_device() {
    let mut manager = manager(Backend::default());
    assert_eq!(
        manager.attach_device(VM, assignment("paravirtual0")),
        forbidden(DeviceClass::Unclassified)
    );
}

#[test]
fn headless_vm_starts_with_a_paravirtual_device_whatever_its_name() {
    let mut backend = Backend::default();
    backend
        .classes
        .insert("vfio-display".into(), DeviceClass::Paravirtual);
    let mut manager = manager(backend);
    manager
        .attach_device(VM, assignment("vfio-display"))
        .unwrap();
    manager.start(VM).unwrap();
    assert!(manager.backend().running);
}

#[test]
fn owner_desktop_starts_with_every_host_device_class() {
    for class in HOST_CLASSES {
        let mut backend = backend(class);
        backend.launch_only = vec![DeviceClass::Input];
        let mut manager = manager(backend);
        manager
            .set_device_profile(VM, DeviceProfile::OwnerDesktop)
            .unwrap();
        manager.attach_device(VM, assignment("resource")).unwrap();
        manager.set_device_ledger(granting_ledger()).unwrap();

        manager.start(VM).unwrap();
        assert_eq!(*manager.backend().calls.borrow(), ["validate", "start"]);
    }
}

/// Counts admission checks.
struct CountingPolicy(Arc<Mutex<usize>>);

impl VmAdmissionPolicy for CountingPolicy {
    fn admit(&mut self, _: u64, _: VmConfig, _: IsolationProfile) -> Result<(), String> {
        *self.0.lock().unwrap() += 1;
        Ok(())
    }
}

fn assert_start_has_no_effect(
    mut manager: HypervisorManager<Backend>,
    store: &Store,
    class: DeviceClass,
) {
    let before = store.snapshot.borrow().clone();
    let admissions = Arc::new(Mutex::new(0));
    manager.set_admission_policy(Some(Box::new(CountingPolicy(Arc::clone(&admissions)))));

    assert_eq!(manager.start(VM), forbidden(class));

    assert!(manager.backend().calls.borrow().is_empty());
    assert_eq!(*admissions.lock().unwrap(), 0);
    assert_eq!(manager.state(VM), Some(VmState::Stopped));
    assert_eq!(manager.resources().available(), REQUEST);
    assert_eq!(*store.snapshot.borrow(), before);
}

#[test]
fn headless_start_with_a_stored_host_device_has_no_effect_even_if_the_ledger_grants_it() {
    for class in HOST_CLASSES {
        let store = stored_headless_vm_with_device(VmState::Stopped);
        let manager = HypervisorManager::with_store_and_device_ledger(
            backend(class),
            capacity(),
            Box::new(store.clone()),
            granting_ledger(),
        )
        .unwrap();
        assert_start_has_no_effect(manager, &store, class);
    }
}

#[test]
fn headless_start_with_a_host_device_outside_the_assignments_has_no_effect() {
    for class in HOST_CLASSES {
        let store = Store::default();
        let backend = Backend {
            launch_only: vec![DeviceClass::Paravirtual, class],
            ..Backend::default()
        };
        let mut manager =
            HypervisorManager::with_store(backend, capacity(), Box::new(store.clone())).unwrap();
        manager.register(VM, REQUEST).unwrap();
        assert_start_has_no_effect(manager, &store, class);
    }
}

#[test]
fn headless_vm_cannot_reserve_a_stored_host_device() {
    let ledger = granting_ledger();
    ledger.lock().unwrap().release(VM).unwrap();
    let mut manager = HypervisorManager::with_store_and_device_ledger(
        backend(DeviceClass::HostPci),
        capacity(),
        Box::new(stored_headless_vm_with_device(VmState::Stopped)),
        Arc::clone(&ledger),
    )
    .unwrap();

    assert_eq!(manager.reserve_devices(VM), forbidden(DeviceClass::HostPci));
    assert_eq!(ledger.lock().unwrap().owner("resource"), None);
}

/// Stopping it would lose guest state on an upgrade, and the profile does not
/// describe the process that is already running.
#[test]
fn recovery_keeps_a_running_headless_vm_but_its_next_start_is_refused() {
    let mut backend = backend(DeviceClass::Display);
    backend.running = true;
    let store = stored_headless_vm_with_device(VmState::Running);
    let mut manager = HypervisorManager::with_store(backend, capacity(), Box::new(store)).unwrap();
    assert_eq!(manager.state(VM), Some(VmState::Running));

    manager.stop(VM).unwrap();
    assert_eq!(manager.start(VM), forbidden(DeviceClass::Display));

    manager
        .set_device_profile(VM, DeviceProfile::OwnerDesktop)
        .unwrap();
    manager.start(VM).unwrap();
}

#[test]
fn stored_host_devices_can_be_removed_from_a_headless_vm_one_at_a_time() {
    let store = stored_headless_vm_with_device(VmState::Stopped);
    store.snapshot.borrow_mut().as_mut().unwrap().vms[0]
        .device_assignments
        .push(assignment("second"));
    let mut manager =
        HypervisorManager::with_store(backend(DeviceClass::Display), capacity(), Box::new(store))
            .unwrap();

    manager.detach_device(VM, "second").unwrap();
    manager.detach_device(VM, "resource").unwrap();
    manager.start(VM).unwrap();
}

#[test]
fn desktop_with_host_devices_cannot_become_headless() {
    let mut assigned = manager(backend(DeviceClass::Display));
    assigned
        .set_device_profile(VM, DeviceProfile::OwnerDesktop)
        .unwrap();
    assigned.attach_device(VM, assignment("resource")).unwrap();

    let mut launch_only = manager(Backend {
        launch_only: vec![DeviceClass::Input],
        ..Backend::default()
    });
    launch_only
        .set_device_profile(VM, DeviceProfile::OwnerDesktop)
        .unwrap();

    for (mut manager, class) in [
        (assigned, DeviceClass::Display),
        (launch_only, DeviceClass::Input),
    ] {
        assert_eq!(
            manager.set_device_profile(VM, DeviceProfile::Headless),
            forbidden(class)
        );
        assert_eq!(
            manager.device_profile(VM),
            Some(DeviceProfile::OwnerDesktop)
        );
    }
}

#[test]
fn device_profile_changes_only_while_the_vm_is_stopped() {
    let mut manager = manager(Backend::default());
    assert_eq!(
        manager.set_device_profile(99, DeviceProfile::OwnerDesktop),
        Err(HypervisorError::UnknownVm { vm_id: 99 })
    );
    manager.start(VM).unwrap();
    assert_eq!(
        manager.set_device_profile(VM, DeviceProfile::OwnerDesktop),
        Err(HypervisorError::DeviceBusy {
            vm_id: VM,
            state: VmState::Running,
        })
    );
    assert_eq!(manager.device_profile(VM), Some(DeviceProfile::Headless));
}

#[test]
fn device_profile_is_saved_or_left_unchanged() {
    let store = Store::default();
    let mut manager =
        HypervisorManager::with_store(Backend::default(), capacity(), Box::new(store.clone()))
            .unwrap();
    manager.register(VM, REQUEST).unwrap();

    store.fail_save.set(true);
    assert!(matches!(
        manager.set_device_profile(VM, DeviceProfile::OwnerDesktop),
        Err(HypervisorError::Store(_))
    ));
    assert_eq!(manager.device_profile(VM), Some(DeviceProfile::Headless));

    store.fail_save.set(false);
    manager
        .set_device_profile(VM, DeviceProfile::OwnerDesktop)
        .unwrap();
    let restored =
        HypervisorManager::with_store(Backend::default(), capacity(), Box::new(store)).unwrap();
    assert_eq!(
        restored.device_profile(VM),
        Some(DeviceProfile::OwnerDesktop)
    );
}

/// The classes that `QemuBackend` reports for its own launch configuration.
#[cfg(target_os = "linux")]
mod qemu {
    use super::*;
    use fole::qemu::{
        QemuAccelerator, QemuBackend, QemuDesktopPassthroughConfig, QemuEvdevInputConfig,
        QemuLaunchConfig, QemuVfioFunctionConfig, QemuVfioGroupConfig, QemuVhostUserDeviceConfig,
    };
    use std::path::PathBuf;

    fn launch() -> QemuLaunchConfig {
        QemuLaunchConfig {
            executable: "/nonexistent/qemu".into(),
            machine: "q35".into(),
            cpu: "host".into(),
            accelerator: QemuAccelerator::Kvm,
            disks: vec![],
            networks: vec![],
        }
    }

    fn group() -> QemuVfioGroupConfig {
        QemuVfioGroupConfig {
            device_id: "resource".into(),
            id: "guest-resource".into(),
            functions: vec![QemuVfioFunctionConfig {
                bdf: "0000:03:00.0".into(),
                vendor_id: 0x1002,
                device_id: 1,
            }],
        }
    }

    fn keyboard() -> QemuEvdevInputConfig {
        QemuEvdevInputConfig {
            id: "kbd0".into(),
            path: "/dev/input/event3".into(),
            grab_all: true,
        }
    }

    fn vhost_user(model: &str, virtio_device_id: Option<u16>) -> QemuVhostUserDeviceConfig {
        QemuVhostUserDeviceConfig {
            device_id: "resource".into(),
            id: "guest-resource".into(),
            model: model.into(),
            socket: "/run/device.sock".into(),
            virtio_device_id,
            queue_count: virtio_device_id.map(|_| 2),
            queue_size: virtio_device_id.map(|_| 256),
        }
    }

    /// Returns a manager for `VM` and the runtime directory of its backend.
    fn manager(
        name: &str,
        configure: impl FnOnce(&mut QemuBackend),
    ) -> (HypervisorManager<QemuBackend>, PathBuf) {
        let runtime =
            std::env::temp_dir().join(format!("fole-policy-{name}-{}", std::process::id()));
        let mut backend = QemuBackend::new(runtime.clone());
        configure(&mut backend);
        let mut manager = HypervisorManager::new(backend, capacity());
        manager.register(VM, REQUEST).unwrap();
        (manager, runtime)
    }

    fn assert_refused(name: &str, class: DeviceClass, configure: impl FnOnce(&mut QemuBackend)) {
        let (mut manager, runtime) = manager(name, configure);
        assert_eq!(
            manager.attach_device(VM, assignment("resource")),
            forbidden(class),
            "{name}"
        );
        // The launch configuration alone is enough to refuse the start.
        assert_eq!(manager.start(VM), forbidden(class), "{name}");
        assert!(!runtime.exists(), "{name}");
        assert_eq!(manager.resources().available(), REQUEST);
    }

    #[test]
    fn headless_vm_is_refused_physical_pci_functions_and_displays() {
        assert_refused("vfio", DeviceClass::HostPci, |backend| {
            backend
                .configure_vm_with_vfio_groups(VM, launch(), vec![group()])
                .unwrap();
        });
        assert_refused("desktop", DeviceClass::Display, |backend| {
            let desktop = QemuDesktopPassthroughConfig {
                displays: vec![group()],
                inputs: vec![keyboard()],
            };
            backend
                .configure_vm_with_desktop_passthrough(VM, launch(), desktop)
                .unwrap();
        });
    }

    #[test]
    fn headless_vm_is_refused_paravirtual_displays_and_inputs() {
        for (index, (model, virtio_device_id, class)) in [
            ("vhost-user-gpu-pci", None, DeviceClass::Display),
            ("vhost-user-input-pci", None, DeviceClass::Input),
            // Generic models are identified by their VirtIO device ID.
            ("vhost-user-test-device-pci", Some(16), DeviceClass::Display),
            ("vhost-user-test-device-pci", Some(18), DeviceClass::Input),
        ]
        .into_iter()
        .enumerate()
        {
            assert_refused(&format!("vhost-{index}"), class, |backend| {
                let devices = vec![vhost_user(model, virtio_device_id)];
                backend
                    .configure_vm_with_vhost_user_devices(VM, launch(), devices)
                    .unwrap();
            });
        }
    }

    /// Evdev inputs are never device assignments, so the ledger cannot see them.
    #[test]
    fn headless_vm_cannot_start_with_evdev_inputs_added_after_registration() {
        let (mut manager, runtime) = manager("evdev", |backend| {
            backend.configure_vm(VM, launch()).unwrap();
        });
        manager
            .backend_mut()
            .set_inputs(VM, vec![keyboard()])
            .unwrap();

        assert_eq!(manager.start(VM), forbidden(DeviceClass::Input));
        assert!(!runtime.exists());

        // An owner desktop gets past the policy and fails only at the missing binary.
        manager
            .set_device_profile(VM, DeviceProfile::OwnerDesktop)
            .unwrap();
        assert!(matches!(
            manager.start(VM),
            Err(HypervisorError::Backend(error)) if error.contains("Spawn")
        ));
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn owner_desktop_can_be_configured_with_a_display_group() {
        let (mut manager, _) = manager("owner", |backend| {
            let desktop = QemuDesktopPassthroughConfig {
                displays: vec![group()],
                inputs: vec![keyboard()],
            };
            backend
                .configure_vm_with_desktop_passthrough(VM, launch(), desktop)
                .unwrap();
        });
        manager
            .set_device_profile(VM, DeviceProfile::OwnerDesktop)
            .unwrap();
        assert_eq!(manager.attach_device(VM, assignment("resource")), Ok(()));
    }

    #[test]
    fn headless_vm_can_use_another_paravirtual_device() {
        let (mut manager, runtime) = manager("paravirtual", |backend| {
            let devices = vec![vhost_user("vhost-user-test-device-pci", Some(60))];
            backend
                .configure_vm_with_vhost_user_devices(VM, launch(), devices)
                .unwrap();
        });
        assert_eq!(manager.attach_device(VM, assignment("resource")), Ok(()));
        // The start passes the policy. Only the missing binary stops it.
        assert!(matches!(
            manager.start(VM),
            Err(HypervisorError::Backend(error)) if error.contains("Spawn")
        ));
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn device_missing_from_the_launch_configuration_is_unclassified() {
        let (mut manager, _) = manager("unknown", |backend| {
            let mut device = vhost_user("vhost-user-test-device-pci", Some(60));
            device.id = "another-guest-id".into();
            backend
                .configure_vm_with_vhost_user_devices(VM, launch(), vec![device])
                .unwrap();
        });
        assert_eq!(
            manager.attach_device(VM, assignment("resource")),
            forbidden(DeviceClass::Unclassified)
        );
    }
}
