// SPDX-License-Identifier: BSD-3-Clause

//! Which classes of host device each VM may use, independent of device ownership.

/// Kind of host resource that a device gives to a guest.
///
/// The class comes from the backend's launch configuration, never from a device or
/// VM name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeviceClass {
    /// A display or graphics controller, passed through or paravirtual.
    Display,
    /// A keyboard, pointer, or other input device.
    Input,
    /// A physical PCI function handed to the guest, such as with VFIO.
    HostPci,
    /// A paravirtual device that is neither a display nor an input. A host process
    /// serves it, and the host keeps the hardware.
    Paravirtual,
    /// The backend cannot tell what the device is.
    Unclassified,
}

/// Device capabilities of one VM, saved with its registration.
///
/// This is independent of [`IsolationProfile`](crate::capabilities::IsolationProfile)
/// and of the [`DeviceAssignmentLedger`](crate::device::DeviceAssignmentLedger): a
/// free or owned device does not widen what a profile permits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DeviceProfile {
    /// Permits only [`DeviceClass::Paravirtual`]. This is the default.
    #[default]
    Headless,
    /// Permits every class, for a VM that takes over the host's desktop.
    OwnerDesktop,
}

impl DeviceProfile {
    /// Reports whether a VM with this profile may use a device of `class`.
    pub fn permits(self, class: DeviceClass) -> bool {
        match self {
            Self::Headless => class == DeviceClass::Paravirtual,
            Self::OwnerDesktop => true,
        }
    }
}
