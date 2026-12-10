#!/bin/sh
# Fails if any workspace crate that runs on a server has a runtime dependency other than `libc`.
# Dev tools (tools/) are not shipped and are not checked here.
set -eu

shipped="sabuf"
allowed="libc"

status=0
for crate in $shipped; do
    deps=$(cargo tree --locked --package "$crate" --edges normal --prefix none --format '{p}' \
        | awk -v self="$crate" '$1 != self {print $1}' | sort -u)
    for dep in $deps; do
        case " $allowed " in
            *" $dep "*) ;;
            *) echo "$crate: runtime dependency not allowed: $dep" >&2; status=1 ;;
        esac
    done
done
[ "$status" -eq 0 ] && echo "runtime dependencies: only {$allowed} allowed, none other found"
exit "$status"
