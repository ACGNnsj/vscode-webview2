#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/eh_frame.rs"]
mod eh_frame;

use eh_frame::{decode, encode, Frame, HEADER_LEN, MAX_PAYLOAD};

// Wire fixtures obtained from the checked-in Node reference implementation.
const CONTROL: &[u8] = b"\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x0d{\"type\":\"ok\"}";
const ACK: &[u8] = b"\x03\x00\x00\x00\x00\x00\x00\x00\x09\x00\x00\x00\x00";

#[test]
fn matches_node_bytes_and_consumes_only_one_frame() {
    let frame = Frame {
        kind: 2,
        id: 0,
        ack: 0,
        payload: br#"{"type":"ok"}"#,
    };
    assert_eq!(encode(frame).unwrap(), CONTROL);
    let stream = [CONTROL, ACK].concat();
    let (first, rest) = decode(&stream).unwrap().unwrap();
    assert_eq!(first, frame);
    assert_eq!(rest, ACK);
    let (second, rest) = decode(rest).unwrap().unwrap();
    assert_eq!(
        second,
        Frame {
            kind: 3,
            id: 0,
            ack: 9,
            payload: b""
        }
    );
    assert!(rest.is_empty());
}

#[test]
fn waits_for_a_complete_header_and_payload() {
    for split in 0..CONTROL.len() {
        assert_eq!(decode(&CONTROL[..split]).unwrap(), None);
    }
    assert!(decode(CONTROL).unwrap().is_some());
}

#[test]
fn rejects_oversized_length_before_waiting_for_payload() {
    let mut header = [0u8; HEADER_LEN];
    header[9..13].copy_from_slice(&u32::try_from(MAX_PAYLOAD + 1).unwrap().to_be_bytes());
    assert!(decode(&header).is_err());
}

#[test]
fn accepts_a_fifty_mib_document_with_rpc_metadata() {
    let payload = vec![b'x'; 60 * 1024 * 1024];
    let encoded = encode(Frame {
        kind: 1,
        id: 7,
        ack: 0,
        payload: &payload,
    })
    .unwrap();
    let (frame, rest) = decode(&encoded).unwrap().unwrap();
    assert_eq!(frame.payload, payload);
    assert!(rest.is_empty());
}
