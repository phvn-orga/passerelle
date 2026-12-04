use std::io::{Cursor, Read};

use passerelle_proto::{
    ClipboardContent, Error, Hello, HelloError, MAX_CONTENT_LEN, MAX_FRAME_LEN, MIC_FRAME_BYTES,
    Message, MicDemand, PROTOCOL_VERSION, Role, message_type, normalize_text, read_message,
    to_crlf, write_message,
};

fn round_trip(message: Message) {
    let mut wire = Vec::new();
    write_message(&mut wire, &message).unwrap();
    let mut reader = Cursor::new(wire);
    assert_eq!(read_message(&mut reader).unwrap(), message);
    assert!(matches!(read_message(&mut reader), Err(Error::Closed)));
}

fn frame(type_byte: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = ((payload.len() + 1) as u32).to_be_bytes().to_vec();
    frame.push(type_byte);
    frame.extend_from_slice(payload);
    frame
}

fn read(bytes: Vec<u8>) -> Result<Message, Error> {
    read_message(&mut Cursor::new(bytes))
}

#[test]
fn every_message_round_trips() {
    round_trip(Message::Hello(Hello::new(Role::Linux, "laptop")));
    round_trip(Message::Hello(Hello::new(Role::Windows, "payangar-pc")));
    round_trip(Message::Ping);
    round_trip(Message::Pong);
    round_trip(Message::MicDemand(MicDemand {
        active: true,
        process: Some("claude.exe".into()),
    }));
    round_trip(Message::MicDemand(MicDemand {
        active: false,
        process: None,
    }));
    round_trip(Message::MicAudio(
        (0..MIC_FRAME_BYTES).map(|i| i as u8).collect(),
    ));
    round_trip(Message::MicStop);
    round_trip(Message::ClipboardData(ClipboardContent::Text(
        "héllo\nwörld".into(),
    )));
    round_trip(Message::ClipboardData(ClipboardContent::Png(vec![
        0x89, b'P', b'N', b'G',
    ])));
    round_trip(Message::ClipboardData(
        ClipboardContent::Text(String::new()),
    ));
    round_trip(Message::ClipboardPull);
    round_trip(Message::ClipboardUnchanged);
}

#[test]
fn wire_format_matches_the_spec() {
    let bytes = Message::Ping.encode().unwrap();
    assert_eq!(bytes, [0, 0, 0, 1, 0x02]);

    let bytes = Message::ClipboardData(ClipboardContent::Text("ab".into()))
        .encode()
        .unwrap();
    assert_eq!(bytes, [0, 0, 0, 4, 0x20, 0x01, b'a', b'b']);

    let bytes = Message::Hello(Hello::new(Role::Linux, "x"))
        .encode()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes[5..]).unwrap();
    assert_eq!(
        json,
        serde_json::json!({ "version": PROTOCOL_VERSION, "role": "linux", "name": "x" })
    );
}

#[test]
fn several_frames_in_a_row() {
    let mut wire = Vec::new();
    write_message(&mut wire, &Message::Ping).unwrap();
    write_message(&mut wire, &Message::ClipboardPull).unwrap();
    let mut reader = Cursor::new(wire);
    assert_eq!(read_message(&mut reader).unwrap(), Message::Ping);
    assert_eq!(read_message(&mut reader).unwrap(), Message::ClipboardPull);
}

#[test]
fn frame_too_long_is_refused_before_reading_it() {
    let header = ((MAX_FRAME_LEN + 1) as u32).to_be_bytes().to_vec();
    assert!(matches!(read(header), Err(Error::FrameTooLong(n)) if n == MAX_FRAME_LEN + 1));
}

#[test]
fn empty_frame_is_refused() {
    assert!(matches!(read(vec![0, 0, 0, 0]), Err(Error::EmptyFrame)));
}

#[test]
fn unknown_type_is_refused() {
    assert!(matches!(
        read(frame(0x7f, b"")),
        Err(Error::UnknownType(0x7f))
    ));
}

