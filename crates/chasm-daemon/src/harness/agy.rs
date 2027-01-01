//! Antigravity's CLI over its ACP server, `agy acp`: JSON-RPC on the
//! shim's pipes. Nothing chasm writes is echoed, so the mapper reads chasm's
//! writes as evidence too ([`chasm_acp::AcpMapper`]).
//!
//! A run opens its agy session itself: once attached, the scheduler writes
//! `initialize`, then, once agy accepted chasm, `session/new`,
//! `session/resume`, or for a fork's first run `session/fork`
//! ([`HarnessDriver::handshake`]), carrying chasm's hint for agy's system
//! prompt when `initialize` says agy takes one. Each step is an outbox
//! intent of the run, so a chasmd that restarts in between writes it once.
//! Prompts and cancels name the session the run opened, so none goes out
//! before it is open. A run whose handshake fails is stopped.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chasm_acp::wire::{self, Id};
use chasm_agy::form;
use chasm_history::agy::LatestCall;
use chasm_model::PromptContent;
use chasm_model::{
    ActionId, AgentMode, Handshake, LiveState, ModelCall, Request, RunMapper, RunSeq, TaskId,
    TurnCause,
};
use rusqlite::Connection;

use super::acp;
use super::{
    Choice, ForkAt, HarnessDriver, Launch, Next, Observer, Reply, RunCtx, find_bin, rpc_id,
};
use crate::Shared;
use crate::resume::Check;
use crate::source::RunSource;

mod children;

pub(crate) struct Agy;

/// Whether agy takes `key` from chasmd's environment: its Gemini and
/// Google Cloud login and API settings. agy signs in through the keychain
/// otherwise.
pub(crate) fn inherits(key: &str) -> bool {
    key.starts_with("GEMINI_")
        || key.starts_with("GOOGLE_")
        || key.starts_with("AGY_")
        || key.starts_with("ANTIGRAVITY_")
}

impl HarnessDriver for Agy {
    fn argv(
        &self,
        env: &BTreeMap<String, String>,
        plugins: &crate::plugin::Plugins,
        launch: Launch<'_>,
    ) -> Result<Vec<String>, String> {
        let program = bin(env)?;
        let mut argv = vec![program];
        let guide = plugins.arg(&crate::plugin::AGY);
        argv.extend(chasm_agy::launch::args(
            !launch.ask_approvals,
            guide,
            plugins.texts_dir().display().to_string(),
        ));
        Ok(argv)
    }

