//! The few libc calls std does not wrap. This is the only module allowed to use `unsafe`.
#![allow(unsafe_code)]

use std::mem::MaybeUninit;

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