#[test]
fn invalid_json_is_refused() {
    for payload in [
        &b"{not json"[..],
        br#"{"version":1,"role":"mac","name":"x"}"#,
        br#"{"version":1,"role":"linux"}"#,
    ] {
        assert!(matches!(
            read(frame(message_type::HELLO, payload)),
            Err(Error::InvalidPayload {
                message: "Hello",
                ..
            })
        ));
    }
    assert!(matches!(
        read(frame(message_type::MIC_DEMAND, br#"{"active":"yes"}"#)),
        Err(Error::InvalidPayload {
            message: "MicDemand",
            ..
        })
    ));
}

#[test]
fn unreadable_binary_payloads_are_refused() {
    let cases: Vec<(u8, Vec<u8>)> = vec![
        (message_type::PING, vec![1]),
        (message_type::CLIPBOARD_PULL, vec![1]),
        (message_type::CLIPBOARD_DATA, vec![]),
        (message_type::CLIPBOARD_DATA, vec![0x03, b'a']),
        (message_type::CLIPBOARD_DATA, vec![0x01, 0xff, 0xfe]),
        (message_type::MIC_AUDIO, vec![0; MIC_FRAME_BYTES - 1]),
    ];
    for (type_byte, payload) in cases {
        assert!(
            matches!(
                read(frame(type_byte, &payload)),
                Err(Error::InvalidPayload { .. })
            ),
            "type 0x{type_byte:02x}, {} bytes",
            payload.len()
        );
    }
}

#[test]
fn content_over_the_maximum_is_refused_both_ways() {
    let big = ClipboardContent::Png(vec![0; MAX_CONTENT_LEN + 1]);
    assert!(matches!(
        Message::ClipboardData(big.clone()).encode(),
        Err(Error::InvalidPayload { .. })
    ));

    let mut payload = vec![0x02];
    payload.extend(big.bytes());
    assert!(matches!(
        read(frame(message_type::CLIPBOARD_DATA, &payload)),
        Err(Error::InvalidPayload { .. })
    ));

    round_trip(Message::ClipboardData(ClipboardContent::Png(vec![
        0;
        MAX_CONTENT_LEN
    ])));
}

#[test]
fn cut_in_the_middle_of_a_frame() {
    let whole = Message::ClipboardData(ClipboardContent::Text("hello".into()))
        .encode()
        .unwrap();
    for cut in 1..whole.len() {
        assert!(
            matches!(read(whole[..cut].to_vec()), Err(Error::Truncated)),
            "cut after {cut} bytes"
        );
    }
}

/// A reader that hands out one byte per call, like a slow socket.
struct Trickle(Cursor<Vec<u8>>);

impl Read for Trickle {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(1);
        self.0.read(&mut buf[..n])
    }
}

#[test]
fn frames_split_across_reads() {
    let message = Message::Hello(Hello::new(Role::Windows, "pc"));
    let mut reader = Trickle(Cursor::new(message.encode().unwrap()));
    assert_eq!(read_message(&mut reader).unwrap(), message);
}

#[test]
fn hello_checks() {
    let hello = Hello::new(Role::Windows, "payangar-pc");
    assert_eq!(hello.check(Role::Windows, Some("payangar-pc")), Ok(()));
    assert_eq!(hello.check(Role::Windows, None), Ok(()));
    assert_eq!(hello.check(Role::Windows, Some("PAYANGAR-PC")), Ok(()));
    assert!(matches!(
        hello.check(Role::Linux, None),
        Err(HelloError::Role { .. })
    ));
    assert!(matches!(
        hello.check(Role::Windows, Some("other")),
        Err(HelloError::Name { .. })
    ));
    let old = Hello {
        version: PROTOCOL_VERSION + 1,
        ..hello
    };
    assert!(matches!(
        old.check(Role::Windows, None),
        Err(HelloError::Version { .. })
    ));
}

#[test]
fn text_normalization() {
    assert_eq!(normalize_text("a\r\nb\rc\nd"), "a\nb\nc\nd");
    assert_eq!(to_crlf("a\nb\r\nc"), "a\r\nb\r\nc");
}

#[test]
fn text_goes_on_the_wire_with_lf() {
    let bytes = Message::ClipboardData(ClipboardContent::Text("a\r\nb\rc".into()))
        .encode()
        .unwrap();
    assert_eq!(&bytes[6..], b"a\nb\nc");
}

#[test]
fn hello_from_another_version_says_so_even_when_unreadable() {
    let payload = br#"{"version":2,"role":"linux","hostname":"x"}"#;
    match read(frame(message_type::HELLO, payload)) {
        Err(Error::InvalidPayload { message, reason }) => {
            assert_eq!(message, "Hello");
            assert!(reason.contains("version 2"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn fingerprint_ignores_line_endings_but_not_kind() {
    let lf = ClipboardContent::Text("a\nb".into());
    let crlf = ClipboardContent::Text("a\r\nb".into());
    let other = ClipboardContent::Text("a\nc".into());
    let png = ClipboardContent::Png(b"a\nb".to_vec());
    assert_eq!(lf.fingerprint(), crlf.fingerprint());
    assert_ne!(lf.fingerprint(), other.fingerprint());
    assert_ne!(lf.fingerprint(), png.fingerprint());
}

#[test]
fn debug_never_shows_content() {
    let shown = format!(
        "{:?}",
        Message::ClipboardData(ClipboardContent::Text("hunter2".into()))
    );
    assert!(!shown.contains("hunter2"), "{shown}");
    assert!(shown.contains("7 bytes"), "{shown}");
}

#[test]
fn debug_never_shows_audio() {
    let shown = format!("{:?}", Message::MicAudio(vec![7; MIC_FRAME_BYTES]));
    assert_eq!(shown, "MicAudio(1920 bytes)");
}
