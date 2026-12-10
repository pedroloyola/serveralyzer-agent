//! `uninstall`: removes the schedule entry, then the agent's folder. It runs `crontab` or
//! `systemctl`, so it stays outside the sandbox that `init` and `sample` run in.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{Fail, Paths, ring};

/// Every crontab line the agent adds ends with this.
pub const CRON_MARKER: &str = "# serveralyzer-agent";
const UNIT: &str = "serveralyzer-agent";

/// Removes the schedule, then the folder. Running it again, or with nothing installed, is not
/// an error. When the schedule cannot be removed the folder stays, with `crontab.bak` in it.
pub fn uninstall(paths: &Paths) -> Result<(), Fail> {
    match fs::read_to_string(paths.dir.join("schedule")) {
        Ok(kind) if kind.trim() == "cron" => remove_cron(paths)?,
        Ok(kind) if kind.trim() == "systemd" => remove_systemd(paths)?,
        // No folder, no schedule file, or one we do not know: clear both kinds.
        _ => {
            remove_cron(paths)?;
            remove_systemd(paths)?;
        }
    }
    remove_dir(&paths.dir)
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
    /// Whether this listing holds exactly `want`. An empty crontab may list as none.
    fn is(&self, want: &str) -> bool {
        match self {
            Self::Text(text) => text == want,
            Self::None => want.trim().is_empty(),
        }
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
/// on any difference.
fn remove_cron(paths: &Paths) -> Result<(), Fail> {
    let Listing::Text(original) = crontab_list()? else {
        return Ok(());
    };
    let kept = without_agent(&original);
    if kept == original {
        return Ok(());
    }
    backup(paths, original.as_bytes())?;
    if crontab_write(kept.as_bytes()) && crontab_list().is_ok_and(|l| l.is(&kept)) {
        return Ok(());
    }
    if crontab_write(original.as_bytes()) && crontab_list().is_ok_and(|l| l.is(&original)) {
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
    fn an_empty_crontab_may_list_as_none() {
        assert!(Listing::None.is(""));
        assert!(Listing::None.is("\n"));
        assert!(!Listing::None.is("a\n"));
        assert!(Listing::Text("a\n".into()).is("a\n"));
        assert!(!Listing::Text("a\n".into()).is("a"));
    }
}
