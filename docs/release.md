# Release build

Each release attaches two static Linux binaries and their sums:

- `serveralyzer-agent-<version>-x86_64-unknown-linux-musl`
- `serveralyzer-agent-<version>-aarch64-unknown-linux-musl`
- `SHA256SUMS`

They have no runtime dependencies, not even libc, so one binary runs on any distribution of its
architecture. Anyone can build the same bytes from the tag and compare.

## Verify a download

```sh
sha256sum -c --ignore-missing SHA256SUMS
chmod +x serveralyzer-agent-*
```

## Build the same bytes

`scripts/build-release.sh <output folder>` builds both targets and writes the binaries and
`SHA256SUMS`. Run it in the image CI uses, on x86_64 (Docker on an arm64 machine emulates it with
`--platform linux/amd64`). On any other host the script stops, since the aarch64 bytes would
differ; `SERVERALYZER_BUILD_ANY_HOST=1` builds anyway, with a warning. CI runs this recipe on
every pull request, from the checked-out commit rather than a fresh clone, and compares its
`SHA256SUMS`:

```sh
git clone https://github.com/pedroloyola/serveralyzer-agent
cd serveralyzer-agent
git checkout v<version>
docker run --rm --platform linux/amd64 -v "$PWD":/src -w /src \
  -e SOURCE_DATE_EPOCH="$(git log -1 --format=%ct)" \
  rust@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc \
  scripts/build-release.sh dist
diff dist/SHA256SUMS /path/to/downloaded/SHA256SUMS
```

The image has no git, so the commit time is passed in; outside it the script reads it from git.

## What makes it reproducible

- The toolchain: `rust-toolchain.toml` pins Rust and both musl targets, and the image is pinned
  by digest. `scripts/toolchain.pins` pins the commit hashes that `rustc -vV` and `cargo -vV`
  print for that release, and the script stops before building if either differs, if
  `rust-toolchain.toml` names another release, or if it cannot read them
  (`scripts/check-toolchain.sh`).
- `Cargo.lock` with `--locked`, and a fresh target folder for every build.
- Static linking with the toolchain's own `rust-lld` (`-C linker=rust-lld -C
  target-feature=+crt-static`), so no system linker or C library takes part, and no build ID.
- `--remap-path-prefix` for the checkout and the Cargo home, so the folder the build ran in
  leaves no trace. The only paths left are those of the prebuilt standard library.
- The script sets these flags itself and clears what the environment could set instead:
  `RUSTFLAGS` variants, the build target, `CARGO_PROFILE_RELEASE_*`, `RUSTC`,
  `CARGO_BUILD_RUSTC` and rustc wrappers. Cargo config files you add yourself still count.
- `SOURCE_DATE_EPOCH` set to the commit time. Nothing in the binary reads the clock at build time
  today; it is set so nothing ever can.
- The release profile in `Cargo.toml`: one codegen unit, LTO, `panic = "abort"`, stripped.

Both targets are built on x86_64. The aarch64 binary differs in a few bytes when the build host
is arm64 itself, so x86_64 is the one host the published sums hold for.

## What CI checks

On every pull request and on a tag (`.github/workflows/release-build.yml`):

- `scripts/check-toolchain.sh --self-test`: the real pins pass and altered copies of them fail,
  so the toolchain check in front of every build is shown to stop a toolchain that differs.
- Two x86_64 runners (Ubuntu 24.04 and 22.04) each build twice, the second time from a copy in
  another folder and with another Cargo home; the two builds must match, and so must the two
  runners' `SHA256SUMS`. Both runners build in the same pinned image, so this shows the build
  does not depend on the host (its kernel and machine), not that it would match on another
  distribution.
- The docker recipe above, run on a third runner from a mount at `/src`, must give the same
  `SHA256SUMS`.
- The binaries run on their own architecture (x86_64 and arm64 runners) under `strace`
  (`scripts/check-syscalls.sh <binary>`): no socket or `io_uring` call, nothing refused by the
  sandbox, and `init` prints `sandbox: seccomp landlock`.

## Making a release

The expected flow: the maintainer tags a commit on `main` as `v<version>`, matching `version` in
`Cargo.toml`, and pushes the tag; the workflow creates the release as a draft; the maintainer
reads it and publishes it. `.github/workflows/release.yml` runs only on a `v*` tag: it checks the
tag, runs the build and checks above, and attaches the x86_64 runner's binaries and `SHA256SUMS`
to the tag's draft release.

Right before it attaches anything, the upload job reads the tag again through the API and stops
unless the tag still points at the commit that was built (an annotated tag is followed to its
commit), that commit is on `main`, and the tag is `v` plus the `version` in that commit's
`Cargo.toml`. It then looks the release up in the list of releases, drafts included: with no
release it creates a draft; with one it attaches only if that release is still a draft, and stops
if it was published; with more than one it stops. So a second run attaches to the same draft
instead of making another. It never publishes a release, never replaces a file already attached,
and never checks out or runs the repository's code. Every job reads the repository only, except
that last one, which can write releases and nothing else.

## Vulnerability scan

`.github/workflows/audit.yml` runs every Monday and on demand: a pinned `cargo-audit`, installed
with `--locked`, checks `Cargo.lock` against the RustSec advisory database. It reads the
repository only, uses no secrets and runs on GitHub-hosted runners. It is not a required check: a
failed run is for the maintainer to read before the next release. The Rust standard library and
the toolchain are not in `Cargo.lock`, so advisories for them are not covered; the maintainer
reads those before tagging.
