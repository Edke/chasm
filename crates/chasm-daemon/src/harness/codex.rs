//! Codex over its app server, `codex app-server`: JSON-RPC requests,
//! responses and notifications on stdin and stdout. Codex echoes nothing
//! chasm writes as chasm wrote it, so the mapper reads chasm's writes as
//! evidence too ([`chasm_codex::CodexMapper`]).
//!
//! A run is one app-server process with one thread. Once attached, the
//! scheduler initializes the connection, then sets chasm's skills root,
//! asks for the models and starts or resumes the thread
//! ([`HarnessDriver::handshake`]); the thread's answer readies the run.
//! Codex loads the user's own config, `AGENTS.md`, skills and MCP servers,
//! as its terminal UI does; chasm writes none of them, and sets the
//! session's approval policy and sandbox on the command line.
//!
//! A fork, and a rewind, opens a new thread off the one it continues
//! (`thread/fork`), leaving that one as it was: through the turn a reply
//! ended, or before the turn a prompt started. Codex's `thread/revert`
//! would rewrite the thread itself, and an undone rewind goes back to it.
//!
//! Codex asks before running a command or applying a patch its sandbox
//! doesn't allow; those requests are chasm's approval cards. Its other
//! requests of a client are refused.

use chasm_core::os::{FileExt, MetadataExt};
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use chasm_codex::wire;
use chasm_model::PromptContent;
use chasm_model::{
    ActionId, AgentMode, AlwaysOffer, Handshake, LiveState, Request, RunHandshake, RunMapper,
    RunSeq, TaskId, TurnCause,
};
use memchr::memmem;
use serde_json::{Value, json};

use super::{
    Choice, ForkAt, HarnessDriver, Launch, Next, Observer, Prompt, Reply, RunCtx, find_bin, rpc_id,
};
use crate::Shared;
use crate::resume::Check;
use crate::source::RunSource;

pub(crate) struct Codex;

/// Whether Codex takes `key` from chasmd's environment: its own settings
/// (`CODEX_HOME` and the like) and the API keys and endpoints of the
/// providers it can call, besides the proxy and certificate variables every
/// child takes. Codex signs in to a ChatGPT account through its own auth
/// file otherwise. What a Codex running chasmd tells the commands
/// it runs is the command's, not chasmd's.
pub(crate) fn inherits(key: &str) -> bool {
    const PER_COMMAND: &[&str] = &[
        "CODEX_THREAD_ID",
        "CODEX_TOOL_CALL_ID",
        "CODEX_SANDBOX",
        "CODEX_SANDBOX_NETWORK_DISABLED",
        "CODEX_NETWORK_PROXY_ACTIVE",
        "CODEX_CI",
    ];
    if PER_COMMAND.contains(&key) {
        return false;
    }
    key.starts_with("CODEX_")
        || key.starts_with("OPENAI_")
        || key.starts_with("AZURE_")
        || key.ends_with("_API_KEY")
}

/// The line that ends a turn.
const SYNC_MARKER: &str = r#""method":"turn/completed""#;

const QUESTION_HINT: &str = "- After `request_user_input_async`, do any independent work, then \
end your turn if you need the answer. The question stays open and the user's reply resumes you. \
Never sleep, poll or schedule a wake-up to wait for an answer.";

/// The write starting a new, empty thread in place of run `run`'s, for
/// the `/clear` that `action` sent, as the run's handshake opened its
/// thread ([`wire::clear`]). `None` if the run's log has no such request.
pub(crate) fn clear(
    source: &RunSource,
    session: &str,
    run: RunSeq,
    action: ActionId,
) -> Option<Vec<u8>> {
    let msg = super::opened(source, session, run)?
        .iter()
        .find_map(|msg| wire::clear(action, msg))?;
    Some(wire::line(&msg))
}

impl HarnessDriver for Codex {
    fn argv(
        &self,
        env: &BTreeMap<String, String>,
        _plugins: &crate::plugin::Plugins,
        launch: Launch<'_>,
    ) -> Result<Vec<String>, String> {
        if let Some(thread) = launch.resume
            && !self.valid_native_id(thread)
        {
            return Err(format!("{thread:?} is not a Codex thread ID"));
        }
        let mut argv = vec![bin(env)?];
        argv.extend(chasm_codex::launch::args(launch.ask_approvals));
        Ok(argv)
    }

    fn env(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }

    fn unavailable(&self, env: &BTreeMap<String, String>) -> Option<String> {
        bin(env)
            .err()
            .map(|e| format!("codex is not installed ({e})"))
    }

    fn inherits(&self, key: &str) -> bool {
        inherits(key)
    }

    fn sync_markers(&self) -> Vec<String> {
        vec![SYNC_MARKER.to_owned()]
    }

    /// The answer to `config/read` holds the whole configuration, with the
    /// credentials of its MCP servers; only the instructions are spooled.
    fn redactions(&self) -> Vec<chasm_run::session_dir::Redaction> {
        vec![chasm_run::session_dir::Redaction {
            when: "/result/config".to_owned(),
            keep: vec!["/result/config/developer_instructions".to_owned()],
        }]
    }

    fn mapper(&self, run: RunSeq) -> Box<dyn RunMapper> {
        Box::new(chasm_codex::mapper(run))
    }

    fn tool_image(&self, line: &[u8], id: &str, index: usize) -> Option<Vec<u8>> {
        chasm_codex::tool_image(line, id, index)
    }

    fn tool_output(&self, line: &[u8], id: &str) -> Option<String> {
        chasm_codex::tool_output(line, id)
    }

    fn valid_native_id(&self, id: &str) -> bool {
        chasm_codex::launch::valid_thread_id(id)
    }

    fn handshake(&self, run: &RunCtx<'_>, live: &LiveState) -> Next {
        let stage = match &live.handshake {
            Some(RunHandshake { run: r, stage }) if *r == run.run => Some(stage),
            _ => None,
        };
        match stage {
            None => {
                let intent = format!("init:{}:{}", run.session, run.run);
                let payload = wire::initialize(&rpc_id(&intent));
                Next::Write { intent, payload }
            }
            Some(Handshake::Initialized { .. }) => {
                let intent = format!("config:{}:{}", run.session, run.run);
                let skills = run
                    .plugins
                    .arg(&crate::plugin::CODEX)
                    .map(|dir| PathBuf::from(dir).join("skills").display().to_string());
                let payload = wire::configure(&rpc_id(&intent), skills.as_deref(), run.cwd);
                Next::Write { intent, payload }
            }
            Some(Handshake::Configured {
                developer_instructions,
                unread,
            }) => {
                let intent = super::open_intent(run.session, run.run);
                let open = match (run.resume, run.fork_at) {
                    (Some(thread), Some(at)) => wire::Open::Fork {
                        thread,
                        at: fork_point(at),
                    },
                    // Codex keeps a thread only once it has a turn: one it
                    // never kept starts afresh.
                    (Some(thread), None) if rollout(run.harness_env, thread).is_some() => {
                        wire::Open::Resume(thread)
                    }
                    (None, Some(_)) => return Next::Failed,
                    _ => wire::Open::Start,
                };
                let payload = wire::open(
                    &rpc_id(&intent),
                    run.cwd,
                    open,
                    run.ask_approvals,
                    // A configuration that couldn't be read leaves the user's
                    // instructions as they are.
                    (!unread)
                        .then(|| {
                            wire::instructions(
                                developer_instructions.as_deref(),
                                &format!("{}\n{QUESTION_HINT}", crate::skill::HINT),
                            )
                        })
                        .as_deref(),
                );
                Next::Write { intent, payload }
            }
            // A thread ID chasm can't write back fails the run, rather than
            // every resume of it.
            Some(Handshake::Ready { session }) if !self.valid_native_id(session) => Next::Failed,
            Some(Handshake::Ready { .. }) => Next::Ready,
            Some(Handshake::Failed {}) => Next::Failed,
        }
    }

