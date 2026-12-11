//! The sandbox `init` and `sample` enter before they read or write anything: Landlock where the
//! kernel has it, then a seccomp filter that allows only the syscalls listed here and makes every
//! other one fail with `EPERM`. Neither can be lifted. `uninstall` runs outside it, since it runs
//! `crontab` and `systemctl`. See `docs/agent.md`.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::{Fail, sys};

#[cfg(not(target_endian = "little"))]
compile_error!("the seccomp filter reads syscall arguments as little-endian");

/// Where Landlock stands after [`enter`]. seccomp is always on, or `enter` failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Landlock {
    /// Applied: the agent can write only in its folder and read only the files it reads.
    On,
    /// The kernel has no Landlock (before 5.13) or has it turned off.
    Off,
}

/// The syscalls the agent makes once it is in the sandbox, by name for the test that pins them.
/// `write` is allowed on stdout and stderr only, and `fcntl` only to set close-on-exec (musl's
/// `open` does it again after `O_CLOEXEC`), so those two are checked apart from these. On x86_64,
/// static musl opens files with `open`, which that architecture still has, rather than `openat`.
/// A plain run shows most of them under `strace` (`scripts/check-syscalls.sh`); the rest are paths
/// a plain run does not take: removing the file when `init` runs out of disk (`unlink` on x86_64,
/// `unlinkat`), `fstat` and `newfstatat` where the kernel has no `statx`, the allocator growing
/// or giving back memory (`brk`, `mremap`, `madvise`), `clock_gettime` where the vDSO is missing,
/// and `rt_sigreturn` after a signal.
const ALLOWED: &[(&str, libc::c_long)] = &[
    ("read", libc::SYS_read),
    ("close", libc::SYS_close),
    ("openat", libc::SYS_openat),
    #[cfg(target_arch = "x86_64")]
    ("open", libc::SYS_open),
    ("pread64", libc::SYS_pread64),
    ("pwrite64", libc::SYS_pwrite64),
    ("fstat", libc::SYS_fstat),
    ("newfstatat", libc::SYS_newfstatat),
    ("statx", libc::SYS_statx),
    ("statfs", libc::SYS_statfs),
    ("flock", libc::SYS_flock),
    ("fchmod", libc::SYS_fchmod),
    ("ftruncate", libc::SYS_ftruncate),
    ("fsync", libc::SYS_fsync),
    #[cfg(target_arch = "x86_64")]
    ("unlink", libc::SYS_unlink),
    ("unlinkat", libc::SYS_unlinkat),
    ("brk", libc::SYS_brk),
    ("mmap", libc::SYS_mmap),
    ("munmap", libc::SYS_munmap),
    ("mremap", libc::SYS_mremap),
    ("madvise", libc::SYS_madvise),
    ("clock_gettime", libc::SYS_clock_gettime),
    ("clock_nanosleep", libc::SYS_clock_nanosleep),
    ("rt_sigreturn", libc::SYS_rt_sigreturn),
    ("exit_group", libc::SYS_exit_group),
];

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("the seccomp allowlist is written for x86_64 and aarch64 only");

/// `AUDIT_ARCH_*` of this target: a syscall made through another ABI ends the process.
#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;

/// On x86_64, syscall numbers with this bit set are the x32 ABI, which the filter refuses.
#[cfg(target_arch = "x86_64")]
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

// Classic BPF opcodes, from <linux/bpf_common.h>; `libc` does not have them.
/// `BPF_LD | BPF_W | BPF_ABS`: load the 32-bit word at an offset of `seccomp_data`.
const BPF_LD_W_ABS: u16 = 0x20;
/// `BPF_JMP | BPF_JEQ | BPF_K`.
const BPF_JMP_JEQ_K: u16 = 0x15;
/// `BPF_JMP | BPF_JGE | BPF_K`.
#[cfg(target_arch = "x86_64")]
const BPF_JMP_JGE_K: u16 = 0x35;
/// `BPF_RET | BPF_K`.
const BPF_RET_K: u16 = 0x06;

