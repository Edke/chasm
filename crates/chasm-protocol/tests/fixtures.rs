//! Wire fixtures: every file under `fixtures/` decodes through a real frame,
//! re-encodes to the same JSON, and together the files cover every variant
//! of the message enums.
//!
//! The fixtures are reviewed wire data, written by hand: a change that
//! alters the encoding of an existing message fails here.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use chasm_model::{ActionId, CanonicalEvent, ItemBody, ItemKind, Request};
use chasm_protocol::ctl;
use chasm_protocol::layout::{
    Axis, Binding, LayoutAction, Node, PlaceResource, Placed, Placement, Side,
};
use chasm_protocol::wire::{self, Error};
use chasm_protocol::{
    ActResult, Action, AttentionRank, AttentionReason, BusyReason, Checks, ClientKind, ClientMsg,
    Created, DaemonPhase, Disposition, FetchBody, FetchError, FetchReq, Harness, JobOwner, JobRole,
    Key, MemoryPressure, Op, OutboxStatus, PrState, QueuePlace, Refusal, Rejection, RemovedBranch,
    ResetReason, Review, Row, RunawayKind, SendMode, ServerMsg, SessionStatus, SnoozeUntil,
    StopState, TerminalKind, TerminalLifecycle, Topic, TopicSnapshot, WakeupCadence, WakeupEnd,
    WorktreeAgentState, WorktreeOpKind, WorktreeOpState, WorktreeStage, WorktreeUpstream, model,
};
use chasm_shim_protocol::framing::{read_frame, write_frame};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

fn fixture_dir(kind: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(kind)
}

fn fixtures(kind: &str) -> Vec<(String, String)> {
    let mut files: Vec<_> = fs::read_dir(fixture_dir(kind))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no {kind} fixtures");
    files
        .into_iter()
        .map(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            (name, fs::read_to_string(&p).unwrap())
        })
        .collect()
}

fn frame(payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    write_frame(&mut buf, payload).unwrap();
    buf
}

/// Decodes `text` from a frame, re-encodes it, and checks the JSON is
/// unchanged and decodes to the same value.
fn round_trip<T: wire::WireMsg + PartialEq + std::fmt::Debug>(name: &str, text: &str) -> T {
    let stream = frame(text.as_bytes());
    let mut r = stream.as_slice();
    let msg: T = wire::read(&mut r)
        .unwrap_or_else(|e| panic!("{name}: {e}"))
        .unwrap();
    assert!(
        wire::read::<T>(&mut r).unwrap().is_none(),
        "{name}: clean EOF"
    );

    let encoded = wire::encode(&msg).unwrap();
    let payload = read_frame(&mut encoded.as_slice()).unwrap().unwrap();
    let original: Value = serde_json::from_str(text).unwrap();
    let again: Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(again, original, "{name}: re-encoding changed the JSON");
    assert_eq!(wire::decode::<T>(&payload).unwrap(), msg, "{name}");
    msg
}

/// Every variant name of `T`, read from its derived `Deserialize`.
fn variants<T: DeserializeOwned>() -> &'static [&'static str] {
    use serde::de::{self, Visitor};
    use std::fmt;

    #[derive(Debug)]
    struct Found(&'static [&'static str]);
    impl fmt::Display for Found {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{:?}", self.0)
        }
    }
    impl std::error::Error for Found {}
    impl de::Error for Found {
        fn custom<M: fmt::Display>(msg: M) -> Self {
            panic!("not an enum: {msg}")
        }
    }

    struct Probe;
    impl<'de> de::Deserializer<'de> for Probe {
        type Error = Found;
        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Found> {
            panic!("not an enum")
        }
        fn deserialize_enum<V: Visitor<'de>>(
            self,
            _: &'static str,
            variants: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Found> {
            Err(Found(variants))
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map struct identifier ignored_any
        }
    }

    match T::deserialize(Probe) {
        Err(Found(v)) => v,
        Ok(_) => unreachable!(),
    }
}

/// Records every enum variant a value serializes, as `(enum, variant)`.
mod record {
    use std::collections::BTreeSet;
    use std::fmt;

    use serde::Serialize;
    use serde::ser;

    pub type Seen = BTreeSet<(&'static str, &'static str)>;