    fn env(&self) -> &'static [(&'static str, &'static str)] {
        chasm_agy::launch::ENV
    }

    fn unavailable(&self, env: &BTreeMap<String, String>) -> Option<String> {
        bin(env)
            .err()
            .map(|e| format!("agy is not installed ({e})"))
    }

    fn inherits(&self, key: &str) -> bool {
        inherits(key)
    }

    /// `agy models`, which lists every model and thinking level the
    /// account offers without opening a session. agy lists its commands
    /// only in a session, so they are read off its files.
    fn command_probe(
        &self,
        env: &BTreeMap<String, String>,
        plugins: &crate::plugin::Plugins,
        cwd: &Path,
    ) -> Option<crate::slash::Probe> {
        use crate::slash::{Listing, Probe, Read};
        let guide = plugins.arg(&crate::plugin::AGY).map(PathBuf::from);
        let paths = crate::slash::disk::AgyPaths::new(env, cwd, guide);
        let commands = crate::slash::disk::agy(&paths);
        let fallback = commands.clone();
        let mut variants: Vec<(String, String)> = Vec::new();
        Some(Probe {
            args: vec!["models".to_owned()],
            own_args: true,
            input: Vec::new(),
            read: Box::new(move |line| match line {
                serde_json::Value::String(line) => {
                    if let Some((id, name)) = chasm_agy::models::parse_line(line) {
                        variants.push((id.to_owned(), name.to_owned()));
                    }
                    Read::More
                }
                serde_json::Value::Null if variants.is_empty() => {
                    Read::Failed("agy models listed none".to_owned())
                }
                serde_json::Value::Null => Read::Done(Listing {
                    commands: commands.clone(),
                    models: chasm_agy::models::group(
                        variants
                            .iter()
                            .map(|(id, name)| (id.as_str(), name.as_str())),
                    ),
                    started: Vec::new(),
                }),
                _ => Read::More,
            }),
            fallback: Box::new(move || fallback),
        })
    }

    fn command_sources(&self, env: &BTreeMap<String, String>, cwd: &Path) -> Vec<PathBuf> {
        crate::slash::disk::agy_sources(&crate::slash::disk::AgyPaths::new(env, cwd, None))
    }

    fn sync_markers(&self) -> Vec<String> {
        acp::sync_markers()
    }

    fn mapper(&self, run: RunSeq) -> Box<dyn RunMapper> {
        Box::new(chasm_agy::mapper(run))
    }

    fn tool_image(&self, line: &[u8], id: &str, index: usize) -> Option<Vec<u8>> {
        chasm_acp::tool_image(line, id, index)
    }

    fn tool_output(&self, line: &[u8], id: &str) -> Option<String> {
        chasm_acp::tool_output(line, id)
    }

    /// agy's sessions are UUIDs.
    fn valid_native_id(&self, id: &str) -> bool {
        valid_id(id)
    }

    fn handshake(&self, run: &RunCtx<'_>, live: &LiveState) -> Next {
        acp::handshake(run, live, valid_id, |stage, params| {
            if matches!(
                stage,
                Some(Handshake::Initialized {
                    appends_system_prompt: true
                })
            ) {
                params["_meta"] = chasm_agy::launch::system_prompt_meta(crate::skill::HINT);
            }
        })
    }

    fn refuses_unsupported(&self) -> bool {
        true
    }

    fn opens_sessions(&self) -> bool {
        true
    }

    /// agy can only fork a whole session, so a rewind opens a new one.
    fn rewind_point(
        &self,
        _shared: &Shared,
        _session: &str,
        _native: &str,
        _prompt: &super::Prompt<'_>,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn rewinds_afresh(&self) -> bool {
        true
    }

    fn prompt(
        &self,
        intent: &str,
        action: ActionId,
        content: &[PromptContent],
        session: Option<&str>,
        _harness_env: &BTreeMap<String, String>,
        _mode: AgentMode,
    ) -> Option<Vec<u8>> {
        acp::prompt(intent, action, content, session)
    }

    /// `session/cancel` stops whatever turn runs when agy reads it: ACP
    /// can't name a turn.
    fn interrupt(
        &self,
        _intent: &str,
        _cause: &TurnCause,
        session: Option<&str>,
        _turn: Option<&str>,
    ) -> Option<Vec<u8>> {
        acp::cancel(session)
    }

    fn stop_task(&self, _intent: &str, _task: &TaskId) -> Option<Vec<u8>> {
        None
    }

    /// agy answers each `session/set_config_option`, and may adjust the
    /// thinking level to the model chosen before it.
    fn answers_choices(&self) -> bool {
        true
    }

    /// `agy acp` opens and resumes every session on its built-in model at
    /// `high`, whatever `settings.json` says; only its terminal UI and
    /// print mode read that.
    fn ignores_settings(&self) -> bool {
        true
    }

    /// agy takes a model, a thinking level and a mode as its session's
    /// `model`, `thought_level` and `mode` config options, once it has a
    /// session.
    fn choose(&self, intent: &str, choice: Choice<'_>, session: Option<&str>) -> Option<Vec<u8>> {
        let (option, value) = match choice {
            // Bypassing permissions is its launch's: under it, agy's own
            // mode is its default.
            Choice::Mode(AgentMode::Default | AgentMode::Bypass) => ("mode", "default"),
            Choice::Mode(AgentMode::AcceptEdits) => ("mode", "accept-edits"),
            Choice::Mode(AgentMode::Plan) => ("mode", "plan"),
            Choice::Speed(_) | Choice::Mode(AgentMode::Auto) => return None,
            Choice::Effort(effort) => ("thought_level", effort),
            Choice::Model(model) => ("model", model),
        };
        let id = Id::Str(rpc_id(intent));
        Some(wire::set_config_option(id, session?, option, value).to_line())
    }

    fn probe_context(&self, _intent: &str) -> Option<Vec<u8>> {
        None
    }

    fn reply(&self, provider: &str, req: &Request, reply: Reply<'_>) -> Option<Vec<u8>> {
        acp::reply(provider, req, reply, |questions, answers| {
            let answers: Vec<form::Answer> = questions
                .iter()
                .map(|q| {
                    answers
                        .iter()
                        .find(|a| a.question == q.question)
                        .map(|a| form::Answer {
                            labels: a.labels.clone(),
                            text: a.text.clone(),
                        })
                        .unwrap_or_default()
                })
                .collect();
            Some(form::content(questions, &answers))
        })
    }

    /// agy forks only a whole session, and says on `session/fork` whether
    /// it still has it.
    fn fork_check(
        &self,
        _shared: &Shared,
        _profile: &crate::profile::Profile,
        _session: &str,
        _native: &str,
        at: ForkAt<'_>,
    ) -> Result<(), String> {
        match at {
            ForkAt::Reply(_) => Err("agy can only fork a whole session".to_owned()),
            ForkAt::Whole => Ok(()),
        }
    }

    /// agy keeps its sessions in its own store and says on
    /// `session/resume` whether it still has one.
    fn resume_check(
        &self,
        _shared: &Shared,
        _session: &str,
        native: &str,
    ) -> Result<(Check, String, Option<u64>), String> {
        Ok((
            Check::Match,
            format!("agy checks session {native} when the run resumes it"),
            None,
        ))
    }

    /// Records where agy keeps the conversation `provider` (its brain
    /// directory, in the store under the run's `HOME`), without copying
    /// it: agy's own store is what a resume reads.
    fn capture(
        &self,
        db: &Connection,
        source: &RunSource,
        _config: &chasm_config::Config,
        session: &str,
        run: RunSeq,
        provider: Option<&str>,
    ) -> Result<(), String> {
        let home = || -> Result<Option<PathBuf>, String> {
            let intent = source
                .intent(session, run)
                .map_err(|e| format!("cannot read the intent of run {run}: {e}"))?;
            Ok(intent
                .and_then(|i| i.env.get("HOME").map(PathBuf::from))
                .or_else(chasm_history::home))
        };
        let brain = match provider.filter(|p| self.valid_native_id(p)) {
            Some(p) => home()?
                .map(|h| chasm_history::agy::brain(&h.join(chasm_history::agy::STORE), p))
                .filter(|b| b.is_dir()),
            None => None,
        };
        crate::transcripts::record_linked(db, session, run, provider, brain.as_deref())
    }

    /// Reads the store of the session's profile, where its agy keeps the
    /// session.
    fn observer(
        &self,
        _source: &std::sync::Arc<RunSource>,
        _session: &str,
        profile: &crate::profile::Profile,
        conversations: Vec<String>,
    ) -> Option<Box<dyn Observer>> {
        let earlier = (conversations.into_iter())
            .filter(|c| self.valid_native_id(c))
            .collect();
        Some(Box::new(Transcript {
            root: crate::import::agy::store(&profile.harness_env())?,
            children: children::Conversations::new(earlier),
            ..Transcript::default()
        }))
    }
}

