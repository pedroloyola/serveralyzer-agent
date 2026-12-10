# samples.sabuf, format version 1

This is the one contract between the agent and the app that reads its file. The reference
implementation is `crates/sabuf`; the golden vectors in `vectors/` are generated from
`tools/gen-vectors` and every reader must pass them.

The file names no OS and no architecture: the same reader handles every target.

## Layout

All integers are little-endian and read at fixed offsets, never by casting memory.

A **header** of 64 bytes, written once when the file is created and never again:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `SAAGENT\0` |
| 8 | 2 | format version, `1` |
| 10 | 2 | record size, `32` |
| 12 | 4 | capacity in records, `10080` |
| 16 | 2 | sample interval in seconds, `60` |
| 18 | 2 | reserved, zero |
| 20 | 8 | created at, Unix ms |
| 28 | 32 | reserved, zero |
| 60 | 4 | CRC-32C of bytes 0-59 |

Then `capacity` **records** of 32 bytes:

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | record version, `1` (0 marks a slot never written) |
| 1 | 1 | flags: bit 0 CPU present, 1 memory, 2 disk, 3 load1; bits 4-7 zero in version 1 |
| 2 | 2 | CPU, hundredths of a percent, 0-10000 |
| 4 | 2 | memory, hundredths of a percent, 0-10000 |
| 6 | 2 | disk of `/`, hundredths of a percent, 0-10000 |
| 8 | 4 | load1 × 100 |
| 12 | 4 | sequence number, starts at 1, never reused |
| 16 | 8 | wall clock at the sample, Unix ms |
| 24 | 4 | seconds since boot: does not jump with the wall clock, drops at a reboot |
| 28 | 4 | CRC-32C of bytes 0-27 |

The file is exactly 64 + 10080 × 32 = **322,624 bytes**. It never grows and never shrinks.

CRC-32C is the Castagnoli CRC: reflected polynomial `0x82F63B78`, initial value and final XOR
`0xFFFFFFFF`. Its check value, over the ASCII bytes `123456789`, is `0xE3069283`.

A metric that could not be read has its flag clear and its field zero: unknown, never zero. A
known zero has its flag set.

"Seconds since boot" is a counter that does not jump with the wall clock and drops at a reboot.
On Linux it is `CLOCK_BOOTTIME`.

## Writing

- Record `seq` goes to slot `(seq - 1) mod 10080`, at byte `64 + slot × 32`.
- Each run reads the file, takes the highest `seq` of a valid record, and writes `seq + 1` with
  one 32-byte write at its slot. A file with no valid record starts at `seq` 1. A writer whose
  newest `seq` is 4,294,967,295 writes nothing: a `seq` is never reused.
- The header is never written again, and there is no second file and no rename.
- After 10,080 samples (7 days) each write overwrites the oldest record.

## Reading

A reader treats the file as untrusted input. It never allocates from a length in the file and
never fails on a bad record, only on a bad file.

**The file** is refused when any of these holds, checked in this order (the first match is the
error the vectors name):

| Code | When |
|---|---|
| `too_short` | fewer than 64 bytes |
| `bad_magic` | bytes 0-7 are not `SAAGENT\0` |
| `bad_header_crc` | the CRC at 60 does not match bytes 0-59 |
| `unsupported_format_version` | format version is not 1; a reader never guesses at another |
| `bad_record_size` | record size is not 32 |
| `bad_capacity` | capacity is not 10080 |
| `bad_interval` | interval is not 60 |
| `reserved_not_zero` | bytes 18-19 or 28-59 are not all zero |
| `bad_length` | the header is valid but the file is not exactly 322,624 bytes |

**A slot** that is all zeros was never written and is skipped silently. Any other slot either
holds a valid record or is skipped for the first of these reasons:

| Code | When |
|---|---|
| `not_empty` | record version 0 but another byte is not zero |
| `bad_crc` | the CRC at 28 does not match bytes 0-27 (a torn or damaged write) |
| `reserved_flags` | record version 1 and any of flag bits 4-7 set |
| `zero_seq` | sequence number 0 |
| `wrong_slot` | `(seq - 1) mod 10080` is not this slot |
| `value_without_flag` or `out_of_range` | a field is bad, as below |

The fields are checked one at a time, in the order cpu, memory, disk, load1. The first bad field
gives the code: `value_without_flag` when its flag is clear and it is not zero, `out_of_range`
when it is a percent field with its flag set and above 10000. So a record with cpu not zero and
its flag clear, and memory above 10000, is `value_without_flag`; one with memory above 10000 and
disk not zero with its flag clear is `out_of_range`. load1 has no upper bound.

Because every `seq` has exactly one slot, two valid records never share a `seq`. Records are
ordered by `seq`, never by either clock: the wall clock may step back or forward, and seconds
since boot drop at every reboot.

## Versions

- A new **format version** means a new file: the agent replaces a file of another format
  version at `init`, and a reader refuses a format version it does not know.
- A new **record version** keeps the format version. Version 1 fields keep their offsets and
  meaning, and new fields use flag bits 4-7. A reader that knows only version 1 reads a record of
  a higher version for its version 1 fields and ignores flag bits 4-7 there. The CRC and every
  check in the table above still apply.

## Golden vectors

`vectors/manifest.json` lists every file in `vectors/` with what a reader must find in it:

- `"readable": false` and the `error` code of the first table, or
- `"readable": true`, `created_at_ms`, `record_count`, `newest_seq`, every skipped slot under
  `invalid` with the code of the second table, and the valid records by ascending `seq`: all of
  them under `records` when there are at most 64, otherwise the first and last eight under
  `first_records` and `last_records`.

In a record, `null` is an unknown metric. Percents are hundredths, load1 is × 100, times are
Unix ms.

Regenerate with `cargo run -p gen-vectors`. CI runs `cargo run -p gen-vectors -- --check`, which
fails on a stale, missing or extra file.