    #[derive(Debug)]
    pub struct Never;
    impl fmt::Display for Never {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("recording failed")
        }
    }
    impl std::error::Error for Never {}
    impl ser::Error for Never {
        fn custom<T: fmt::Display>(msg: T) -> Self {
            panic!("{msg}")
        }
    }

    pub struct Rec<'a>(pub &'a mut Seen);

    type R = Result<(), Never>;

    macro_rules! scalars {
        ($($f:ident: $t:ty),*) => { $(fn $f(self, _: $t) -> R { Ok(()) })* };
    }

    impl<'a, 'b> ser::Serializer for &'b mut Rec<'a> {
        type Ok = ();
        type Error = Never;
        type SerializeSeq = Self;
        type SerializeTuple = Self;
        type SerializeTupleStruct = Self;
        type SerializeTupleVariant = Self;
        type SerializeMap = Self;
        type SerializeStruct = Self;
        type SerializeStructVariant = Self;

        scalars!(serialize_bool: bool, serialize_i8: i8, serialize_i16: i16,
            serialize_i32: i32, serialize_i64: i64, serialize_u8: u8,
            serialize_u16: u16, serialize_u32: u32, serialize_u64: u64,
            serialize_f32: f32, serialize_f64: f64, serialize_char: char,
            serialize_str: &str, serialize_bytes: &[u8],
            serialize_unit_struct: &'static str);

        fn serialize_none(self) -> R {
            Ok(())
        }
        fn serialize_unit(self) -> R {
            Ok(())
        }
        fn serialize_some<T: ?Sized + Serialize>(self, v: &T) -> R {
            v.serialize(self)
        }
        fn serialize_newtype_struct<T: ?Sized + Serialize>(self, _: &'static str, v: &T) -> R {
            v.serialize(self)
        }
        fn serialize_unit_variant(self, name: &'static str, _: u32, var: &'static str) -> R {
            self.0.insert((name, var));
            Ok(())
        }
        fn serialize_newtype_variant<T: ?Sized + Serialize>(
            self,
            name: &'static str,
            _: u32,
            var: &'static str,
            v: &T,
        ) -> R {
            self.0.insert((name, var));
            v.serialize(self)
        }
        fn serialize_tuple_variant(
            self,
            name: &'static str,
            _: u32,
            var: &'static str,
            _: usize,
        ) -> Result<Self, Never> {
            self.0.insert((name, var));
            Ok(self)
        }
        fn serialize_struct_variant(
            self,
            name: &'static str,
            _: u32,
            var: &'static str,
            _: usize,
        ) -> Result<Self, Never> {
            self.0.insert((name, var));
            Ok(self)
        }
        fn serialize_seq(self, _: Option<usize>) -> Result<Self, Never> {
            Ok(self)
        }
        fn serialize_tuple(self, _: usize) -> Result<Self, Never> {
            Ok(self)
        }
        fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self, Never> {
            Ok(self)
        }
        fn serialize_map(self, _: Option<usize>) -> Result<Self, Never> {
            Ok(self)
        }
        fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self, Never> {
            Ok(self)
        }
    }

    macro_rules! compound {
        ($($tr:ident :: $f:ident ($($k:ident),*)),*) => {$(
            impl ser::$tr for &mut Rec<'_> {
                type Ok = ();
                type Error = Never;
                fn $f<T: ?Sized + Serialize>(&mut self, $($k: &'static str,)* v: &T) -> R {
                    $(let _ = $k;)*
                    v.serialize(&mut **self)
                }
                fn end(self) -> R {
                    Ok(())
                }
            }
        )*};
    }
    compound!(
        SerializeSeq::serialize_element(),
        SerializeTuple::serialize_element(),
        SerializeTupleStruct::serialize_field(),
        SerializeTupleVariant::serialize_field(),
        SerializeStruct::serialize_field(key),
        SerializeStructVariant::serialize_field(key)
    );

    impl ser::SerializeMap for &mut Rec<'_> {
        type Ok = ();
        type Error = Never;
        fn serialize_key<T: ?Sized + Serialize>(&mut self, k: &T) -> R {
            k.serialize(&mut **self)
        }
        fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> R {
            v.serialize(&mut **self)
        }
        fn end(self) -> R {
            Ok(())
        }
    }
}

