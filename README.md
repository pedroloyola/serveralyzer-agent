# serveralyzer-agent

Optional on-server metrics collector for ServerAlyzer Pro (Linux, no root, no network).

It runs once a minute, writes CPU, memory, disk and load into one fixed-size file in the user's
home folder, and keeps 7 days. Nothing leaves the server: the app reads that file over the same
SSH session it already uses.

## Layout

- `docs/file-format.md`: the `samples.sabuf` format, the contract between the agent and the app.
- `docs/agent.md`: the binary's commands, folder, sandbox, metrics and failure codes.
- `docs/release.md`: the reproducible release build and how to verify it.
- `crates/agent`: the `serveralyzer-agent` binary: `init`, `sample`, `uninstall`.
- `crates/sabuf`: reader and writer of that format. No dependencies.
- `tools/gen-vectors`: generates the golden vectors in `vectors/`; `--check` verifies them.
- `vectors/`: golden files every reader must pass, described in `vectors/manifest.json`.

`init` and `sample` run in a sandbox: a seccomp allowlist that refuses every other syscall, and
Landlock where the kernel has it.

Releases are static musl binaries for x86_64 and aarch64 Linux, built reproducibly by a toolchain
checked against pinned commit hashes, with their SHA-256 sums: `docs/release.md` says how to check
one, how to build the same bytes yourself, and how the release is made and scanned weekly.

## Build and test

```sh
cargo test --locked --workspace
cargo run -p gen-vectors            # regenerate vectors/
cargo run -p gen-vectors -- --check # what CI runs
```

The toolchain is pinned in `rust-toolchain.toml`, and its commit hashes in
`scripts/toolchain.pins`. The only runtime dependency allowed in code that runs on a server is
`libc`; `scripts/check-runtime-deps.sh` enforces it in CI.
`scripts/check-syscalls.sh` runs `init` and `sample` under `strace -f` (CI installs `strace`).

## Licence

MIT
