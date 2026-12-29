# Fole

Fole is an open-source, general-purpose hypervisor stack for Linux. It will use
KVM and QEMU to manage the VM lifecycle, isolate guest resources, and coordinate
device allocation and release. The core will support ordinary Linux guests and
can be used independently by other projects.

## Fole in Forja

Forja Shared will run Fole on Urupema OS to manage the owner's desktop VM and
the Talos worker. Urupema OS owns the host image, boot chain, and installation.
The initial Forja backend is urupema-virt2 with Leandro for GPU sharing. Fole
will expose VM and device operations. Forja will supply admission rules, owner
GPU priority, and workload checkpoint policy. Shared deployments will require
separate validation of hardware, firmware, GPU isolation, and attestation.

## Development status

This initial commit prepares the first VM configuration contract. A VM request
needs at least one vCPU and a positive memory allocation in MiB. The Rust
library currently contains a stub. VM launch and GPU integration are planned.

Run the build check and contract tests from the repository root.

```sh
cargo check --locked --offline --all-targets
cargo test --locked --offline --test vm_contract
```

The three contract tests intentionally fail until resource validation is
implemented. They need no KVM device, QEMU binary, or Cargo dependencies.
See [TOMI-TASK.md](TOMI-TASK.md) for the development handoff.

## License

Fole's own code is licensed under BSD-3-Clause. See [LICENSE](LICENSE).
