use super::*;

fn id(n: usize) -> String {
    format!("sha256:{n:064x}")
}

#[test]
fn round_trip_keeps_order() {
    let hashes: Vec<String> = (0..5).rev().map(id).collect();
    assert_eq!(decode(&encode(&hashes)), hashes);
}

#[test]
fn empty_round_trips() {
    assert!(encode(&[]).is_empty());
    assert!(decode(&[]).is_empty());
}

#[test]
fn encoding_is_newline_separated_newest_last() {
    let bytes = encode(&[id(1), id(2)]);
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        format!("{}\n{}\n", id(1), id(2))
    );
}

#[test]
fn cap_keeps_the_newest() {
    let hashes: Vec<String> = (0..MAX_HASHES + 5).map(id).collect();
    let bytes = encode(&hashes);
    assert!(bytes.len() < MAX_STATE_BYTES);
    let back = decode(&bytes);
    assert_eq!(back.len(), MAX_HASHES);
    assert_eq!(back.first(), Some(&id(5)));
    assert_eq!(back.last(), Some(&id(MAX_HASHES + 4)));
}

#[test]
fn decode_caps_a_long_record() {
    let text: String = (0..MAX_HASHES + 3)
        .map(|n| format!("{}\n", id(n)))
        .collect();
    let back = decode(text.as_bytes());
    assert_eq!(back.len(), MAX_HASHES);
    assert_eq!(back.first(), Some(&id(3)));
}

#[test]
fn bad_lines_are_skipped() {
    let text = format!(
        "garbage\n{}\n\nsha256:abc\nmd5:{}\n{}\n  {}  \nsha256:{}\n",
        id(1),
        "0".repeat(64),
        id(2),
        id(3),
        "G".repeat(64),
    );
    assert_eq!(decode(text.as_bytes()), vec![id(1), id(2), id(3)]);
}

#[test]
fn encode_leaves_out_non_ids() {
    let bytes = encode(&[id(1), "nope".to_string(), id(2)]);
    assert_eq!(decode(&bytes), vec![id(1), id(2)]);
}

#[test]
fn not_utf8_gives_nothing() {
    assert!(decode(&[0xff, 0xfe, b'\n']).is_empty());
}

#[test]
fn oversized_record_gives_nothing() {
    let big = vec![b'\n'; MAX_STATE_BYTES + 1];
    assert!(decode(&big).is_empty());
}
