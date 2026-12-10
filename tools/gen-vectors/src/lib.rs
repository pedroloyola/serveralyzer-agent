//! The golden vectors of the `samples.sabuf` format.
//!
//! Each case builds a file byte by byte and states what a reader must find in it. The files
//! and `manifest.json` in `vectors/` are generated from here and committed; CI checks that they
//! are up to date. The app's reader is tested against the same files, so the two
//! implementations cannot drift without a failing test.

#![allow(clippy::indexing_slicing, clippy::cast_possible_truncation)]

use std::fmt::Write as _;

use sabuf::{
    CAPACITY, FILE_SIZE, FileError, HEADER_SIZE, RECORD_SIZE, Record, RecordError, new_file,
    offset_of, seal_header, seal_record,
};

/// `created_at` of every vector: 2026-12-01T00:00:00Z.
pub const CREATED_AT_MS: u64 = 1_796_083_200_000;

/// Above this many records the manifest lists only the first and last [`EDGE`].
pub const FULL_LIST_MAX: usize = 64;
/// How many records the manifest lists at each end of a long file.
pub const EDGE: usize = 8;

/// What a reader must find.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// The file reads, with these valid records (by seq) and these skipped slots (by slot).
    Readable {
        /// Every valid record, ascending seq.
        records: Vec<Record>,
        /// Every written slot that must be skipped, ascending slot.
        invalid: Vec<(u32, RecordError)>,
    },
    /// The whole file is refused.
    Unreadable(FileError),
}

/// One golden vector.
#[derive(Debug, Clone)]
pub struct Case {
    /// File name without extension.
    pub name: &'static str,
    /// What it shows, one line.
    pub about: &'static str,
    /// The file's bytes.
    pub bytes: Vec<u8>,
    /// What a reader must find.
    pub expect: Expect,
}

fn record(seq: u32) -> Record {
    Record {
        version: 1,
        seq,
        wall_ms: CREATED_AT_MS + u64::from(seq) * 60_000,
        boot_s: 600 + seq * 60,
        cpu: Some((seq * 37 % 10_001) as u16),
        memory: Some((2_000 + seq * 11 % 6_000) as u16),
        disk: Some(4_321),
        load1: Some(seq * 3 % 800),
    }
}

fn write(file: &mut [u8], slot: u32, bytes: &[u8; RECORD_SIZE]) {
    let at = HEADER_SIZE + slot as usize * RECORD_SIZE;
    file[at..at + RECORD_SIZE].copy_from_slice(bytes);
}

fn put(file: &mut [u8], r: &Record) {
    let at = offset_of(r.seq).expect("seq >= 1") as usize;
    file[at..at + RECORD_SIZE].copy_from_slice(&r.encode());
}

fn readable(name: &'static str, about: &'static str, records: Vec<Record>) -> Case {
    let mut bytes = new_file(CREATED_AT_MS);
    records.iter().for_each(|r| put(&mut bytes, r));
    Case {
        name,
        about,
        bytes,
        expect: Expect::Readable {
            records,
            invalid: Vec::new(),
        },
    }
}

/// A bare 64-byte header, edited and resealed. The reader checks the header before the length,
/// so these files need no records.
fn bad_header(
    name: &'static str,
    about: &'static str,
    error: FileError,
    edit: impl Fn(&mut [u8; HEADER_SIZE]),
) -> Case {
    let mut head: [u8; HEADER_SIZE] = new_file(CREATED_AT_MS)[..HEADER_SIZE]
        .try_into()
        .expect("header");
    edit(&mut head);
    seal_header(&mut head);
    Case {
        name,
        about,
        bytes: head.to_vec(),
        expect: Expect::Unreadable(error),
    }
}