#[test]
fn fixtures_cover_every_variant() {
    let mut seen = record::Seen::new();
    let mut rec = record::Rec(&mut seen);
    for (name, text) in fixtures("client") {
        round_trip::<ClientMsg>(&name, &text)
            .serialize(&mut rec)
            .unwrap();
    }
    for (name, text) in fixtures("server") {
        round_trip::<ServerMsg>(&name, &text)
            .serialize(&mut rec)
            .unwrap();
    }
    for (name, text) in fixtures("event") {
        round_trip::<CanonicalEvent>(&name, &text)
            .serialize(&mut rec)
            .unwrap();
    }

    let enums: BTreeMap<&str, &[&str]> = BTreeMap::from([
        ("ClientMsg", variants::<ClientMsg>()),
        ("ServerMsg", variants::<ServerMsg>()),
        ("Topic", variants::<Topic>()),
        ("TopicSnapshot", variants::<TopicSnapshot>()),
        ("Op", variants::<Op>()),
        ("Row", variants::<Row>()),
        ("Key", variants::<Key>()),
        ("Action", variants::<Action>()),
        (
            "ProjectCloseActivity",
            variants::<chasm_protocol::ProjectCloseActivity>(),
        ),
        ("ActResult", variants::<ActResult>()),
        ("Rejection", variants::<Rejection>()),
        ("Availability", variants::<chasm_protocol::Availability>()),
        ("Preset", variants::<chasm_protocol::Preset>()),
        ("FetchReq", variants::<FetchReq>()),
        ("CiCommand", variants::<chasm_protocol::CiCommand>()),
        ("CiTarget", variants::<chasm_protocol::CiTarget>()),
        (
            "Decision",
            variants::<chasm_protocol::interaction::Decision>(),
        ),
        ("Kind", variants::<chasm_protocol::interaction::Kind>()),
        ("FetchBody", variants::<FetchBody>()),
        ("CanonicalEvent", variants::<CanonicalEvent>()),
        ("ItemBody", variants::<ItemBody>()),
        ("ItemKind", variants::<ItemKind>()),
        ("Attachment", variants::<model::Attachment>()),
        ("Request", variants::<Request>()),
        ("AlwaysOffer", variants::<model::AlwaysOffer>()),
        ("Refusal", variants::<Refusal>()),
        ("ResetReason", variants::<ResetReason>()),
        ("Created", variants::<Created>()),
        ("Disposition", variants::<Disposition>()),
        ("SnoozeUntil", variants::<SnoozeUntil>()),
        ("BusyReason", variants::<BusyReason>()),
        ("StopState", variants::<StopState>()),
        ("FetchError", variants::<FetchError>()),
        ("Harness", variants::<Harness>()),
        ("SessionStatus", variants::<SessionStatus>()),
        ("DaemonPhase", variants::<DaemonPhase>()),
        ("WorktreeStage", variants::<WorktreeStage>()),
        ("RemovedBranch", variants::<RemovedBranch>()),
        ("WorktreeUpstream", variants::<WorktreeUpstream>()),
        ("WorktreeAgentState", variants::<WorktreeAgentState>()),
        ("WorktreeOpKind", variants::<WorktreeOpKind>()),
        ("SetupStage", variants::<chasm_protocol::SetupStage>()),
        ("WorktreeOpState", variants::<WorktreeOpState>()),
        ("OutboxStatus", variants::<OutboxStatus>()),
        ("AttentionRank", variants::<AttentionRank>()),
        ("AttentionReason", variants::<AttentionReason>()),
        ("TurnCause", variants::<model::TurnCause>()),
        ("Resolution", variants::<model::Resolution>()),
        ("RunOutcome", variants::<model::RunOutcome>()),
        ("RewoundFiles", variants::<model::RewoundFiles>()),
        ("RewindFiles", variants::<chasm_protocol::RewindFiles>()),
        ("FileFact", variants::<chasm_protocol::FileFact>()),
        ("ChangeScope", variants::<chasm_protocol::ChangeScope>()),
        ("GitAct", variants::<chasm_protocol::GitAct>()),
        ("Discard", variants::<chasm_protocol::Discard>()),
        ("GitDone", variants::<chasm_protocol::GitDone>()),
        ("Returned", variants::<chasm_protocol::Returned>()),
        ("GitRefused", variants::<chasm_protocol::GitRefused>()),
        ("PushRefused", variants::<chasm_protocol::PushRefused>()),
        ("UpdateRefused", variants::<chasm_protocol::UpdateRefused>()),
        ("FilePatch", variants::<chasm_protocol::FilePatch>()),
        ("TurnOutcome", variants::<model::TurnOutcome>()),
        ("Handshake", variants::<model::Handshake>()),
        ("TodoOp", variants::<model::TodoOp>()),
        ("Notice", variants::<model::Notice>()),
        ("ResetCause", variants::<model::ResetCause>()),
        ("CommandKind", variants::<model::CommandKind>()),
        ("CommandSource", variants::<model::CommandSource>()),
        ("Severity", variants::<model::config::Severity>()),
        ("Source", variants::<model::config::Source>()),
        ("Lock", variants::<model::config::Lock>()),
        ("KeyBinding", variants::<model::config::KeyBinding>()),
        ("Dim", variants::<model::config::Dim>()),
        ("Dir", variants::<model::config::Dir>()),
        ("Paste", variants::<model::config::Paste>()),
        ("SizeSpec", variants::<model::config::SizeSpec>()),
        // `Worktree`, the default, is left out of `Interaction`.
        ("PopupScope", &["Global"][..]),
        ("ToolKind", variants::<model::ToolKind>()),
        ("ToolOutcome", variants::<model::ToolOutcome>()),
        ("SpoolFile", variants::<model::SpoolFile>()),
        ("TaskKind", variants::<model::TaskKind>()),
        ("TaskStatus", variants::<model::TaskStatus>()),
        ("SubagentOutcome", variants::<model::SubagentOutcome>()),
        ("StepKind", variants::<model::StepKind>()),
        ("StepState", variants::<model::StepState>()),
        ("TodoStatus", variants::<model::TodoStatus>()),
        ("ApprovalMode", variants::<model::ApprovalMode>()),
        ("AgentMode", variants::<model::AgentMode>()),
        ("RunState", variants::<model::RunState>()),
        ("TurnState", variants::<model::TurnState>()),
        ("WorkClock", variants::<model::WorkClock>()),
        ("TurnClock", variants::<chasm_protocol::TurnClock>()),
        ("Delta", variants::<model::Delta>()),
        ("ScopeId", variants::<model::ScopeId>()),
        ("InterruptReason", variants::<model::InterruptReason>()),
        ("ItemStatus", variants::<model::ItemStatus>()),
        ("ClientKind", variants::<ClientKind>()),
        ("SendMode", variants::<SendMode>()),
        ("QueuePlace", variants::<QueuePlace>()),
        ("MoveTarget", variants::<chasm_protocol::MoveTarget>()),
        ("SidebarPlace", variants::<chasm_protocol::SidebarPlace>()),
        ("TerminalKind", variants::<TerminalKind>()),
        ("TerminalLifecycle", variants::<TerminalLifecycle>()),
        ("LayoutAction", variants::<LayoutAction>()),
        ("PaneEdit", variants::<chasm_protocol::layout::PaneEdit>()),
        ("PlaceResource", variants::<PlaceResource>()),
        ("Placement", variants::<Placement>()),
        ("Placed", variants::<Placed>()),
        ("Axis", variants::<Axis>()),
        ("Side", variants::<Side>()),
        ("Direction", variants::<chasm_protocol::layout::Direction>()),
        ("Binding", variants::<Binding>()),
        ("Node", variants::<Node>()),
        ("ProjectIcon", variants::<chasm_protocol::ProjectIcon>()),
        ("PrState", variants::<PrState>()),
        ("PrHead", variants::<chasm_protocol::PrHead>()),
        ("RemovalPolicy", variants::<chasm_protocol::RemovalPolicy>()),
        ("Hold", variants::<chasm_protocol::Hold>()),
        ("CleanupReason", variants::<chasm_protocol::CleanupReason>()),
        ("RemovalReason", variants::<chasm_protocol::RemovalReason>()),
        ("Checks", variants::<Checks>()),
        ("Review", variants::<Review>()),
        ("PromptSource", variants::<model::PromptSource>()),
        ("ChasmSource", variants::<model::ChasmSource>()),
        ("EarlierRun", variants::<model::EarlierRun>()),
        (
            "AutomationOutcome",
            variants::<chasm_protocol::AutomationOutcome>(),
        ),
        (
            "AutomationPause",
            variants::<chasm_protocol::AutomationPause>(),
        ),
        (
            "AutomationLate",
            variants::<chasm_protocol::AutomationLate>(),
        ),
        (
            "AutomationNoticeKind",
            variants::<chasm_protocol::AutomationNoticeKind>(),
        ),
        (
            "AutomationPlace",
            variants::<chasm_protocol::AutomationPlace>(),
        ),
        (
            "AutomationLeft",
            variants::<chasm_protocol::AutomationLeft>(),
        ),
        (
            "AutomationHold",
            variants::<chasm_protocol::AutomationHold>(),
        ),
        ("WakeupCadence", variants::<WakeupCadence>()),
        ("WakeupEnd", variants::<WakeupEnd>()),
        ("WatchTrigger", variants::<chasm_protocol::WatchTrigger>()),
        ("WatchLifetime", variants::<chasm_protocol::WatchLifetime>()),
        ("WatchKeyRule", variants::<chasm_protocol::WatchKeyRule>()),
        // `Json`, the default, is never written.
        ("WatchOutput", &["Text"][..]),
        ("WatchState", variants::<chasm_protocol::WatchState>()),
        ("WatchPause", variants::<chasm_protocol::WatchPause>()),
        ("WatchEnd", variants::<chasm_protocol::WatchEnd>()),
        ("WatchStage", variants::<chasm_protocol::WatchStage>()),
        (
            "WatchRunOutcome",
            variants::<chasm_protocol::WatchRunOutcome>(),
        ),
        ("WatchScope", variants::<chasm_protocol::WatchScope>()),
        ("MergeState", variants::<chasm_protocol::MergeState>()),
        ("MergeFailed", variants::<chasm_protocol::MergeFailed>()),
        ("JobOwner", variants::<JobOwner>()),
        ("JobRole", variants::<JobRole>()),
        ("MemoryPressure", variants::<MemoryPressure>()),
        (
            "DevicePlatform",
            variants::<chasm_protocol::DevicePlatform>(),
        ),
        ("DevicePhase", variants::<chasm_protocol::DevicePhase>()),
        ("DeviceWait", variants::<chasm_protocol::DeviceWait>()),
        ("DeviceStep", variants::<chasm_protocol::DeviceStep>()),
        ("DeviceLink", variants::<chasm_protocol::DeviceLink>()),
        ("DeviceControl", variants::<chasm_protocol::DeviceControl>()),
        (
            "DeviceBaseState",
            variants::<chasm_protocol::DeviceBaseState>(),
        ),
        ("DeviceCommand", variants::<chasm_protocol::DeviceCommand>()),
        ("DeviceVerb", variants::<chasm_protocol::DeviceVerb>()),
        ("DeviceInput", variants::<chasm_protocol::DeviceInput>()),
        ("DeviceSide", variants::<chasm_protocol::DeviceSide>()),
        ("DeviceTurn", variants::<chasm_protocol::DeviceTurn>()),
        ("DeviceExpect", variants::<chasm_protocol::DeviceExpect>()),
        ("DeviceOutcome", variants::<chasm_protocol::DeviceOutcome>()),
        (
            "SourceCertainty",
            variants::<chasm_protocol::SourceCertainty>(),
        ),
        ("RunawayKind", variants::<RunawayKind>()),
        (
            "StatusItemState",
            variants::<chasm_protocol::StatusItemState>(),
        ),
        ("ReviewFailure", variants::<chasm_protocol::ReviewFailure>()),
        ("ReviewSide", variants::<chasm_protocol::ReviewSide>()),
        ("ThreadOn", variants::<chasm_protocol::ThreadOn>()),
        ("ThreadState", variants::<chasm_protocol::ThreadState>()),
        ("Place", variants::<chasm_protocol::Place>()),
        ("Unplaced", variants::<chasm_protocol::Unplaced>()),
        ("StatusItemAct", variants::<chasm_protocol::StatusItemAct>()),
        ("BarMove", variants::<model::config::BarMove>()),
        ("BarSide", variants::<model::config::BarSide>()),
        ("Shape", variants::<model::status_bar::Shape>()),
        ("Art", variants::<model::status_bar::Art>()),
        // `Area` and `Start`, the defaults, are never written.
        ("GraphStyle", &["Line", "Bars"][..]),
        ("Align", &["Center", "End"][..]),
        ("GoalChange", variants::<model::GoalChange>()),
        ("GoalStatus", variants::<model::GoalStatus>()),
        (
            "SecretRequest",
            variants::<chasm_protocol::secret::Request>(),
        ),
        ("SecretReply", variants::<chasm_protocol::secret::Reply>()),
        ("CtlRequest", variants::<ctl::Request>()),
        (
            "BrowserCommand",
            variants::<chasm_protocol::BrowserCommand>(),
        ),
        ("PageSight", variants::<chasm_protocol::PageSight>()),
        ("MachineAsk", variants::<chasm_protocol::MachineAsk>()),
        ("MachineAnswer", variants::<chasm_protocol::MachineAnswer>()),
        ("CtlResponse", variants::<ctl::Response>()),
        ("CtlRunState", variants::<ctl::RunState>()),
        ("Phase", variants::<ctl::Phase>()),
        ("Check", variants::<ctl::Check>()),
        ("StopRequested", variants::<ctl::StopRequested>()),
        ("IntentStatus", variants::<ctl::IntentStatus>()),
        ("ProfilePlaced", variants::<ctl::ProfilePlaced>()),
        ("ShimKind", variants::<chasm_shim_protocol::ShimKind>()),
        ("GithubLevel", variants::<model::config::GithubLevel>()),
        ("Involves", variants::<chasm_protocol::Involves>()),
        ("LaunchTarget", variants::<chasm_protocol::LaunchTarget>()),
        ("LaunchStatus", variants::<chasm_protocol::LaunchStatus>()),
        (
            "RemoteActivityKind",
            variants::<chasm_protocol::RemoteActivityKind>(),
        ),
        (
            "CheckoutValidation",
            variants::<chasm_protocol::CheckoutValidation>(),
        ),
        // `Ordinary` is the default, which is left out.
        ("SessionRole", &["SideChat", "AutomationRun"][..]),
        ("ReportKind", variants::<chasm_protocol::ReportKind>()),
        ("ProjectKind", variants::<chasm_protocol::ProjectKind>()),
        (
            "TransferAction",
            variants::<chasm_protocol::TransferAction>(),
        ),
        (
            "TransferCreated",
            variants::<chasm_protocol::TransferCreated>(),
        ),
        ("TransferFetch", variants::<chasm_protocol::TransferFetch>()),
        (
            "TransferFetchBody",
            variants::<chasm_protocol::TransferFetchBody>(),
        ),
        (
            "TransferDirection",
            variants::<chasm_protocol::TransferDirection>(),
        ),
        ("TransferState", variants::<chasm_protocol::TransferState>()),
        ("TransferMode", variants::<chasm_protocol::TransferMode>()),
        (
            "TransferErrorCode",
            variants::<chasm_protocol::TransferErrorCode>(),
        ),
        ("AnsweredBy", variants::<chasm_protocol::AnsweredBy>()),
        ("UsageRange", variants::<chasm_protocol::UsageRange>()),
        ("Result", &["Ok", "Err"][..]),
    ]);
    let unlisted: Vec<_> = seen
        .iter()
        .filter(|(e, _)| !enums.contains_key(e))
        .collect();
    assert!(
        unlisted.is_empty(),
        "enums missing from this list: {unlisted:?}"
    );
    let missing: Vec<_> = enums
        .iter()
        .flat_map(|(e, vs)| vs.iter().map(move |v| (*e, *v)))
        .filter(|ev| !seen.contains(ev))
        .collect();
    assert!(
        missing.is_empty(),
        "variants without a fixture: {missing:?}"
    );
}

