//! The binary as the app runs it: a fresh `$HOME`, real `/proc`, and fake `crontab` and
//! `systemctl` commands first on `$PATH`.

#![allow(missing_docs, clippy::indexing_slicing)]

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_serveralyzer-agent");

/// A fresh home with a `bin/` for the fake commands. Removed on drop.
struct Home {
    root: PathBuf,
}

impl Home {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("sa-cli-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("bin")).unwrap();
        Self { root }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn dir(&self) -> PathBuf {
        self.home().join(".local/share/serveralyzer-agent")
    }

    fn samples(&self) -> PathBuf {
        self.dir().join("samples.sabuf")
    }

    fn crontab_file(&self) -> PathBuf {
        self.root.join("crontab")
    }

    /// A fake command in `bin/`.
    fn fake(&self, name: &str, script: &str) {
        let path = self.root.join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A `crontab` keeping its table in one file. With `drop_writes` it accepts writes and
    /// throws them away, as a broken cron would.
    fn fake_crontab(&self, drop_writes: bool) {
        let store = self.crontab_file();
        let store = store.display();
        let write = if drop_writes {
            "cat >/dev/null".to_string()
        } else {
            format!("cat >'{store}'")
        };
        self.fake(
            "crontab",
            &format!(
                "case \"$1\" in\n\
                 -l) if [ -f '{store}' ]; then cat '{store}'; else echo 'no crontab for test' >&2; exit 1; fi ;;\n\
                 -) {write} ;;\n\
                 *) exit 2 ;;\n\
                 esac\n"
            ),
        );
    }

    fn run(&self, args: &[&str]) -> Output {
        let path = format!("{}:/usr/bin:/bin", self.root.join("bin").display());
        Command::new(BIN)
            .args(args)
            .env_clear()
            .env("HOME", self.home())
            .env("PATH", path)
            .output()
            .unwrap()
    }

    fn ring(&self) -> sabuf::Ring {
        sabuf::parse(&fs::read(self.samples()).unwrap()).unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn ok(out: &Output) {
    assert!(
        out.status.success(),
        "status {:?}, stderr {:?}",
        out.status,
        out.stderr
    );
    assert!(
        out.stdout.is_empty() && out.stderr.is_empty(),
        "prints nothing on success"
    );
}

fn fails(out: &Output, code: &str, exit: i32) {
    assert_eq!(out.status.code(), Some(exit));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("serveralyzer-agent: {code}\n")
    );
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn init_then_sample_records_this_machine() {
    let h = Home::new("sample");
    ok(&h.run(&["init"]));
    assert_eq!(mode(&h.dir()), 0o700);
    assert_eq!(mode(&h.samples()), 0o600);
    assert_eq!(
        fs::metadata(h.samples()).unwrap().len(),
        sabuf::FILE_SIZE as u64
    );
    assert!(h.ring().records.is_empty());

    ok(&h.run(&["sample"]));
    let ring = h.ring();
    assert_eq!(ring.records.len(), 1);
    let r = ring.records[0];
    assert_eq!(r.seq, 1);
    // CPU can be unknown if no tick passed in 500 ms; the others always read on Linux.
    assert!(
        r.memory.is_some() && r.disk.is_some() && r.load1.is_some(),
        "{r:?}"
    );
    assert!(r.wall_ms > 1_600_000_000_000);

    ok(&h.run(&["init"]));
    ok(&h.run(&["sample"]));
    let seqs: Vec<u32> = h.ring().records.iter().map(|r| r.seq).collect();
    assert_eq!(seqs, [1, 2], "init keeps a valid file");
}

#[test]
fn sample_skips_while_the_lock_is_held() {
    let h = Home::new("lock");
    ok(&h.run(&["init"]));
    let holder = File::options()
        .read(true)
        .write(true)
        .open(h.samples())
        .unwrap();
    holder.try_lock().unwrap();
    ok(&h.run(&["sample"]));
    fails(&h.run(&["init"]), "busy", 8);
    drop(holder);
    assert!(h.ring().records.is_empty());
}

#[test]
fn failures_print_one_fixed_line() {
    let h = Home::new("fail");
    fails(&h.run(&[]), "usage", 2);
    fails(&h.run(&["sample", "x"]), "usage", 2);
    fails(&h.run(&["status"]), "usage", 2);
    fails(&h.run(&["sample"]), "no_file", 4);

    fs::create_dir_all(h.dir()).unwrap();
    fs::write(h.samples(), b"not a samples file").unwrap();
    fails(&h.run(&["sample"]), "unreadable", 5);

    let out = Command::new(BIN)
        .arg("sample")
        .env_clear()
        .env("HOME", "relative/home")
        .output()
        .unwrap();
    fails(&out, "home", 3);
}

#[test]
fn uninstall_removes_only_the_agents_cron_lines() {
    let h = Home::new("cron");
    h.fake_crontab(false);
    ok(&h.run(&["init"]));
    fs::write(h.dir().join("schedule"), "cron\n").unwrap();
    let mine = "* * * * * ~/.local/share/serveralyzer-agent/run sample # serveralyzer-agent\n";
    fs::write(
        h.crontab_file(),
        format!("MAILTO=me\n{mine}0 3 * * * backup.sh\n"),
    )
    .unwrap();

    ok(&h.run(&["uninstall"]));
    assert_eq!(
        fs::read_to_string(h.crontab_file()).unwrap(),
        "MAILTO=me\n0 3 * * * backup.sh\n"
    );
    assert!(!h.dir().exists());
    assert!(
        h.home().join(".local/share").exists(),
        "only the agent's folder goes"
    );

    ok(&h.run(&["uninstall"]));
}

#[test]
fn uninstall_with_no_crontab_still_removes_the_folder() {
    let h = Home::new("nocron");
    h.fake_crontab(false);
    ok(&h.run(&["init"]));
    fs::write(h.dir().join("schedule"), "cron\n").unwrap();
    ok(&h.run(&["uninstall"]));
    assert!(!h.dir().exists());
    assert!(!h.crontab_file().exists(), "no crontab is created");
}

#[test]
fn uninstall_keeps_the_folder_when_the_crontab_will_not_change() {
    let h = Home::new("badcron");
    h.fake_crontab(true);
    ok(&h.run(&["init"]));
    fs::write(h.dir().join("schedule"), "cron\n").unwrap();
    let table = "MAILTO=me\n* * * * * run sample # serveralyzer-agent\n";
    fs::write(h.crontab_file(), table).unwrap();

    fails(&h.run(&["uninstall"]), "crontab_restored", 12);
    assert_eq!(fs::read_to_string(h.crontab_file()).unwrap(), table);
    assert_eq!(
        fs::read_to_string(h.dir().join("crontab.bak")).unwrap(),
        table
    );
    assert_eq!(mode(&h.dir().join("crontab.bak")), 0o600);
    assert!(h.samples().exists());
}

#[test]
fn uninstall_refuses_an_unreadable_crontab() {
    let h = Home::new("cronerr");
    h.fake("crontab", "echo 'crontab: permission denied' >&2\nexit 1\n");
    ok(&h.run(&["init"]));
    fs::write(h.dir().join("schedule"), "cron\n").unwrap();
    fails(&h.run(&["uninstall"]), "crontab_unreadable", 11);
    assert!(h.samples().exists());
}

#[test]
fn uninstall_removes_the_systemd_units() {
    let h = Home::new("systemd");
    let log = h.root.join("systemctl.log");
    h.fake("systemctl", &format!("echo \"$*\" >>'{}'\n", log.display()));
    ok(&h.run(&["init"]));
    fs::write(h.dir().join("schedule"), "systemd\n").unwrap();
    let units = h.home().join(".config/systemd/user");
    fs::create_dir_all(units.join("timers.target.wants")).unwrap();
    fs::write(units.join("serveralyzer-agent.service"), "").unwrap();
    fs::write(units.join("serveralyzer-agent.timer"), "").unwrap();
    fs::write(units.join("other.timer"), "").unwrap();
    std::os::unix::fs::symlink(
        units.join("serveralyzer-agent.timer"),
        units.join("timers.target.wants/serveralyzer-agent.timer"),
    )
    .unwrap();

    ok(&h.run(&["uninstall"]));
    assert!(!h.dir().exists());
    assert!(!units.join("serveralyzer-agent.service").exists());
    assert!(!units.join("serveralyzer-agent.timer").exists());
    assert!(
        fs::symlink_metadata(units.join("timers.target.wants/serveralyzer-agent.timer")).is_err()
    );
    assert!(units.join("other.timer").exists());
    assert_eq!(
        fs::read_to_string(log).unwrap(),
        "--user disable --now serveralyzer-agent.timer\n--user daemon-reload\n"
    );
}

#[test]
fn uninstall_refuses_a_symlinked_folder() {
    let h = Home::new("symdir");
    h.fake_crontab(false);
    let elsewhere = h.root.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(elsewhere.join("keep"), "").unwrap();
    fs::create_dir_all(h.home().join(".local/share")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, h.dir()).unwrap();
    fails(&h.run(&["uninstall"]), "unsafe_path", 14);
    assert!(elsewhere.join("keep").exists());
}