    /// Codex's app server, initialized and asked `skills/list` for the
    /// skills it loads in `cwd`, chasm's among them, then left to exit on
    /// the end of its input; no thread is opened. Its custom prompts come
    /// from its home, as its terminal UI reads them.
    fn command_probe(
        &self,
        env: &BTreeMap<String, String>,
        plugins: &crate::plugin::Plugins,
        cwd: &Path,
    ) -> Option<crate::slash::Probe> {
        use crate::slash::{Listing, Probe, Read, disk};
        const INIT: &str = "chasm-commands-init";
        const MODELS: &str = "chasm-models";
        const ROOTS: &str = "chasm-commands-roots";
        const LIST: &str = "chasm-commands";
        let home = crate::harness::codex_home(env);
        let prompts = {
            let home = home.clone();
            move || disk::codex_prompts(&home)
        };
        let cwd = cwd.to_str()?.to_owned();
        let skills = plugins
            .arg(&crate::plugin::CODEX)
            .map(|dir| PathBuf::from(dir).join("skills").display().to_string());
        let listed = prompts.clone();
        let mut commands = None;
        let mut models = None;
        // Done once both answers are in.
        fn done(
            commands: &mut Option<Vec<chasm_model::AgentCommand>>,
            models: &mut Option<Vec<chasm_model::ModelOption>>,
        ) -> Read {
            match (commands.is_some(), models.is_some()) {
                (true, true) => Read::Done(Listing {
                    commands: commands.take().unwrap_or_default(),
                    models: models.take().unwrap_or_default(),
                    started: Vec::new(),
                }),
                _ => Read::More,
            }
        }
        Some(Probe {
            args: Vec::new(),
            own_args: false,
            input: wire::initialize(INIT),
            read: Box::new(move |msg| {
                let failed = |what: &str| Read::Failed(format!("{what} answered {}", msg["error"]));
                let list = || {
                    let mut out = wire::line(&chasm_codex::skills::list(LIST, &cwd));
                    out.extend(wire::line(&json!({
                        "id": MODELS,
                        "method": "model/list",
                        "params": {},
                    })));
                    out
                };
                match msg["id"].as_str() {
                    Some(INIT) if msg.get("error").is_some() => failed("initialize"),
                    // chasm's skills, then the list once Codex has them.
                    Some(INIT) => {
                        let mut out = wire::line(&json!({"method": "initialized"}));
                        match &skills {
                            Some(root) => out.extend(wire::line(&json!({
                                "id": ROOTS,
                                "method": "skills/extraRoots/set",
                                "params": {"extraRoots": [root]},
                            }))),
                            None => out.extend(list()),
                        }
                        Read::Write(out)
                    }
                    Some(ROOTS) => Read::Write(list()),
                    Some(LIST) if msg.get("error").is_some() => failed("skills/list"),
                    Some(LIST) => {
                        let mut list = chasm_codex::skills::parse(&msg["result"], &cwd);
                        list.extend(listed());
                        commands = Some(list);
                        done(&mut commands, &mut models)
                    }
                    // Without its models the commands are still a list.
                    Some(MODELS) => {
                        models = Some(match msg.get("error") {
                            None => chasm_codex::model_list(&msg["result"]["data"]),
                            Some(_) => Vec::new(),
                        });
                        done(&mut commands, &mut models)
                    }
                    _ => Read::More,
                }
            }),
            fallback: Box::new(prompts),
        })
    }

    fn command_sources(&self, env: &BTreeMap<String, String>, cwd: &Path) -> Vec<PathBuf> {
        let home = crate::harness::codex_home(env);
        let user = PathBuf::from(env.get("HOME").map_or("/", String::as_str));
        vec![
            home.join("prompts"),
            home.join("skills"),
            home.join("config.toml"),
            home.join("auth.json"),
            cwd.join(".codex/skills"),
            cwd.join(".agents/skills"),
            user.join(".agents/skills"),
        ]
    }

    fn opens_sessions(&self) -> bool {
        true
    }

    fn refuses_unsupported(&self) -> bool {
        true
    }

    fn prompt(
        &self,
        intent: &str,
        action: ActionId,
        content: &[PromptContent],
        session: Option<&str>,
        harness_env: &BTreeMap<String, String>,
        mode: AgentMode,
    ) -> Option<Vec<u8>> {
        let thread = session?;
        let input = input(content, harness_env);
        Some(wire::line(&wire::turn(
            &rpc_id(intent),
            thread,
            action,
            input,
            mode,
        )))
    }

    /// Codex takes a prompt into the turn it names, which it must have
    /// named first.
    fn steer(
        &self,
        intent: &str,
        action: ActionId,
        content: &[PromptContent],
        session: Option<&str>,
        turn: Option<&str>,
        harness_env: &BTreeMap<String, String>,
    ) -> Option<Vec<u8>> {
        let (thread, turn) = (session?, turn?);
        let input = input(content, harness_env);
        let msg = wire::steer(&rpc_id(intent), thread, turn, action, input);
        Some(wire::line(&msg))
    }

    /// Codex stops the turn named, and answers once it has; before Codex
    /// names it, an interrupt stops the turn starting.
    fn interrupt(
        &self,
        intent: &str,
        _cause: &TurnCause,
        session: Option<&str>,
        turn: Option<&str>,
    ) -> Option<Vec<u8>> {
        let thread = session?;
        Some(wire::line(&wire::interrupt(
            &rpc_id(intent),
            thread,
            turn.unwrap_or_default(),
        )))
    }

    fn stop_task(&self, intent: &str, task: &TaskId) -> Option<Vec<u8>> {
        Some(wire::line(&wire::check_terminal(&rpc_id(intent), task)?))
    }

    fn goal(
        &self,
        intent: &str,
        change: &chasm_model::GoalChange,
        replacing: bool,
        session: Option<&str>,
    ) -> Option<Vec<u8>> {
        let thread = session?;
        let msgs = wire::goal(&rpc_id(intent), thread, change, replacing);
        Some(msgs.iter().flat_map(wire::line).collect())
    }