fn read(kind: &str, name: &str) -> String {
    fs::read_to_string(fixture_dir(kind).join(format!("{name}.json"))).unwrap()
}

fn value(kind: &str, name: &str) -> Value {
    serde_json::from_str(&read(kind, name)).unwrap()
}

fn decode_value<T: wire::WireMsg>(v: &Value) -> Result<T, Error> {
    wire::read::<T>(&mut frame(&serde_json::to_vec(v).unwrap()).as_slice()).map(Option::unwrap)
}

#[test]
fn unknown_fields_are_ignored() {
    let cases: &[(&str, &str, &[&str])] = &[
        ("server", "welcome", &["Welcome"]),
        (
            "server",
            "snapshot-timeline",
            &["Snapshot", "body", "Timeline", "rows", "0", "item"],
        ),
        (
            "server",
            "snapshot-live-blocking-request",
            &["Snapshot", "body", "Live", "live", "state"],
        ),
        (
            "server",
            "delta-index",
            &["Delta", "ops", "0", "Upsert", "Session"],
        ),
        (
            "server",
            "delta-terminal",
            &["Delta", "ops", "0", "Upsert", "Terminal"],
        ),
        (
            "server",
            "delta-terminal",
            &["Delta", "ops", "0", "Upsert", "Terminal", "worktree"],
        ),
        (
            "server",
            "ack-draft-conflict",
            &["Ack", "result", "Rejected", "reason", "DraftConflict"],
        ),
        (
            "server",
            "snapshot-workspace-layout",
            &["Snapshot", "body", "Workspace"],
        ),
        (
            "server",
            "snapshot-workspace-layout",
            &[
                "Snapshot",
                "body",
                "Workspace",
                "rows",
                "0",
                "WorktreeLayout",
                "windows",
                "0",
                "root",
                "Split",
            ],
        ),
        (
            "server",
            "delta-workspace-layout",
            &["Delta", "ops", "2", "Upsert", "WorkspaceSelection"],
        ),
        (
            "server",
            "ack-layout-placed-terminal",
            &["Ack", "result", "Done", "created", "Placed"],
        ),
        (
            "client",
            "act-layout-place-command-split",
            &["Act", "action", "Layout", "Place", "at", "Split"],
        ),
        ("client", "act-send-queue", &["Act", "action", "Send"]),
        ("client", "hello", &["Hello"]),
        (
            "event",
            "run-ended-exited",
            &["RunEnded", "outcome", "Exited"],
        ),
    ];
    for (kind, name, path) in cases {
        let original = value(kind, name);
        let mut extended = original.clone();
        let mut target = &mut extended;
        for step in *path {
            target = match step.parse::<usize>() {
                Ok(i) => &mut target[i],
                Err(_) => &mut target[*step],
            };
        }
        target
            .as_object_mut()
            .unwrap_or_else(|| panic!("{name}: {path:?} is not an object"))
            .insert(
                "added_later".into(),
                serde_json::json!({"nested": [1, "x"]}),
            );

        let check = |v: &Value| match *kind {
            "client" => serde_json::to_value(decode_value::<ClientMsg>(v).unwrap()).unwrap(),
            "server" => serde_json::to_value(decode_value::<ServerMsg>(v).unwrap()).unwrap(),
            _ => serde_json::to_value(decode_value::<CanonicalEvent>(v).unwrap()).unwrap(),
        };
        assert_ne!(extended, original, "{name}");
        assert_eq!(
            check(&extended),
            original,
            "{name}: unknown field not ignored"
        );
    }
}

