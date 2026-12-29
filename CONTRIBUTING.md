# Contributing

Contributions are welcome through issues and pull requests.

## Development setup

Install a current stable Rust toolchain. QEMU is optional for the contract
suite and required for process-lifecycle integration tests. KVM tests run when
the host exposes an accessible `/dev/kvm`.

Run the local checks from the repository root.

```sh
cargo fmt --check
cargo test --locked --offline
cargo check --locked --offline --all-targets
cargo clippy --locked --offline --all-targets -- -D warnings
cargo doc --locked --offline --no-deps
```

To run the QEMU tests against a system emulator, set its executable path.

```sh
FOLE_QEMU_BINARY=/usr/bin/qemu-system-x86_64 cargo test --locked --offline
```

## Changes

Add or update contract tests for behavior changes. Keep backend-specific
behavior behind the backend boundary, preserve explicit error behavior, and
update the README and AICP map when public contracts or ownership change.
Avoid including guest data, secrets, or host-specific paths in test fixtures
and reports.