    fn probe_context(&self, _intent: &str) -> Option<Vec<u8>> {
        None
    }

    /// Model, speed and effort are thread settings. Approvals go on turn/start.
    fn choose(&self, intent: &str, choice: Choice<'_>, session: Option<&str>) -> Option<Vec<u8>> {
        let thread = session?;
        let id = rpc_id(intent);
        let msg = match choice {
            Choice::Model(model) => wire::set_model(&id, thread, model),
            Choice::Speed(tier) => wire::set_speed(&id, thread, tier),
            Choice::Effort(effort) => wire::set_effort(&id, thread, effort),
            Choice::Mode(_) => return None,
        };
        Some(wire::line(&msg))
    }

    /// An interrupted turn's approvals are answered first, so the turn
    /// isn't left waiting on one.
    fn interrupt_refuses_requests(&self) -> bool {
        true
    }

    /// Codex applies a settings change as it reads it; one at a time
    /// keeps its answers in order.
    fn answers_choices(&self) -> bool {
        true
    }

    /// An approval takes Codex's decision: `accept`, `acceptForSession`
    /// when the card offered it, `decline`, which lets the turn go on
    /// without the call, or `cancel`, which ends the turn. A question's
    /// answers go by Codex's question IDs, the labels picked then any
    /// text; declining one answers none of its questions, which Codex
    /// takes as the user skipping them. Codex's other requests are refused
    /// as methods chasm doesn't serve.
    fn reply(&self, provider: &str, req: &Request, reply: Reply<'_>) -> Option<Vec<u8>> {
        let id = wire::request_id(provider)?;
        let msg = match (req, reply) {
            (Request::Approval { .. }, Reply::Approve { .. }) => wire::decide(&id, "accept"),
            (
                Request::Approval { .. },
                Reply::ApproveAlways {
                    offer: AlwaysOffer::Option { option_id, .. },
                    ..
                },
            ) if option_id == chasm_codex::ACCEPT_FOR_SESSION => {
                wire::decide(&id, chasm_codex::ACCEPT_FOR_SESSION)
            }
            (Request::Approval { .. }, Reply::Deny { .. }) => wire::decide(&id, "decline"),
            (Request::Approval { .. }, Reply::Refuse) => wire::decide(&id, "cancel"),
            (Request::Question { questions }, Reply::Answer { answers, .. }) => {
                let mut by_id = serde_json::Map::new();
                for question in questions {
                    let id = question.id.clone()?;
                    let picked = answers
                        .iter()
                        .find(|a| a.question == question.question)
                        .map(|a| {
                            let text = a.text.iter().filter(|t| !t.trim().is_empty());
                            a.labels.iter().chain(text).cloned().collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    by_id.insert(id, json!({"answers": picked}));
                }
                json!({"id": id, "result": {"answers": by_id}})
            }
            (Request::Question { .. }, Reply::Deny { .. } | Reply::Refuse) => {
                json!({"id": id, "result": {"answers": {}}})
            }
            (_, Reply::Refuse) => {
                let method = match req {
                    Request::Unsupported { subtype, .. } => subtype.as_str(),
                    _ => "this request",
                };
                wire::error(
                    &id,
                    wire::METHOD_NOT_FOUND,
                    &format!("chasm doesn't serve {method}"),
                )
            }
            _ => return None,
        };
        Some(wire::line(&msg))
    }

    /// Codex keeps a thread in a rollout file under its sessions
    /// directory once the thread has a turn. A thread with none starts
    /// afresh; one whose rollout a run of `session` found and is gone
    /// can't be resumed.
    fn resume_check(
        &self,
        shared: &Shared,
        session: &str,
        native: &str,
    ) -> Result<(Check, String, Option<u64>), String> {
        if !self.valid_native_id(native) {
            return Err(format!("{native:?} is not a Codex thread ID"));
        }
        let env = crate::profile::of_session_now(shared, session)?.harness_env();
        if let Some(path) = rollout(&env, native) {
            return Ok((
                Check::Match,
                format!("Codex resumes {}", path.display()),
                None,
            ));
        }
        let linked = crate::transcripts::last_linked_transcript(&shared.db(), session, native)
            .map_err(|e| e.to_string())?;
        Ok(match linked {
            Some(path) => (
                Check::Unavailable,
                format!("Codex's rollout of thread {native}, {path}, is gone"),
                None,
            ),
            None => (
                Check::Match,
                format!("Codex never kept thread {native}; the new run starts a thread"),
                None,
            ),
        })
    }

    /// Codex forks a thread it kept, whole or at a turn: through the turn
    /// a reply ended, or before the turn a prompt started, for a rewind
    /// ([`fork_point`]). Codex itself checks that the thread has the turn.
    fn fork_check(
        &self,
        _shared: &Shared,
        profile: &crate::profile::Profile,
        _session: &str,
        native: &str,
        _at: ForkAt<'_>,
    ) -> Result<(), String> {
        if !self.valid_native_id(native) {
            return Err(format!("{native:?} is not a Codex thread ID"));
        }
        let env = profile.harness_env();
        rollout(&env, native)
            .map(drop)
            .ok_or_else(|| format!("Codex has no rollout of thread {native}"))
    }

    /// The turn Codex started for the prompt, which a fork leaves out with
    /// all after it: Codex's answer to the prompt's `turn/start`, in the
    /// run it went to. Codex answers a `turn/start` that finds a turn
    /// running with that turn's ID, joining it; a turn holds what came
    /// before such a prompt, so it can't be gone back to.
    fn rewind_point(
        &self,
        shared: &Shared,
        session: &str,
        native: &str,
        prompt: &Prompt<'_>,
    ) -> Result<Option<String>, String> {
        let profile = crate::profile::of_session_now(shared, session)?;
        self.fork_check(shared, &profile, session, native, ForkAt::Whole)?;
        let request: Value = serde_json::from_slice(prompt.payload)
            .map_err(|e| format!("cannot read Codex prompt: {e}"))?;
        let id = request["id"]
            .as_str()
            .ok_or("Codex prompt has no request ID")?;
        let (turn, joined) = turn_of(shared, session, prompt.run, id)
            .map_err(|e| format!("cannot read run {}: {e}", prompt.run))?
            .ok_or("Codex didn't start a turn for that prompt")?;
        if joined {
            return Err(
                "that prompt joined a turn already running, and Codex can only \
                 go back to the start of a turn"
                    .to_owned(),
            );
        }
        Ok(Some(format!("{BEFORE}{turn}")))
    }

    fn native_file(&self, env: &BTreeMap<String, String>, id: &str) -> Option<PathBuf> {
        rollout(env, id)
    }

    fn observer(
        &self,
        _source: &std::sync::Arc<RunSource>,
        _session: &str,
        profile: &crate::profile::Profile,
        _conversations: Vec<String>,
    ) -> Option<Box<dyn Observer>> {
        Some(Box::new(Names {
            index: session_index(&profile.harness_env()),
            ..Names::default()
        }))
    }
}

/// Codex's index of thread names in the home `env` names.
pub(crate) fn session_index(env: &BTreeMap<String, String>) -> PathBuf {
    crate::harness::codex_home(env).join("session_index.jsonl")
}

/// The name of every thread Codex's `session_index.jsonl` at `index`
/// names, as [`Names`] reads one thread's: the last whole line for a
/// thread wins, and one naming it nothing leaves it unnamed.
pub(crate) fn thread_names(index: &Path) -> HashMap<String, String> {
    let Ok(bytes) = std::fs::read(index) else {
        return HashMap::new();
    };
    let whole = bytes
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(&[][..], |end| &bytes[..end]);
    let mut names: HashMap<String, Option<String>> = HashMap::new();
    for line in whole.split(|&b| b == b'\n') {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let Some(id) = value["id"].as_str() else {
            continue;
        };
        let name = value["thread_name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        names.insert(id.to_owned(), name);
    }
    names
        .into_iter()
        .filter_map(|(id, name)| Some((id, name?)))
        .collect()
}

/// How chasm keeps a rewind's fork point: before the turn it names. A
/// fork point without it is a reply's: through its turn.
const BEFORE: &str = "before:";

/// Codex's fork of a thread at chasm's fork point `at`.
fn fork_point(at: ForkAt<'_>) -> wire::ForkAt<'_> {
    match at {
        ForkAt::Whole => wire::ForkAt::Whole,
        ForkAt::Reply(at) => match at.strip_prefix(BEFORE) {
            Some(turn) => wire::ForkAt::Before(turn),
            None => wire::ForkAt::Through(at),
        },
    }
}

/// The turn Codex answered request `id` of run `run` with, and whether
/// an earlier answer of the run named that turn too.
fn turn_of(
    shared: &Shared,
    session: &str,
    run: RunSeq,
    id: &str,
) -> std::io::Result<Option<(String, bool)>> {
    let mut turns = std::collections::HashSet::new();
    let mut found = None;
    let mut line = Vec::new();
    static TURN: LazyLock<memmem::Finder<'static>> =
        LazyLock::new(|| memmem::Finder::new(br#""turn""#));
    let mut take = |line: &[u8]| {
        if found.is_some() || TURN.find(line).is_none() {
            return;
        }
        let Ok(msg) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        if msg.get("method").is_some() {
            return;
        }
        let turn = msg["result"]["turn"]["id"]
            .as_str()
            .filter(|t| !t.is_empty());
        if msg["id"] == id {
            found = turn.map(|t| (t.to_owned(), turns.contains(t)));
        } else if let Some(turn) = turn {
            turns.insert(turn.to_owned());
        }
    };
    shared
        .engine()
        .source()
        .read_out(session, run, 0, None, &mut |_, chunk| {
            for part in chunk.split_inclusive(|&b| b == b'\n') {
                line.extend_from_slice(part);
                if line.ends_with(b"\n") {
                    take(&line);
                    line.clear();
                }
            }
            Ok(())
        })?;
    take(&line);
    Ok(found)
}

/// A prompt's texts, in order, a custom prompt's expanded from the
/// Codex home of `env`.
fn texts(content: &[PromptContent], env: &BTreeMap<String, String>) -> Vec<String> {
    let texts: Vec<&str> = content
        .iter()
        .filter_map(|part| match part {
            PromptContent::Text(t) => Some(t.as_str()),
            PromptContent::Image { .. } => None,
        })
        .collect();
    let last = texts.len().saturating_sub(1);
    texts
        .iter()
        .enumerate()
        .map(|(ix, text)| {
            // Codex's app server takes a custom prompt's name as text; its
            // terminal UI expands it. The prompt's own text comes after
            // its attachments. A browser note's comment is what names one,
            // and its layouts follow the expansion, as does what Chasm
            // tells an automation's run.
            if ix != last || !text.starts_with("/prompts:") {
                return (*text).to_owned();
            }
            let (typed, layouts) = match chasm_model::browser_note::parse(text) {
                Some(note) => text.split_at(note.comment.len()),
                None => crate::automation::prompt::split_command(text),
            };
            let home = crate::harness::codex_home(env);
            match crate::slash::disk::expand_codex_prompt(&home, typed) {
                Some(expanded) => expanded + layouts,
                None => (*text).to_owned(),
            }
        })
        .collect()
}

/// A prompt's input, its parts in order, its texts as [`texts`] has them.
fn input(content: &[PromptContent], env: &BTreeMap<String, String>) -> Vec<Value> {
    let texts = texts(content, env);
    let mut texts = texts.iter();
    let parts: Vec<wire::Input<'_>> = content
        .iter()
        .filter_map(|part| match part {
            PromptContent::Text(_) => texts.next().map(|t| wire::Input::Text(t)),
            PromptContent::Image { media_type, data } => Some(wire::Input::Image(media_type, data)),
        })
        .collect();
    wire::input(&parts)
}

/// The rollout Codex keeps thread `id` in:
/// `sessions/<year>/<month>/<day>/rollout-<time>-<id>.jsonl` in its home,
/// the newest day first, else `archived_sessions/`. Codex compresses older
/// ones, adding `.zst`; the home Codex run in `env` has.
pub(crate) fn rollout(env: &BTreeMap<String, String>, id: &str) -> Option<PathBuf> {
    chasm_history::codex_rollout(&crate::harness::codex_home(env), id)
}

/// The thread names Codex keeps in its home's `session_index.jsonl`,
/// where naming a thread appends a line and the last line for a thread
/// wins.
#[derive(Default)]
struct Names {
    index: PathBuf,
    provider: String,
    next_check: Option<Instant>,
    stamp: Option<Metadata>,
    title: Option<String>,
    #[cfg(test)]
    checks: usize,
    #[cfg(test)]
    opens: usize,
    #[cfg(test)]
    bytes_read: usize,
}

const INDEX_BLOCK: usize = 64 * 1024;

impl Names {
    // Growth can hide a rewrite anywhere before the old EOF. Search from
    // the end so a recent name still costs just one block.
    fn latest_name(&mut self, file: &File, mut end: u64) -> std::io::Result<Option<String>> {
        let mut block = vec![0; end.min(INDEX_BLOCK as u64) as usize];
        let mut suffix = Vec::new();
        let mut terminated = false;
        while end > 0 {
            let len = end.min(INDEX_BLOCK as u64) as usize;
            end -= len as u64;
            file.read_exact_at(&mut block[..len], end)?;
            #[cfg(test)]
            {
                self.bytes_read += len;
            }
            let mut rows = block[..len].rsplit(|&b| b == b'\n').peekable();
            while let Some(row) = rows.next() {
                let continued = end > 0 && rows.peek().is_none();
                if !terminated {
                    // Ignore the trailing fragment until its newline arrives.
                    terminated = !continued;
                    continue;
                }
                if continued {
                    // Store fragments backwards so even very long lines
                    // can be assembled without repeatedly moving the suffix.
                    suffix.extend(row.iter().rev().copied());
                    continue;
                }
                let row = if suffix.is_empty() {
                    row
                } else {
                    suffix.extend(row.iter().rev().copied());
                    suffix.reverse();
                    &suffix
                };
                let text = String::from_utf8_lossy(row);
                if text.contains(&self.provider)
                    && let Ok(value) = serde_json::from_str::<Value>(&text)
                    && value["id"] == self.provider
                {
                    return Ok(value["thread_name"]
                        .as_str()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned));
                }
                suffix.clear();
            }
        }
        Ok(None)
    }

    fn read_index(&mut self) -> Option<String> {
        #[cfg(test)]
        {
            self.checks += 1;
        }
        let Ok(current) = self.index.metadata() else {
            self.stamp = None;
            return None;
        };
        let stamp = |m: &Metadata| {
            (
                m.dev(),
                m.ino(),
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        };
        if self
            .stamp
            .as_ref()
            .is_some_and(|old| stamp(old) == stamp(&current))
        {
            return None;
        }

        // Rotation can race the path lookup. Cache the descriptor's stamp.
        #[cfg(test)]
        {
            self.opens += 1;
        }
        let file = File::open(&self.index).ok()?;
        let opened = file.metadata().ok()?;
        let name = self.latest_name(&file, opened.len()).ok()?;
        if stamp(&opened) != stamp(&file.metadata().ok()?) {
            return None;
        }
        self.stamp = Some(opened);
        name
    }

    fn refresh_at(&mut self, provider: &str, now: Instant) -> bool {
        if !Codex.valid_native_id(provider) {
            return false;
        }
        self.next_check = Some(now + Duration::from_millis(250));
        let mut changed = false;
        if self.provider != provider {
            changed = self.title.take().is_some();
            self.provider = provider.to_owned();
            self.stamp = None;
        }
        if let Some(title) = self.read_index() {
            changed |= self.title.as_ref() != Some(&title);
            self.title = Some(title);
        }
        changed
    }
}

impl Observer for Names {
    fn refresh_streaming(&mut self, provider: &str, now: Instant) -> bool {
        if self.provider == provider && self.next_check.is_some_and(|due| now < due) {
            return false;
        }
        self.refresh_at(provider, now)
    }

    fn refresh(&mut self, provider: &str) -> bool {
        self.refresh_at(provider, Instant::now())
    }

    fn apply(&self, live: &mut LiveState) {
        if self.title.is_some() {
            live.title.clone_from(&self.title);
        }
    }
}

/// `codex`: [`chasm_codex::launch::BIN_ENV`], else the first on `env`'s
/// `PATH`.
fn bin(env: &BTreeMap<String, String>) -> Result<String, String> {
    find_bin(
        chasm_codex::launch::DEFAULT_BIN,
        std::env::var_os(chasm_codex::launch::BIN_ENV).as_deref(),
        env,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::ForkAt;

    fn parse(line: &[u8]) -> Vec<Value> {
        assert!(line.ends_with(b"\n"));
        line.split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_slice(l).unwrap())
            .collect()
    }

    const THREAD: &str = "01a24def-bd19-7ba1-b239-cfdfe316bbf7";

    #[test]
    fn stopping_a_terminal_checks_who_owns_the_process_id_first() {
        let task = TaskId("terminal:T:1234:one".into());
        let request = Codex.stop_task("stop", &task).unwrap();
        let msg = &parse(&request)[0];
        assert_eq!(msg["method"], "thread/backgroundTerminals/list");
        assert_eq!(msg["params"]["threadId"], "T");
        assert!(
            Codex
                .stop_task("stop", &TaskId("subagent".into()))
                .is_none()
        );
    }

    #[test]
    fn the_handshake_initializes_then_opens_the_thread_once_per_run() {
        let data = tempfile::tempdir().unwrap();
        let plugins = crate::plugin::Plugins::new(data.path().to_owned());
        let ctx = RunCtx {
            session: "S",
            run: RunSeq(2),
            cwd: "/w",
            resume: None,
            fork_at: None,
            plugins: &plugins,
            ask_approvals: true,
            harness_env: &BTreeMap::new(),
        };
        let mut live = LiveState::default();
        let Next::Write { intent, payload } = Codex.handshake(&ctx, &live) else {
            panic!("initialize first");
        };
        assert_eq!(intent, "init:S:2");
        assert_eq!(parse(&payload)[0]["method"], "initialize");
        let stage = |stage| {
            Some(RunHandshake {
                run: RunSeq(2),
                stage,
            })
        };
        live.handshake = stage(Handshake::Initialized {
            appends_system_prompt: false,
        });
        let Next::Write { intent, payload } = Codex.handshake(&ctx, &live) else {
            panic!("then configure");
        };
        assert_eq!(intent, "config:S:2");
        let msgs = parse(&payload);
        let skills = data.path().join(crate::plugin::CODEX.dir).join("skills");
        assert_eq!(
            msgs[1]["params"]["extraRoots"],
            json!([skills.display().to_string()])
        );
        assert!(skills.join("chasm/SKILL.md").is_file());
        assert_eq!(msgs[3]["method"], "config/read");
        // The thread opens with the user's own instructions and chasm's hint,
        // as Codex takes a thread's in place of the user's.
        let hint = format!("{}\n{QUESTION_HINT}", crate::skill::HINT);
        for (user, expected) in [
            (None, hint.clone()),
            (Some("Be brief."), format!("Be brief.\n\n{hint}")),
        ] {
            live.handshake = stage(Handshake::Configured {
                developer_instructions: user.map(str::to_owned),
                unread: false,
            });
            let Next::Write { intent, payload } = Codex.handshake(&ctx, &live) else {
                panic!("then open");
            };
            assert_eq!(intent, "open:S:2");
            let msgs = parse(&payload);
            assert_eq!(msgs[0]["method"], "thread/start");
            assert_eq!(msgs[0]["params"]["approvalPolicy"], "on-request");
            assert_eq!(msgs[0]["params"]["sandbox"], "read-only");
            assert_eq!(msgs[0]["params"]["developerInstructions"], expected);
        }
        live.handshake = stage(Handshake::Ready {
            session: THREAD.into(),
        });
        assert_eq!(Codex.handshake(&ctx, &live), Next::Ready);
        live.handshake = stage(Handshake::Ready {
            session: "bad id".into(),
        });
        assert_eq!(Codex.handshake(&ctx, &live), Next::Failed);
    }

    #[cfg(unix)]
    #[test]
    fn a_launch_sets_the_approvals() {
        let tmp = tempfile::tempdir().unwrap();
        let env = BTreeMap::from([("PATH".to_owned(), tmp.path().display().to_string())]);
        assert!(
            Codex
                .unavailable(&env)
                .is_some_and(|e| e.contains("no codex on PATH"))
        );
        let bin = tmp.path().join("codex");
        std::fs::write(&bin, "").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(Codex.unavailable(&env), None);
        let plugins = crate::plugin::Plugins::new(tmp.path().to_owned());
        let launch = |resume, fork_at, ask_approvals| {
            Codex.argv(
                &env,
                &plugins,
                Launch {
                    resume,
                    fork_at,
                    ask_approvals,
                    ..Launch::default()
                },
            )
        };
        let argv = launch(None, None, true).unwrap();
        assert_eq!(argv[0], bin.display().to_string());
        assert_eq!(argv[1], "app-server");
        assert!(argv.contains(&r#"approval_policy="on-request""#.to_owned()));
        assert!(
            launch(Some(THREAD), None, false).unwrap()[1..]
                .contains(&r#"approval_policy="never""#.to_owned())
        );
        assert!(launch(Some("bad id"), None, false).is_err());
        // A fork opens in the handshake.
        assert_eq!(
            launch(Some(THREAD), Some(ForkAt::Reply("x")), false).unwrap(),
            launch(Some(THREAD), None, false).unwrap()
        );
    }

    /// A fork's run opens a new thread off the one it forks: whole, through
    /// a reply's turn, or before a rewound prompt's.
    #[test]
    fn a_fork_s_handshake_forks_the_thread_at_its_point() {
        let data = tempfile::tempdir().unwrap();
        let plugins = crate::plugin::Plugins::new(data.path().to_owned());
        let live = LiveState {
            handshake: Some(RunHandshake {
                run: RunSeq(1),
                stage: Handshake::Configured {
                    developer_instructions: None,
                    unread: false,
                },
            }),
            ..LiveState::default()
        };
        let open = |resume, fork_at| {
            let ctx = RunCtx {
                session: "S",
                run: RunSeq(1),
                cwd: "/w",
                resume,
                fork_at,
                plugins: &plugins,
                ask_approvals: false,
                harness_env: &BTreeMap::new(),
            };
            match Codex.handshake(&ctx, &live) {
                Next::Write { payload, .. } => Some(parse(&payload).pop().unwrap()),
                _ => None,
            }
        };
        let whole = open(Some(THREAD), Some(ForkAt::Whole)).unwrap();
        assert_eq!(whole["method"], "thread/fork");
        assert_eq!(whole["params"]["threadId"], THREAD);
        assert!(whole["params"].get("lastTurnId").is_none());
        let reply = open(Some(THREAD), Some(ForkAt::Reply("T1"))).unwrap();
        assert_eq!(reply["params"]["lastTurnId"], "T1");
        let rewind = open(Some(THREAD), Some(ForkAt::Reply("before:T2"))).unwrap();
        assert_eq!(rewind["params"]["beforeTurnId"], "T2");
        assert!(rewind["params"].get("lastTurnId").is_none());
        // A fork of no thread can't open.
        assert_eq!(open(None, Some(ForkAt::Whole)), None);
    }

    #[test]
    fn approvals_take_codex_s_decisions_and_other_requests_are_refused() {
        let approval = Request::Approval {
            tool: "Bash".into(),
            input: json!({"command": "ls"}),
            item: None,
            always: None,
            options: None,
            subagent: None,
            flagged: None,
        };
        let reply = |provider, req: &Request, reply| {
            Codex
                .reply(provider, req, reply)
                .map(|l| parse(&l).remove(0))
        };
        let input = json!({});
        assert_eq!(
            reply(
                "0",
                &approval,
                Reply::Approve {
                    input: &input,
                    mode: None
                }
            ),
            Some(json!({"id": 0, "result": {"decision": "accept"}}))
        );
        let offer = AlwaysOffer::Option {
            option_id: chasm_codex::ACCEPT_FOR_SESSION.into(),
            label: chasm_model::ALLOW_FOR_SESSION.into(),
            warning: None,
        };
        assert_eq!(
            reply(
                "3",
                &approval,
                Reply::ApproveAlways {
                    input: &input,
                    offer: &offer
                }
            )
            .unwrap()["result"]["decision"],
            "acceptForSession"
        );
        assert_eq!(
            reply("0", &approval, Reply::Deny { message: None }).unwrap()["result"]["decision"],
            "decline"
        );
        assert_eq!(
            reply("0", &approval, Reply::Refuse).unwrap()["result"]["decision"],
            "cancel"
        );
        let unsupported = Request::Unsupported {
            subtype: "mcpServer/elicitation/request".into(),
            raw: chasm_model::RawJson(serde_json::value::to_raw_value(&json!({})).unwrap()),
        };
        let refused = reply("\"q\"", &unsupported, Reply::Refuse).unwrap();
        assert_eq!(refused["id"], "q");
        assert_eq!(refused["error"]["code"], wire::METHOD_NOT_FOUND);
        assert_eq!(reply("{}", &approval, Reply::Refuse), None);
    }

    /// A custom prompt a browser note's comment names takes the comment's
    /// arguments, and the note's layouts follow what it expands to.
    #[test]
    fn a_notes_custom_prompt_expands_from_its_comment_only() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("prompts")).unwrap();
        std::fs::write(
            home.path().join("prompts/fix.md"),
            "Fix $1 now: $ARGUMENTS.\n",
        )
        .unwrap();
        let env = BTreeMap::from([("CODEX_HOME".to_owned(), home.path().display().to_string())]);
        let layout = r#"{"viewport":[1,1],"region":[0,0,1,1],"elements":[]}"#;
        let crop = |comment: &str| {
            let crop = chasm_model::Attachment::Image {
                blob: "a".repeat(64).parse().unwrap(),
                media_type: "image/png".into(),
                width: 1,
                height: 1,
                bytes: 1,
                name: Some("browser-note.png".into()),
                layout: Some(layout.into()),
                callouts: None,
            };
            chasm_model::browser_note::wire(comment, &[crop]).into_owned()
        };
        let note = crop("/prompts:fix the card");
        let layouts = &note["/prompts:fix the card".len()..];
        let content = [
            PromptContent::Text("[Image: source: /x]".into()),
            PromptContent::Text(note.clone()),
        ];
        assert_eq!(
            texts(&content, &env),
            [
                "[Image: source: /x]".to_owned(),
                format!("Fix the now: the card.{layouts}"),
            ]
        );
        // What Chasm tells a run is no argument.
        let run = "/prompts:fix the card\n\n<chasm-automation-run>\nIt's $1.";
        assert_eq!(
            texts(&[PromptContent::Text(run.into())], &env),
            ["Fix the now: the card.\n\n<chasm-automation-run>\nIt's $1."]
        );
        // Without a custom prompt, a note goes as it is.
        let plain = crop("/prompts:missing x");
        assert_eq!(texts(&[PromptContent::Text(plain.clone())], &env), [plain]);
        // Nor does a note that only quotes a custom prompt.
        let quoted = crop("see /prompts:fix x");
        assert_eq!(
            texts(&[PromptContent::Text(quoted.clone())], &env),
            [quoted]
        );
        // Nor any text but the prompt's own.
        let first = PromptContent::Text(note.clone());
        assert_eq!(texts(&[first, content[1].clone()], &env)[0], note);
    }

    #[test]
    fn a_prompt_and_choices_go_to_the_thread() {
        let action: ActionId = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
        let content = [
            PromptContent::Text("a".into()),
            PromptContent::Text("b".into()),
        ];
        assert!(
            Codex
                .prompt(
                    "i",
                    action,
                    &content,
                    None,
                    &BTreeMap::new(),
                    AgentMode::Default
                )
                .is_none()
        );
        let msg = parse(
            &Codex
                .prompt(
                    "i",
                    action,
                    &content,
                    Some(THREAD),
                    &BTreeMap::new(),
                    AgentMode::Default,
                )
                .unwrap(),
        )
        .remove(0);
        assert_eq!(msg["params"]["threadId"], THREAD);
        assert_eq!(msg["params"]["input"].as_array().unwrap().len(), 2);
        let home = tempfile::tempdir().unwrap();
        let (content, _) = crate::attach::image_prompt(home.path());
        let msg = parse(
            &Codex
                .prompt(
                    "i",
                    action,
                    &content,
                    Some(THREAD),
                    &BTreeMap::new(),
                    AgentMode::Default,
                )
                .unwrap(),
        )
        .remove(0);
        assert_eq!(msg["params"]["input"][1]["type"], "image");
        let model = parse(
            &Codex
                .choose("i", Choice::Model("gpt-6.2-sol"), Some(THREAD))
                .unwrap(),
        );
        assert_eq!(model[0]["params"]["model"], "gpt-6.2-sol");
        let effort = parse(
            &Codex
                .choose("i", Choice::Effort("low"), Some(THREAD))
                .unwrap(),
        );
        assert_eq!(effort[0]["params"]["effort"], "low");
        assert!(effort[0]["params"].get("serviceTier").is_none());
        for (tier, expected) in [
            ("priority", json!("priority")),
            (chasm_model::STANDARD, Value::Null),
        ] {
            let change = parse(
                &Codex
                    .choose("i", Choice::Speed(tier), Some(THREAD))
                    .unwrap(),
            );
            assert_eq!(
                change[0]["params"],
                json!({"threadId":THREAD,"serviceTier":expected})
            );
        }
        assert!(
            Codex
                .choose(
                    "i",
                    Choice::Mode(chasm_model::AgentMode::Plan),
                    Some(THREAD)
                )
                .is_none()
        );
        let interrupt = |turn| {
            parse(
                &Codex
                    .interrupt("i", &TurnCause::Resume {}, Some(THREAD), turn)
                    .unwrap(),
            )
            .remove(0)
        };
        assert_eq!(interrupt(Some("t1"))["params"]["turnId"], "t1");
        assert_eq!(interrupt(None)["params"]["turnId"], "");
    }

    #[test]
    fn answers_go_by_codex_s_question_ids() {
        let question = |id: &str, q: &str| chasm_model::Question {
            id: Some(id.into()),
            question: q.into(),
            header: None,
            options: vec![],
            multi_select: false,
        };
        let questions = vec![question("colour", "Which colour?"), question("why", "Why?")];
        let req = Request::Question {
            questions: questions.clone(),
        };
        let answers = vec![
            chasm_protocol::QuestionAnswer {
                question: "Which colour?".into(),
                labels: vec!["Teal".into()],
                text: None,
            },
            chasm_protocol::QuestionAnswer {
                question: "Why?".into(),
                labels: vec![],
                text: Some("calm".into()),
            },
        ];
        let line = Codex
            .reply(
                "7",
                &req,
                Reply::Answer {
                    questions: &questions,
                    answers: &answers,
                },
            )
            .unwrap();
        let msg = parse(&line).remove(0);
        assert_eq!(msg["id"], 7);
        assert_eq!(
            msg["result"]["answers"],
            json!({"colour": {"answers": ["Teal"]}, "why": {"answers": ["calm"]}})
        );
        // Denied, or refused for an interrupt, it answers none of them.
        for reply in [Reply::Deny { message: None }, Reply::Refuse] {
            let line = Codex.reply("8", &req, reply).unwrap();
            assert_eq!(
                parse(&line).remove(0),
                json!({"id": 8, "result": {"answers": {}}})
            );
        }
    }

    #[test]
    fn a_thread_s_rollout_is_found_by_its_id_newest_day_first() {
        let dir = tempfile::tempdir().unwrap();
        let env = BTreeMap::from([(
            chasm_model::Harness::CODEX_CONFIG_ENV.to_owned(),
            dir.path().display().to_string(),
        )]);
        let day = |d: &str| {
            let p = dir.path().join(d);
            std::fs::create_dir_all(&p).unwrap();
            p
        };
        let archived =
            day("archived_sessions").join(format!("rollout-2026-10-01T01-00-00_{THREAD}.jsonl"));
        std::fs::write(&archived, "").unwrap();
        assert_eq!(rollout(&env, THREAD), Some(archived));
        let old =
            day("sessions/2026/11/30").join(format!("rollout-2026-11-30T01-00-00-{THREAD}.jsonl"));
        std::fs::write(&old, "").unwrap();
        assert_eq!(rollout(&env, THREAD), Some(old));
        let new =
            day("sessions/2026/12/07").join(format!("rollout-2026-12-07T01-00-00-{THREAD}.jsonl"));
        std::fs::write(&new, "").unwrap();
        assert_eq!(rollout(&env, THREAD), Some(new));
        assert_eq!(rollout(&env, "01a24def-0000"), None);
        let zst = day("sessions/2026/12/08")
            .join(format!("rollout-2026-12-08T01-00-00-{THREAD}.jsonl.zst"));
        std::fs::write(&zst, "").unwrap();
        assert_eq!(rollout(&env, THREAD), Some(zst));
    }

    fn line(id: &str, name: &str) -> String {
        format!("{}\n", json!({"id": id, "thread_name": name}))
    }

    /// Every thread's name is read as an observer of it reads it.
    #[test]
    fn thread_names_take_each_threads_last_whole_line() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("session_index.jsonl");
        assert!(thread_names(&index).is_empty(), "no index");
        let other = "01a24def-bd19-7ba1-b239-cfdfe316bbf8";
        let cleared = "01a24def-bd19-7ba1-b239-cfdfe316bbf9";
        let text = line(THREAD, "first")
            + &line(other, "kept")
            + "not json\n"
            + &line(cleared, "named")
            + &line(THREAD, " renamed ")
            + &line(cleared, " ")
            + r#"{"id":"01a24def-bd19-7ba1-b239-cfdfe316bbf8","thread_name":"unfinished"#;
        std::fs::write(&index, &text).unwrap();
        let names = thread_names(&index);
        assert_eq!(names.len(), 2, "{names:?}");
        assert_eq!(names[THREAD], "renamed");
        assert_eq!(names[other], "kept");
    }

    #[test]
    fn unchanged_bursts_skip_index_opens_but_provider_changes_are_immediate() {
        let dir = tempfile::tempdir().unwrap();
        let mut names = Names {
            index: dir.path().join("session_index.jsonl"),
            ..Names::default()
        };
        let other = "01a24def-bd19-7ba1-b239-cfdfe316bbf8";
        let text = line(THREAD, "first") + &line(other, "second");
        std::fs::write(&names.index, &text).unwrap();
        let start = Instant::now();
        assert!(names.refresh_streaming(THREAD, start));
        for i in 1..=1000 {
            assert!(!names.refresh_streaming(THREAD, start + Duration::from_millis(i)));
        }
        assert_eq!((names.checks, names.opens), (5, 1));
        assert_eq!(names.bytes_read, text.len());
        let now = start + Duration::from_secs(1);
        assert!(names.refresh_streaming(other, now));
        assert_eq!(names.title.as_deref(), Some("second"));
        assert_eq!(names.opens, 2);

        std::fs::write(&names.index, text + &line(other, "late")).unwrap();
        assert!(!names.refresh_streaming(other, now + Duration::from_millis(1)));
        assert_eq!(names.opens, 2);
        // The actor's timer refreshes even without another output batch.
        let timer = names.next_check.unwrap();
        assert!(names.refresh_at(other, timer));
        assert_eq!(names.title.as_deref(), Some("late"));
        assert_eq!(names.opens, 3);
        assert!(!names.refresh_streaming(other, timer));
        assert_eq!(names.checks, 7);
    }

    #[test]
    fn a_thread_is_named_by_its_last_index_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut names = Names {
            index: dir.path().join("session_index.jsonl"),
            ..Names::default()
        };
        let text = line(THREAD, "first") + &line("other", "x") + &line(THREAD, " Fix the build ");
        std::fs::write(&names.index, &text[..text.len() - 1]).unwrap();
        assert!(names.refresh(THREAD));
        assert_eq!(names.title.as_deref(), Some("first"));
        assert!(!names.refresh(THREAD));
        assert_eq!(names.opens, 1);
        std::fs::write(&names.index, &text).unwrap();
        assert!(names.refresh(THREAD));
        assert_eq!(names.title.as_deref(), Some("Fix the build"));
        assert_eq!(names.bytes_read, 2 * text.len() - 1);
        assert!(!names.refresh(THREAD));

        let shorter = line(THREAD, "after truncation") + &line("other", THREAD);
        assert!(shorter.len() < text.len());
        std::fs::write(&names.index, &shorter).unwrap();
        assert!(names.refresh(THREAD));
        assert_eq!(names.title.as_deref(), Some("after truncation"));
    }

    #[test]
    fn complete_and_partial_names_can_span_multiple_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let mut names = Names {
            index: dir.path().join("session_index.jsonl"),
            ..Names::default()
        };
        let first = "α".repeat(INDEX_BLOCK + 1);
        let second = "β".repeat(INDEX_BLOCK + 1);
        let text = line(THREAD, &first) + &line(THREAD, &second);
        std::fs::write(&names.index, &text[..text.len() - 1]).unwrap();
        assert!(names.refresh(THREAD));
        assert_eq!(names.title.as_deref(), Some(first.as_str()));
        std::fs::write(&names.index, text).unwrap();
        assert!(names.refresh(THREAD));
        assert_eq!(names.title.as_deref(), Some(second.as_str()));
    }

    #[test]
    fn regrowth_can_hide_a_rename_at_or_before_the_old_eof() {
        let dir = tempfile::tempdir().unwrap();
        let other = "01a24def-bd19-7ba1-b239-cfdfe316bbf8";
        let old = line(THREAD, "old");
        let renamed = old.clone() + &line(THREAD, "new");
        let rewritten =
            renamed.clone() + &line("other", "short") + &line("other", &"y".repeat(300));
        for extra in [0, 300] {
            let mut names = Names {
                index: dir.path().join("session_index.jsonl"),
                ..Names::default()
            };
            let initial = old.clone() + &line(other, &"x".repeat(3 + extra));
            assert_eq!(initial.len(), renamed.len() + extra);
            assert!(rewritten.len() > initial.len());
            std::fs::write(&names.index, initial).unwrap();
            assert!(names.refresh(THREAD));
            let inode = names.index.metadata().unwrap().ino();

            std::fs::write(&names.index, &rewritten).unwrap();
            assert_eq!(names.index.metadata().unwrap().ino(), inode);
            assert!(names.refresh(THREAD));
            assert_eq!(names.title.as_deref(), Some("new"));
            assert!(!names.refresh(THREAD));
        }
    }

    #[test]
    fn rewrites_and_rotations_rediscover_the_latest_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut names = Names {
            index: dir.path().join("session_index.jsonl"),
            ..Names::default()
        };
        std::fs::write(&names.index, line("other", "x")).unwrap();
        assert!(!names.refresh(THREAD));
        std::fs::write(&names.index, line(THREAD, "one")).unwrap();
        assert!(names.refresh(THREAD));
        std::fs::write(&names.index, line(THREAD, "two")).unwrap();
        File::options()
            .write(true)
            .open(&names.index)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        assert!(names.refresh(THREAD));
        assert_eq!(names.title.as_deref(), Some("two"));

        for title in ["six", "longer"] {
            let replacement = dir.path().join("replacement");
            std::fs::write(&replacement, line(THREAD, title)).unwrap();
            std::fs::rename(replacement, &names.index).unwrap();
            assert!(names.refresh(THREAD));
            assert_eq!(names.title.as_deref(), Some(title));
        }

        std::fs::write(
            &names.index,
            line(THREAD, "new") + &line("other", "padding"),
        )
        .unwrap();
        assert!(names.refresh(THREAD));
        assert_eq!(names.title.as_deref(), Some("new"));

        let padding = line("other", &"x".repeat(300));
        std::fs::write(&names.index, line(THREAD, "one") + &padding).unwrap();
        assert!(names.refresh(THREAD));
        std::fs::write(
            &names.index,
            line(THREAD, "two") + &padding + &line("other", "more"),
        )
        .unwrap();
        assert!(names.refresh(THREAD));
        assert_eq!(names.title.as_deref(), Some("two"));
    }

    #[test]
    fn the_environment_keeps_codex_and_provider_settings_only() {
        for key in [
            "CODEX_HOME",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "AZURE_OPENAI_API_KEY",
        ] {
            assert!(inherits(key), "{key}");
        }
        for key in [
            "CODEX_THREAD_ID",
            "CODEX_SANDBOX",
            "EDITOR",
            "CHASM_CHANNEL",
        ] {
            assert!(!inherits(key), "{key}");
        }
    }
}
