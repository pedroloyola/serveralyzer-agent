//! The `samples.sabuf` ring file of serveralyzer-agent, format version 1.
//!
//! `docs/file-format.md` is the contract; this crate is its reference implementation.
//! Everything here is pure: no I/O, no allocation from a length read in the file, no panics
//! on any input. A file is a 64-byte header followed by [`CAPACITY`] records of 32 bytes,
//! all little-endian. Record `seq` lives in slot `(seq - 1) % CAPACITY`.

mod crc;

use core::fmt;

pub use crc::crc32c;

/// Magic at offset 0 of the header.
pub const MAGIC: [u8; 8] = *b"SAAGENT\0";
/// The only format version this crate reads and writes.
pub const FORMAT_VERSION: u16 = 1;
/// The record version this crate writes. Readers accept any version from 1 up.
pub const RECORD_VERSION: u8 = 1;
/// Size of the header in bytes.
pub const HEADER_SIZE: usize = 64;
/// Size of one record in bytes.
pub const RECORD_SIZE: usize = RECORD_SIZE_U16 as usize;
const RECORD_SIZE_U16: u16 = 32;
/// Number of record slots: 7 days of one-minute samples.
pub const CAPACITY: u32 = 10_080;
/// Sample interval in seconds.
pub const INTERVAL_SECS: u16 = 60;
/// Exact size of a version 1 file: 322,624 bytes.
pub const FILE_SIZE: usize = HEADER_SIZE + CAPACITY as usize * RECORD_SIZE;
/// Upper bound of the percent fields, in hundredths of a percent.
pub const PERCENT_MAX: u16 = 10_000;

/// Flag bit: the CPU field holds a value.
pub const FLAG_CPU: u8 = 1 << 0;
/// Flag bit: the memory field holds a value.
pub const FLAG_MEMORY: u8 = 1 << 1;
/// Flag bit: the disk field holds a value.
pub const FLAG_DISK: u8 = 1 << 2;
/// Flag bit: the load1 field holds a value.
pub const FLAG_LOAD1: u8 = 1 << 3;
const FLAGS_V1: u8 = FLAG_CPU | FLAG_MEMORY | FLAG_DISK | FLAG_LOAD1;

const HEADER_CRC_AT: usize = 60;
const RECORD_CRC_AT: usize = 28;

/// Reads `N` bytes at `at`. Callers pass constant offsets inside a fixed-size buffer, so the
/// fallback is never taken; it only keeps the code free of panicking slices.
fn take<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    at.checked_add(N)
        .and_then(|end| bytes.get(at..end))
        .and_then(|s| s.try_into().ok())
        .unwrap_or([0; N])
}

fn put(buf: &mut [u8], at: usize, value: &[u8]) {
    if let Some(dst) = at
        .checked_add(value.len())
        .and_then(|end| buf.get_mut(at..end))
    {
        dst.copy_from_slice(value);
    }
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(take(bytes, at))
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(take(bytes, at))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(take(bytes, at))
}

/// The header, written once by `init` and never again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// When the file was created, Unix milliseconds.
    pub created_at_ms: u64,
}

/// Why a file cannot be read at all. The app shows every one of these as unreadable data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileError {
    /// Shorter than the header.
    TooShort,
    /// The magic is not `SAAGENT\0`.
    BadMagic,
    /// The header's CRC-32C does not match bytes 0-59.
    BadHeaderCrc,
    /// A format version other than 1.
    UnsupportedFormatVersion(u16),
    /// A record size other than 32.
    BadRecordSize(u16),
    /// A capacity other than 10,080.
    BadCapacity(u32),
    /// A sample interval other than 60 seconds.
    BadInterval(u16),
    /// A reserved header byte is not zero.
    ReservedNotZero,
    /// The header is valid but the file is not exactly [`FILE_SIZE`] bytes.
    BadLength(usize),
}

