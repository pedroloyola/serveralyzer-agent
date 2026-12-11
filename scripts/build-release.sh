#!/bin/sh
# Builds the release binaries reproducibly: static musl for x86_64 and aarch64, linked by the
# toolchain's own rust-lld, so any host with the pinned toolchain (rust-toolchain.toml, checked
# against scripts/toolchain.pins) gives the same bytes. Writes
# serveralyzer-agent-<version>-<target> for each target and SHA256SUMS into the output folder,
# which must not exist yet. See docs/release.md.
#
# usage: scripts/build-release.sh <output folder>
set -eu

[ $# -eq 1 ] || { echo "usage: $0 <output folder>" >&2; exit 2; }
out=$1
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

# The published sums hold for an x86_64 build host only: built on arm64, the aarch64 binary
# differs in a few bytes. Another host builds only when asked to, and then says so.
host=$(uname -m)
if [ "$host" != x86_64 ]; then
    if [ "${SERVERALYZER_BUILD_ANY_HOST:-}" != 1 ]; then
        echo "build host is $host, not x86_64: the bytes will not match the published sums" >&2
        echo "set SERVERALYZER_BUILD_ANY_HOST=1 to build anyway" >&2
        exit 2
    fi
    echo "warning: build host is $host, not x86_64: the bytes may not match the published sums" >&2
fi

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || { echo "no version in Cargo.toml" >&2; exit 1; }

# No timestamp ends up in the binary today; the commit time is set anyway, so nothing that reads
# the clock at build time ever can. Taken from git, or given by the caller where there is no
# repository (a source archive).
if [ -z "${SOURCE_DATE_EPOCH:-}" ]; then
    SOURCE_DATE_EPOCH=$(git -c safe.directory="$root" log -1 --format=%ct)
fi
export SOURCE_DATE_EPOCH

# These flags replace any the caller's environment sets for the compiler, the target, the release
# profile, the rustc to run or a rustc wrapper; Cargo config files the caller adds still count.
# The checkout and the Cargo home are remapped to fixed names, so the folder a build runs in
# leaves no trace in the panic messages.
cargo_home=${CARGO_HOME:-$HOME/.cargo}
unset CARGO_BUILD_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_TARGET
unset RUSTC CARGO_BUILD_RUSTC
unset RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER
unset CARGO_BUILD_RUSTC_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER
for name in $(env | sed -n 's/^\(CARGO_PROFILE_RELEASE_[A-Za-z0-9_]*\)=.*/\1/p'); do
    unset "$name"
done
RUSTFLAGS="-C linker=rust-lld -C target-feature=+crt-static -C link-arg=--build-id=none"
RUSTFLAGS="$RUSTFLAGS --remap-path-prefix=$root=/build --remap-path-prefix=$cargo_home=/cargo"
export RUSTFLAGS

# The rustc and cargo that run here must be the pinned ones (scripts/toolchain.pins): a toolchain
# that only carries the same version number stops the build.
"$root/scripts/check-toolchain.sh"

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
