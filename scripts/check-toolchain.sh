#!/bin/sh
# Fails unless the rustc and cargo that run in this checkout are the ones scripts/toolchain.pins
# names: the release and commit hash that `rustc -vV` and `cargo -vV` print must equal the pinned
# ones, and rust-toolchain.toml must ask for that release. Anything it cannot read counts as a
# mismatch. scripts/build-release.sh runs it before building.
#
# usage: scripts/check-toolchain.sh              check the toolchain against scripts/toolchain.pins
#        scripts/check-toolchain.sh --self-test  prove the check fails when it must
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

# pin FILE NAME: the value on FILE's "NAME value" line, empty if there is none.
pin() {
    sed -n "s/^$2 \([^ ]*\)\$/\1/p" "$1" | head -n 1
}

# field NAME: the value of NAME in the `-vV` output on stdin, empty if there is none.
field() {
    sed -n "s/^$1: \(.*\)\$/\1/p" | head -n 1
}

# is_hash VALUE: true if VALUE is a full 40-character lowercase hex commit hash.
is_hash() {
    case "$1" in
        *[!0-9a-f]*) return 1 ;;
    esac
    [ ${#1} -eq 40 ]
}

# check PINS: fails, saying why, unless the toolchain matches PINS.
check() {
    pins=$1
    release=$(pin "$pins" release)
    rustc_hash=$(pin "$pins" rustc-commit-hash)
    cargo_hash=$(pin "$pins" cargo-commit-hash)
    if [ -z "$release" ] || ! is_hash "$rustc_hash" || ! is_hash "$cargo_hash"; then
        echo "$pins must pin release, rustc-commit-hash and cargo-commit-hash (40 hex digits)" >&2
        return 1
    fi

    channel=$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml | head -n 1)
    if [ "$channel" != "$release" ]; then
        echo "rust-toolchain.toml asks for ${channel:-no release}, $pins pins $release" >&2
        return 1
    fi

    if ! rustc_vv=$(rustc -vV) || ! cargo_vv=$(cargo -vV); then
        echo "rustc -vV or cargo -vV failed" >&2
        return 1
    fi
    status=0
    for tool in rustc cargo; do
        if [ "$tool" = rustc ]; then
            vv=$rustc_vv want=$rustc_hash
        else
            vv=$cargo_vv want=$cargo_hash
        fi
        got_release=$(printf '%s\n' "$vv" | field release)
        got_hash=$(printf '%s\n' "$vv" | field commit-hash)
        if [ "$got_release" != "$release" ] || [ "$got_hash" != "$want" ]; then
            echo "$tool is ${got_release:-unknown} ${got_hash:-unknown}, $pins pins $release $want" >&2
            status=1
        fi
    done
    if [ $status -ne 0 ]; then
        echo "this is not the pinned toolchain, so the build would not give the published bytes" >&2
        echo "a deliberate toolchain bump updates $pins with rust-toolchain.toml" >&2
        return 1
    fi
    echo "toolchain: rustc and cargo $release ($rustc_hash, $cargo_hash), as pinned"
}

# self_test: the real pins must pass, and every altered copy of them must fail.
self_test() {
    check scripts/toolchain.pins >/dev/null
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    zero=0000000000000000000000000000000000000000
    i=0
    for edit in \
        "s/^rustc-commit-hash .*/rustc-commit-hash $zero/" \
        "s/^cargo-commit-hash .*/cargo-commit-hash $zero/" \
        "s/^release .*/release 1.0.0/" \
        "/^rustc-commit-hash /d" \
        "s/^cargo-commit-hash \(.*\).\$/cargo-commit-hash \1/"; do
        i=$((i + 1))
        sed "$edit" scripts/toolchain.pins >"$tmp/pins-$i"
        if check "$tmp/pins-$i" >/dev/null 2>&1; then
            echo "self-test: pins altered with '$edit' were accepted" >&2
            return 1
        fi
    done
    echo "self-test: the real pins pass, $i altered copies fail"
}

case "${1:-}" in
    "") check scripts/toolchain.pins ;;
    --self-test) self_test ;;
    *) echo "usage: $0 [--self-test]" >&2; exit 2 ;;
esac
