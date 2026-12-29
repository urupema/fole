# Prepare handoff

The first slice validates the CPU and memory request for one VM before
launch. Accept positive vCPU and MiB values. Return a distinct error for zero
vCPUs or zero MiB. Host capacity, backend limits, and launch are later slices.

The public types and inert validator are in `src/lib.rs`. The contract is in
`tests/vm_contract.rs`, written before the validator stub.

Cargo and Rust 1.100.1 were available locally. Cargo supplies the test runner
and generated the lockfile offline. The crate uses the standard library and
requires no external crates. Run from the repository root.

```sh
cargo check --locked --offline --all-targets
cargo test --locked --offline --test vm_contract
```

The test command compiled and ran all three tests. Each failed at its result
assertion because the stub returned `Unimplemented`. The expected results
were success, `ZeroVcpus`, and `ZeroMemory`. GREEN is pending. There is no
executable or VM artifact to smoke-test in this slice.

Implement the validation in the next stage and run the same tests to GREEN.
