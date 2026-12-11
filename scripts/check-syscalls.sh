#!/bin/sh
# Runs the agent's `init` and `sample` under `strace -f` in a fresh $HOME and fails if either
# makes any socket-family or io_uring call, if the seccomp filter is not installed, or if any call
# after it is refused (EPERM from seccomp, EACCES from Landlock): the allowlist in
# crates/agent/src/sandbox.rs would then be missing a call the agent makes. Needs `strace`.
#
# With no argument it builds and checks this host's release binary (glibc). Given a binary, it
# checks that one instead: CI passes the static musl binaries that ship (scripts/build-release.sh).
#
# usage: scripts/check-syscalls.sh [binary]
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
if [ $# -ge 1 ]; then
    bin=$1
else
    cargo build --locked --release --quiet --manifest-path "$root/Cargo.toml" -p serveralyzer-agent
    bin="${CARGO_TARGET_DIR:-$root/target}/release/serveralyzer-agent"
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/home"

status=0
for command in init sample; do
    trace="$work/$command.trace"
    # A failed run is still traced to the end: what the filter refused is in the trace.
    if ! env -i HOME="$work/home" strace -f -qq -o "$trace" "$bin" "$command" >"$work/out" 2>&1; then
        echo "$command: exited non-zero: $(cat "$work/out")" >&2
        status=1
    fi
    # One line per call: "PID name(args) = result". Drop the PID.
    sed 's/^[0-9]* *//' "$trace" >"$work/calls"

    if grep -E '^(socket|socketpair|connect|bind|listen|accept4?|sendto|sendmsg|sendmmsg|recvfrom|recvmsg|recvmmsg|io_uring_[a-z]+)\(' "$work/calls"; then
        echo "$command: made a socket-family or io_uring call" >&2
        status=1
    fi
    if ! grep -q '^seccomp(SECCOMP_SET_MODE_FILTER, .*) = 0$' "$work/calls"; then
        echo "$command: the seccomp filter was not installed" >&2
        status=1
        continue
    fi
    after=$(sed '1,/^seccomp(SECCOMP_SET_MODE_FILTER/d' "$work/calls")
    if ! printf '%s\n' "$after" | grep -qE '^(openat|open)\('; then
        echo "$command: no open or openat after the filter; is the trace complete?" >&2
        status=1
    fi
    if printf '%s\n' "$after" | grep -E '= -1 (EPERM|EACCES)'; then
        echo "$command: a call was refused inside the sandbox" >&2
        status=1
    fi
    echo "$command: $(printf '%s\n' "$after" | sed -n 's/^\([a-z0-9_]*\)(.*/\1/p' | sort -u | tr '\n' ' ')"
done
exit "$status"