/// Every golden vector, in manifest order.
pub fn cases() -> Vec<Case> {
    let mut cases = vec![
        readable("empty", "a new file: header, every slot zero", Vec::new()),
        readable(
            "partial",
            "five samples; unknown metrics are flag clear and zero, a known zero is flag set",
            {
                let mut rs: Vec<Record> = (1..=5).map(record).collect();
                rs[2].memory = None;
                rs[3] = Record {
                    cpu: None,
                    memory: None,
                    disk: None,
                    load1: None,
                    ..rs[3]
                };
                rs[4].cpu = Some(10_000);
                rs[4].disk = Some(0);
                rs[4].load1 = Some(0);
                rs
            },
        ),
        readable(
            "wrapped",
            "seq 1 to 10085 written in order: the ring holds 6 to 10085, the newest in slot 4",
            (6..=CAPACITY + 5).map(record).collect(),
        ),
        readable(
            "clocks",
            "wall clock steps back 1 h at seq 5 and forward 1 day at seq 9; a reboot at seq 7",
            (1..=12)
                .map(|seq| {
                    let mut r = record(seq);
                    r.wall_ms = match seq {
                        ..5 => r.wall_ms,
                        5..9 => r.wall_ms - 3_600_000,
                        _ => r.wall_ms + 86_400_000,
                    };
                    r.boot_s = if seq < 7 {
                        600 + seq * 60
                    } else {
                        25 + (seq - 7) * 60
                    };
                    r
                })
                .collect(),
        ),
        readable(
            "future-record-version",
            "seq 2 is record version 2 with flag bit 4 set: read for its version 1 fields",
            {
                let mut rs: Vec<Record> = (1..=3).map(record).collect();
                rs[1].version = 2;
                rs
            },
        ),
    ];
    // The version 2 record carries a flag bit version 1 does not know. Encode cannot write it,
    // so set it here and reseal.
    {
        let case = &mut cases[4];
        let at = offset_of(2).expect("seq 2") as usize;
        let mut bytes: [u8; RECORD_SIZE] =
            case.bytes[at..at + RECORD_SIZE].try_into().expect("record");
        bytes[1] |= 1 << 4;
        seal_record(&mut bytes);
        case.bytes[at..at + RECORD_SIZE].copy_from_slice(&bytes);
    }
    cases.push(corrupt_records());
    cases.push(field_order());
    cases.push({
        let mut bytes = new_file(CREATED_AT_MS);
        (1..=3).for_each(|seq| put(&mut bytes, &record(seq)));
        let len = HEADER_SIZE + 3 * RECORD_SIZE + 17;
        bytes.truncate(len);
        Case {
            name: "truncated",
            about: "a valid header and records, cut in the middle of the fourth slot",
            bytes,
            expect: Expect::Unreadable(FileError::BadLength(len)),
        }
    });
    cases.push({
        let mut bytes = new_file(CREATED_AT_MS);
        put(&mut bytes, &record(1));
        bytes.push(0);
        Case {
            name: "extra-byte",
            about: "a valid file with one byte appended",
            bytes,
            expect: Expect::Unreadable(FileError::BadLength(FILE_SIZE + 1)),
        }
    });
    cases.push(Case {
        name: "too-short",
        about: "63 bytes: shorter than the header",
        bytes: new_file(CREATED_AT_MS)[..HEADER_SIZE - 1].to_vec(),
        expect: Expect::Unreadable(FileError::TooShort),
    });
    cases.extend([
        bad_header(
            "bad-magic",
            "magic ends in byte 1 instead of 0, CRC valid",
            FileError::BadMagic,
            |h| h[7] = 1,
        ),
        {
            let mut c = bad_header(
                "bad-header-crc",
                "one bit of created_at flipped after sealing",
                FileError::BadHeaderCrc,
                |_| {},
            );
            c.bytes[20] ^= 1;
            c
        },
        bad_header(
            "format-version-2",
            "format version 2, CRC valid: refused, never guessed",
            FileError::UnsupportedFormatVersion(2),
            |h| h[8] = 2,
        ),
        bad_header(
            "bad-record-size",
            "record size 48, CRC valid",
            FileError::BadRecordSize(48),
            |h| h[10] = 48,
        ),
        bad_header(
            "bad-capacity",
            "capacity 10081, CRC valid",
            FileError::BadCapacity(10_081),
            |h| h[12..16].copy_from_slice(&10_081u32.to_le_bytes()),
        ),
        bad_header(
            "bad-interval",
            "interval 30 s, CRC valid",
            FileError::BadInterval(30),
            |h| h[16] = 30,
        ),
        bad_header(
            "header-reserved",
            "a reserved header byte set, CRC valid",
            FileError::ReservedNotZero,
            |h| h[40] = 1,
        ),
    ]);
    cases
}