impl FileError {
    /// Stable code used by the golden vectors' manifest.
    pub fn code(&self) -> &'static str {
        match self {
            Self::TooShort => "too_short",
            Self::BadMagic => "bad_magic",
            Self::BadHeaderCrc => "bad_header_crc",
            Self::UnsupportedFormatVersion(_) => "unsupported_format_version",
            Self::BadRecordSize(_) => "bad_record_size",
            Self::BadCapacity(_) => "bad_capacity",
            Self::BadInterval(_) => "bad_interval",
            Self::ReservedNotZero => "reserved_not_zero",
            Self::BadLength(_) => "bad_length",
        }
    }
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFormatVersion(v) => write!(f, "unsupported format version {v}"),
            Self::BadRecordSize(v) => write!(f, "bad record size {v}"),
            Self::BadCapacity(v) => write!(f, "bad capacity {v}"),
            Self::BadInterval(v) => write!(f, "bad interval {v}"),
            Self::BadLength(v) => write!(f, "bad length {v}, expected {FILE_SIZE}"),
            other => f.write_str(other.code()),
        }
    }
}

impl std::error::Error for FileError {}

impl Header {
    /// The 64 header bytes, CRC included.
    pub fn encode(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0u8; HEADER_SIZE];
        put(&mut buf, 0, &MAGIC);
        put(&mut buf, 8, &FORMAT_VERSION.to_le_bytes());
        put(&mut buf, 10, &RECORD_SIZE_U16.to_le_bytes());
        put(&mut buf, 12, &CAPACITY.to_le_bytes());
        put(&mut buf, 16, &INTERVAL_SECS.to_le_bytes());
        put(&mut buf, 20, &self.created_at_ms.to_le_bytes());
        seal_header(&mut buf);
        buf
    }

    /// Reads the header at the start of `file`. Checks, in this order: length of at least 64
    /// bytes, magic, CRC, format version, record size, capacity, interval, reserved bytes.
    /// It does not check the file's total length; [`parse`] does.
    pub fn decode(file: &[u8]) -> Result<Self, FileError> {
        let head: [u8; HEADER_SIZE] = file
            .get(..HEADER_SIZE)
            .and_then(|s| s.try_into().ok())
            .ok_or(FileError::TooShort)?;
        if take::<8>(&head, 0) != MAGIC {
            return Err(FileError::BadMagic);
        }
        if u32_at(&head, HEADER_CRC_AT) != crc32c(&take::<HEADER_CRC_AT>(&head, 0)) {
            return Err(FileError::BadHeaderCrc);
        }
        match u16_at(&head, 8) {
            FORMAT_VERSION => {}
            v => return Err(FileError::UnsupportedFormatVersion(v)),
        }
        match u16_at(&head, 10) {
            v if usize::from(v) == RECORD_SIZE => {}
            v => return Err(FileError::BadRecordSize(v)),
        }
        match u32_at(&head, 12) {
            CAPACITY => {}
            v => return Err(FileError::BadCapacity(v)),
        }
        match u16_at(&head, 16) {
            INTERVAL_SECS => {}
            v => return Err(FileError::BadInterval(v)),
        }
        if u16_at(&head, 18) != 0 || take::<32>(&head, 28) != [0; 32] {
            return Err(FileError::ReservedNotZero);
        }
        Ok(Self {
            created_at_ms: u64_at(&head, 20),
        })
    }
}

/// Writes the CRC of bytes 0-59 at offset 60. Public for test tools that build bad headers.
pub fn seal_header(buf: &mut [u8; HEADER_SIZE]) {
    let crc = crc32c(&take::<HEADER_CRC_AT>(buf, 0));
    put(buf, HEADER_CRC_AT, &crc.to_le_bytes());
}

/// Writes the CRC of bytes 0-27 at offset 28. Public for test tools that build bad records.
pub fn seal_record(buf: &mut [u8; RECORD_SIZE]) {
    let crc = crc32c(&take::<RECORD_CRC_AT>(buf, 0));
    put(buf, RECORD_CRC_AT, &crc.to_le_bytes());
}

/// One sample. A metric the agent could not read is `None`: unknown, never zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    /// Record version, 1 or more. Version 0 marks a slot never written and is never a record.
    pub version: u8,
    /// Sequence number: starts at 1, never reused.
    pub seq: u32,
    /// Wall clock at the sample, Unix milliseconds. May jump.
    pub wall_ms: u64,
    /// Seconds since boot: does not jump with the wall clock, drops at a reboot.
    pub boot_s: u32,
    /// CPU, hundredths of a percent, 0-10000.
    pub cpu: Option<u16>,
    /// Memory, hundredths of a percent, 0-10000.
    pub memory: Option<u16>,
    /// Disk of `/`, hundredths of a percent, 0-10000.
    pub disk: Option<u16>,
    /// Load average over one minute, times 100.
    pub load1: Option<u32>,
}