#[test]
fn defaulted_fields_may_be_absent() {
    // An older peer's encoding, without the optional and defaulted fields.
    let mut v = value("server", "snapshot-index");
    let rows = v["Snapshot"]["body"]["Index"]["rows"]
        .as_array_mut()
        .unwrap();
    for row in rows.iter_mut() {
        let (_, record) = row.as_object_mut().unwrap().iter_mut().next().unwrap();
        let record = record.as_object_mut().unwrap();
        for field in [
            "unseen",
            "completed",
            "queued",
            "draft_preview",
            "title",
            "attention",
            "open_request",
            "main",
            "locked",
            "prunable",
            "branch",
            "head",
            "role",
        ] {
            record.remove(field);
        }
    }
    let ServerMsg::Snapshot {
        body: TopicSnapshot::Index { rows },
        ..
    } = decode_value::<ServerMsg>(&v).unwrap()
    else {
        panic!()
    };
    let Some(Row::Session(s)) = rows.iter().find(|r| matches!(r, Row::Session(_))) else {
        panic!()
    };
    assert!(!s.unseen && !s.completed && s.queued == 0 && s.title.is_none());
    assert!(rows.iter().all(|r| match r {
        Row::Session(s) => s.role.is_ordinary(),
        _ => true,
    }));

    let mut v = value("server", "snapshot-index-terminals");
    let rows = v["Snapshot"]["body"]["Index"]["rows"]
        .as_array_mut()
        .unwrap();
    for row in rows.iter_mut() {
        let Some(t) = row.get_mut("Terminal") else {
            continue;
        };
        let t = t.as_object_mut().unwrap();
        for field in ["title", "cwd", "foreground", "bell_seq", "last_command"] {
            t.remove(field);
        }
        if let Some(exited) = t["lifecycle"].get_mut("Exited") {
            *exited = serde_json::json!({});
        }
    }
    let ServerMsg::Snapshot {
        body: TopicSnapshot::Index { rows },
        ..
    } = decode_value::<ServerMsg>(&v).unwrap()
    else {
        panic!()
    };
    for row in &rows {
        if let Row::Terminal(t) = row {
            assert!(t.title.is_none() && t.cwd.is_none() && t.foreground.is_none());
            assert_eq!(t.bell_seq, 0);
            assert!(t.last_command.is_none());
            if let TerminalLifecycle::Exited { status, signal } = &t.lifecycle {
                assert!(status.is_none() && signal.is_none());
            }
        }
    }

    let mut live = value("server", "snapshot-live-new-session");
    let snap = &mut live["Snapshot"]["body"]["Live"]["live"];
    for field in ["queued", "outbox"] {
        snap.as_object_mut().unwrap().remove(field);
    }
    *snap.get_mut("state").unwrap() = serde_json::json!({});
    decode_value::<ServerMsg>(&live).unwrap();
}