/// How often a session's title is looked up again: agy rewrites its
/// summaries database at every step, so a change to it says little.
/// `CHASM_TEST_AGY_TITLE_EVERY_MS` shortens it for tests.
const TITLE_EVERY: Duration = Duration::from_secs(5);

/// agy's own record of a conversation: the model call its transcript
/// records last, which ACP doesn't report, its title in
/// `conversation_summaries.db`, and what its detached subagents did
/// ([`children`]).
#[derive(Default)]
struct Transcript {
    root: PathBuf,
    provider: String,
    latest: LatestCall,
    call: Option<ModelCall>,
    title: Option<String>,
    title_read: Option<Instant>,
    children: children::Conversations,
}

impl Observer for Transcript {
    fn refresh(&mut self, provider: &str) -> bool {
        if !Agy.valid_native_id(provider) {
            return false;
        }
        let mut changed = false;
        if self.provider != provider {
            changed = self.call.is_some() || self.title.is_some();
            *self = Self {
                root: std::mem::take(&mut self.root),
                provider: provider.to_owned(),
                children: std::mem::take(&mut self.children),
                ..Self::default()
            };
        }
        // A transcript that can't be read now keeps what was read before.
        let brain = chasm_history::agy::brain(&self.root, provider);
        if let Ok(call) = self.latest.read(&brain)
            && self.call.as_ref() != call
        {
            self.call = call.cloned();
            changed = true;
        }
        changed |= self.children.refresh(&self.root, provider);
        if self.title_read.is_none_or(|at| {
            at.elapsed() >= crate::test_time::or_env("CHASM_TEST_AGY_TITLE_EVERY_MS", TITLE_EVERY)
        }) {
            self.title_read = Some(Instant::now());
            if let Some(rows) = chasm_history::agy::metadata(&self.root, Some(provider)) {
                let title = rows.into_iter().next().and_then(|m| m.title);
                changed |= self.title != title;
                self.title = title;
            }
        }
        changed
    }