/// Why a written slot does not hold a valid record. The reader skips such a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordError {
    /// Record version 0 (never written) but some other byte is not zero.
    NotEmpty,
    /// The record's CRC-32C does not match bytes 0-27: a torn or damaged write.
    BadCrc,
    /// A record version 1 with flag bits 4-7 set.
    ReservedFlags,
    /// Sequence number 0.
    ZeroSeq,
    /// The sequence number belongs in another slot.
    WrongSlot,
    /// A percent field above 10000.
    OutOfRange,
    /// A field whose flag is clear is not zero.
    ValueWithoutFlag,
}

impl RecordError {
    /// Stable code used by the golden vectors' manifest.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotEmpty => "not_empty",
            Self::BadCrc => "bad_crc",
            Self::ReservedFlags => "reserved_flags",
            Self::ZeroSeq => "zero_seq",
            Self::WrongSlot => "wrong_slot",
            Self::OutOfRange => "out_of_range",
            Self::ValueWithoutFlag => "value_without_flag",
        }
    }
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for RecordError {}

/// The slot of record `seq`, or `None` for `seq` 0.
pub fn slot_of(seq: u32) -> Option<u32> {
    seq.checked_sub(1).map(|n| n % CAPACITY)
}

/// The byte offset of record `seq` in the file, or `None` for `seq` 0.
pub fn offset_of(seq: u32) -> Option<u64> {
    slot_of(seq).map(|slot| HEADER_SIZE as u64 + u64::from(slot) * RECORD_SIZE as u64)
}

impl Record {
    /// The 32 record bytes, flags and CRC included. A `None` metric is written as flag clear
    /// and field zero.
    pub fn encode(&self) -> [u8; RECORD_SIZE] {
        let mut flags = 0u8;
        let mut buf = [0u8; RECORD_SIZE];
        for (flag, at, value) in [
            (FLAG_CPU, 2, self.cpu),
            (FLAG_MEMORY, 4, self.memory),
            (FLAG_DISK, 6, self.disk),
        ] {
            if let Some(v) = value {
                flags |= flag;
                put(&mut buf, at, &v.to_le_bytes());
            }
        }
        if let Some(v) = self.load1 {
            flags |= FLAG_LOAD1;
            put(&mut buf, 8, &v.to_le_bytes());
        }
        put(&mut buf, 0, &[self.version, flags]);
        put(&mut buf, 12, &self.seq.to_le_bytes());
        put(&mut buf, 16, &self.wall_ms.to_le_bytes());
        put(&mut buf, 24, &self.boot_s.to_le_bytes());
        seal_record(&mut buf);
        buf
    }

