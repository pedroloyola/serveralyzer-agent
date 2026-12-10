//! Every vector reads exactly as its case says, and the committed files are up to date.

#![allow(missing_docs)]

use std::path::Path;

use gen_vectors::{Expect, cases, files};
use sabuf::parse;

#[test]
fn every_vector_reads_as_stated() {
    for case in cases() {
        let got = parse(&case.bytes);
        match &case.expect {
            Expect::Unreadable(error) => assert_eq!(got, Err(*error), "{}", case.name),
            Expect::Readable { records, invalid } => {
                let ring = got.unwrap_or_else(|e| panic!("{}: {e}", case.name));
                assert_eq!(&ring.records, records, "{}", case.name);
                let got_invalid: Vec<_> = ring.invalid.iter().map(|s| (s.slot, s.error)).collect();
                assert_eq!(&got_invalid, invalid, "{}", case.name);
            }
        }
    }
}

#[test]
fn text_needs_no_json_escaping() {
    for case in cases() {
        for text in [case.name, case.about] {
            assert!(
                text.chars()
                    .all(|c| c.is_ascii() && !c.is_ascii_control() && c != '"' && c != '\\'),
                "{text}"
            );
        }
    }
}

#[test]
fn names_are_unique() {
    let mut names: Vec<_> = cases().iter().map(|c| c.name).collect();
    let n = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), n);
}

#[test]
fn committed_vectors_are_up_to_date() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors");
    for (name, bytes) in files() {
        let on_disk = std::fs::read(dir.join(&name))
            .unwrap_or_else(|e| panic!("vectors/{name}: {e}; run `cargo run -p gen-vectors`"));
        assert!(
            on_disk == bytes,
            "vectors/{name} is stale; run `cargo run -p gen-vectors` and commit it"
        );
    }
}