/// One file with every way a record can be skipped. Seq 1 to 10 were written, then damaged.
fn corrupt_records() -> Case {
    let mut bytes = new_file(CREATED_AT_MS);
    (1..=10).for_each(|seq| put(&mut bytes, &record(seq)));
    let resealed = |r: Record, edit: &dyn Fn(&mut [u8; RECORD_SIZE])| {
        let mut b = r.encode();
        edit(&mut b);
        seal_record(&mut b);
        b
    };
    // Slot 1, seq 2: one bit flipped in the CPU field.
    let mut b = record(2).encode();
    b[2] ^= 0x10;
    write(&mut bytes, 1, &b);
    // Slot 2, seq 3: torn write, only the first 16 bytes reached an empty slot.
    let mut b = [0u8; RECORD_SIZE];
    b[..16].copy_from_slice(&record(3).encode()[..16]);
    write(&mut bytes, 2, &b);
    // Slot 3, seq 4: CPU 10001, CRC valid.
    write(
        &mut bytes,
        3,
        &resealed(record(4), &|b| {
            b[2..4].copy_from_slice(&10_001u16.to_le_bytes())
        }),
    );
    // Slot 4, seq 5: memory flag clear but the field is 1, CRC valid.
    write(
        &mut bytes,
        4,
        &resealed(record(5), &|b| {
            b[1] &= !sabuf::FLAG_MEMORY;
            b[4..6].copy_from_slice(&1u16.to_le_bytes());
        }),
    );
    // Slot 5, seq 6: record version 1 with flag bit 5 set, CRC valid.
    write(&mut bytes, 5, &resealed(record(6), &|b| b[1] |= 1 << 5));
    // Slot 6, seq 7: seq 0, CRC valid.
    write(&mut bytes, 6, &resealed(record(7), &|b| b[12..16].fill(0)));
    // Slot 7, seq 8: holds seq 20, CRC valid.
    write(&mut bytes, 7, &record(20).encode());
    // Slot 100, never written: record version 0 with one stray byte.
    let mut b = [0u8; RECORD_SIZE];
    b[9] = 0xA5;
    write(&mut bytes, 100, &b);
    Case {
        name: "corrupt-records",
        about: "seq 1 to 10 written, then slots 1-7 and 100 damaged one way each; 1, 9, 10 stay valid",
        bytes,
        expect: Expect::Readable {
            records: vec![record(1), record(9), record(10)],
            invalid: vec![
                (1, RecordError::BadCrc),
                (2, RecordError::BadCrc),
                (3, RecordError::OutOfRange),
                (4, RecordError::ValueWithoutFlag),
                (5, RecordError::ReservedFlags),
                (6, RecordError::ZeroSeq),
                (7, RecordError::WrongSlot),
                (100, RecordError::NotEmpty),
            ],
        },
    }
}

/// Two bad fields in one record: the first field in the order cpu, memory, disk, load1 names
/// the error, whatever the kind of the second.
fn field_order() -> Case {
    let mut bytes = new_file(CREATED_AT_MS);
    (1..=4).for_each(|seq| put(&mut bytes, &record(seq)));
    let resealed = |r: Record, edit: &dyn Fn(&mut [u8; RECORD_SIZE])| {
        let mut b = r.encode();
        edit(&mut b);
        seal_record(&mut b);
        b
    };
    // Slot 1, seq 2: CPU flag clear but the field is 1, and memory 10001, CRC valid.
    write(
        &mut bytes,
        1,
        &resealed(record(2), &|b| {
            b[1] &= !sabuf::FLAG_CPU;
            b[2..4].copy_from_slice(&1u16.to_le_bytes());
            b[4..6].copy_from_slice(&10_001u16.to_le_bytes());
        }),
    );
    // Slot 2, seq 3: memory 10001, and disk flag clear but the field is 1, CRC valid.
    write(
        &mut bytes,
        2,
        &resealed(record(3), &|b| {
            b[1] &= !sabuf::FLAG_DISK;
            b[4..6].copy_from_slice(&10_001u16.to_le_bytes());
            b[6..8].copy_from_slice(&1u16.to_le_bytes());
        }),
    );
    Case {
        name: "field-order",
        about: "two bad fields per record; the first of cpu, memory, disk, load1 names the error",
        bytes,
        expect: Expect::Readable {
            records: vec![record(1), record(4)],
            invalid: vec![
                (1, RecordError::ValueWithoutFlag),
                (2, RecordError::OutOfRange),
            ],
        },
    }
}

