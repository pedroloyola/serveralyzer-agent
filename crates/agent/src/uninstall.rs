//! `uninstall`: removes the schedule entry, then the agent's folder. It runs `crontab` or
//! `systemctl`, so it stays outside the sandbox that `init` and `sample` run in.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{Fail, Paths, ring};

/// Every crontab line the agent adds ends with this.
pub const CRON_MARKER: &str = "# serveralyzer-agent";
const UNIT: &str = "serveralyzer-agent";
/// The longest `schedule` file read; the words in it are `cron` and `systemd`.
const SCHEDULE_MAX: u64 = 16;

/// Removes the schedule, then the folder. Running it again, or with nothing installed, is not
/// an error. When the schedule cannot be removed the folder stays, with `crontab.bak` in it.
/// While `crontab.bak` is there, the user's crontab may be damaged and that file may be the only
/// copy of it, so `uninstall` changes nothing and fails again with `crontab_restore_failed`.
pub fn uninstall(paths: &Paths) -> Result<(), Fail> {
    match fs::symlink_metadata(paths.dir.join("crontab.bak")) {
        Ok(_) => return Err(Fail::CrontabRestoreFailed),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(Fail::from_io(&e)),
    }
    match schedule(paths)?.as_deref() {
        Some("cron") => remove_cron(paths)?,
        Some("systemd") => remove_systemd(paths)?,
        // No folder, no schedule file, or one we do not know: clear both kinds.
        _ => {
            remove_cron(paths)?;
            remove_systemd(paths)?;
        }
    }
    remove_dir(&paths.dir)
}

/// The word in `schedule`, read without following a symlink and only from a regular file, at
/// most [`SCHEDULE_MAX`] bytes. `None` when it is missing or does not read as text.
fn schedule(paths: &Paths) -> Result<Option<String>, Fail> {
    let path = paths.dir.join("schedule");
    match fs::symlink_metadata(&path) {
        Ok(meta) if !meta.is_file() => return Err(Fail::UnsafePath),
        Ok(_) => {}
        Err(_) => return Ok(None),
    }
    // O_NONBLOCK: a FIFO put there after the check must not hang the open.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|e| Fail::from_io(&e))?;
    if !file.metadata().map_err(|e| Fail::from_io(&e))?.is_file() {
        return Err(Fail::UnsafePath);
    }
    let mut bytes = Vec::new();
    file.take(SCHEDULE_MAX)
        .read_to_end(&mut bytes)
        .map_err(|e| Fail::from_io(&e))?;
    Ok(String::from_utf8(bytes).ok().map(|s| s.trim().to_owned()))
}

/// What `crontab -l` said.
#[derive(Debug, PartialEq, Eq)]
enum Listing {
    /// The user's crontab.
    Text(String),
    /// The user has no crontab, or there is no `crontab` command.
    None,
}

impl Listing {
    /// Whether this listing holds every line of `want`, in order, with no agent line beyond
    /// those `want` has. Lines are compared without trailing blanks, and blank lines and extra
    /// lines (a header some crons add when listing) are allowed. An empty crontab may list as
    /// none.
    fn holds(&self, want: &str) -> bool {
        let text = match self {
            Self::Text(text) => text.as_str(),
            Self::None => "",
        };
        let lines = || text.lines().map(str::trim_end).filter(|l| !l.is_empty());
        let wanted = || want.lines().map(str::trim_end).filter(|l| !l.is_empty());
        let marked = |l: &&str| l.ends_with(CRON_MARKER);
        if lines().filter(marked).count() > wanted().filter(marked).count() {
            return false;
        }
        let mut have = lines();
        wanted().all(|w| have.any(|l| l == w))
    }
}

fn crontab_list() -> Result<Listing, Fail> {
    let out = match Command::new("crontab")
        .arg("-l")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => out,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Listing::None),
        Err(_) => return Err(Fail::CrontabUnreadable),
    };
    if out.status.success() {
        return String::from_utf8(out.stdout)
            .map(Listing::Text)
            .map_err(|_| Fail::CrontabUnreadable);
    }
    if String::from_utf8_lossy(&out.stderr)
        .to_ascii_lowercase()
        .contains("no crontab")
    {
        Ok(Listing::None)
    } else {
        Err(Fail::CrontabUnreadable)
    }
}

/// Replaces the user's crontab with `text`. True when `crontab` says it worked.
fn crontab_write(text: &[u8]) -> bool {
    let Ok(mut child) = Command::new("crontab")
        .arg("-")
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let fed = child
        .stdin
        .take()
        .is_some_and(|mut s| s.write_all(text).is_ok());
    let exited = child.wait().is_ok_and(|status| status.success());
    fed && exited
}

