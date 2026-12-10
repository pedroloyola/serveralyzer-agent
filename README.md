# serveralyzer-agent

Optional on-server metrics collector for ServerAlyzer Pro (Linux, no root, no network).

It runs once a minute, writes CPU, memory, disk and load into one fixed-size file in the user's
home folder, and keeps 7 days. Nothing leaves the server: the app reads that file over the same
SSH session it already uses.

## Layout

- `docs/file-format.md`: the `samples.sabuf` format, the contract between the agent and the app.
- `docs/agent.md`: the binary's commands, folder, metrics and failure codes.
- `crates/agent`: the `serveralyzer-agent` binary: `init`, `sample`, `uninstall`.
- `crates/sabuf`: reader and writer of that format. No dependencies.
- `tools/gen-vectors`: generates the golden vectors in `vectors/`; `--check` verifies them.
- `vectors/`: golden files every reader must pass, described in `vectors/manifest.json`.

The sandbox and the reproducible release build come in later changes.

## Build and test

```sh
cargo test --locked --workspace
cargo run -p gen-vectors            # regenerate vectors/
cargo run -p gen-vectors -- --check # what CI runs
```

The toolchain is pinned in `rust-toolchain.toml`. The only runtime dependency allowed in code
that runs on a server is `libc`; `scripts/check-runtime-deps.sh` enforces it in CI.

## Licence

MIT