fn opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| "null".to_owned(), |v| v.to_string())
}

fn record_json(r: &Record) -> String {
    format!(
        "{{\"seq\": {}, \"slot\": {}, \"version\": {}, \"wall_ms\": {}, \"boot_s\": {}, \"cpu\": {}, \"memory\": {}, \"disk\": {}, \"load1\": {}}}",
        r.seq,
        sabuf::slot_of(r.seq).unwrap_or(0),
        r.version,
        r.wall_ms,
        r.boot_s,
        opt(r.cpu),
        opt(r.memory),
        opt(r.disk),
        opt(r.load1),
    )
}

fn record_list(out: &mut String, key: &str, records: &[Record]) {
    let _ = writeln!(out, "      \"{key}\": [");
    for (i, r) in records.iter().enumerate() {
        let comma = if i + 1 < records.len() { "," } else { "" };
        let _ = writeln!(out, "        {}{comma}", record_json(r));
    }
    let _ = write!(out, "      ]");
}

/// `manifest.json`: one entry per case. Hand-written JSON so the tool needs no dependency.
/// Times are Unix ms, percents hundredths, load1 times 100, `null` an unknown metric.
pub fn manifest(cases: &[Case]) -> String {
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str("  \"format_version\": 1,\n");
    let _ = writeln!(out, "  \"file_size\": {FILE_SIZE},");
    let _ = writeln!(out, "  \"capacity\": {CAPACITY},");
    let _ = writeln!(out, "  \"full_list_max\": {FULL_LIST_MAX},");
    out.push_str("  \"vectors\": [\n");
    for (i, case) in cases.iter().enumerate() {
        out.push_str("    {\n");
        let _ = writeln!(out, "      \"file\": \"{}.sabuf\",", case.name);
        let _ = writeln!(out, "      \"about\": \"{}\",", case.about);
        let _ = writeln!(out, "      \"length\": {},", case.bytes.len());
        match &case.expect {
            Expect::Unreadable(e) => {
                out.push_str("      \"readable\": false,\n");
                let _ = writeln!(out, "      \"error\": \"{}\"", e.code());
            }
            Expect::Readable { records, invalid } => {
                out.push_str("      \"readable\": true,\n");
                let _ = writeln!(out, "      \"created_at_ms\": {CREATED_AT_MS},");
                let _ = writeln!(out, "      \"record_count\": {},", records.len());
                let _ = writeln!(
                    out,
                    "      \"newest_seq\": {},",
                    opt(records.last().map(|r| r.seq))
                );
                let invalid_json: Vec<String> = invalid
                    .iter()
                    .map(|(slot, e)| format!("{{\"slot\": {slot}, \"error\": \"{}\"}}", e.code()))
                    .collect();
                let _ = writeln!(out, "      \"invalid\": [{}],", invalid_json.join(", "));
                if records.len() <= FULL_LIST_MAX {
                    record_list(&mut out, "records", records);
                } else {
                    record_list(&mut out, "first_records", &records[..EDGE]);
                    out.push_str(",\n");
                    record_list(&mut out, "last_records", &records[records.len() - EDGE..]);
                }
                out.push('\n');
            }
        }
        out.push_str(if i + 1 < cases.len() {
            "    },\n"
        } else {
            "    }\n"
        });
    }
    out.push_str("  ]\n}\n");
    out
}

/// Every file the tool owns in `vectors/`, name and content, in manifest order.
pub fn files() -> Vec<(String, Vec<u8>)> {
    let cases = cases();
    let mut files: Vec<(String, Vec<u8>)> = cases
        .iter()
        .map(|c| (format!("{}.sabuf", c.name), c.bytes.clone()))
        .collect();
    files.push(("manifest.json".to_owned(), manifest(&cases).into_bytes()));
    files
}
