// SPDX-License-Identifier: BSD-3-Clause

#[cfg(target_os = "linux")]
fn main() {
    use fole::capabilities::LinuxHostProbe;

    let snapshot = LinuxHostProbe::system().inspect();
    println!("KVM device path: {:?}", snapshot.kvm_device);
    println!("AMD SEV kernel setting: {:?}", snapshot.sev);
    println!("AMD SEV-SNP kernel setting: {:?}", snapshot.sev_snp);
    println!("Intel TDX kernel setting: {:?}", snapshot.tdx);
    println!("TPM inventory: {:?}", snapshot.tpm_inventory);
    for tpm in &snapshot.tpms {
        println!("  {}: {:?}, backing unverified", tpm.name, tpm.version);
    }
    println!("IOMMU inventory: {:?}", snapshot.iommu_inventory);
    for group in &snapshot.iommu_groups {
        println!("  group {}: {:?}", group.id, group.devices);
    }
    println!("PCI inventory: {:?}", snapshot.pci_inventory);
    for device in &snapshot.pci_devices {
        println!(
            "  {} {:04x}:{:04x} class={:06x} driver={:?} iommu_group={:?}",
            device.bdf,
            device.vendor_id,
            device.device_id,
            device.class,
            device.driver,
            device.iommu_group
        );
    }
    println!(
        "Reported security inputs: {:?}",
        snapshot.reported_security_capabilities()
    );
    println!("These observations do not verify confidential launch, DMA isolation, or safe device assignment.");
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("This example reads Linux sysfs and is available on Linux hosts.");
}
