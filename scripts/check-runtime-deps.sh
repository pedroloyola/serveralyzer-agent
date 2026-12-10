#!/bin/sh
# Fails if any workspace crate that runs on a server has a runtime dependency other than `libc`
# or another of those crates, which is checked in turn. Dev tools (tools/) are not shipped and
# are not checked here.
#
# usage: scripts/check-runtime-deps.sh              check the shipped crates
#        scripts/check-runtime-deps.sh --self-test  prove the check fails when it must
set -eu

# Crates that run on a server, separated by spaces or newlines. Add each new one here.
shipped="
serveralyzer-agent
sabuf
"
allowed="libc"

root=$(cd "$(dirname "$0")/.." && pwd)

# deps_of MANIFEST CRATE: prints CRATE's runtime dependencies, one name per line. Fails when
# `cargo tree` fails or does not list CRATE, so a broken tree never reads as "no dependencies".
deps_of() {
    if ! tree=$(cargo tree --locked --manifest-path "$1" --package "$2" \
        --edges normal --prefix none --format '{p}'); then
        echo "$2: cargo tree failed" >&2
        return 1
    fi
    case "$tree" in
        "$2 "*) ;;
        *) echo "$2: cargo tree did not list the crate" >&2; return 1 ;;
    esac
    printf '%s\n' "$tree" | awk -v self="$2" '$1 != self {print $1}' | sort -u
}

# check MANIFEST CRATE...: fails if any CRATE has a runtime dependency outside $allowed and the
# CRATEs themselves.
check() {
    manifest=$1
    shift
    ok=" $allowed $* "
    status=0
    for crate in "$@"; do
        if ! deps=$(deps_of "$manifest" "$crate"); then
            status=1
            continue
        fi
        for dep in $deps; do
            case "$ok" in
                *" $dep "*) ;;
                *) echo "$crate: runtime dependency not allowed: $dep" >&2; status=1 ;;
            esac
        done
    done
    return "$status"
}

# A throwaway workspace of path crates, so the self-test needs no network.
self_test() {
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    crate() {
        name=$1
        shift
        mkdir -p "$dir/$name/src"
        : >"$dir/$name/src/lib.rs"
        {
            printf '[package]\nname = "%s"\nversion = "0.0.0"\nedition = "2024"\n\n[dependencies]\n' "$name"
            for dep in "$@"; do
                printf '%s = { path = "../%s" }\n' "$dep" "$dep"
            done
        } >"$dir/$name/Cargo.toml"
    }
    crate libc
    crate forbidden
    crate good libc
    crate bad libc forbidden
    crate outer good
    printf '[workspace]\nresolver = "3"\nmembers = ["libc", "forbidden", "good", "bad", "outer"]\n' >"$dir/Cargo.toml"
    cargo generate-lockfile --quiet --offline --manifest-path "$dir/Cargo.toml"

    failed=0
    expect() {
        want=$1
        shift
        if (check "$dir/Cargo.toml" "$@") 2>/dev/null; then got=pass; else got=fail; fi
        if [ "$got" = "$want" ]; then
            echo "self-test: $* -> $got, as expected"
        else
            echo "self-test: $* -> $got, expected $want" >&2
            failed=1
        fi
    }
    expect pass good
    expect fail bad
    expect fail good bad
    expect fail missing
    expect pass outer good
    expect fail outer
    return "$failed"
}

case "${1:-}" in
    --self-test) self_test ;;
    "")
        # shellcheck disable=SC2086 # $shipped is a word list
        check "$root/Cargo.toml" $shipped
        echo "runtime dependencies: only {$allowed} and the shipped crates allowed, none other found"
        ;;
    *)
        echo "usage: $0 [--self-test]" >&2
        exit 2
        ;;
esac
