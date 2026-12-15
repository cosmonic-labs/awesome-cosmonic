use super::*;

fn entry(name: &str, size: u64, is_dir: bool) -> RawEntry {
    RawEntry {
        name: name.to_string(),
        size,
        modified_ns: 7,
        is_dir,
    }
}

fn hex_sha256(data: &[u8]) -> String {
    let mut id = String::from(ID_PREFIX);
    for byte in Sha256::digest(data) {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

#[test]
fn hashes_known_content() {
    let id = hash_bytes(b"abc", 3).unwrap();
    assert_eq!(
        id,
        "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn hashes_an_empty_file() {
    assert_eq!(hash_bytes(b"", 0).unwrap(), hex_sha256(b""));
}

#[test]
fn a_size_mismatch_is_an_error() {
    assert!(hash_bytes(b"abcd", 3).is_err());
    assert!(hash_bytes(b"abcd", 5).is_err());
}

#[test]
fn hashes_across_chunk_boundaries() {
    for len in [
        HASH_CHUNK - 1,
        HASH_CHUNK,
        HASH_CHUNK + 1,
        3 * HASH_CHUNK,
        3 * HASH_CHUNK + 5,
    ] {
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        assert_eq!(
            hash_bytes(&data, len as u64).unwrap(),
            hex_sha256(&data),
            "len {len}"
        );
    }
}

#[test]
fn an_oversized_chunk_is_an_error() {
    let mut job = HashJob::new(u64::MAX);
    assert!(job.feed(&vec![0; HASH_CHUNK + 1]).is_err());
}

#[test]
fn the_offset_follows_the_bytes_fed() {
    let mut job = HashJob::new(3 * HASH_CHUNK as u64);
    assert_eq!(job.offset(), 0);
    assert_eq!(job.feed(&vec![1; HASH_CHUNK]).unwrap(), None);
    assert_eq!(job.offset(), HASH_CHUNK as u64);
    assert_eq!(chunk_len() as usize, HASH_CHUNK);
}

#[test]
fn a_file_that_ends_early_or_grows_is_an_error() {
    let mut job = HashJob::new(HASH_CHUNK as u64 + 10);
    assert_eq!(job.feed(&vec![0; HASH_CHUNK]).unwrap(), None);
    assert!(job.feed(&[0; 5]).is_err());
    let mut job = HashJob::new(HASH_CHUNK as u64);
    assert_eq!(job.feed(&vec![0; HASH_CHUNK]).unwrap(), None);
    assert!(job.feed(&[0; 1]).is_err());
}

#[test]
fn lists_regular_files_only_sorted() {
    let listed = to_stats(vec![
        entry("b.pdf", 2, false),
        entry("a.pdf", 1, false),
        entry("sub", 0, true),
    ]);
    let names: Vec<&str> = listed.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(names, ["a.pdf", "b.pdf"]);
    assert_eq!(listed[1].size, 2);
    assert_eq!(listed[1].mtime, 7);
}

#[test]
fn unsafe_and_repeated_names_are_dropped() {
    let listed = to_stats(vec![
        entry("", 1, false),
        entry(".", 1, false),
        entry("..", 1, false),
        entry("a/b", 1, false),
        entry("a\\b", 1, false),
        entry("tab\there", 1, false),
        entry("ok.txt", 1, false),
        entry("ok.txt", 1, false),
    ]);
    let names: Vec<&str> = listed.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(names, ["ok.txt"]);
}

#[test]
fn a_listing_is_capped() {
    let many = (0..MAX_ENTRIES + 5)
        .map(|i| entry(&format!("f{i:06}"), 1, false))
        .collect();
    assert_eq!(to_stats(many).len(), MAX_ENTRIES);
}
