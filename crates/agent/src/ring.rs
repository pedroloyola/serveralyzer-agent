//! `init` and `sample`: the two commands that touch the samples file.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use sabuf::{FILE_SIZE, Header, RECORD_VERSION, Record};

use crate::{Fail, Paths, is_no_space, metrics, sys, wall_ms};

/// `sample` gives up, writing nothing, when it has taken longer than this.
pub const DEADLINE: Duration = Duration::from_secs(5);
/// The kernel ends `sample` after this many seconds if it is somehow still running.
pub const ALARM_SECS: u32 = 6;
/// The gap between the two readings of `/proc/stat`.
const CPU_GAP: Duration = Duration::from_millis(500);

/// Opens the samples file read-write without following a symlink, creating it 0600 if `create`.
fn open(path: &Path, create: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

/// Takes the file's lock without waiting. `Ok(false)` when someone else holds it.
fn try_lock(file: &File) -> Result<bool, Fail> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(Fail::from_io(&e)),
    }
}

/// Reads the whole file, up to one byte past a valid file's size, so a longer file shows.
fn read_capped(file: &File) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; FILE_SIZE + 1];
    let mut len = 0;
    while let Some(rest) = buf.get_mut(len..)
        && !rest.is_empty()
    {
        match file.read_at(rest, u64::try_from(len).unwrap_or(u64::MAX)) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buf.truncate(len);
    Ok(buf)
}

/// Creates the agent's folder 0700 if it is missing, and refuses one that is not a real folder.
/// The mode is set through a descriptor opened without following a symlink, so a folder swapped
/// for a link after the check is never followed. Returns that descriptor.
pub fn make_dir(dir: &Path) -> Result<File, Fail> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).map_err(|e| Fail::from_io(&e))?;
    }
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(Fail::from_io(&e)),
    }
    let folder = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ENOTDIR) => Fail::UnsafePath,
            _ => Fail::from_io(&e),
        })?;
    let meta = folder.metadata().map_err(|e| Fail::from_io(&e))?;
    if !meta.is_dir() {
        return Err(Fail::UnsafePath);
    }
    folder
        .set_permissions(Permissions::from_mode(0o700))
        .map_err(|e| Fail::from_io(&e))?;
    Ok(folder)
}

/// Opens the agent's folder for `sample`, only to name it to the sandbox: `no_file` when it is
/// missing, `unsafe_path` when it is a symlink or not a folder.
pub fn open_dir(dir: &Path) -> Result<File, Fail> {
    let folder = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ENOENT) => Fail::NoFile,
            Some(libc::ENOTDIR | libc::ELOOP) => Fail::UnsafePath,
            _ => Fail::from_io(&e),
        })?;
    let meta = folder.metadata().map_err(|e| Fail::from_io(&e))?;
    if !meta.is_dir() {
        return Err(Fail::UnsafePath);
    }
    Ok(folder)
}

/// Creates the samples file, or keeps it when it is already a valid format version 1 file.
/// Anything else there (another format version, a damaged header, a wrong length) is replaced
/// by an empty file. Out of disk, it removes what it wrote and fails with `no_space`. The folder
/// must exist: [`make_dir`] comes first.
pub fn init(paths: &Paths, now_ms: u64) -> Result<(), Fail> {
    let path = paths.samples();
    let file = open(&path, true).map_err(|e| Fail::from_io(&e))?;
    if !try_lock(&file)? {
        return Err(Fail::Busy);
    }
    let meta = file.metadata().map_err(|e| Fail::from_io(&e))?;
    if !meta.is_file() {
        return Err(Fail::UnsafePath);
    }
    file.set_permissions(Permissions::from_mode(0o600))
        .map_err(|e| Fail::from_io(&e))?;
    let current = read_capped(&file).map_err(|e| Fail::from_io(&e))?;
    if current.len() == FILE_SIZE && Header::decode(&current).is_ok() {
        return Ok(());
    }
    let written = file
        .set_len(0)
        .and_then(|()| file.write_all_at(&sabuf::new_file(now_ms), 0))
        .and_then(|()| file.sync_all());
    match written {
        Ok(()) => Ok(()),
        Err(e) => {
            if is_no_space(&e) {
                // The old content was unreadable anyway; leave no partial file behind.
                let _ = fs::remove_file(&path);
            }
            Err(Fail::from_io(&e))
        }
    }
}

