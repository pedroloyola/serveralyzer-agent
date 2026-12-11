#!/bin/sh
# Builds the release binaries reproducibly: static musl for x86_64 and aarch64, linked by the
# toolchain's own rust-lld, so any host with the pinned toolchain (rust-toolchain.toml) gives the
# same bytes. Writes serveralyzer-agent-<version>-<target> for each target and SHA256SUMS into
# the output folder, which must not exist yet. See docs/release.md.
#
# usage: scripts/build-release.sh <output folder>
set -eu

[ $# -eq 1 ] || { echo "usage: $0 <output folder>" >&2; exit 2; }
out=$1
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || { echo "no version in Cargo.toml" >&2; exit 1; }

# No timestamp ends up in the binary today; the commit time is set anyway, so nothing that reads
# the clock at build time ever can. Taken from git, or given by the caller where there is no
# repository (a source archive).
if [ -z "${SOURCE_DATE_EPOCH:-}" ]; then
    SOURCE_DATE_EPOCH=$(git -c safe.directory="$root" log -1 --format=%ct)
fi
export SOURCE_DATE_EPOCH

# Only these flags, whatever the caller's environment says. The checkout and the Cargo home are
# remapped to fixed names, so the folder a build runs in leaves no trace in the panic messages.
cargo_home=${CARGO_HOME:-$HOME/.cargo}
unset CARGO_BUILD_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_TARGET
RUSTFLAGS="-C linker=rust-lld -C target-feature=+crt-static -C link-arg=--build-id=none"
RUSTFLAGS="$RUSTFLAGS --remap-path-prefix=$root=/build --remap-path-prefix=$cargo_home=/cargo"
export RUSTFLAGS

# A fresh target folder, so nothing cached from an earlier build can leak in.
build=$(mktemp -d)
trap 'rm -rf "$build"' EXIT
export CARGO_TARGET_DIR="$build"

mkdir "$out"
for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    cargo build --locked --release --quiet -p serveralyzer-agent --target "$target"
    cp "$build/$target/release/serveralyzer-agent" "$out/serveralyzer-agent-$version-$target"
done
(cd "$out" && sha256sum serveralyzer-agent-* >SHA256SUMS && cat SHA256SUMS)