/// The crontab without the agent's lines, every other byte kept.
fn without_agent(text: &str) -> String {
    text.split_inclusive('\n')
        .filter(|line| !line.trim_end().ends_with(CRON_MARKER))
        .collect()
}

/// The safe crontab edit: list, back up, write, list again to check, and put the original back
/// when the check fails. Once the original is back and checked, the backup goes, so a
/// `crontab.bak` left in the folder always means the crontab may be damaged.
fn remove_cron(paths: &Paths) -> Result<(), Fail> {
    let Listing::Text(original) = crontab_list()? else {
        return Ok(());
    };
    let kept = without_agent(&original);
    if kept == original {
        return Ok(());
    }
    backup(paths, original.as_bytes())?;
    if crontab_write(kept.as_bytes()) && crontab_list().is_ok_and(|l| l.holds(&kept)) {
        return Ok(());
    }
    if crontab_write(original.as_bytes()) && crontab_list().is_ok_and(|l| l.holds(&original)) {
        // If the backup cannot be removed it stays, and the next run fails safe on it.
        let _ = fs::remove_file(paths.dir.join("crontab.bak"));
        Err(Fail::CrontabRestored)
    } else {
        Err(Fail::CrontabRestoreFailed)
    }
}

/// Writes `crontab.bak`, 0600, into the agent's folder, making the folder again if it is gone.
fn backup(paths: &Paths, bytes: &[u8]) -> Result<(), Fail> {
    ring::make_dir(&paths.dir)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(paths.dir.join("crontab.bak"))
        .map_err(|e| Fail::from_io(&e))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| Fail::from_io(&e))
}

/// Runs `systemctl --user` with `args`, ignoring the outcome: the unit files go either way.
fn systemctl(args: &[&str]) {
    let _ = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Stops and disables the timer, then removes the units and the timer's symlink.
fn remove_systemd(paths: &Paths) -> Result<(), Fail> {
    let units = paths.home.join(".config/systemd/user");
    let files: [PathBuf; 3] = [
        units.join(format!("timers.target.wants/{UNIT}.timer")),
        units.join(format!("{UNIT}.timer")),
        units.join(format!("{UNIT}.service")),
    ];
    if !files.iter().any(|f| fs::symlink_metadata(f).is_ok()) {
        return Ok(());
    }
    systemctl(&["disable", "--now", &format!("{UNIT}.timer")]);
    for file in &files {
        match fs::remove_file(file) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(Fail::from_io(&e)),
        }
    }
    systemctl(&["daemon-reload"]);
    Ok(())
}

/// Removes the agent's folder, refusing anything that is not a real folder.
fn remove_dir(dir: &Path) -> Result<(), Fail> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Fail::from_io(&e)),
        Ok(meta) if !meta.is_dir() => Err(Fail::UnsafePath),
        Ok(_) => fs::remove_dir_all(dir).map_err(|e| Fail::from_io(&e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_marked_lines_go() {
        let text = "MAILTO=me\n* * * * * backup.sh\n\
                    * * * * * ~/.local/share/serveralyzer-agent/run sample # serveralyzer-agent\n\
                    0 3 * * * other # serveralyzer-agent-like\n\
                    @reboot x # serveralyzer-agent  \n";
        assert_eq!(
            without_agent(text),
            "MAILTO=me\n* * * * * backup.sh\n0 3 * * * other # serveralyzer-agent-like\n"
        );
        assert_eq!(without_agent("a\nb"), "a\nb");
        assert_eq!(without_agent("x # serveralyzer-agent"), "");
    }

    #[test]
    fn a_listing_holds_the_wanted_lines_in_order() {
        let want = "MAILTO=me\n\n0 3 * * * backup.sh\n";
        assert!(Listing::Text(want.into()).holds(want));
        assert!(Listing::Text("MAILTO=me\n0 3 * * * backup.sh".into()).holds(want));
        let header = "# DO NOT EDIT THIS FILE - edit the master and reinstall.\n";
        assert!(Listing::Text(format!("{header}{want}")).holds(want));
        assert!(!Listing::Text("0 3 * * * backup.sh\nMAILTO=me\n".into()).holds(want));
        assert!(!Listing::Text("MAILTO=me\n".into()).holds(want));
        let left = format!("{want}* * * * * run sample {CRON_MARKER}\n");
        assert!(
            !Listing::Text(left.clone()).holds(want),
            "an agent line remains"
        );
        assert!(
            Listing::Text(left.clone()).holds(&left),
            "unless they were wanted"
        );
    }

    #[test]
    fn an_empty_crontab_may_list_as_none() {
        assert!(Listing::None.holds(""));
        assert!(Listing::None.holds("\n"));
        assert!(!Listing::None.holds("a\n"));
    }
}