/// One reading of the metrics. `None` is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Reading {
    /// CPU, hundredths of a percent.
    pub cpu: Option<u16>,
    /// Memory, hundredths of a percent.
    pub memory: Option<u16>,
    /// Disk of `/`, hundredths of a percent.
    pub disk: Option<u16>,
    /// Load over one minute, times 100.
    pub load1: Option<u32>,
}

/// When a reading was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    /// Wall clock, Unix ms.
    pub wall_ms: u64,
    /// Seconds since boot.
    pub boot_s: u32,
}

/// Reads the metrics from this machine. Takes about [`CPU_GAP`].
fn read_metrics() -> Reading {
    let stat = || fs::read_to_string("/proc/stat").ok();
    let first = stat();
    thread::sleep(CPU_GAP);
    let second = stat();
    let cpu = match (first, second) {
        (Some(a), Some(b)) => metrics::parse_stat(&a)
            .zip(metrics::parse_stat(&b))
            .and_then(|(a, b)| metrics::cpu_percent(a, b)),
        _ => None,
    };
    Reading {
        cpu,
        memory: fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|t| metrics::memory_percent(&t)),
        disk: sys::statvfs_root().and_then(|(b, f, a)| metrics::disk_percent(b, f, a)),
        load1: fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|t| metrics::load1(&t)),
    }
}

/// Appends one sample. Exits quietly, writing nothing, when another run holds the lock or the
/// disk is full; a missed minute is not an error. The caller sets the alarm first.
pub fn sample(paths: &Paths) -> Result<(), Fail> {
    let started = Instant::now();
    let file = match open(&paths.samples(), false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Fail::NoFile),
        Err(e) => return Err(Fail::from_io(&e)),
    };
    let take = || {
        let reading = read_metrics();
        let boot_s = sys::boot_seconds().ok_or(Fail::Io)?;
        Ok((
            reading,
            Stamp {
                wall_ms: wall_ms(),
                boot_s,
            },
        ))
    };
    write_sample(&file, take, started + DEADLINE)
}

