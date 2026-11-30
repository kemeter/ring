# Contributing to Ring

Thanks for your interest in Ring. Bug reports, documentation fixes and code changes are all welcome.

## Reporting a bug or asking for a feature

Open an [issue](https://github.com/kemeter/ring/issues). For a bug, include:

- the Ring version (`ring --version`) and the runtime involved (Docker, Podman, containerd, Cloud Hypervisor, Firecracker);
- the manifest or command that triggers it, reduced to the smallest one that still does;
- what you expected and what happened, with the relevant server logs.

Replace passwords, tokens and secret values with placeholders before posting a manifest, a command or logs.

**Do not open a public issue for a security vulnerability.** Follow [SECURITY.md](SECURITY.md) instead.

For a sizeable change (a new feature, a new runtime, a change to the API or the manifest), open an issue first so the design can be agreed on before you write the code.

## Development setup

Ring builds and runs on Linux only; on macOS or Windows, work in a Linux VM. Prerequisites:

- Rust, at the version pinned in [`rust-toolchain.toml`](rust-toolchain.toml) (`rustup` picks it up automatically);
- `protoc` (`protobuf-compiler` on Debian/Ubuntu);
- [Bun](https://bun.sh), to build the dashboard embedded in the binary;
- Docker, for the test suite.

Build the dashboard once, then the server:

```bash
cd dashboard && bun install && bun run build && cd ..
cargo build
```

See [Install and run](documentation/tutorials/install-and-run.md) to start a local server.

## Before opening a pull request

Run the main CI checks (the `audit` job in [`.github/workflows/ci.yml`](.github/workflows/ci.yml) also runs `cargo audit` when you change dependencies):

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

If you touched the dashboard:

```bash
cd dashboard
bun run build
bun run lint
bun run check
bunx playwright install chromium && bun run test:e2e
```

The Playwright tests run against the server serving `dashboard/build/`, so rebuild the dashboard before running them, and rebuild the server (`cargo build`) when you changed Rust code.

If you touched a runtime, run its end-to-end suite, for example `tests/e2e/run.sh docker`. Run it on a disposable VM or a dedicated test host: between tests it removes every Ring-managed container and kills Ring and VMM processes, including ones it did not start. See the header of [`tests/e2e/run.sh`](tests/e2e/run.sh) for the available suites and what each one needs (root, KVM, a VMM binary).

## Pull requests

- Branch from `main` and target `main`.
- Keep a pull request to one change. A feature comes with its tests, its migration if any, and its documentation in the same commit.
- Write commit messages as one line in the imperative that says what the change does and why, for example `Hold containerd instance snapshots under a lease until their container exists`.
- Add new behaviour to tests: unit tests next to the code, an end-to-end test when it depends on a real runtime.
- Never edit a migration that has already been released: add a new one.
- Add an entry under `[Unreleased]` in [`CHANGELOG.md`](CHANGELOG.md) for any user-visible change. If users must act when upgrading, also add a step to [`UPGRADE.md`](UPGRADE.md) and list the change under `Breaking`.
- Update the [documentation](documentation/index.md) when you change a command, the manifest, the API or the configuration.

## License

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).