// Offsets in `struct seccomp_data`: nr, arch, then args[0] split in its low and high words.
const DATA_NR: u32 = 0;
const DATA_ARCH: u32 = 4;
const DATA_ARG0_LO: u32 = 16;
const DATA_ARG0_HI: u32 = 20;
const DATA_ARG1_LO: u32 = 24;
const DATA_ARG1_HI: u32 = 28;
const DATA_ARG2_LO: u32 = 32;
const DATA_ARG2_HI: u32 = 36;

const RET_ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
const RET_EPERM: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM.cast_unsigned();
const RET_KILL: u32 = libc::SECCOMP_RET_KILL_PROCESS;

fn stmt(code: u16, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u16, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

/// A syscall number as the filter compares it. None of ours is negative or that large, and a
/// number that did not fit would match no syscall, so it would be refused, never allowed.
fn nr(n: libc::c_long) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The seccomp program: refuse a foreign ABI, allow `write` on fd 1 and 2, `fcntl(fd, F_SETFD,
/// FD_CLOEXEC)` and the [`ALLOWED`] syscalls, and fail everything else with `EPERM`.
fn filter() -> Vec<libc::sock_filter> {
    let mut p = vec![
        stmt(BPF_LD_W_ABS, DATA_ARCH),
        jump(BPF_JMP_JEQ_K, AUDIT_ARCH, 1, 0),
        stmt(BPF_RET_K, RET_KILL),
        stmt(BPF_LD_W_ABS, DATA_NR),
    ];
    #[cfg(target_arch = "x86_64")]
    p.extend([
        jump(BPF_JMP_JGE_K, X32_SYSCALL_BIT, 0, 1),
        stmt(BPF_RET_K, RET_EPERM),
    ]);
    // write(fd, ...) with fd 1 or 2: the whole 64-bit argument, so 1 + 2^32 is no way around.
    p.extend([
        jump(BPF_JMP_JEQ_K, nr(libc::SYS_write), 0, 7),
        stmt(BPF_LD_W_ABS, DATA_ARG0_HI),
        jump(BPF_JMP_JEQ_K, 0, 0, 3),
        stmt(BPF_LD_W_ABS, DATA_ARG0_LO),
        jump(BPF_JMP_JEQ_K, 1, 2, 0),
        jump(BPF_JMP_JEQ_K, 2, 1, 0),
        stmt(BPF_RET_K, RET_EPERM),
        stmt(BPF_RET_K, RET_ALLOW),
    ]);
    // fcntl(fd, F_SETFD, FD_CLOEXEC) on any fd, both 64-bit arguments compared: musl's `open`
    // sets close-on-exec again after `O_CLOEXEC`, for kernels that ignore the flag. Nothing else.
    p.extend([
        jump(BPF_JMP_JEQ_K, nr(libc::SYS_fcntl), 0, 10),
        stmt(BPF_LD_W_ABS, DATA_ARG1_HI),
        jump(BPF_JMP_JEQ_K, 0, 0, 6),
        stmt(BPF_LD_W_ABS, DATA_ARG1_LO),
        jump(BPF_JMP_JEQ_K, libc::F_SETFD.cast_unsigned(), 0, 4),
        stmt(BPF_LD_W_ABS, DATA_ARG2_HI),
        jump(BPF_JMP_JEQ_K, 0, 0, 2),
        stmt(BPF_LD_W_ABS, DATA_ARG2_LO),
        jump(BPF_JMP_JEQ_K, libc::FD_CLOEXEC.cast_unsigned(), 1, 0),
        stmt(BPF_RET_K, RET_EPERM),
        stmt(BPF_RET_K, RET_ALLOW),
    ]);
    // Each match jumps over the rest of the list and the EPERM, to the ALLOW at the end.
    let count = ALLOWED.len();
    for (i, &(_, n)) in ALLOWED.iter().enumerate() {
        let to_allow = u8::try_from(count - i).unwrap_or(0);
        p.push(jump(BPF_JMP_JEQ_K, nr(n), to_allow, 0));
    }
    p.push(stmt(BPF_RET_K, RET_EPERM));
    p.push(stmt(BPF_RET_K, RET_ALLOW));
    p
}

// Landlock file system rights, from <linux/landlock.h>.
const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const ACCESS_FS_READ_FILE: u64 = 1 << 2;
const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
const ACCESS_FS_TRUNCATE: u64 = 1 << 14;

/// Every file system right Landlock ABI version `abi` knows, so all of them are denied unless a
/// rule allows them: 13 in version 1, `REFER` in 2, `TRUNCATE` in 3, `IOCTL_DEV` in 5.
fn handled(abi: u32) -> u64 {
    match abi {
        1 => (1 << 13) - 1,
        2 => (1 << 14) - 1,
        3 | 4 => (1 << 15) - 1,
        _ => (1 << 16) - 1,
    }
}

/// What the agent may do in its folder: read, write, create and remove the samples file, and
/// truncate it (`init`). Nothing beneath it can be run, linked or made into a folder.
const DIR_ACCESS: u64 = ACCESS_FS_READ_FILE
    | ACCESS_FS_WRITE_FILE
    | ACCESS_FS_REMOVE_FILE
    | ACCESS_FS_MAKE_REG
    | ACCESS_FS_TRUNCATE;

/// The only files `sample` reads outside its folder.
const PROC_FILES: [&str; 3] = ["/proc/stat", "/proc/meminfo", "/proc/loadavg"];

/// Errors from the ABI query meaning "no Landlock here": not in this kernel, turned off at boot,
/// or refused by a container's own filter.
fn landlock_missing(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EPERM)
    )
}