    fn apply(&self, live: &mut LiveState) {
        live.model_call.clone_from(&self.call);
        live.title.clone_from(&self.title);
        self.children.apply(live);
    }

    fn observed(&self) -> Option<&dyn crate::publish::session::Observed> {
        Some(&self.children)
    }
}

/// The write opening a new, empty session in place of run `run`'s, in
/// the same agy, for the `/clear` that `action` sent: a `session/new` as
/// the run's handshake opened its session ([`wire::clear_session`]).
/// `None` if the run's log has no such request.
pub(crate) fn clear(
    source: &RunSource,
    session: &str,
    run: RunSeq,
    intent: &str,
    action: ActionId,
) -> Option<Vec<u8>> {
    let id = Id::Str(rpc_id(intent));
    let msg = super::opened(source, session, run)?
        .iter()
        .find_map(|msg| wire::clear_session(id.clone(), action, msg))?;
    Some(msg.to_line())
}

/// The longest agy session ID chasm takes; agy's are UUIDs.
pub(crate) const MAX_SESSION_ID: usize = 64;

/// Whether `id` can be an agy conversation's ID, and so a directory's
/// name in its store.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_SESSION_ID
        && !id.starts_with('-')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// `agy`: [`chasm_agy::launch::BIN_ENV`], else the first on `env`'s `PATH`.
pub(crate) fn bin(env: &BTreeMap<String, String>) -> Result<String, String> {
    find_bin(
        chasm_agy::launch::DEFAULT_BIN,
        std::env::var_os(chasm_agy::launch::BIN_ENV).as_deref(),
        env,
    )
}

#[cfg(test)]
mod tests {
    use chasm_model::{AgentCommand, CommandKind, Question, QuestionOption, RawJson};
    use chasm_model::{
        AlwaysOffer, ApprovalOptions, RunEvidence, RunHandshake, SpoolFile, SpoolPos, reducer,
    };
    use chasm_protocol::QuestionAnswer;
    use serde_json::{Value, json};

    use super::*;

    fn parse(line: &[u8]) -> Value {
        assert!(line.ends_with(b"\n"));
        serde_json::from_slice(line).unwrap()
    }

