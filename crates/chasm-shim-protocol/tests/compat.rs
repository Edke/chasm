//! Peers from different builds must decode each other's messages when the
//! newer one has added optional fields.

#[allow(dead_code)]
mod legacy;
mod samples;

use chasm_shim_protocol::*;
use ciborium::Value;
use serde::{Deserialize, Serialize};

/// `Request` as a newer peer might define it, with an added optional field.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum NewerRequest {
    Hello {
        protocol: u16,
        channel: String,
        epoch: u64,
        role: Role,
        frames: bool,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        run_id: Option<String>,
        #[serde(default)]
        resume_token: Option<String>,
    },
}

#[test]
fn older_peer_ignores_added_field() {
    let mut stream = Vec::new();
    let newer = NewerRequest::Hello {
        protocol: PROTOCOL + 1,
        channel: "stable".into(),
        epoch: 9,
        role: Role::Controller,
        frames: true,
        session_id: Some("s1".into()),
        run_id: Some("r1".into()),
        resume_token: Some("token".into()),
    };
    write_msg(&mut stream, &newer).unwrap();
    let decoded: Request = read_msg(&mut stream.as_slice()).unwrap().unwrap();
    assert_eq!(
        decoded,
        Request::Hello {
            protocol: PROTOCOL + 1,
            channel: "stable".into(),
            epoch: 9,
            role: Role::Controller,
            frames: true,
            session_id: Some("s1".into()),
            run_id: Some("r1".into()),
            features: Features::EMPTY,
        }
    );
}

#[test]
fn newer_peer_defaults_missing_field() {
    let mut stream = Vec::new();
    let older = Request::Hello {
        protocol: PROTOCOL,
        channel: "stable".into(),
        epoch: 1,
        role: Role::Viewer,
        frames: true,
        session_id: None,
        run_id: None,
        features: Features::EMPTY,
    };
    write_msg(&mut stream, &older).unwrap();
    let decoded: NewerRequest = read_msg(&mut stream.as_slice()).unwrap().unwrap();
    assert_eq!(
        decoded,
        NewerRequest::Hello {
            protocol: PROTOCOL,
            channel: "stable".into(),
            epoch: 1,
            role: Role::Viewer,
            frames: true,
            session_id: None,
            run_id: None,
            resume_token: None,
        }
    );
}