/// Builds the Landlock ruleset for the folder open as `dir`, or `None` where the kernel has no
/// Landlock. A `/proc` file that cannot be opened gets no rule, so it reads as unknown.
fn ruleset(dir: &File) -> Result<Option<OwnedFd>, Fail> {
    let abi = match sys::landlock_abi() {
        Ok(abi) => abi,
        Err(e) if landlock_missing(&e) => return Ok(None),
        Err(_) => return Err(Fail::Sandbox),
    };
    let handled = handled(abi);
    let ruleset = sys::landlock_create(handled).map_err(|_| Fail::Sandbox)?;
    sys::landlock_add_path(&ruleset, dir.as_fd(), DIR_ACCESS & handled)
        .map_err(|_| Fail::Sandbox)?;
    for path in PROC_FILES {
        if let Ok(file) = open_path(Path::new(path)) {
            sys::landlock_add_path(&ruleset, file.as_fd(), ACCESS_FS_READ_FILE)
                .map_err(|_| Fail::Sandbox)?;
        }
    }
    Ok(Some(ruleset))
}

/// Opens `path` only to name it in a rule: `O_PATH` reads nothing.
fn open_path(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
        .open(path)
}

/// Sets `no_new_privs`, applies the ruleset if any, then installs the filter. Allocates nothing,
/// so the tests can run it in a forked child.
fn apply(ruleset: Option<&OwnedFd>, program: &[libc::sock_filter]) -> io::Result<()> {
    sys::no_new_privs()?;
    if let Some(ruleset) = ruleset {
        sys::landlock_restrict(ruleset)?;
    }
    sys::install_filter(program)
}

