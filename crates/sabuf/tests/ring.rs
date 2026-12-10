//! Behaviour of the ring file: writes, wrap, torn writes, clocks, and every file-level error.

#![allow(
    missing_docs,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation
)]

use sabuf::{
    CAPACITY, FILE_SIZE, FileError, HEADER_SIZE, Header, RECORD_SIZE, Record, RecordError,
    new_file, newest_seq, next_seq, offset_of, parse, seal_header, slot_of,
};

const CREATED: u64 = 1_796_083_200_000;

fn sample(seq: u32) -> Record {
    Record {
        version: 1,
        seq,
        wall_ms: CREATED + u64::from(seq) * 60_000,
        boot_s: 1_000 + seq * 60,
        cpu: Some((seq * 7 % 10_001) as u16),
        memory: Some(5_000),
        disk: Some(4_200),
        load1: Some(seq % 400),
    }
}

/// Writes the next record the way the agent does: find the newest, write newest + 1 at its slot.
fn append(file: &mut [u8], make: impl Fn(u32) -> Record) -> u32 {
    let seq = next_seq(newest_seq(file).unwrap()).unwrap();
    let at = offset_of(seq).unwrap() as usize;
    file[at..at + RECORD_SIZE].copy_from_slice(&make(seq).encode());
    seq
}

#[test]
fn sizes_match_the_contract() {
    assert_eq!(FILE_SIZE, 322_624);
    assert_eq!(new_file(CREATED).len(), FILE_SIZE);
}

#[test]
fn new_file_is_empty_and_keeps_its_header() {
    let ring = parse(&new_file(CREATED)).unwrap();
    assert_eq!(
        ring.header,
        Header {
            created_at_ms: CREATED
        }
    );
    assert!(ring.records.is_empty());
    assert!(ring.invalid.is_empty());
    assert_eq!(next_seq(newest_seq(&new_file(CREATED)).unwrap()), Some(1));
}

#[test]
fn record_round_trips_with_unknown_metrics() {
    let mut r = sample(42);
    r.memory = None;
    r.load1 = None;
    let bytes = r.encode();
    assert_eq!(bytes[1], 0b0101, "flags: cpu and disk only");
    assert_eq!(&bytes[4..6], &[0, 0], "unknown memory is written as zero");
    assert_eq!(Record::decode(&bytes, slot_of(42).unwrap()), Ok(Some(r)));
}

#[test]
fn zero_with_its_flag_is_a_value_not_unknown() {
    let mut r = sample(1);
    r.cpu = Some(0);
    r.load1 = Some(0);
    let back = Record::decode(&r.encode(), 0).unwrap().unwrap();
    assert_eq!(back.cpu, Some(0));
    assert_eq!(back.load1, Some(0));
}

#[test]
fn bounds_are_inclusive() {
    let mut r = sample(1);
    r.cpu = Some(10_000);
    r.load1 = Some(u32::MAX);
    assert!(Record::decode(&r.encode(), 0).unwrap().is_some());
    r.cpu = Some(10_001);
    assert_eq!(Record::decode(&r.encode(), 0), Err(RecordError::OutOfRange));
}

#[test]
fn writes_go_to_their_slot_and_wrap_after_seven_days() {
    let mut file = new_file(CREATED);
    // Write directly up to just before the wrap (scanning before every write is quadratic),
    // then let the agent's own path take it over the edge.
    for seq in 1..CAPACITY - 2 {
        let at = offset_of(seq).unwrap() as usize;
        file[at..at + RECORD_SIZE].copy_from_slice(&sample(seq).encode());
    }
    for expected in CAPACITY - 2..=CAPACITY + 5 {
        assert_eq!(append(&mut file, sample), expected);
    }
    let ring = parse(&file).unwrap();
    assert_eq!(ring.records.len(), CAPACITY as usize);
    assert_eq!(ring.records.first().unwrap().seq, 6);
    assert_eq!(ring.records.last().unwrap().seq, CAPACITY + 5);
    assert!(ring.invalid.is_empty());
    // The newest overwrote slot 4.
    let at = HEADER_SIZE + 4 * RECORD_SIZE;
    assert_eq!(&file[at..at + RECORD_SIZE], &sample(CAPACITY + 5).encode());
}

#[test]
fn a_record_in_another_slot_is_refused() {
    let r = sample(3);
    assert_eq!(Record::decode(&r.encode(), 3), Err(RecordError::WrongSlot));
    assert_eq!(Record::decode(&r.encode(), 2).unwrap(), Some(r));
}

#[test]
fn every_single_bit_flip_is_caught() {
    let good = sample(9).encode();
    for bit in 0..RECORD_SIZE * 8 {
        let mut bytes = good;
        bytes[bit / 8] ^= 1 << (bit % 8);
        assert!(
            Record::decode(&bytes, slot_of(9).unwrap()).is_err(),
            "bit {bit} flipped and still read as a record"
        );
    }
}

/// Power loss in the middle of a write: the first `cut` bytes are new, the rest are what the
/// slot held before. The reader must see either the old record, the new one, or nothing.
#[test]
fn torn_writes_never_produce_a_wrong_record() {
    for before in [None, Some(sample(1))] {
        let new = if before.is_some() {
            sample(1 + CAPACITY)
        } else {
            sample(1)
        };
        let old_bytes = before.map_or([0u8; RECORD_SIZE], |r| r.encode());
        let new_bytes = new.encode();
        for cut in 0..=RECORD_SIZE {
            let mut head_first = old_bytes;
            head_first[..cut].copy_from_slice(&new_bytes[..cut]);
            // The same with the tail written first.
            let mut tail_first = old_bytes;
            tail_first[RECORD_SIZE - cut..].copy_from_slice(&new_bytes[RECORD_SIZE - cut..]);
            for torn in [head_first, tail_first] {
                let got = Record::decode(&torn, 0);
                if torn == old_bytes {
                    assert_eq!(got, Ok(before));
                } else if torn == new_bytes {
                    assert_eq!(got, Ok(Some(new)));
                } else {
                    assert!(got.is_err(), "cut at {cut} over {before:?} read as {got:?}");
                }
            }
        }
    }
}

