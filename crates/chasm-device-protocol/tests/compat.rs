//! What builds of different ages say to each other.

use chasm_device_protocol::journal::{Cursor, EndReason, Entry, Kinds, Record};
use chasm_device_protocol::*;
use chasm_shim_protocol::{encode_msg, framing};
use ciborium::Value;
use serde::Serialize;

fn actor() -> Actor {
    Actor::Agent {
        session: "s".into(),
        turn: Some("t".into()),
    }
}

fn payload(message: &impl Serialize) -> Vec<u8> {
    framing::encode_cbor_generic(message).unwrap()[framing::HEADER_LEN..].to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hello() -> Request {
    Request::Hello(Hello {
        protocol: 1,
        channel: "stable".into(),
        role: Role::Daemon,
        epoch: 3,
        device_id: "d".into(),
        run_id: "r".into(),
        features: Features::FRAMES,
    })
}

/// The bytes of the first version. A change here breaks running shims.
#[test]
fn the_first_version_is_frozen() {
    let touch = Request::Input {
        actor: Actor::User,
        event: InputEvent::Touch {
            finger: 1,
            phase: TouchPhase::Down,
            at: Point::new(1.5, 2.0),
            edge: None,
        },
    };
    let ended = Event::Ended {
        reason: EndReason::Shutdown,
    };
    let record = Record::new(7, 9, Entry::Lost { count: 2 });
    let text = |json: &str| json.to_owned();
    let shown = [
        diagnostic(&hello()),
        diagnostic(&touch),
        diagnostic(&Request::Shutdown {}),
        diagnostic(&ended),
        diagnostic(&record),
    ];
    assert_eq!(
        shown,
        [
            text(
                "{Hello: {protocol: 1, channel: stable, role: Daemon, epoch: 3, \
                 device_id: d, run_id: r, features: 1}}"
            ),
            text(
                "{Input: {actor: User, event: {Touch: {finger: 1, phase: Down, \
                 at: {x: 1.5, y: 2}}}}}"
            ),
            text("{Shutdown: {}}"),
            text("{Ended: {reason: Shutdown}}"),
            text("{seq: 7, t: 9, kind: 1, entry: {Lost: {count: 2}}}"),
        ]
    );
    assert_eq!(
        hex(&payload(&Request::Shutdown {})),
        "a16853687574646f776ea0"
    );
}

/// A message as text, by its encoded names and values.
fn diagnostic(message: &impl Serialize) -> String {
    fn show(value: &Value) -> String {
        match value {
            Value::Integer(i) => i128::from(*i).to_string(),
            Value::Float(f) => f.to_string(),
            Value::Text(text) => text.clone(),
            Value::Bool(b) => b.to_string(),
            Value::Null => "null".to_owned(),
            Value::Array(items) => {
                let items: Vec<_> = items.iter().map(show).collect();
                format!("[{}]", items.join(", "))
            }
            Value::Map(entries) => {
                let entries: Vec<_> = entries
                    .iter()
                    .map(|(k, v)| format!("{}: {}", show(k), show(v)))
                    .collect();
                format!("{{{}}}", entries.join(", "))
            }
            other => format!("{other:?}"),
        }
    }
    show(&Value::serialized(message).unwrap())
}

/// Gives every struct in `value` a field from the future.
fn extend(value: &mut Value) {
    match value {
        Value::Map(entries) => {
            entries.iter_mut().for_each(|(_, v)| extend(v));
            // A map of one entry is an enum's variant.
            if entries.len() != 1 {
                entries.push((Value::Text("from_the_future".into()), Value::Bool(true)));
            }
        }
        Value::Array(items) => items.iter_mut().for_each(extend),
        _ => {}
    }
}

#[test]
fn fields_from_a_newer_build_are_passed_over() {
    let act = Request::Act(Box::new(Act {
        id: 1 << 100,
        actor: actor(),
        action: Action::Type {
            target: Some(Target::Element(ElementRef::default())),
            text: "x".into(),
            replace: true,
            secret: true,
        },
        expect: Some(Expectation::Appears(Selector::identifier("i"))),
        limit_ms: Some(1),
        step: Some(2),
    }));
    let step = Request::Step(Box::new(Step {
        id: 2,
        actor: actor(),
        part: StepPart::Ended {
            met: Some(true),
            not_done: None,
        },
    }));
    let mut state = DeviceState {
        control: Some(actor()),
        ..DeviceState::default()
    };
    state.capabilities.touch = Availability::Available;
    for request in [hello(), act, step] {
        let mut value = Value::serialized(&request).unwrap();
        extend(&mut value);
        assert_ne!(value, Value::serialized(&request).unwrap());
        let read: Request = framing::decode_msg(&payload(&value)).unwrap();
        assert_eq!(read, request);
    }
    let event = Event::State(Box::new(state));
    let mut value = Value::serialized(&event).unwrap();
    extend(&mut value);
    let read: Event = framing::decode_msg(&payload(&value)).unwrap();
    assert_eq!(read, event);
}

#[test]
fn what_an_older_build_leaves_out_has_a_meaning() {
    /// The least a peer of protocol 1 may send.
    #[derive(Serialize)]
    enum Old {
        State { power: Power },
    }
    let read: Event = framing::decode_msg(&payload(&Old::State { power: Power::On })).unwrap();
    let Event::State(state) = read else {
        panic!("{read:?}");
    };
    assert_eq!(state.power, Power::On);
    // Nothing is taken to work that wasn't said to.
    let Availability::Unavailable { why } = &state.capabilities.touch else {
        panic!("{state:?}");
    };
    assert_eq!(why, "not reported");
}

#[test]
fn a_record_from_a_newer_build_costs_only_itself() {
    #[derive(Serialize)]
    enum NewEntry {
        Folded { angle: u32 },
    }
    #[derive(Serialize)]
    struct NewRecord {
        seq: u64,
        t: u64,
        kind: u64,
        entry: NewEntry,
    }
    let mut frames = framing::encode_cbor_generic(&NewRecord {
        seq: 1,
        t: 10,
        kind: 1 << 40,
        entry: NewEntry::Folded { angle: 90 },
    })
    .unwrap();
    let known = Record::new(2, 20, Entry::Lost { count: 1 });
    frames.extend(encode_msg(&known).unwrap());
    let chunk = journal::Chunk {
        frames,
        next_seq: 3,
        end: true,
        gap: None,
    };
    let records = chunk.records().unwrap();
    assert_eq!((records[0].seq, records[0].t), (1, 10));
    assert_eq!(records[0].kind, Kinds(1 << 40));
    assert_eq!(records[0].entry, Entry::Unknown);
    assert_eq!(records[1], known);
    // Whoever asks for everything gets it too.
    assert!(Kinds::default().intersects(records[0].kind));
}

#[test]
fn a_gated_message_needs_its_feature() {
    let frames = Event::Frames { service: None };
    let mut out = Vec::new();
    let refused = write_gated(&mut out, Features::EMPTY, &frames).unwrap_err();
    assert!(matches!(refused, Error::NotNegotiated(Features::FRAMES)));
    assert!(!refused.is_fatal() && out.is_empty());
    write_gated(&mut out, Features::FRAMES, &frames).unwrap();
    assert_eq!(read_msg(&mut out.as_slice()).unwrap(), Some(frames));

    for request in [
        Request::Input {
            actor: Actor::User,
            event: InputEvent::Fold { to: Fold::Open },
        },
        Request::Act(Box::new(Act {
            id: 1,
            actor: actor(),
            action: Action::Fold { to: Fold::Closed },
            expect: None,
            limit_ms: None,
            step: None,
        })),
        Request::Step(Box::new(Step {
            id: 2,
            actor: actor(),
            part: StepPart::Began {
                doing: Doing::Fold { to: Fold::Open },
            },
        })),
    ] {
        let mut out = Vec::new();
        let refused = write_gated(&mut out, Features::FRAMES, &request).unwrap_err();
        assert!(matches!(refused, Error::NotNegotiated(Features::FOLD)));
        assert!(!refused.is_fatal() && out.is_empty());
        write_gated(&mut out, Features::FOLD, &request).unwrap();
        assert_eq!(read_msg(&mut out.as_slice()).unwrap(), Some(request));
    }
}

/// The largest tree and result there can be still fit in a message.
#[test]
fn the_largest_messages_fit() {
    let long = || Some("ü".repeat(3000));
    let node = |id| Node {
        element: ElementRef {
            id,
            class: long().unwrap(),
            identifier: long(),
            label: long(),
        },
        kind: long().unwrap(),
        parent: Some(0),
        value: long(),
        placeholder: long(),
        frame: Rect {
            x: 0.1,
            y: 0.1,
            width: 0.1,
            height: 0.1,
        },
        traits: Traits(u32::MAX),
    };
    let mut small = node(0);
    small.element = ElementRef::default();
    (small.value, small.placeholder) = (None, None);
    for nodes in [(0..60).map(node).collect::<Vec<_>>(), vec![small; 6000]] {
        let mut tree = UiTree {
            nodes: nodes.clone(),
            ..UiTree::default()
        };
        tree.bound();
        assert!(tree.truncated && !tree.nodes.is_empty());
        let mut out = Vec::new();
        let event = Event::Tree {
            req: 1,
            tree: Box::new(tree),
        };
        write_gated(&mut out, Features::EMPTY, &event).unwrap();

        let mut result = ActionResult {
            stop: Stop::Failed {
                error: long().unwrap(),
            },
            noisy: nodes.iter().map(|n| n.element.clone()).collect(),
            errors: vec![long().unwrap(); 100],
            unseen: vec![
                Unseen {
                    why: long().unwrap(),
                    ..Unseen::default()
                };
                100
            ],
            diff: TreeDiff {
                added: nodes.clone(),
                removed: nodes.clone(),
                changed: nodes
                    .iter()
                    .map(|n| Change {
                        before: n.clone(),
                        after: n.clone(),
                    })
                    .collect(),
                moved: nodes.iter().map(|n| n.element.clone()).collect(),
                truncated: false,
            },
            ..ActionResult::stopped(Stop::Settled, Delivered::All)
        };
        result.bound();
        assert!(result.diff.truncated);
        let mut out = Vec::new();
        let event = Event::ActDone {
            id: u128::MAX,
            result: Box::new(result),
        };
        write_gated(&mut out, Features::EMPTY, &event).unwrap();
        // With room for the record and chunk around it.
        assert!(out.len() < MAX_MESSAGE - (64 << 10), "{}", out.len());
    }
}

#[test]
fn typed_text_isnt_printed() {
    let request = Request::Input {
        actor: Actor::User,
        event: InputEvent::Text {
            text: "hunter2".into(),
        },
    };
    let service = FrameService {
        name: "secret-name".into(),
        version: 1,
    };
    let printed = format!("{request:?} {service:?} {:?}", Cursor::End);
    assert!(!printed.contains("hunter2") && !printed.contains("secret-name"));
}

#[test]
fn android_buttons_require_negotiation_in_both_requests() {
    for button in [Button::Back, Button::Recents] {
        for request in [
            Request::Input {
                actor: Actor::User,
                event: InputEvent::Button {
                    button,
                    phase: Press::Down,
                },
            },
            Request::Act(Box::new(Act {
                id: 1,
                actor: actor(),
                action: Action::Button { button },
                expect: None,
                limit_ms: None,
                step: None,
            })),
        ] {
            let mut out = Vec::new();
            assert!(matches!(
                write_gated(&mut out, Features::FRAMES, &request),
                Err(Error::NotNegotiated(Features::ANDROID_BUTTONS))
            ));
            assert!(out.is_empty());
            write_gated(&mut out, Features::ANDROID_BUTTONS, &request).unwrap();
            assert!(!out.is_empty());
        }
    }
}

#[test]
fn android_intent_persists_launch_identity_without_credentials() {
    use chasm_device_protocol::run::{BackendIntent, Intent};

    let intent = Intent {
        device_id: "d".into(),
        run_id: "r".into(),
        channel: "test".into(),
        backend: BackendIntent::AndroidEmulator {
            avd_name: "a".into(),
            avd_dir: "/avds/a.avd".into(),
            avd_home: "/avds".into(),
            sdk_root: "/sdk".into(),
            adb_serial: "emulator-5580".into(),
            adb_port: Some(15047),
            adb_server_pid: Some(456),
            adb_server_start_us: Some(789),
            grpc_port: 18655,
            pid: 123,
            start_us: 1234567890123456,
            launch_home: "/launch".into(),
        },
        limits: Default::default(),
        user_away_ms: 30000,
        fresh: true,
        locked: false,
        about: Default::default(),
    };
    let json = serde_json::to_string(&intent).unwrap();
    assert_eq!(serde_json::from_str::<Intent>(&json).unwrap(), intent);
    let mut old = serde_json::to_value(&intent).unwrap();
    let fields = old["backend"]["AndroidEmulator"].as_object_mut().unwrap();
    fields.remove("adb_server_pid");
    fields.remove("adb_server_start_us");
    let decoded: Intent = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), old);
}
