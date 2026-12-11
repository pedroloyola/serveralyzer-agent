//! serveralyzer-agent: an optional metrics collector for ServerAlyzer Pro.
//!
//! `init` creates the samples file, `sample` (run once a minute by cron or a systemd user timer)
//! appends one record to it, and `uninstall` removes the schedule and the agent's folder. `init`
//! and `sample` first enter a sandbox (seccomp, and Landlock where the kernel has it). It opens no
//! socket. On success only `init` prints, one fixed line saying whether Landlock is on; on failure
//! it prints one fixed line on stderr, with no value and no path, and exits with that failure's
//! code. See `docs/agent.md`.

#[cfg(not(target_os = "linux"))]
compile_error!("serveralyzer-agent runs on Linux only");

mod metrics;
mod ring;
mod sandbox;
mod sys;
mod uninstall;

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

/// Why a command failed. Each has a fixed stderr line and exit code, listed in `docs/agent.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fail {
    /// Not exactly one argument, or not a known command.
    Usage,
    /// `$HOME` is unset, empty or not an absolute path.
    Home,
    /// `sample` found no samples file: `init` was not run.
    NoFile,
    /// The samples file is not a readable format version 1 file of the right length.
    Unreadable,
    /// No room on the disk for `init` to write the file. Nothing is left behind.
    NoSpace,
    /// Any other I/O error.
    Io,
    /// Another `init` or `sample` holds the file's lock.
    Busy,
    /// The newest sequence number is 4,294,967,295: nothing more is ever written.
    SeqExhausted,
    /// `sample` took more than 5 seconds and wrote nothing.
    Deadline,
    /// `crontab -l` failed in a way other than "no crontab". Nothing was changed.
    CrontabUnreadable,
    /// Writing the crontab failed or did not stick; the original was put back. Folder kept.
    CrontabRestored,
    /// Writing the crontab failed and so did putting it back. The original is in `crontab.bak`.
    CrontabRestoreFailed,
    /// The folder or the samples file is a symlink or not of the expected type.
    UnsafePath,
    /// The sandbox could not be entered. Nothing was read or written.
    Sandbox,
}

impl Fail {
    /// The word printed after `serveralyzer-agent: ` on stderr.
    pub fn code(self) -> &'static str {
        match self {
            Self::Usage => "usage",
            Self::Home => "home",
            Self::NoFile => "no_file",
            Self::Unreadable => "unreadable",
            Self::NoSpace => "no_space",
            Self::Io => "io",
            Self::Busy => "busy",
            Self::SeqExhausted => "seq_exhausted",
            Self::Deadline => "deadline",
            Self::CrontabUnreadable => "crontab_unreadable",
            Self::CrontabRestored => "crontab_restored",
            Self::CrontabRestoreFailed => "crontab_restore_failed",
            Self::UnsafePath => "unsafe_path",
            Self::Sandbox => "sandbox",
        }
    }

    /// The exit code. 1 is never used, so it cannot be mistaken for a crash of the wrapper.
    pub fn exit(self) -> u8 {
        match self {
            Self::Usage => 2,
            Self::Home => 3,
            Self::NoFile => 4,
            Self::Unreadable => 5,
            Self::NoSpace => 6,
            Self::Io => 7,
            Self::Busy => 8,
            Self::SeqExhausted => 9,
            Self::Deadline => 10,
            Self::CrontabUnreadable => 11,
            Self::CrontabRestored => 12,
            Self::CrontabRestoreFailed => 13,
            Self::UnsafePath => 14,
            Self::Sandbox => 15,
        }
    }

    /// An I/O error, told apart only where the caller can act on it.
    pub fn from_io(e: &io::Error) -> Self {
        if is_no_space(e) {
            Self::NoSpace
        } else if e.raw_os_error() == Some(libc::ELOOP) {
            Self::UnsafePath
        } else {
            Self::Io
        }
    }
}

/// ENOSPC, or EDQUOT: out of disk, or out of the user's quota.
pub fn is_no_space(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT))
}

/// Where everything lives, from `$HOME`.
#[derive(Debug, Clone)]
pub struct Paths {
    /// The user's home folder.
    pub home: PathBuf,
    /// `~/.local/share/serveralyzer-agent`, mode 0700.
    pub dir: PathBuf,
}

impl Paths {
    /// From `$HOME`, which must be an absolute path.
    pub fn from_env() -> Result<Self, Fail> {
        let home = PathBuf::from(std::env::var_os("HOME").ok_or(Fail::Home)?);
        if !home.is_absolute() {
            return Err(Fail::Home);
        }
        Ok(Self::new(home))
    }

    /// Under `home`.
    pub fn new(home: PathBuf) -> Self {
        let dir = home.join(".local/share/serveralyzer-agent");
        Self { home, dir }
    }

    /// The ring file.
    pub fn samples(&self) -> PathBuf {
        self.dir.join("samples.sabuf")
    }
}

/// The wall clock in Unix milliseconds; 0 before 1970.
pub fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn run(args: &[OsString]) -> Result<(), Fail> {
    let [command] = args else {
        return Err(Fail::Usage);
    };
    let command = command.to_str().ok_or(Fail::Usage)?;
    // Check the command before $HOME, so a typo reads as a typo.
    if !matches!(command, "init" | "sample" | "uninstall") {
        return Err(Fail::Usage);
    }
    let paths = Paths::from_env()?;
    match command {
        "init" => {
            // The folder is made before the sandbox, which can only name what exists.
            let dir = ring::make_dir(&paths.dir)?;
            let line = match sandbox::enter(&dir)? {
                sandbox::Landlock::On => "sandbox: seccomp landlock",
                sandbox::Landlock::Off => "sandbox: seccomp",
            };
            ring::init(&paths, wall_ms())?;
            // Printed once the file is in place, so a failure prints only its own line. Nothing
            // to do if stdout is gone: the file is there either way.
            let _ = writeln!(io::stdout(), "{line}");
            Ok(())
        }
        "sample" => {
            sys::alarm(ring::ALARM_SECS);
            let dir = ring::open_dir(&paths.dir)?;
            sandbox::enter(&dir)?;
            ring::sample(&paths)
        }
        _ => uninstall::uninstall(&paths),
    }
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(fail) => {
            // Nothing to do if stderr is gone.
            let _ = writeln!(io::stderr(), "serveralyzer-agent: {}", fail.code());
            ExitCode::from(fail.exit())
        }
    }
}