/// Adds an unknown field to every struct map that has a `text` key, i.e.
/// every encoded `Cell`.
fn add_field_to_cells(v: &mut Value) {
    match v {
        Value::Map(entries) => {
            if entries.iter().any(|(k, _)| k.as_text() == Some("text")) {
                entries.push((
                    Value::Text("future".into()),
                    Value::Map(vec![(Value::Text("nested".into()), Value::Array(vec![]))]),
                ));
            }
            for (_, v) in entries {
                add_field_to_cells(v);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(add_field_to_cells),
        _ => {}
    }
}

#[test]
fn older_peer_ignores_added_field_nested_in_frame() {
    let frame = Event::Frame(Box::new(Frame {
        stream_gen: 1,
        rev: 1,
        full: true,
        size: (2, 1),
        cursor: Cursor {
            col: 0,
            row: 0,
            shape: CursorShape::Block,
            visible: true,
            blinking: false,
        },
        alt_screen: false,
        history_len: 0,
        history_start: 0,
        rows: vec![(
            0,
            Row {
                wrapped: false,
                cells: vec![Cell {
                    text: "a".into(),
                    width: Width::Single,
                    fg: Color::Indexed(1),
                    bg: Color::Named(NamedColor::Background),
                    underline: None,
                    flags: 0,
                    link: None,
                }],
            },
        )],
        shift: None,
        packed: None,
        palette: None,
        title: None,
        history_gen: None,
        modes: None,
        palette_resets: Vec::new(),
        default_colors: None,
        links: Vec::new(),
    }));

    let mut value = Value::serialized(&frame).unwrap();
    let before = value.clone();
    add_field_to_cells(&mut value);
    assert_ne!(value, before, "no cell map was found to extend");

    let mut stream = Vec::new();
    write_msg(&mut stream, &value).unwrap();
    let decoded: Event = read_msg(&mut stream.as_slice()).unwrap().unwrap();
    assert_eq!(decoded, frame);
}

/// `Event` as a newer peer might define it, with an added variant.
#[derive(Serialize)]
enum NewerEvent {
    Resynced { stream_gen: u64 },
}

#[test]
fn unknown_variant_is_a_non_fatal_decode_error() {
    let mut stream = Vec::new();
    write_msg(&mut stream, &NewerEvent::Resynced { stream_gen: 3 }).unwrap();
    write_msg(&mut stream, &Event::Effect(Effect::Bell)).unwrap();
    let mut r = stream.as_slice();
    let err = read_msg::<Event>(&mut r).unwrap_err();
    assert!(matches!(err, Error::Decode(_)) && !err.is_fatal(), "{err}");
    assert_eq!(read_msg(&mut r).unwrap(), Some(Event::Effect(Effect::Bell)));
}

/// `Hello` and `HelloAck` as sent before they carried a session ID.
#[derive(Serialize)]
enum OlderRequest {
    Hello {
        protocol: u16,
        channel: String,
        epoch: u64,
        role: Role,
        frames: bool,
    },
}

#[derive(Deserialize)]
enum OlderEvent {
    HelloAck { child_pid: i32, out_end: u64 },
}

#[test]
fn session_and_run_ids_are_optional_in_both_directions() {
    let mut stream = Vec::new();
    let older = OlderRequest::Hello {
        protocol: PROTOCOL,
        channel: "stable".into(),
        epoch: 3,
        role: Role::Controller,
        frames: false,
    };
    write_msg(&mut stream, &older).unwrap();
    let decoded: Request = read_msg(&mut stream.as_slice()).unwrap().unwrap();
    assert!(matches!(
        decoded,
        Request::Hello {
            session_id: None,
            run_id: None,
            epoch: 3,
            ..
        }
    ));

    let mut stream = Vec::new();
    let ack = Event::HelloAck {
        protocol: PROTOCOL,
        kind: ShimKind::Agent,
        build_id: "b".into(),
        child_pid: 42,
        pgid: 42,
        out_start: 0,
        out_end: 7,
        session_id: Some("s1".into()),
        run_id: Some("r1".into()),
        features: Features::EMPTY,
    };
    write_msg(&mut stream, &ack).unwrap();
    let OlderEvent::HelloAck { child_pid, out_end } =
        read_msg(&mut stream.as_slice()).unwrap().unwrap();
    assert_eq!((child_pid, out_end), (42, 7));
}

fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    let mut stream = Vec::new();
    write_msg(&mut stream, msg).unwrap();
    stream
}

fn decode<T: serde::de::DeserializeOwned>(stream: &[u8]) -> Result<T, Error> {
    read_msg(&mut &*stream).map(|m| m.expect("a message"))
}

/// `msg` as the other definition of it decodes it.
fn convert<T: Serialize, U: serde::de::DeserializeOwned>(msg: &T) -> U {
    decode(&encode(msg)).unwrap()
}

/// A message as a legacy peer sends it decodes with every new field at its
/// default, and encodes back to the same bytes, so defaults cost nothing on
/// the wire.
fn check_legacy<Old, New>(old: &Old) -> New
where
    Old: Serialize,
    New: Serialize + serde::de::DeserializeOwned,
{
    let new: New = convert(old);
    assert_eq!(encode(&new), encode(old));
    new
}

/// Sends `msg` through the gate with no features negotiated and with the
/// ones it needs. Without them nothing is written; with them, or if it
/// needs none, a legacy peer decodes it only if it needs none.
fn check_gate<New, Old>(msg: &New)
where
    New: Gated + Serialize + std::fmt::Debug,
    Old: serde::de::DeserializeOwned + std::fmt::Debug,
{
    let required = msg.required_features();
    let mut out = Vec::new();
    let sent = write_gated(&mut out, Features::EMPTY, msg);
    if required.is_empty() {
        sent.unwrap();
        decode::<Old>(&out).unwrap_or_else(|e| panic!("legacy peer can't decode {msg:?}: {e}"));
    } else {
        let err = sent.unwrap_err();
        assert!(
            matches!(err, Error::NotNegotiated(f) if f == required) && !err.is_fatal(),
            "{msg:?}: {err}"
        );
        assert!(out.is_empty(), "{msg:?} was written");
        // The other features don't let it through either.
        let others = Features(Features::ALL.0 & !required.0);
        assert!(write_gated(&mut out, others, msg).is_err() && out.is_empty());
    }
    out.clear();
    write_gated(&mut out, required, msg).unwrap();
    assert_eq!(out, encode(msg));
}

#[test]
fn gate_never_sends_a_legacy_peer_what_it_cannot_read() {
    let mut gated = Features::EMPTY;
    for request in samples::requests() {
        check_gate::<_, legacy::Request>(&request);
        gated.0 |= request.required_features().0;
    }
    for event in samples::events() {
        check_gate::<_, legacy::Event>(&event);
        gated.0 |= event.required_features().0;
    }
    // Every feature gates at least one sample, so the sweep covers each,
    // but those that change what a message does rather than gate one.
    let behavioral = Features(
        Features::CLAIM_GEOMETRY.0 | Features::INTERACTIONS.0 | Features::PI_MCP.0,
    );
    assert_eq!(Features(gated.0 | behavioral.0), Features::ALL);
    assert!(gated.intersection(behavioral).is_empty());
}

/// Which feature each gated message needs, stated independently of
/// `required_features`.
#[test]
fn each_gated_message_needs_its_own_feature() {
    let key = |kind| InputEvent::Key {
        key: Key::Char("a".into()),
        mods: Mods::default(),
        text: None,
        kind,
        shifted_key: None,
        base_layout_key: None,
    };
    let frame = |full| {
        let Some(Event::Frame(frame)) = samples::events()
            .into_iter()
            .find(|e| matches!(e, Event::Frame(_)))
        else {
            unreachable!()
        };
        Event::Frame(Box::new(Frame {
            full,
            palette_resets: vec![3],
            ..*frame
        }))
    };
    let requests = [
        (Request::Input(key(KeyKind::Press)), Features::EMPTY),
        (Request::Input(key(KeyKind::Repeat)), Features::KEY_EVENTS),
        (Request::Input(key(KeyKind::Release)), Features::KEY_EVENTS),
        (
            Request::Input(InputEvent::ImeCommit { text: "x".into() }),
            Features::IME_COMMIT,
        ),
        (Request::Private(PrivateLine(vec![])), Features::PRIVATE_RPC),
        (Request::Frames { on: true }, Features::PAUSE_FRAMES),
        (
            Request::SendSignal {
                signal: chasm_core::os::Signal::Kill,
                foreground: None,
            },
            Features::SIGNALS,
        ),
        (Request::Find(FindQuery::default()), Features::FIND),
        (Request::Clear, Features::CLEAR),
        (
            Request::SignalForeground { sig: 2, pgid: 2 },
            Features::SIGNAL_FOREGROUND,
        ),
    ];
    let events = [
        (Event::Ownership { owned: true }, Features::OWNERSHIP),
        (Event::Private(PrivateLine(vec![])), Features::PRIVATE_RPC),
        (Event::Found(Found::default()), Features::FIND),
        (frame(false), Features::PALETTE_RESETS),
        (
            Event::Frame(Box::new(Frame {
                full: false,
                palette_resets: Vec::new(),
                shift: Some(RowShift {
                    top: 0,
                    bottom: 2,
                    delta: 1,
                }),
                ..frame_of(&frame(false))
            })),
            Features::PACKED_FRAMES,
        ),
        (
            Event::Frame(Box::new(Frame {
                palette_resets: Vec::new(),
                packed: Some(vec![0, 0, 0]),
                ..frame_of(&frame(true))
            })),
            Features::PACKED_FRAMES,
        ),
        // A full frame replaces the palette; its resets mean nothing.
        (frame(true), Features::EMPTY),
    ];
    for (msg, feature) in &requests {
        assert_eq!(msg.required_features(), *feature, "{msg:?}");
    }
    for (msg, feature) in &events {
        assert_eq!(msg.required_features(), *feature, "{msg:?}");
    }
}

#[test]
fn legacy_messages_decode_with_new_fields_at_their_defaults() {
    let hello: Request = check_legacy(&legacy::Request::Hello {
        protocol: 1,
        channel: "stable".into(),
        epoch: 2,
        role: legacy::Role::Controller,
        frames: false,
        session_id: Some("s1".into()),
        run_id: None,
    });
    assert!(matches!(
        hello,
        Request::Hello {
            features: Features::EMPTY,
            frames: false,
            ..
        }
    ));

    let ack: Event = check_legacy(&legacy::Event::HelloAck {
        protocol: 1,
        kind: legacy::ShimKind::Pty,
        build_id: "old".into(),
        child_pid: 7,
        pgid: 7,
        out_start: 0,
        out_end: 9,
        session_id: None,
        run_id: None,
    });
    assert!(matches!(
        ack,
        Event::HelloAck {
            features: Features::EMPTY,
            ..
        }
    ));

    let resize: Request = check_legacy(&legacy::Request::Resize { cols: 80, rows: 24 });
    assert_eq!(
        resize,
        Request::Resize {
            cols: 80,
            rows: 24,
            cell_width: 0,
            cell_height: 0,
        }
    );

    let rgb = |v| legacy::Rgb { r: v, g: v, b: v };
    let theme: Request = check_legacy(&legacy::Request::Input(legacy::InputEvent::Theme {
        fg: rgb(1),
        bg: rgb(2),
        cursor: rgb(3),
    }));
    assert!(matches!(
        theme,
        Request::Input(InputEvent::Theme { ansi: None, .. })
    ));

    let key: Request = check_legacy(&legacy::Request::Input(legacy::InputEvent::Key {
        key: legacy::Key::Char("a".into()),
        mods: legacy::Mods(legacy::Mods::CTRL),
        text: Some("a".into()),
    }));
    assert_eq!(
        key,
        Request::Input(InputEvent::key(
            Key::Char("a".into()),
            Mods(Mods::CTRL),
            Some("a".into())
        ))
    );

    let rows: Vec<legacy::Row> = convert(&samples::rows());
    let frame: Event = check_legacy(&legacy::Event::Frame(Box::new(legacy::Frame {
        stream_gen: 1,
        rev: 1,
        full: true,
        size: (4, 3),
        cursor: legacy::Cursor {
            col: 0,
            row: 0,
            shape: legacy::CursorShape::Block,
            visible: true,
        },
        alt_screen: false,
        history_len: 0,
        rows: (0..).zip(rows.clone()).collect(),
        palette: Some(vec![(1, legacy::Rgb { r: 1, g: 2, b: 3 })]),
        title: None,
        history_start: 0,
    })));
    let Event::Frame(frame) = frame else {
        panic!("{frame:?}");
    };
    assert_eq!(
        (
            frame.history_gen,
            frame.modes,
            frame.default_colors,
            frame.palette_resets.len(),
            frame.links.len()
        ),
        (None, None, None, 0, 0)
    );
    let screen = Screen::from_full(&frame).unwrap();
    assert_eq!(screen.modes, None);
    assert_eq!(screen.history_gen, None);
    assert_eq!(screen.default_colors, DefaultColors::default());
    assert!(screen.links.is_empty());

    let page: Event = check_legacy(&legacy::Event::Rows {
        from_abs_line: 5,
        evicted_before: 2,
        rows,
    });
    assert!(matches!(
        page,
        Event::Rows {
            history_gen: None,
            ref links,
            ..
        } if links.is_empty()
    ));
}

/// A new viewer and a shim from before negotiation, exchanging messages
/// as each side encodes them.
#[test]
fn new_viewer_keeps_to_the_legacy_subset_with_an_old_shim() {
    let offer = Features::ALL;
    let hello = Request::Hello {
        protocol: PROTOCOL,
        channel: "stable".into(),
        epoch: 0,
        role: Role::Viewer,
        frames: true,
        session_id: Some("s1".into()),
        run_id: Some("r1".into()),
        features: offer,
    };
    let seen: legacy::Request = decode(&encode(&hello)).unwrap();
    assert!(matches!(seen, legacy::Request::Hello { frames: true, .. }));

    let ack: Event = convert(&legacy::Event::HelloAck {
        protocol: 1,
        kind: legacy::ShimKind::Pty,
        build_id: "old".into(),
        child_pid: 7,
        pgid: 7,
        out_start: 0,
        out_end: 0,
        session_id: Some("s1".into()),
        run_id: Some("r1".into()),
    });
    let Event::HelloAck { features, .. } = ack else {
        panic!("{ack:?}");
    };
    let negotiated = offer.intersection(features);
    assert_eq!(negotiated, Features::EMPTY);

    let key = |kind| InputEvent::Key {
        key: Key::Char("a".into()),
        mods: Mods(Mods::SHIFT),
        text: Some("A".into()),
        kind,
        shifted_key: Some('A'),
        base_layout_key: Some('a'),
    };
    let mut out = Vec::new();
    for refused in [
        key(KeyKind::Release),
        key(KeyKind::Repeat),
        InputEvent::ImeCommit { text: "é".into() },
    ] {
        let err = write_gated(&mut out, negotiated, &Request::Input(refused)).unwrap_err();
        assert!(matches!(err, Error::NotNegotiated(_)), "{err}");
    }
    assert!(out.is_empty());
    // A press, alternates and all, reaches the old shim as the press it was.
    write_gated(&mut out, negotiated, &Request::Input(key(KeyKind::Press))).unwrap();
    assert_eq!(
        decode::<legacy::Request>(&out).unwrap(),
        legacy::Request::Input(legacy::InputEvent::Key {
            key: legacy::Key::Char("a".into()),
            mods: legacy::Mods(legacy::Mods::SHIFT),
            text: Some("A".into()),
        })
    );
}

/// An old controller's `Hello` reaches a new shim without features, and
/// what the shim then sends it decodes on the old controller.
#[test]
fn old_controller_attaches_to_a_new_shim() {
    let hello: Request = convert(&legacy::Request::Hello {
        protocol: 1,
        channel: "stable".into(),
        epoch: 4,
        role: legacy::Role::Controller,
        frames: false,
        session_id: Some("s1".into()),
        run_id: Some("r1".into()),
    });
    let Request::Hello { features, .. } = hello else {
        panic!("{hello:?}");
    };
    let negotiated = features.intersection(Features::ALL);
    let ack = Event::HelloAck {
        protocol: PROTOCOL,
        kind: ShimKind::Pty,
        build_id: "new".into(),
        child_pid: 7,
        pgid: 7,
        out_start: 0,
        out_end: 0,
        session_id: Some("s1".into()),
        run_id: Some("r1".into()),
        features: negotiated,
    };
    let mut out = Vec::new();
    write_gated(&mut out, negotiated, &ack).unwrap();
    for event in [
        Event::Ownership { owned: false },
        Event::Meta(Meta::Title("zsh".into())),
    ] {
        let _ = write_gated(&mut out, negotiated, &event);
    }
    let mut r = out.as_slice();
    assert!(matches!(
        read_msg::<legacy::Event>(&mut r).unwrap(),
        Some(legacy::Event::HelloAck { child_pid: 7, .. })
    ));
    assert_eq!(
        read_msg::<legacy::Event>(&mut r).unwrap(),
        Some(legacy::Event::Meta(legacy::Meta::Title("zsh".into())))
    );
    assert!(read_msg::<legacy::Event>(&mut r).unwrap().is_none());
}

fn frame_of(event: &Event) -> Frame {
    match event {
        Event::Frame(frame) => (**frame).clone(),
        _ => panic!("{event:?}"),
    }
}

/// A frame's packed rows decode into its rows, after any it carries
/// unpacked, and the decoded frame has nothing left packed.
#[test]
fn packed_rows_decode_into_rows() {
    let Some(Event::Frame(sample)) = samples::events()
        .into_iter()
        .find(|e| matches!(e, Event::Frame(f) if f.full))
    else {
        unreachable!()
    };
    let mut packed = Vec::new();
    packed::pack_rows(sample.rows[1..].iter().map(|(i, r)| (*i, r)), &mut packed);
    let wire = Event::Frame(Box::new(Frame {
        rows: sample.rows[..1].to_vec(),
        packed: Some(packed),
        ..(*sample).clone()
    }));
    let mut stream = Vec::new();
    write_gated(&mut stream, Features::PACKED_FRAMES, &wire).unwrap();
    // Smaller than the same rows as CBOR.
    let mut plain = Vec::new();
    write_msg(&mut plain, &Event::Frame(sample.clone())).unwrap();
    assert!(
        stream.len() < plain.len(),
        "{} >= {}",
        stream.len(),
        plain.len()
    );
    let decoded: Event = read_msg(&mut stream.as_slice()).unwrap().unwrap();
    assert_eq!(decoded, Event::Frame(sample));
}

/// Packed rows that don't decode fail the frame's decoding, which the
/// reader reports as a message it can skip.
#[test]
fn malformed_packed_rows_fail_the_frame() {
    let Some(Event::Frame(sample)) = samples::events()
        .into_iter()
        .find(|e| matches!(e, Event::Frame(_)))
    else {
        unreachable!()
    };
    let wire = Event::Frame(Box::new(Frame {
        packed: Some(vec![0, 0, 1, 0x7f]),
        ..*sample
    }));
    let mut stream = Vec::new();
    write_msg(&mut stream, &wire).unwrap();
    assert!(matches!(
        read_msg::<Event>(&mut stream.as_slice()),
        Err(Error::Decode(_))
    ));
}