#[test]
fn unknown_variants_fail_without_breaking_the_stream() {
    let renamed = |kind: &str, name: &str, path: &[&str], from: &str| {
        let mut v = value(kind, name);
        let mut target = &mut v;
        for step in path {
            target = match step.parse::<usize>() {
                Ok(i) => &mut target[i],
                Err(_) => &mut target[*step],
            };
        }
        match target {
            Value::Object(o) => {
                let inner = o
                    .remove(from)
                    .unwrap_or_else(|| panic!("{name}: no {from}"));
                o.insert("AddedLater".into(), inner);
            }
            Value::String(s) => {
                assert_eq!(s, from, "{name}");
                *s = "AddedLater".into();
            }
            _ => panic!("{name}: {path:?}"),
        }
        v
    };
    let client = [
        renamed("client", "hello", &[], "Hello"),
        renamed("client", "act-approve", &["Act", "action"], "Approve"),
        renamed(
            "client",
            "act-send-queue",
            &["Act", "action", "Send", "mode"],
            "Queue",
        ),
        renamed(
            "client",
            "subscribe-index",
            &["Subscribe", "topic"],
            "Index",
        ),
    ];
    let server = [
        renamed("server", "daemon-ready", &[], "DaemonReady"),
        // An unknown op between known ones fails the whole delta.
        renamed(
            "server",
            "delta-partial-item",
            &["Delta", "ops", "1"],
            "Append",
        ),
        renamed(
            "server",
            "delta-index",
            &["Delta", "ops", "0", "Upsert"],
            "Session",
        ),
        renamed("server", "ack-done", &["Ack", "result"], "Done"),
        renamed(
            "server",
            "snapshot-timeline",
            &["Snapshot", "body", "Timeline", "rows", "0", "item", "body"],
            "UserMessage",
        ),
    ];
    let event = [renamed("event", "usage", &[], "Usage")];

    fn check<T: wire::WireMsg + std::fmt::Debug>(bad: &Value, next: &str) {
        let mut stream = frame(&serde_json::to_vec(bad).unwrap());
        stream.extend(frame(next.as_bytes()));
        let mut r = stream.as_slice();
        let err = wire::read::<T>(&mut r).unwrap_err();
        assert!(matches!(err, Error::Decode(_)), "{bad}: {err}");
        assert!(!err.is_fatal());
        assert!(wire::read::<T>(&mut r).unwrap().is_some(), "next frame");
    }
    for bad in &client {
        check::<ClientMsg>(bad, &read("client", "hello"));
    }
    for bad in &server {
        check::<ServerMsg>(bad, &read("server", "daemon-ready"));
    }
    for bad in &event {
        check::<CanonicalEvent>(bad, &read("event", "usage"));
    }
}