    fn approval(options: Option<ApprovalOptions>) -> Request {
        Request::Approval {
            tool: "run_command".into(),
            input: json!({}),
            item: None,
            always: None,
            options,
            subagent: None,
            flagged: None,
        }
    }

    fn replay_initialize(run: RunSeq, request: &[u8]) -> LiveState {
        let recording = include_str!("../../../chasm-agy/fixtures/resume-1.ndjson");
        let frame: Value = serde_json::from_str(recording.lines().nth(1).unwrap()).unwrap();
        let mut response = frame["msg"].clone();
        response["id"] = parse(request)["id"].clone();
        let line = format!("{response}\n");
        let mut mapper = Agy.mapper(run);
        let mut state = reducer::State::default();
        for (file, len, evidence) in [
            (
                SpoolFile::In,
                request.len(),
                RunEvidence::In {
                    req_id: 1,
                    bytes: request,
                    at_ms: 0,
                },
            ),
            (
                SpoolFile::Out,
                line.len(),
                RunEvidence::Out {
                    offset: 0,
                    line: line.as_bytes(),
                    at_ms: 0,
                },
            ),
        ] {
            let ev = reducer::Evidence {
                pos: SpoolPos {
                    run,
                    file,
                    offset: 0,
                    len: len as u64,
                },
                at_ms: 0,
            };
            for event in mapper.evidence(evidence) {
                state.apply(&ev, event);
            }
        }
        state.live().clone()
    }

    #[test]
    fn the_handshake_initializes_then_opens_the_session_once_per_run() {
        let env = BTreeMap::new();
        let plugins = crate::plugin::Plugins::new("/d".into());
        let ctx = |resume| RunCtx {
            session: "S",
            run: RunSeq(2),
            cwd: "/w",
            plugins: &plugins,
            ask_approvals: false,
            resume,
            fork_at: None,
            harness_env: &env,
        };
        let mut live = LiveState::default();
        let Next::Write { intent, payload } = Agy.handshake(&ctx(None), &live) else {
            panic!("initialize first");
        };
        assert_eq!(intent, "initialize:S:2");
        let replayed = replay_initialize(RunSeq(2), &payload);
        let init = parse(&payload);
        assert_eq!(init["method"], "initialize");
        assert_eq!(init["id"], rpc_id("initialize:S:2"));
        assert_eq!(
            init["params"]["clientCapabilities"]["elicitation"],
            json!({"form": {}})
        );
        // A stage of an earlier run doesn't count.
        live.handshake = Some(RunHandshake {
            run: RunSeq(1),
            stage: Handshake::Ready {
                session: "old".into(),
            },
        });
        assert!(
            matches!(Agy.handshake(&ctx(None), &live), Next::Write { intent, .. } if intent == "initialize:S:2")
        );
        live.handshake = Some(RunHandshake {
            run: RunSeq(2),
            stage: Handshake::Initialized {
                appends_system_prompt: false,
            },
        });
        let Next::Write { intent, payload } = Agy.handshake(&ctx(Some("old")), &live) else {
            panic!("then open");
        };
        assert_eq!(intent, "open:S:2");
        let open = parse(&payload);
        assert_eq!(open["id"], rpc_id("open:S:2"));
        assert_eq!(open["method"], "session/resume");
        assert_eq!(
            open["params"],
            json!({"sessionId": "old", "cwd": "/w", "mcpServers": []})
        );
        let Next::Write { payload, .. } = Agy.handshake(&ctx(None), &live) else {
            panic!();
        };
        assert_eq!(parse(&payload)["method"], "session/new");
        // A fork opens a new session with all of the one it forks, until
        // its agent has named that session.
        let fork = RunCtx {
            fork_at: Some(ForkAt::Whole),
            ..ctx(Some("old"))
        };
        let Next::Write { payload, .. } = Agy.handshake(&fork, &live) else {
            panic!();
        };
        let open = parse(&payload);
        assert_eq!(open["method"], "session/fork");
        assert_eq!(open["params"]["sessionId"], "old");
        let named = LiveState {
            provider_session: Some("mine".into()),
            ..live.clone()
        };
        let Next::Write { payload, .. } = Agy.handshake(&fork, &named) else {
            panic!();
        };
        assert_eq!(parse(&payload)["method"], "session/resume");
        // An agy that takes text for its system prompt gets chasm's hint
        // on whichever request opens the session.
        let appends = LiveState {
            handshake: Some(RunHandshake {
                run: RunSeq(2),
                stage: Handshake::Initialized {
                    appends_system_prompt: true,
                },
            }),
            ..live.clone()
        };
        for (run, method) in [
            (ctx(None), "session/new"),
            (ctx(Some("old")), "session/resume"),
            (fork, "session/fork"),
        ] {
            let write = Agy.handshake(&run, &appends);
            assert_eq!(Agy.handshake(&run, &replayed), write);
            let Next::Write { payload, .. } = write else {
                panic!();
            };
            let open = parse(&payload);
            assert_eq!(open["method"], method);
            assert_eq!(
                open["params"]["_meta"],
                json!({"antigravity": {"systemPrompt": {"append": crate::skill::HINT}}})
            );
        }
        live.handshake.as_mut().unwrap().stage = Handshake::Ready {
            session: "new".into(),
        };
        assert_eq!(Agy.handshake(&ctx(None), &live), Next::Ready);
        assert_eq!(live.ready_session(RunSeq(2)), Some("new"));
        live.handshake.as_mut().unwrap().stage = Handshake::Ready {
            session: "../invalid".into(),
        };
        assert_eq!(Agy.handshake(&ctx(None), &live), Next::Failed);
        live.handshake.as_mut().unwrap().stage = Handshake::Failed {};
        assert_eq!(Agy.handshake(&ctx(None), &live), Next::Failed);
    }