#[test]
fn a_torn_newest_record_is_rewritten_by_the_next_run() {
    let mut file = new_file(CREATED);
    for _ in 0..3 {
        append(&mut file, sample);
    }
    // seq 4 torn halfway.
    let at = offset_of(4).unwrap() as usize;
    file[at..at + 16].copy_from_slice(&sample(4).encode()[..16]);
    assert_eq!(newest_seq(&file).unwrap(), Some(3));
    assert_eq!(append(&mut file, sample), 4);
    let ring = parse(&file).unwrap();
    assert_eq!(
        ring.records.iter().map(|r| r.seq).collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    assert!(ring.invalid.is_empty());
}

#[test]
fn records_are_ordered_by_seq_whatever_the_clocks_do() {
    let mut file = new_file(CREATED);
    for _ in 0..12 {
        append(&mut file, |seq| {
            let mut r = sample(seq);
            // Wall clock steps back an hour at 5, forward a day at 9; a reboot at 7.
            r.wall_ms = match seq {
                ..5 => r.wall_ms,
                5..9 => r.wall_ms - 3_600_000,
                _ => r.wall_ms + 86_400_000,
            };
            r.boot_s = if seq < 7 {
                1_000 + seq * 60
            } else {
                20 + (seq - 7) * 60
            };
            r
        });
    }
    let ring = parse(&file).unwrap();
    let seqs: Vec<u32> = ring.records.iter().map(|r| r.seq).collect();
    assert_eq!(seqs, (1..=12).collect::<Vec<_>>());
    assert!(
        ring.records[5].wall_ms < ring.records[3].wall_ms,
        "the step back is kept as written"
    );
    assert!(
        ring.records[6].boot_s < ring.records[5].boot_s,
        "the reboot is kept as written"
    );
}

#[test]
fn seq_never_wraps() {
    assert_eq!(next_seq(Some(u32::MAX)), None);
    assert_eq!(next_seq(Some(u32::MAX - 1)), Some(u32::MAX));
    assert_eq!(slot_of(0), None);
    assert_eq!(offset_of(0), None);
    assert_eq!(slot_of(u32::MAX), Some((u32::MAX - 1) % CAPACITY));
}

#[test]
fn file_level_errors() {
    let good = new_file(CREATED);
    let header = |edit: &dyn Fn(&mut [u8; HEADER_SIZE])| {
        let mut h: [u8; HEADER_SIZE] = good[..HEADER_SIZE].try_into().unwrap();
        edit(&mut h);
        seal_header(&mut h);
        let mut file = good.clone();
        file[..HEADER_SIZE].copy_from_slice(&h);
        parse(&file).map(|_| ())
    };
    assert_eq!(parse(&good[..HEADER_SIZE - 1]), Err(FileError::TooShort));
    assert_eq!(parse(&[]), Err(FileError::TooShort));
    assert_eq!(header(&|h| h[0] = b'X'), Err(FileError::BadMagic));
    assert_eq!(
        header(&|h| h[8] = 2),
        Err(FileError::UnsupportedFormatVersion(2))
    );
    assert_eq!(header(&|h| h[10] = 33), Err(FileError::BadRecordSize(33)));
    assert_eq!(
        header(&|h| h[12] = 0x61),
        Err(FileError::BadCapacity(10_081))
    );
    assert_eq!(header(&|h| h[16] = 30), Err(FileError::BadInterval(30)));
    assert_eq!(header(&|h| h[18] = 1), Err(FileError::ReservedNotZero));
    assert_eq!(header(&|h| h[59] = 1), Err(FileError::ReservedNotZero));
    let mut bad_crc = good.clone();
    bad_crc[60] ^= 1;
    assert_eq!(parse(&bad_crc), Err(FileError::BadHeaderCrc));
    let mut bad_field_crc = good.clone();
    bad_field_crc[20] ^= 1;
    assert_eq!(parse(&bad_field_crc), Err(FileError::BadHeaderCrc));
    for len in [
        HEADER_SIZE,
        HEADER_SIZE + 1,
        FILE_SIZE - RECORD_SIZE,
        FILE_SIZE - 1,
    ] {
        assert_eq!(parse(&good[..len]), Err(FileError::BadLength(len)));
    }
    let mut long = good.clone();
    long.push(0);
    assert_eq!(parse(&long), Err(FileError::BadLength(FILE_SIZE + 1)));
}

#[test]
fn no_input_panics() {
    // A cheap deterministic fuzz: random bytes in the header and in records never panic, and a
    // file that parses always has at most CAPACITY records, all in their slot.
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let base = new_file(CREATED);
    for _ in 0..2_000 {
        let mut file = base.clone();
        for _ in 0..(next() % 64) {
            let at = (next() % FILE_SIZE as u64) as usize;
            file[at] = next() as u8;
        }
        let len = if next() % 8 == 0 {
            (next() % (FILE_SIZE as u64 + 2)) as usize
        } else {
            FILE_SIZE
        };
        file.resize(len, 0);
        if let Ok(ring) = parse(&file) {
            assert!(ring.records.len() <= CAPACITY as usize);
            assert!(ring.records.windows(2).all(|w| w[0].seq < w[1].seq));
        }
    }
}
