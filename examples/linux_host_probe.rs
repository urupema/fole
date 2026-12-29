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
    println!(
        "Reported security inputs: {:?}",
        snapshot.reported_security_capabilities()
    );
    println!("These observations do not verify confidential launch or device assignment.");
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("This example reads Linux sysfs and is available on Linux hosts.");
}