/// The part of `sample` after opening the file, with the metrics and clocks passed in so tests
/// can drive them.
pub fn write_sample(
    file: &File,
    take: impl FnOnce() -> Result<(Reading, Stamp), Fail>,
    deadline: Instant,
) -> Result<(), Fail> {
    if !try_lock(file)? {
        return Ok(());
    }
    let meta = file.metadata().map_err(|e| Fail::from_io(&e))?;
    if !meta.is_file() {
        return Err(Fail::UnsafePath);
    }
    let bytes = read_capped(file).map_err(|e| Fail::from_io(&e))?;
    let newest = sabuf::newest_seq(&bytes).map_err(|_| Fail::Unreadable)?;
    let seq = sabuf::next_seq(newest).ok_or(Fail::SeqExhausted)?;
    let offset = sabuf::offset_of(seq).ok_or(Fail::SeqExhausted)?;
    let (reading, stamp) = take()?;
    if Instant::now() > deadline {
        return Err(Fail::Deadline);
    }
    let record = Record {
        version: RECORD_VERSION,
        seq,
        wall_ms: stamp.wall_ms,
        boot_s: stamp.boot_s,
        cpu: reading.cpu,
        memory: reading.memory,
        disk: reading.disk,
        load1: reading.load1,
    };
    match file.write_all_at(&record.encode(), offset) {
        Ok(()) => Ok(()),
        Err(e) if is_no_space(&e) => Ok(()),
        Err(e) => Err(Fail::from_io(&e)),
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A fresh folder under the system temp folder, removed on drop. While it lives the sandbox
    /// tests do not fork, so no child keeps a lock of this test's files.
    struct TempDir(
        PathBuf,
        #[allow(dead_code)] std::sync::RwLockReadGuard<'static, ()>,
    );

    impl TempDir {
        fn new(name: &str) -> Self {
            let guard = sys::no_fork();
            let dir = std::env::temp_dir().join(format!("sa-ring-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir, guard)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    fn records(paths: &Paths) -> Vec<Record> {
        sabuf::parse(&fs::read(paths.samples()).unwrap())
            .unwrap()
            .records
    }

    fn reading() -> Reading {
        Reading {
            cpu: Some(1234),
            memory: None,
            disk: Some(10_000),
            load1: Some(0),
        }
    }

    /// `init` as the binary runs it, without the sandbox: the folder first.
    fn init(paths: &Paths, now_ms: u64) -> Result<(), Fail> {
        make_dir(&paths.dir)?;
        super::init(paths, now_ms)
    }

    fn sample_at(paths: &Paths, wall_ms: u64, boot_s: u32) -> Result<(), Fail> {
        let file = open(&paths.samples(), false).unwrap();
        write_sample(
            &file,
            || Ok((reading(), Stamp { wall_ms, boot_s })),
            later(),
        )
    }

    #[test]
    fn init_creates_and_keeps_the_file() {
        let tmp = TempDir::new("init");
        let paths = Paths::new(tmp.0.clone());
        init(&paths, 1000).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&paths.dir), 0o700);
        assert_eq!(mode(&paths.samples()), 0o600);
        sample_at(&paths, 5000, 10).unwrap();
        init(&paths, 2000).unwrap();
        let ring = sabuf::parse(&fs::read(paths.samples()).unwrap()).unwrap();
        assert_eq!(ring.header.created_at_ms, 1000);
        assert_eq!(ring.records.len(), 1);
    }

    #[test]
    fn init_replaces_another_format_version_and_a_wrong_length() {
        let tmp = TempDir::new("replace");
        let paths = Paths::new(tmp.0.clone());
        init(&paths, 1000).unwrap();
        let mut bytes = fs::read(paths.samples()).unwrap();
        let mut head: [u8; sabuf::HEADER_SIZE] = bytes[..sabuf::HEADER_SIZE].try_into().unwrap();
        head[8] = 2;
        sabuf::seal_header(&mut head);
        bytes[..sabuf::HEADER_SIZE].copy_from_slice(&head);
        fs::write(paths.samples(), &bytes).unwrap();
        init(&paths, 2000).unwrap();
        let ring = sabuf::parse(&fs::read(paths.samples()).unwrap()).unwrap();
        assert_eq!(ring.header.created_at_ms, 2000);

        let mut long = sabuf::new_file(3000);
        long.push(0);
        fs::write(paths.samples(), &long).unwrap();
        init(&paths, 4000).unwrap();
        let ring = sabuf::parse(&fs::read(paths.samples()).unwrap()).unwrap();
        assert_eq!(ring.header.created_at_ms, 4000);
    }

    #[test]
    fn init_refuses_a_symlinked_file() {
        let tmp = TempDir::new("symlink");
        let paths = Paths::new(tmp.0.clone());
        fs::create_dir_all(&paths.dir).unwrap();
        let target = tmp.0.join("elsewhere");
        fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, paths.samples()).unwrap();
        assert_eq!(init(&paths, 1), Err(Fail::UnsafePath));
        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }

    #[test]
    fn make_dir_tightens_a_folder_and_never_follows_a_link() {
        let tmp = TempDir::new("makedir");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tmp.0.join("share/agent");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        make_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        open_dir(&dir).unwrap();

        let target = tmp.0.join("elsewhere");
        fs::create_dir_all(&target).unwrap();
        fs::set_permissions(&target, Permissions::from_mode(0o755)).unwrap();
        let link = tmp.0.join("share/link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(make_dir(&link).err(), Some(Fail::UnsafePath));
        assert_eq!(open_dir(&link).err(), Some(Fail::UnsafePath));
        assert_eq!(mode(&target), 0o755, "the link's target keeps its mode");

        let file = tmp.0.join("share/file");
        fs::write(&file, b"").unwrap();
        assert_eq!(make_dir(&file).err(), Some(Fail::UnsafePath));
        assert_eq!(open_dir(&file).err(), Some(Fail::UnsafePath));
        assert_eq!(
            open_dir(&tmp.0.join("share/none")).err(),
            Some(Fail::NoFile)
        );
    }

    #[test]
    fn samples_are_ordered_by_seq_whatever_the_clocks_do() {
        let tmp = TempDir::new("clocks");
        let paths = Paths::new(tmp.0.clone());
        init(&paths, 0).unwrap();
        sample_at(&paths, 10_000_000, 500).unwrap();
        // The wall clock steps back an hour.
        sample_at(&paths, 6_400_000, 560).unwrap();
        // A reboot: seconds since boot drop.
        sample_at(&paths, 6_460_000, 3).unwrap();
        let got: Vec<(u32, u64, u32)> = records(&paths)
            .iter()
            .map(|r| (r.seq, r.wall_ms, r.boot_s))
            .collect();
        assert_eq!(
            got,
            [(1, 10_000_000, 500), (2, 6_400_000, 560), (3, 6_460_000, 3)]
        );
        let first = records(&paths)[0];
        assert_eq!(
            (first.cpu, first.memory, first.disk, first.load1),
            (Some(1234), None, Some(10_000), Some(0))
        );
    }

    #[test]
    fn a_held_lock_writes_nothing() {
        let tmp = TempDir::new("lock");
        let paths = Paths::new(tmp.0.clone());
        init(&paths, 0).unwrap();
        let holder = open(&paths.samples(), false).unwrap();
        holder.try_lock().unwrap();
        let mut called = false;
        let file = open(&paths.samples(), false).unwrap();
        let take = || {
            called = true;
            Ok((
                reading(),
                Stamp {
                    wall_ms: 1,
                    boot_s: 1,
                },
            ))
        };
        assert_eq!(write_sample(&file, take, later()), Ok(()));
        assert!(
            !called,
            "metrics are not read while another run holds the lock"
        );
        assert_eq!(init(&paths, 0), Err(Fail::Busy));
        drop(holder);
        assert!(records(&paths).is_empty());
    }

    #[test]
    fn a_missed_deadline_writes_nothing() {
        let tmp = TempDir::new("deadline");
        let paths = Paths::new(tmp.0.clone());
        init(&paths, 0).unwrap();
        let file = open(&paths.samples(), false).unwrap();
        let past = Instant::now();
        let take = || {
            thread::sleep(Duration::from_millis(5));
            Ok((
                reading(),
                Stamp {
                    wall_ms: 1,
                    boot_s: 1,
                },
            ))
        };
        assert_eq!(write_sample(&file, take, past), Err(Fail::Deadline));
        assert!(records(&paths).is_empty());
    }

    #[test]
    fn the_last_seq_is_never_followed() {
        let tmp = TempDir::new("exhausted");
        let paths = Paths::new(tmp.0.clone());
        init(&paths, 0).unwrap();
        let last = Record {
            version: RECORD_VERSION,
            seq: u32::MAX,
            wall_ms: 1,
            boot_s: 1,
            cpu: None,
            memory: None,
            disk: None,
            load1: None,
        };
        let file = open(&paths.samples(), false).unwrap();
        file.write_all_at(&last.encode(), sabuf::offset_of(u32::MAX).unwrap())
            .unwrap();
        assert_eq!(sample_at(&paths, 2, 2), Err(Fail::SeqExhausted));
        assert_eq!(records(&paths), [last]);
    }

    #[test]
    fn an_unreadable_file_is_refused() {
        let tmp = TempDir::new("unreadable");
        let paths = Paths::new(tmp.0.clone());
        fs::create_dir_all(&paths.dir).unwrap();
        fs::write(paths.samples(), vec![0xAB; FILE_SIZE]).unwrap();
        assert_eq!(sample_at(&paths, 1, 1), Err(Fail::Unreadable));
        fs::write(paths.samples(), &sabuf::new_file(0)[..FILE_SIZE - 1]).unwrap();
        assert_eq!(sample_at(&paths, 1, 1), Err(Fail::Unreadable));
    }

    #[test]
    fn the_ring_wraps_into_the_oldest_slot() {
        let tmp = TempDir::new("wrap");
        let paths = Paths::new(tmp.0.clone());
        init(&paths, 0).unwrap();
        let newest = Record {
            version: RECORD_VERSION,
            seq: sabuf::CAPACITY,
            wall_ms: 1,
            boot_s: 1,
            cpu: None,
            memory: None,
            disk: None,
            load1: None,
        };
        let file = open(&paths.samples(), false).unwrap();
        file.write_all_at(&newest.encode(), sabuf::offset_of(sabuf::CAPACITY).unwrap())
            .unwrap();
        sample_at(&paths, 2, 2).unwrap();
        let seqs: Vec<u32> = records(&paths).iter().map(|r| r.seq).collect();
        assert_eq!(seqs, [sabuf::CAPACITY, sabuf::CAPACITY + 1]);
        assert_eq!(sabuf::slot_of(sabuf::CAPACITY + 1), Some(0));
    }
}