#[test]
fn action_ids_must_be_canonical() {
    let mut v = value("client", "act-approve");
    let id = v["Act"]["action_id"].as_str().unwrap().to_lowercase();
    v["Act"]["action_id"] = id.into();
    assert!(matches!(
        decode_value::<ClientMsg>(&v),
        Err(Error::Decode(_))
    ));
    let _: ActionId = "01JEB6Q9X1Y2Z3A4B5C6D7E8F9".parse().unwrap();
}

#[test]
fn routing_survives_an_unknown_body() {
    let mut act = value("client", "act-approve");
    let action = act["Act"]["action"].as_object_mut().unwrap();
    let inner = action.remove("Approve").unwrap();
    action.insert("AddedLater".into(), inner);
    let payload = serde_json::to_vec(&act).unwrap();
    assert!(wire::decode::<ClientMsg>(&payload).is_err());
    assert_eq!(
        wire::routing(&payload),
        Some(wire::Routing::Act {
            action_id: "01JEB6Q9X1Y2Z3A4B5C6D7E8F9".parse().unwrap()
        })
    );

    let mut ctl = value("client", "ctl-live");
    let request = ctl["Ctl"]["request"].as_object_mut().unwrap();
    let inner = request.remove("Live").unwrap();
    request.insert("AddedLater".into(), inner);
    let payload = serde_json::to_vec(&ctl).unwrap();
    assert!(wire::decode::<ClientMsg>(&payload).is_err());
    assert_eq!(
        wire::routing(&payload),
        Some(wire::Routing::Ctl {
            req: chasm_protocol::FetchId(3)
        })
    );

    let mut delta = value("server", "delta-partial-item");
    let op = delta["Delta"]["ops"][1].as_object_mut().unwrap();
    let inner = op.remove("Append").unwrap();
    op.insert("AddedLater".into(), inner);
    let stream = frame(&serde_json::to_vec(&delta).unwrap());
    let payload = wire::read_payload(&mut stream.as_slice()).unwrap().unwrap();
    assert!(wire::decode::<ServerMsg>(&payload).is_err());
    assert_eq!(
        wire::routing(&payload),
        Some(wire::Routing::Delta {
            sub: chasm_protocol::SubId(3)
        })
    );
    assert_eq!(
        wire::routing(read("server", "daemon-ready").as_bytes()),
        None
    );
}