    /// Reads the record in `slot`. `Ok(None)` is a slot never written (all 32 bytes zero).
    ///
    /// Checks, in this order: empty slot, CRC, reserved flags (record version 1 only), sequence
    /// number and slot, then each field in the order cpu, memory, disk, load1; the first bad
    /// field gives the error. A record version above 1 is read for the fields of version 1; its
    /// flag bits 4-7 are ignored, so an older reader keeps working.
    pub fn decode(bytes: &[u8; RECORD_SIZE], slot: u32) -> Result<Option<Self>, RecordError> {
        let [version, flags, ..] = *bytes;
        if version == 0 {
            return if *bytes == [0; RECORD_SIZE] {
                Ok(None)
            } else {
                Err(RecordError::NotEmpty)
            };
        }
        if u32_at(bytes, RECORD_CRC_AT) != crc32c(&take::<RECORD_CRC_AT>(bytes, 0)) {
            return Err(RecordError::BadCrc);
        }
        if version == 1 && flags & !FLAGS_V1 != 0 {
            return Err(RecordError::ReservedFlags);
        }
        let seq = u32_at(bytes, 12);
        match slot_of(seq) {
            None => return Err(RecordError::ZeroSeq),
            Some(s) if s != slot => return Err(RecordError::WrongSlot),
            Some(_) => {}
        }
        let percent = |flag: u8, at: usize| -> Result<Option<u16>, RecordError> {
            match (flags & flag != 0, u16_at(bytes, at)) {
                (false, 0) => Ok(None),
                (false, _) => Err(RecordError::ValueWithoutFlag),
                (true, v) if v > PERCENT_MAX => Err(RecordError::OutOfRange),
                (true, v) => Ok(Some(v)),
            }
        };
        let cpu = percent(FLAG_CPU, 2)?;
        let memory = percent(FLAG_MEMORY, 4)?;
        let disk = percent(FLAG_DISK, 6)?;
        let load1 = match (flags & FLAG_LOAD1 != 0, u32_at(bytes, 8)) {
            (false, 0) => None,
            (false, _) => return Err(RecordError::ValueWithoutFlag),
            (true, v) => Some(v),
        };
        Ok(Some(Self {
            version,
            seq,
            wall_ms: u64_at(bytes, 16),
            boot_s: u32_at(bytes, 24),
            cpu,
            memory,
            disk,
            load1,
        }))
    }
}

/// What one slot holds.
pub type Slot = Result<Option<Record>, RecordError>;

/// Reads the header, checks the file's exact length, and returns the header and an iterator
/// over every slot in slot order. Allocates nothing.
pub fn slots(file: &[u8]) -> Result<(Header, impl Iterator<Item = (u32, Slot)> + '_), FileError> {
    let header = Header::decode(file)?;
    if file.len() != FILE_SIZE {
        return Err(FileError::BadLength(file.len()));
    }
    let (records, _) = file
        .get(HEADER_SIZE..)
        .unwrap_or_default()
        .as_chunks::<RECORD_SIZE>();
    let iter = (0..CAPACITY)
        .zip(records)
        .map(|(slot, bytes)| (slot, Record::decode(bytes, slot)));
    Ok((header, iter))
}

/// The highest valid sequence number in the file, or `None` when no slot holds a valid
/// record. This is what a writer needs: the next record is this plus one.
pub fn newest_seq(file: &[u8]) -> Result<Option<u32>, FileError> {
    let (_, iter) = slots(file)?;
    Ok(iter
        .filter_map(|(_, slot)| slot.ok().flatten())
        .map(|r| r.seq)
        .max())
}

/// The sequence number the next sample gets: 1 in a file with no valid record, else the newest
/// plus one. `None` when the newest is `u32::MAX` (8,000 years of samples): never reuse one.
pub fn next_seq(newest: Option<u32>) -> Option<u32> {
    match newest {
        None => Some(1),
        Some(seq) => seq.checked_add(1),
    }
}

/// A slot that was written but does not hold a valid record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidSlot {
    /// Slot index, 0-based.
    pub slot: u32,
    /// Why it is skipped.
    pub error: RecordError,
}

/// A whole file, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ring {
    /// The header.
    pub header: Header,
    /// Every valid record, by ascending sequence number. At most [`CAPACITY`].
    pub records: Vec<Record>,
    /// Every written slot that is skipped, by slot.
    pub invalid: Vec<InvalidSlot>,
}

/// Reads a whole file. Corrupt records are skipped and listed; only a bad header or a wrong
/// length fails the file.
pub fn parse(file: &[u8]) -> Result<Ring, FileError> {
    let (header, iter) = slots(file)?;
    let mut records = Vec::new();
    let mut invalid = Vec::new();
    for (slot, result) in iter {
        match result {
            Ok(Some(record)) => records.push(record),
            Ok(None) => {}
            Err(error) => invalid.push(InvalidSlot { slot, error }),
        }
    }
    records.sort_unstable_by_key(|r| r.seq);
    Ok(Ring {
        header,
        records,
        invalid,
    })
}

/// A new file as `init` writes it: the header, then every slot zero.
pub fn new_file(created_at_ms: u64) -> Vec<u8> {
    let mut file = vec![0u8; FILE_SIZE];
    put(&mut file, 0, &Header { created_at_ms }.encode());
    file
}