/// Enters the sandbox for the agent's folder, open as `dir`. Any failure after the kernel said it
/// has Landlock, and any failure to install the filter, is `Fail::Sandbox`: the caller then stops
/// without reading or writing anything.
pub fn enter(dir: &File) -> Result<Landlock, Fail> {
    let ruleset = ruleset(dir)?;
    let program = filter();
    apply(ruleset.as_ref(), &program).map_err(|_| Fail::Sandbox)?;
    Ok(if ruleset.is_some() {
        Landlock::On
    } else {
        Landlock::Off
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    /// Set in CI: the Landlock test fails instead of skipping where the kernel has no Landlock.
    const REQUIRE_LANDLOCK: &str = "SERVERALYZER_AGENT_REQUIRE_LANDLOCK";

    /// A fresh folder under the system temp folder, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("sa-sandbox-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn c_path(path: &Path) -> CString {
        CString::new(path.as_os_str().as_bytes()).unwrap()
    }

    /// `open(path, O_CREAT|O_WRONLY)` through `openat`, as raw as the child needs: the errno.
    fn create(path: &CString) -> Result<(), i32> {
        let flags = libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC;
        let fd = sys::raw_syscall(
            libc::SYS_openat,
            libc::c_long::from(libc::AT_FDCWD),
            path.as_ptr() as libc::c_long,
            libc::c_long::from(flags),
        )?;
        let _ = sys::raw_syscall(libc::SYS_close, fd, 0, 0);
        Ok(())
    }

    /// The `struct seccomp_data` fields the filter reads.
    #[derive(Clone, Copy)]
    struct Data {
        nr: u32,
        arch: u32,
        arg0: u64,
        arg1: u64,
        arg2: u64,
    }

    impl Data {
        fn call(nr: u32) -> Self {
            Self {
                nr,
                arch: AUDIT_ARCH,
                arg0: 0,
                arg1: 0,
                arg2: 0,
            }
        }

        /// The 32-bit word at `offset`, as `BPF_LD | BPF_W | BPF_ABS` loads it (little-endian).
        fn word(self, offset: u32) -> Result<u32, String> {
            let lo = |arg: u64| u32::try_from(arg & 0xFFFF_FFFF).unwrap_or_default();
            let hi = |arg: u64| u32::try_from(arg >> 32).unwrap_or_default();
            match offset {
                DATA_NR => Ok(self.nr),
                DATA_ARCH => Ok(self.arch),
                DATA_ARG0_LO => Ok(lo(self.arg0)),
                DATA_ARG0_HI => Ok(hi(self.arg0)),
                DATA_ARG1_LO => Ok(lo(self.arg1)),
                DATA_ARG1_HI => Ok(hi(self.arg1)),
                DATA_ARG2_LO => Ok(lo(self.arg2)),
                DATA_ARG2_HI => Ok(hi(self.arg2)),
                _ => Err(format!("load from offset {offset}")),
            }
        }
    }

    /// Runs a classic BPF program over `data` as the kernel would, knowing only the opcodes the
    /// filter uses. Returns the action and how many instructions ran; a jump out of the program
    /// or a program that ends without returning is an error, as the kernel's checker refuses it.
    fn run(program: &[libc::sock_filter], data: Data) -> Result<(u32, usize), String> {
        let mut acc = 0u32;
        let mut pc = 0usize;
        for steps in 1..=program.len() {
            let ins = program
                .get(pc)
                .ok_or_else(|| format!("pc {pc} is past the end"))?;
            pc += 1;
            let skip = |taken: bool| usize::from(if taken { ins.jt } else { ins.jf });
            match ins.code {
                BPF_LD_W_ABS => acc = data.word(ins.k)?,
                BPF_JMP_JEQ_K => pc += skip(acc == ins.k),
                #[cfg(target_arch = "x86_64")]
                BPF_JMP_JGE_K => pc += skip(acc >= ins.k),
                BPF_RET_K => return Ok((ins.k, steps)),
                code => return Err(format!("opcode {code:#x}")),
            }
        }
        Err("ran off the end".into())
    }

    /// What the filter must do, as `Err` naming the first case it gets wrong.
    fn check(program: &[libc::sock_filter]) -> Result<(), String> {
        let action = |data: Data| run(program, data).map(|(action, _)| action);
        let expect = |what: &str, data: Data, want: u32| match action(data)? {
            got if got == want => Ok(()),
            got => Err(format!("{what}: {got:#x}, want {want:#x}")),
        };

        // Any other ABI on this machine ends the process, whatever the number.
        for arch in [
            0,
            0x4000_0003,
            0x4000_0028,
            0xC000_003E,
            0xC000_00B7,
            u32::MAX,
        ] {
            if arch == AUDIT_ARCH {
                continue;
            }
            for nr in [0, nr(libc::SYS_read), nr(libc::SYS_write), 11] {
                expect(
                    &format!("arch {arch:#x} nr {nr}"),
                    Data {
                        arch,
                        ..Data::call(nr)
                    },
                    RET_KILL,
                )?;
            }
        }

        let allowed: Vec<u32> = ALLOWED.iter().map(|&(_, n)| nr(n)).collect();
        for n in (0..=2047).chain([u32::MAX]) {
            let want = if allowed.contains(&n) {
                RET_ALLOW
            } else {
                RET_EPERM
            };
            expect(&format!("nr {n}"), Data::call(n), want)?;
        }

        // The x32 ABI is refused by its own check, before the number is compared with any
        // allowed one: that is the only way removing the check shows, since no x32 number
        // equals a native one.
        #[cfg(target_arch = "x86_64")]
        for n in (0..=2047).map(|n| n | X32_SYSCALL_BIT) {
            match run(program, Data::call(n))? {
                (RET_EPERM, steps) if steps <= 5 => {}
                got => return Err(format!("x32 nr {n:#x}: {got:?}, want EPERM within 5")),
            }
        }

        let write = nr(libc::SYS_write);
        for (fd, want) in [
            (1, RET_ALLOW),
            (2, RET_ALLOW),
            (0, RET_EPERM),
            (3, RET_EPERM),
            (1 + (1 << 32), RET_EPERM),
            (2 << 32, RET_EPERM),
        ] {
            expect(
                &format!("write fd {fd:#x}"),
                Data {
                    arg0: fd,
                    ..Data::call(write)
                },
                want,
            )?;
        }

        let fcntl = nr(libc::SYS_fcntl);
        let setfd = u64::from(libc::F_SETFD.cast_unsigned());
        let cloexec = u64::from(libc::FD_CLOEXEC.cast_unsigned());
        for (cmd, arg, want) in [
            (setfd, cloexec, RET_ALLOW),
            (setfd, 0, RET_EPERM),
            (setfd, cloexec + (1 << 32), RET_EPERM),
            (setfd + (1 << 32), cloexec, RET_EPERM),
            (u64::from(libc::F_SETFL.cast_unsigned()), cloexec, RET_EPERM),
            (u64::from(libc::F_DUPFD.cast_unsigned()), cloexec, RET_EPERM),
            (u64::from(libc::F_SETLK.cast_unsigned()), cloexec, RET_EPERM),
        ] {
            expect(
                &format!("fcntl cmd {cmd:#x} arg {arg:#x}"),
                Data {
                    arg0: 4,
                    arg1: cmd,
                    arg2: arg,
                    ..Data::call(fcntl)
                },
                want,
            )?;
        }
        Ok(())
    }

    #[test]
    fn the_filter_does_what_it_says() {
        check(&filter()).unwrap();
    }

    fn same(a: &libc::sock_filter, b: &libc::sock_filter) -> bool {
        (a.code, a.jt, a.jf, a.k) == (b.code, b.jt, b.jf, b.k)
    }

    /// Each part of the filter is needed: `check` fails once it is gone. The parts are found by
    /// index and checked to be what the test means to remove, since a search by value can match
    /// another instruction (on x86_64 `read` is 0, like the `write` high-word compare).
    #[test]
    #[allow(clippy::indexing_slicing)]
    fn the_check_catches_a_filter_missing_a_part() {
        let full = filter();
        let count = ALLOWED.len();
        // The list sits right before the final EPERM and ALLOW, the `fcntl` block (11) right
        // before it and the `write` block (8) before that.
        let list = full.len() - count - 2;
        let fcntl = list - 11;
        let write = fcntl - 8;
        let entry = |i: usize| {
            let to_allow = u8::try_from(count - i).unwrap();
            jump(BPF_JMP_JEQ_K, nr(ALLOWED[i].1), to_allow, 0)
        };
        assert!(same(&full[list], &entry(0)), "first allowlist entry");
        assert!(
            same(&full[list + count - 1], &entry(count - 1)),
            "last entry"
        );
        assert!(
            same(&full[write + 2], &jump(BPF_JMP_JEQ_K, 0, 0, 3)),
            "write high word"
        );
        let fcntl_nr = jump(BPF_JMP_JEQ_K, nr(libc::SYS_fcntl), 0, 10);
        assert!(same(&full[fcntl], &fcntl_nr), "fcntl number");
        assert!(
            same(&full[fcntl + 2], &jump(BPF_JMP_JEQ_K, 0, 0, 6)),
            "fcntl cmd high word"
        );
        assert!(
            same(&full[fcntl + 6], &jump(BPF_JMP_JEQ_K, 0, 0, 2)),
            "fcntl arg high word"
        );
        assert!(
            same(&full[1], &jump(BPF_JMP_JEQ_K, AUDIT_ARCH, 1, 0)),
            "arch check"
        );
        // An instruction that never matches and never jumps, so nothing else moves.
        let never = jump(BPF_JMP_JEQ_K, 0x7FFF_FFFF, 0, 0);
        let replaced = |at: usize| {
            let mut p = full.clone();
            p[at] = never;
            p
        };

        // Removed outright: the check must fail. Removing an entry also shifts the jumps after
        // it, so it fails for more than one reason.
        let removed = vec![
            ("arch check", full[3..].to_vec()),
            (
                "first allowlist jump",
                [&full[..list], &full[list + 1..]].concat(),
            ),
            ("fcntl block", [&full[..fcntl], &full[list..]].concat()),
        ];
        #[cfg(target_arch = "x86_64")]
        let removed = {
            assert!(
                same(&full[4], &jump(BPF_JMP_JGE_K, X32_SYSCALL_BIT, 0, 1)),
                "x32"
            );
            let mut removed = removed;
            removed.push(("x32 block", [&full[..4], &full[6..]].concat()));
            removed
        };
        for (part, mutant) in removed {
            assert!(check(&mutant).is_err(), "check passes without the {part}");
        }

        // Neutralised in place, nothing else moving: the check must fail on that part alone.
        let fail_on = |at: usize, want: String| {
            let got = check(&replaced(at)).unwrap_err();
            assert!(
                got.starts_with(&want),
                "instruction {at}: {got}, want {want}…"
            );
        };
        fail_on(list, format!("nr {}:", nr(ALLOWED[0].1)));
        fail_on(
            list + count - 1,
            format!("nr {}:", nr(ALLOWED[count - 1].1)),
        );
        fail_on(write + 2, "write fd 0x100000001:".into());
        fail_on(fcntl + 2, "fcntl cmd 0x100000002 ".into());
        fail_on(fcntl + 6, "fcntl cmd 0x2 arg 0x100000001:".into());
    }

    #[test]
    fn the_allowlist_is_pinned() {
        let names: Vec<&str> = ALLOWED.iter().map(|&(name, _)| name).collect();
        let mut expected = vec![
            "read",
            "close",
            "openat",
            "pread64",
            "pwrite64",
            "fstat",
            "newfstatat",
            "statx",
            "statfs",
            "flock",
            "fchmod",
            "ftruncate",
            "fsync",
            "unlinkat",
            "brk",
            "mmap",
            "munmap",
            "mremap",
            "madvise",
            "clock_gettime",
            "clock_nanosleep",
            "rt_sigreturn",
            "exit_group",
        ];
        if cfg!(target_arch = "x86_64") {
            expected.insert(3, "open");
            expected.insert(14, "unlink");
        }
        assert_eq!(
            names, expected,
            "widening the list needs a review (ADR-034 §5)"
        );
        let mut numbers: Vec<libc::c_long> = ALLOWED.iter().map(|&(_, n)| n).collect();
        numbers.push(libc::SYS_write);
        numbers.sort_unstable();
        numbers.dedup();
        assert_eq!(numbers.len(), ALLOWED.len() + 1, "no number twice");
        assert!(numbers.iter().all(|&n| u32::try_from(n).is_ok()));
        assert!(filter().len() < usize::from(u8::MAX), "every jump fits");
    }

    #[test]
    fn the_filter_refuses_sockets_io_uring_and_anything_unlisted() {
        let program = filter();
        let code = sys::in_child(|| {
            if apply(None, &program).is_err() {
                return 100;
            }
            let eperm = |nr, a, b, c| sys::raw_syscall(nr, a, b, c) == Err(libc::EPERM);
            let checks = [
                eperm(
                    libc::SYS_socket,
                    libc::c_long::from(libc::AF_INET),
                    libc::c_long::from(libc::SOCK_STREAM),
                    0,
                ),
                eperm(
                    libc::SYS_socket,
                    libc::c_long::from(libc::AF_UNIX),
                    libc::c_long::from(libc::SOCK_DGRAM),
                    0,
                ),
                eperm(
                    libc::SYS_socketpair,
                    libc::c_long::from(libc::AF_UNIX),
                    libc::c_long::from(libc::SOCK_STREAM),
                    0,
                ),
                eperm(libc::SYS_io_uring_setup, 1, 0, 0),
                // Not a network call, just not on the list.
                eperm(libc::SYS_getpid, 0, 0, 0),
                eperm(libc::SYS_kill, 0, 0, 0),
                eperm(libc::SYS_seccomp, 0, 0, 0),
                // write only on fd 1 and 2, the whole argument compared.
                eperm(libc::SYS_write, 0, 0, 0),
                eperm(libc::SYS_write, 3, 0, 0),
                eperm(libc::SYS_write, 1 + (1 << 32), 0, 0),
                // fcntl only to set close-on-exec.
                eperm(libc::SYS_fcntl, 2, libc::c_long::from(libc::F_SETFL), 0),
                eperm(libc::SYS_fcntl, 2, libc::c_long::from(libc::F_DUPFD), 3),
                // Allowed calls go through.
                sys::raw_syscall(libc::SYS_write, 2, 0, 0) == Ok(0),
                sys::raw_syscall(
                    libc::SYS_fcntl,
                    2,
                    libc::c_long::from(libc::F_SETFD),
                    libc::c_long::from(libc::FD_CLOEXEC),
                ) == Ok(0),
                sys::raw_syscall(libc::SYS_close, -1, 0, 0) == Err(libc::EBADF),
            ];
            let mut failed = 0;
            for (i, ok) in checks.iter().enumerate() {
                if !ok && failed == 0 {
                    failed = i32::try_from(i).unwrap_or(99) + 1;
                }
            }
            failed
        });
        assert_eq!(code, 0, "check {code} failed (1-based; 100: no filter)");
    }

    #[test]
    fn landlock_keeps_writes_in_the_folder() {
        let tmp = TempDir::new("landlock");
        let inside = tmp.0.join("agent");
        fs::create_dir_all(&inside).unwrap();
        let dir = File::open(&inside).unwrap();
        let Some(ruleset) = ruleset(&dir).unwrap() else {
            assert!(
                std::env::var_os(REQUIRE_LANDLOCK).is_none(),
                "{REQUIRE_LANDLOCK} is set but this kernel has no Landlock"
            );
            eprintln!("no Landlock in this kernel: skipped");
            return;
        };
        let program = filter();
        let ok_path = c_path(&inside.join("samples.sabuf"));
        let outside = c_path(&tmp.0.join("outside"));
        let code = sys::in_child(|| {
            if apply(Some(&ruleset), &program).is_err() {
                return 100;
            }
            if create(&ok_path).is_err() {
                return 1;
            }
            if create(&outside) != Err(libc::EACCES) {
                return 2;
            }
            0
        });
        assert_eq!(code, 0);
        assert!(inside.join("samples.sabuf").exists());
        assert!(!tmp.0.join("outside").exists());
    }
}