    #[test]
    fn prompts_and_cancels_wait_for_the_session() {
        let action: ActionId = "01JF0000000000000000000000".parse().unwrap();
        let hi = [PromptContent::Text("hi".into())];
        assert_eq!(
            Agy.prompt(
                "dispatch:a",
                action,
                &hi,
                None,
                &BTreeMap::new(),
                AgentMode::Default
            ),
            None
        );
        let prompt = parse(
            &Agy.prompt(
                "dispatch:a",
                action,
                &hi,
                Some("S"),
                &BTreeMap::new(),
                AgentMode::Default,
            )
            .unwrap(),
        );
        assert_eq!(prompt["method"], "session/prompt");
        assert_eq!(prompt["id"], rpc_id("dispatch:a"));
        assert_eq!(prompt["params"]["sessionId"], "S");
        assert_eq!(
            prompt["params"]["_meta"]["chasm"]["action"],
            action.to_string()
        );
        let image = PromptContent::Image {
            media_type: "image/png".into(),
            data: "iVBORw==".into(),
        };
        let prompt = parse(
            &Agy.prompt(
                "dispatch:b",
                action,
                &[image, hi[0].clone()],
                Some("S"),
                &BTreeMap::new(),
                AgentMode::Default,
            )
            .unwrap(),
        );
        assert_eq!(
            prompt["params"]["prompt"],
            serde_json::json!([
                {"type": "image", "mimeType": "image/png", "data": "iVBORw=="},
                {"type": "text", "text": "hi"},
            ])
        );
        assert_eq!(Agy.interrupt("i", &TurnCause::Resume {}, None, None), None);
        let cancel = parse(
            &Agy.interrupt("i", &TurnCause::Resume {}, Some("S"), None)
                .unwrap(),
        );
        assert_eq!(
            cancel,
            json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "S"}})
        );
    }

    #[test]
    fn replies_answer_the_request_by_its_wire_id_and_kind() {
        let input = json!({});
        let options = Some(ApprovalOptions {
            allow: Some("allow".into()),
            reject: Some("deny".into()),
        });
        let reply =
            |provider: &str, req: &Request, reply| parse(&Agy.reply(provider, req, reply).unwrap());
        let ok = reply(
            "1",
            &approval(options.clone()),
            Reply::Approve {
                input: &input,
                mode: None,
            },
        );
        assert_eq!(ok["id"], "1");
        assert_eq!(
            ok["result"],
            json!({"outcome": {"outcome": "selected", "optionId": "allow"}})
        );
        let no = reply(
            "#7",
            &approval(options.clone()),
            Reply::Deny {
                message: Some("why"),
            },
        );
        assert_eq!(no["id"], 7);
        assert_eq!(no["result"]["outcome"]["optionId"], "deny");
        // A string ID that starts with `#` stays a string.
        assert_eq!(
            reply("##7", &approval(options), Reply::Deny { message: None })["id"],
            "#7"
        );
        // Without the provider's option there is no approval to send.
        assert_eq!(
            Agy.reply(
                "1",
                &approval(None),
                Reply::Approve {
                    input: &input,
                    mode: None
                }
            ),
            None
        );
        assert_eq!(
            reply("1", &approval(None), Reply::Deny { message: None })["result"],
            json!({"outcome": {"outcome": "cancelled"}})
        );
        let offer = AlwaysOffer::Option {
            option_id: "always".into(),
            label: "Always".into(),
            warning: None,
        };
        let always = reply(
            "1",
            &approval(None),
            Reply::ApproveAlways {
                input: &input,
                offer: &offer,
            },
        );
        assert_eq!(always["result"]["outcome"]["optionId"], "always");
        let rules = AlwaysOffer::Rules { rules: vec![] };
        assert_eq!(
            Agy.reply(
                "1",
                &approval(None),
                Reply::ApproveAlways {
                    input: &input,
                    offer: &rules
                }
            ),
            None
        );

        let option = |label: &str| QuestionOption {
            label: label.into(),
            description: None,
        };
        let questions = vec![
            Question {
                id: None,
                question: "Red or blue?".into(),
                header: None,
                options: vec![option("Red"), option("Blue")],
                multi_select: false,
            },
            Question {
                id: None,
                question: "Pets?".into(),
                header: None,
                options: vec![option("Cats"), option("Dogs")],
                multi_select: true,
            },
        ];
        let question = Request::Question {
            questions: questions.clone(),
        };
        // Answers match their questions by text, in any order.
        let answers = [
            QuestionAnswer {
                question: "Pets?".into(),
                labels: vec!["Dogs".into()],
                text: None,
            },
            QuestionAnswer {
                question: "Red or blue?".into(),
                labels: vec!["Blue".into()],
                text: Some("teal".into()),
            },
        ];
        let answered = reply(
            "2",
            &question,
            Reply::Answer {
                questions: &questions,
                answers: &answers,
            },
        );
        assert_eq!(
            answered["result"],
            json!({"action": "accept", "content": {"q1": "2", "q1_other": "teal", "q2": ["2"]}})
        );
        assert_eq!(
            reply("2", &question, Reply::Deny { message: None })["result"],
            json!({"action": "decline"})
        );

        let unsupported = Request::Unsupported {
            subtype: "fs/read_text_file".into(),
            raw: RawJson(serde_json::value::to_raw_value(&json!({})).unwrap()),
        };
        let refused = reply("3", &unsupported, Reply::Refuse);
        assert_eq!(
            refused["error"],
            json!({"code": -32601, "message": "chasm doesn't serve fs/read_text_file"})
        );
    }

    #[cfg(unix)]
    #[test]
    fn argv_runs_agy_acp_skipping_permissions_unless_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let env = BTreeMap::from([("PATH".to_owned(), tmp.path().display().to_string())]);
        assert!(
            Agy.unavailable(&env)
                .is_some_and(|e| e.contains("no agy on PATH"))
        );
        let bin = tmp.path().join("agy");
        std::fs::write(&bin, "").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(Agy.unavailable(&env), None);
        let plugins = crate::plugin::Plugins::new(tmp.path().to_owned());
        let argv = |ask_approvals| {
            Agy.argv(
                &env,
                &plugins,
                Launch {
                    resume: Some("x"),
                    ask_approvals,
                    ..Launch::default()
                },
            )
            .unwrap()
            .join(" ")
        };
        let bin = bin.display();
        let guide = tmp.path().join(crate::plugin::AGY.dir);
        let guide = guide.display();
        let texts = plugins.texts_dir();
        let texts = texts.display();
        assert_eq!(
            argv(false),
            format!(
                "{bin} acp --disable-telemetry --dangerously-skip-permissions --add-dir {guide} \
                 --add-dir {texts}"
            )
        );
        assert_eq!(
            argv(true),
            format!("{bin} acp --disable-telemetry --add-dir {guide} --add-dir {texts}")
        );
        // An agy whose skill can't be written starts without it.
        let blocked = tempfile::tempdir().unwrap();
        std::fs::write(blocked.path().join(crate::plugin::AGY.dir), "").unwrap();
        let plugins = crate::plugin::Plugins::new(blocked.path().to_owned());
        let argv = Agy
            .argv(
                &env,
                &plugins,
                Launch {
                    ask_approvals: true,
                    ..Launch::default()
                },
            )
            .unwrap();
        let texts = plugins.texts_dir();
        assert_eq!(
            argv[1..],
            [
                "acp",
                "--disable-telemetry",
                "--add-dir",
                texts.to_str().unwrap()
            ]
        );
        assert!(
            plugins
                .problem()
                .is_some_and(|p| p.contains("agy's chasm skill"))
        );
        assert!(inherits("GEMINI_API_KEY") && inherits("GOOGLE_CLOUD_PROJECT"));
        assert!(!inherits("ANTHROPIC_API_KEY") && !inherits("CLAUDE_CONFIG_DIR"));
    }

    #[test]
    fn the_command_probe_lists_skills_off_disk_with_agy_models() {
        use crate::slash::Read;
        let tmp = tempfile::tempdir().unwrap();
        let (home, cwd) = (tmp.path().join("home"), tmp.path().join("cwd"));
        let skill = |path: PathBuf, text: &str| {
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("SKILL.md"), text).unwrap();
        };
        skill(
            cwd.join(".agents/skills/proj"),
            "---\ndescription: P\n---\n",
        );
        skill(home.join(".agents/skills/mine"), "---\nname: mine\n---\n");
        let env = BTreeMap::from([("HOME".to_owned(), home.display().to_string())]);
        let plugins = crate::plugin::Plugins::new(tmp.path().join("data"));
        let skills = |commands: &[AgentCommand]| -> Vec<String> {
            (commands.iter())
                .filter(|c| c.kind == CommandKind::Skill)
                .map(|c| c.name.clone())
                .filter(|n| ["proj", "mine", "chasm", "chasm-coordinator"].contains(&n.as_str()))
                .collect()
        };
        let want = ["chasm", "chasm-coordinator", "mine", "proj"];
        let probe = Agy.command_probe(&env, &plugins, &cwd).unwrap();
        assert_eq!(probe.args, ["models"]);
        assert_eq!(skills(&(probe.fallback)()), want);
        let mut read = Agy.command_probe(&env, &plugins, &cwd).unwrap().read;
        assert!(matches!(
            read(&Value::String("gemini-x\tGemini X".into())),
            Read::More
        ));
        let Read::Done(listing) = read(&Value::Null) else {
            panic!("agy models listed nothing");
        };
        assert_eq!(skills(&listing.commands), want);
        assert!(listing.commands.iter().any(|c| c.name == "compact"));
        assert!(!listing.models.is_empty());
        let sources = Agy.command_sources(&env, &cwd);
        assert!(sources.contains(&cwd.join(".agents/skills")));
        assert!(sources.contains(&home.join(".agents/skills")));
    }
}
