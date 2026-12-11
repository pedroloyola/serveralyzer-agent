//! The few libc calls std does not wrap. This is the only module allowed to use `unsafe`.
#![allow(unsafe_code)]

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

/// Block counts of the file system holding `/`: (total, free, available to users).
// `fsblkcnt_t` is already u64 on the 64-bit targets, but not on every libc.
#[allow(clippy::useless_conversion)]
pub fn statvfs_root() -> Option<(u64, u64, u64)> {
    let mut out = MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: the path is a NUL-terminated literal and `out` points to writable memory the
    // size of a `statvfs`, which the call fills when it returns 0.
    let rc = unsafe { libc::statvfs(c"/".as_ptr(), out.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: statvfs returned 0, so it wrote the whole struct (it was zeroed before anyway).
    let s = unsafe { out.assume_init() };
    Some((
        u64::from(s.f_blocks),
        u64::from(s.f_bfree),
        u64::from(s.f_bavail),
    ))
}

/// Whole seconds of `CLOCK_BOOTTIME`: counts time suspended, does not jump with the wall
/// clock, restarts at boot. Saturates at `u32::MAX` (136 years of uptime).
pub fn boot_seconds() -> Option<u32> {
    let mut ts = MaybeUninit::<libc::timespec>::zeroed();
    // SAFETY: `ts` points to writable memory the size of a `timespec`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, ts.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: clock_gettime returned 0, so it wrote the struct (it was zeroed before anyway).
    let secs = unsafe { ts.assume_init() }.tv_sec;
    Some(u32::try_from(secs.max(0)).unwrap_or(u32::MAX))
}

/// Asks the kernel to end this process with SIGALRM after `secs` seconds. A backstop: the
/// process normally finishes, or gives up on its own, well before.
pub fn alarm(secs: u32) {
    // SAFETY: alarm takes a plain integer and touches no memory of ours.
    unsafe {
        libc::alarm(secs);
    }
}

/// `Ok` for a syscall result of 0 or more, else the error in `errno`.
fn check(rc: libc::c_long) -> io::Result<libc::c_long> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

/// Sets `no_new_privs`: this process and its children can never gain privileges through
/// `execve`. Landlock and seccomp both need it from a process without `CAP_SYS_ADMIN`.
pub fn no_new_privs() -> io::Result<()> {
    // SAFETY: prctl with PR_SET_NO_NEW_PRIVS takes plain integers and touches no memory of ours.
    let rc = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    check(rc.into()).map(drop)
}

/// Installs a seccomp filter on this thread, through the `seccomp` syscall. The kernel copies
/// the program, so it need not outlive the call. Needs `no_new_privs` first.
pub fn install_filter(program: &[libc::sock_filter]) -> io::Result<()> {
    let len =
        u16::try_from(program.len()).map_err(|_| io::Error::from_raw_os_error(libc::E2BIG))?;
    let prog = libc::sock_fprog {
        len,
        filter: program.as_ptr().cast_mut(),
    };
    // SAFETY: `prog` points to `len` instructions borrowed for the whole call; the kernel only
    // reads them, and copies them before it returns.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &raw const prog,
        )
    };
    check(rc).map(drop)
}

/// `landlock_create_ruleset`'s flag asking for the highest ABI version the kernel has.
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
/// `landlock_add_rule`'s rule type for a file or a folder and what is beneath it.
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

/// `struct landlock_ruleset_attr` as in the first ABI version, which every later kernel takes.
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

/// `struct landlock_path_beneath_attr`, packed in the kernel's headers too.
#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// The highest Landlock ABI version this kernel has. Fails with `ENOSYS` where the kernel has no
/// Landlock and `EOPNOTSUPP` where it is built in but turned off.
pub fn landlock_abi() -> io::Result<u32> {
    // SAFETY: with the VERSION flag the kernel reads no attribute: the pointer is null and the
    // size 0, as the man page asks.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    let version = check(rc)?;
    u32::try_from(version).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

/// A new Landlock ruleset that handles (denies unless a rule allows) the file system rights in
/// `handled`.
pub fn landlock_create(handled: u64) -> io::Result<OwnedFd> {
    let attr = RulesetAttr {
        handled_access_fs: handled,
    };
    // SAFETY: `attr` is a live `landlock_ruleset_attr` of the size passed; the kernel only reads it.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &raw const attr,
            size_of::<RulesetAttr>(),
            0u32,
        )
    };
    let fd = i32::try_from(check(rc)?).map_err(|_| io::Error::from_raw_os_error(libc::EBADF))?;
    // SAFETY: the kernel just returned this descriptor to us and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Allows `access` on the file or folder open as `target`, and beneath it for a folder.
pub fn landlock_add_path(ruleset: &OwnedFd, target: BorrowedFd<'_>, access: u64) -> io::Result<()> {
    let attr = PathBeneathAttr {
        allowed_access: access,
        parent_fd: target.as_raw_fd(),
    };
    // SAFETY: both descriptors are borrowed for the call, and `attr` is a live
    // `landlock_path_beneath_attr` the kernel only reads.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd(),
            LANDLOCK_RULE_PATH_BENEATH,
            &raw const attr,
            0u32,
        )
    };
    check(rc).map(drop)
}

/// Applies the ruleset to this thread, for good. Needs `no_new_privs` first.
pub fn landlock_restrict(ruleset: &OwnedFd) -> io::Result<()> {
    // SAFETY: the descriptor is borrowed for the call; no memory is passed.
    let rc = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0u32) };
    check(rc).map(drop)
}

/// Held by [`in_child`] while it forks, and by any test holding a file lock through
/// [`no_fork`]: a child shares its parent's open files, so a lock taken by another test would stay
/// held for as long as the child lives.
#[cfg(test)]
static FORKING: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Keeps [`in_child`] from forking while the guard lives. For tests that take file locks.
#[cfg(test)]
pub fn no_fork() -> std::sync::RwLockReadGuard<'static, ()> {
    FORKING
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs `f` in a forked child and returns its exit status, or -1 if it did not exit normally.
/// For tests of the sandbox, which can never be lifted from the process that enters it.
///
/// The child must not allocate, take a lock or unwind: the test harness has other threads, which
/// the fork leaves behind holding whatever they held. Prepare everything before.
#[cfg(test)]
pub fn in_child(f: impl FnOnce() -> i32) -> i32 {
    let _forking = FORKING
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // SAFETY: fork has no memory arguments. The child only runs `f`, which the caller keeps to
    // plain syscalls, then leaves through `_exit`, which runs no destructor or atexit handler.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        let code = f();
        // SAFETY: see above.
        unsafe { libc::_exit(code) };
    }
    let mut status = 0;
    // SAFETY: `status` is a live int the call writes to.
    let rc = unsafe { libc::waitpid(pid, &raw mut status, 0) };
    assert_eq!(rc, pid, "waitpid failed");
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else {
        -1
    }
}

/// A raw syscall with up to three integer arguments, for the sandbox tests. The errno on
/// failure, else `Ok` with the result.
#[cfg(test)]
pub fn raw_syscall(
    nr: libc::c_long,
    a: libc::c_long,
    b: libc::c_long,
    c: libc::c_long,
) -> Result<libc::c_long, i32> {
    // SAFETY: the tests only pass integers, never pointers, or pointers to live memory.
    let rc = unsafe { libc::syscall(nr, a, b, c) };
    if rc < 0 {
        Err(io::Error::last_os_error().raw_os_error().unwrap_or(0))
    } else {
        Ok(rc)
    }
}