#[test]
fn ratios_outside_their_range_fail_to_decode() {
    for (ratio, ok) in [
        (99, false),
        (100, true),
        (900, true),
        (901, false),
        (0, false),
    ] {
        let mut v = value("client", "act-layout-set-ratio");
        v["Act"]["action"]["Layout"]["SetRatio"]["ratio"] = ratio.into();
        assert_eq!(decode_value::<ClientMsg>(&v).is_ok(), ok, "{ratio}");
    }
}

/// The deepest tree the model admits still decodes inside a framed
/// snapshot, under the JSON decoder's nesting limit.
#[test]
fn the_deepest_tree_decodes_in_a_snapshot() {
    use chasm_protocol::layout::{LayoutRev, MAX_DEPTH, Ratio, Window, WorktreeLayout};
    use chasm_protocol::{DividerId, PaneId, WindowId, WorktreeRef};

    let id = |n: u128| ulid::Ulid(0x0300 + n);
    let mut root = Node::leaf(
        PaneId(id(0)),
        Binding::Terminal {
            terminal: model::TerminalId(id(0)),
        },
    );
    for n in 1..=MAX_DEPTH as u128 {
        root = Node::Split {
            divider: DividerId(id(n)),
            axis: if n.is_multiple_of(2) {
                Axis::LeftRight
            } else {
                Axis::TopBottom
            },
            ratio: Ratio::MIN,
            first: Box::new(Node::leaf(
                PaneId(id(n)),
                Binding::Terminal {
                    terminal: model::TerminalId(id(n)),
                },
            )),
            second: Box::new(root),
        };
    }
    assert_eq!(root.depth(), MAX_DEPTH);
    let layout = WorktreeLayout {
        worktree: WorktreeRef {
            project: chasm_protocol::ProjectId("p".into()),
            path: "/w".into(),
        },
        rev: LayoutRev(1),
        windows: vec![Window {
            id: WindowId(id(0)),
            name: None,
            root,
            selected: PaneId(id(0)),
            zoomed: true,
        }],
        active: Some(WindowId(id(0))),
        previous: None,
    };
    layout.validate().unwrap();
    let msg = ServerMsg::Snapshot {
        sub: chasm_protocol::SubId(1),
        seq: 0,
        body: TopicSnapshot::Workspace {
            ui_state: None,
            display: None,
            config: None,
            profile: None,
            sidebar_projects: vec![chasm_protocol::ProjectId("p".into())],
            rows: vec![Row::WorktreeLayout(layout)],
        },
    };
    let frame = wire::encode(&msg).unwrap();
    assert_eq!(
        wire::read::<ServerMsg>(&mut frame.as_slice()).unwrap(),
        Some(msg)
    );
}
