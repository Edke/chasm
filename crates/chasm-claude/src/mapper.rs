//! One run's stream-json stdout as [`CanonicalEvent`]s.

use chasm_model::{raw_json, raw_json_or_text};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use crate::protocol::{result_aborted, result_error};
use chasm_model::{
    AgentInfo, AlwaysOffer, CanonicalEvent, Delta, FileStat, Harness, Hunk, Item, ItemBody, ItemId,
    ItemKind, ItemStatus, Notice, PermissionRule, PlanSpan, PlanWindow, RateLimitInfo, Request,
    RequestId, ResetCause, Resolution, RunEvidence, RunMapper, RunOutcome, RunSeq, RunTracker,
    ScopeId, StdoutLine, StepState, SubagentStats, TaskId, TaskKind, TaskProgress, TaskState,
    TaskStatus, ToolOutcome, ToolResult, TurnCause, TurnId, TurnOutcome, UsageSnapshot,
};
use serde_json::Value;

use crate::tools;

/// The text Claude Code writes as a user message when the user interrupts
/// a turn: `[Request interrupted by user]`, or `... for tool use]` when a
/// tool call was cut off. The turn's result says the same.
pub const INTERRUPTED: &str = "[Request interrupted by user";

/// The start of the error result Claude Code gives a tool call the user
/// interrupted, for frames without `tool_result_meta`. A tool chasm denied
/// gets chasm's message instead.
const TOOL_INTERRUPTED: &str = "The user doesn't want to proceed with this tool use.";

/// Starts of the user lines Claude Code writes for a slash command's
/// output. The command itself ([`command_prompt`]) is the prompt.
const COMMAND_OUTPUT: &[&str] = &[
    "<local-command-stdout>",
    "<local-command-stderr>",
    "<local-command-caveat>",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolResultState {
    NoResult,
    Pending,
    Received,
}

/// Decodes one run's stdout, a line at a time, in order. See the crate docs
/// for what each frame becomes.
///
/// The events depend only on the lines and their offsets and times, so
/// decoding a run again from its first line gives the same events and item
/// IDs. State that crosses lines (open turn, block counters, tool calls,
/// tasks, open requests) lives here, so a run is always decoded from its
/// start.
/// The model Claude names on the messages it makes itself, not a model's.
const SYNTHETIC_MODEL: &str = "<synthetic>";

#[derive(Debug)]
pub struct Mapper {
    run: RunTracker,
    /// The model of the latest init, whose context window `result` usage
    /// reports.
    model: Option<String>,
    /// `total_cost_usd` of the last result: Claude reports the run's total,
    /// usage the turn's share.
    cost: f64,
    turn: Option<TurnId>,
    turns: u32,
    /// A task whose completion was reported while no turn was open: Claude
    /// starts a turn of its own to report it.
    woken_by: Option<TaskId>,
    /// A command reported stopped while no turn was open: Claude starts a
    /// turn of its own if it stopped it at its time limit, and none if the
    /// host did.
    stopped: Option<TaskId>,
    /// The turn's model call was refused for want of a login.
    signed_out: bool,
    /// Background subagents that ended, in order, whose turns Claude has
    /// yet to start: it starts one for each, once no turn is open.
    relays: VecDeque<TaskId>,
    /// User messages Claude started or echoed: it can echo one twice.
    prompts: HashSet<String>,
    /// User message echoes and final assistant frames seen, by `uuid`.
    finals: HashSet<String>,
    /// Next content block index of each assistant message, counted over its
    /// final frames.
    blocks: HashMap<String, u32>,
    /// The message each scope is streaming, by `parent_tool_use_id`.
    streaming: HashMap<Option<String>, String>,
    /// Items started by stream events, by message ID and block index.
    streamed: HashMap<String, Vec<(u64, ItemId)>>,
    /// Items started and not yet completed, with their first evidence time.
    open: HashMap<ItemId, i64>,
    /// Tool calls by `tool_use_id`, and their result state.
    tools: HashMap<String, ToolResultState>,
    /// The task each tool call started, by `tool_use_id`.
    tool_tasks: HashMap<String, TaskId>,
    /// `Agent` (or `Task`) calls, by `tool_use_id`.
    subagent_calls: HashSet<String>,
    /// Subagents' tool calls told as steps under way, by `tool_use_id`,
    /// with their subagent's task and, for an edit call, what it changes
    /// until its result says whether it applied.
    steps: HashMap<String, (TaskId, Option<FileStat>)>,
    tasks: BTreeMap<TaskId, Task>,
    /// Open blocking requests by provider ID.
    requests: HashMap<String, Asked>,
    /// The efforts chasm's `apply_flag_settings` requests give, by request
    /// ID, until Claude answers them.
    efforts: HashMap<String, Option<String>>,
    /// Only the latest mode request can release queued prompts.
    mode_request: Option<(String, String)>,
    /// The permission mode Claude last reported.
    mode: Option<String>,
    /// Main-scope calls of the tools that change the task list, by
    /// `tool_use_id`, until both the call and its result are known: either
    /// can come first.
    todo_calls: HashMap<String, TodoCall>,
    /// The main-scope message whose usage was last reported as the
    /// context's size: Claude repeats it on every block's frame.
    measured: Option<String>,
    /// Each model's context window, as results report them.
    windows: HashMap<String, u64>,
    /// The commands, skills and agents a prompt can name.
    commands: crate::commands::Catalog,
    /// The notification keys shown in the turn: one shows once a turn.
    notified: HashSet<String>,
    /// Main-scope `Skill` calls, by `tool_use_id`.
    skill_calls: HashSet<String>,
    /// The main-scope `Skill` calls whose results loaded their skills, in
    /// order, until the instructions Claude got with each, which follow the
    /// results, or the next model output or turn result.
    skill_loaded: VecDeque<String>,
    /// What the turn's failed Stop hooks wrote, for the notification that
    /// tells of them.
    hook_errors: Vec<String>,
    /// The turn in which the context was last compacted or reset: the
    /// echo of a context command there is told by its notice.
    context_turn: Option<TurnId>,
    /// Prompt cache time and TTL of the latest main-scope model request,
    /// cleared when the context is compacted or reset.
    prompt_cache: Option<chasm_model::PromptCache>,
    /// Provider UUID of the Chasm idle compaction currently running, if any.
    idle_compact_uuid: Option<String>,
    /// Provider UUIDs of Chasm idle compactions written to stdin and not yet
    /// started on stdout (handles Claude versions without `command_lifecycle`).
    pending_idle_compacts: VecDeque<String>,
    /// Provider UUIDs of Chasm idle compactions whose turns ended in this run.
    settled_idle_compacts: Vec<String>,
}

#[derive(Debug, Default)]
struct TodoCall {
    /// The tool's name and input.
    call: Option<(String, Value)>,
    /// A successful result's `tool_use_result` and text; `None` inside for
    /// a failed one.
    result: Option<Option<(Value, String)>>,
}

#[derive(Debug)]
struct Task {
    state: TaskState,
    /// The files a subagent's applied edits changed, in the order first
    /// changed.
    files: Vec<FileStat>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    Approval,
    Question,
    Unsupported,
}

/// Claude's stdout is nearly all its evidence: chasm's writes come back as
/// echoes on it. Efforts and refused modes aren't named in the answer.
impl RunMapper for Mapper {
    fn evidence(&mut self, ev: RunEvidence<'_>) -> Vec<CanonicalEvent> {
        match ev {
            RunEvidence::Out {
                offset,
                line,
                at_ms,
            } => self.line(offset, line, at_ms),
            RunEvidence::In { bytes, .. } => {
                self.written(bytes);
                Vec::new()
            }
        }
    }

    fn ends_plainly(&self) -> bool {
        true
    }

    fn prompt_cache(&self) -> Option<chasm_model::PromptCache> {
        self.prompt_cache
    }

    fn settled_idle_compacts(&self) -> &[String] {
        &self.settled_idle_compacts
    }

    fn end(&mut self, outcome: RunOutcome) -> Vec<CanonicalEvent> {
        Mapper::end(self, outcome)
    }
}

fn report_speed(frame: &Value, out: &mut Vec<CanonicalEvent>) {
    let Some(state) = frame["fast_mode_state"].as_str() else {
        return;
    };
    let tier = match state {
        "on" | "cooldown" => "fast",
        "off" => chasm_model::STANDARD,
        _ => return,
    };
    out.push(CanonicalEvent::Speed {
        report: chasm_model::SpeedReport {
            tier: tier.into(),
            cooldown: state == "cooldown",
            disabled_reason: frame["fast_mode_disabled_reason"]
                .as_str()
                .map(str::to_owned),
        },
    });
}

impl Mapper {
    /// Remember the choices whose answers need the original request.
    fn written(&mut self, bytes: &[u8]) {
        for line in bytes.split(|b| *b == b'\n') {
            let Ok(frame) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let request = &frame["request"];
            if frame["type"] == "control_request"
                && request["subtype"] == "set_permission_mode"
                && let Some(id) = frame["request_id"]
                    .as_str()
                    .filter(|id| id.starts_with("chasm-"))
                && let Some(mode) = request["mode"].as_str()
            {
                self.mode_request = Some((id.to_owned(), mode.to_owned()));
            }
            if frame["type"] == "control_request"
                && request["subtype"] == "apply_flag_settings"
                && let Some(effort) = request["settings"].get("effortLevel")
                && let Some(id) = frame["request_id"].as_str()
            {
                let effort = effort.as_str().map(str::to_owned);
                self.efforts.insert(id.to_owned(), effort);
            }
            if frame["type"] == "user"
                && let Some(uuid) = frame["uuid"].as_str()
                && crate::protocol::is_idle_compact_uuid(uuid)
            {
                self.pending_idle_compacts.push_back(uuid.to_owned());
            }
        }
    }

    /// Reports Claude's permission mode, if it changed.
    fn set_mode(&mut self, mode: &str, out: &mut Vec<CanonicalEvent>) {
        if self.mode.as_deref() != Some(mode) {
            self.mode = Some(mode.to_owned());
            out.push(CanonicalEvent::Mode {
                mode: mode.to_owned(),
            });
        }
    }

    pub fn new(run: RunSeq) -> Self {
        Self {
            run: RunTracker::new(run),
            model: None,
            cost: 0.0,
            turn: None,
            turns: 0,
            woken_by: None,
            stopped: None,
            signed_out: false,
            relays: VecDeque::new(),
            prompts: HashSet::new(),
            finals: HashSet::new(),
            blocks: HashMap::new(),
            streaming: HashMap::new(),
            streamed: HashMap::new(),
            open: HashMap::new(),
            tools: HashMap::new(),
            tool_tasks: HashMap::new(),
            subagent_calls: HashSet::new(),
            steps: HashMap::new(),
            tasks: BTreeMap::new(),
            requests: HashMap::new(),
            efforts: HashMap::new(),
            mode_request: None,
            mode: None,
            todo_calls: HashMap::new(),
            measured: None,
            windows: HashMap::new(),
            commands: Default::default(),
            notified: HashSet::new(),
            skill_calls: HashSet::new(),
            skill_loaded: VecDeque::new(),
            hook_errors: Vec::new(),
            context_turn: None,
            prompt_cache: None,
            idle_compact_uuid: None,
            pending_idle_compacts: VecDeque::new(),
            settled_idle_compacts: Vec::new(),
        }
    }

    /// Decodes the stdout line at `offset` of `out.bin`, read at `at_ms`
    /// (Unix milliseconds, from `out.idx`). `line` is the whole line as
    /// spooled, with its `\n`, or the unterminated last bytes of a run that
    /// ended mid-write. Blank lines give nothing.
    ///
    /// The first line that isn't blank starts the run, and a frame naming a
    /// new provider session starts it again with that session, which the
    /// reducer takes as an update.
    pub fn line(&mut self, offset: u64, line: &[u8], at_ms: i64) -> Vec<CanonicalEvent> {
        let at = StdoutLine::new(offset, line, at_ms);
        let mut out = Vec::new();
        let text = at.payload();
        if text.iter().all(u8::is_ascii_whitespace) {
            return out;
        }
        if self.try_fast_stream_delta(text, &mut out) {
            return out;
        }
        match serde_json::from_slice::<Value>(text) {
            Ok(frame) => {
                self.run.ensure(frame["session_id"].as_str(), &mut out);
                if let Some(ev) = CanonicalEvent::interaction(self.run.seq, &frame) {
                    out.push(ev);
                } else if !self.frame(&frame, &at, &mut out) {
                    out.push(CanonicalEvent::Raw {
                        at: at.position(self.run.seq),
                        json: raw_json(text),
                    });
                }
            }
            // A torn last record, or output that isn't stream-json: kept as
            // its text.
            Err(_) => {
                self.run.ensure(None, &mut out);
                out.push(CanonicalEvent::Raw {
                    at: at.position(self.run.seq),
                    json: raw_json_or_text(text),
                });
            }
        }
        out
    }

    /// The run ended as `outcome`, after its last line. What it left open
    /// (a turn, tool calls without a result, running tasks) is the
    /// reducer's to close.
    pub fn end(&mut self, outcome: RunOutcome) -> Vec<CanonicalEvent> {
        let mut out = Vec::new();
        self.run.ensure(None, &mut out);
        out.push(CanonicalEvent::RunEnded { outcome });
        out
    }

    /// Maps one frame. Returns `false` for a frame it doesn't know, or
    /// knows only in part, which the caller keeps as
    /// [`CanonicalEvent::Raw`].
    fn frame(&mut self, frame: &Value, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) -> bool {
        let subtype = frame["subtype"].as_str().unwrap_or_default();
        match frame["type"].as_str().unwrap_or_default() {
            "system" => self.system(frame, subtype, out),
            "user" => self.user(frame, at, out),
            "assistant" => self.assistant(frame, at, out),
            "stream_event" => self.stream_event(frame, at, out),
            "result" => {
                self.result(frame, out);
                true
            }
            "control_request" => {
                self.control_request(frame, at, out);
                true
            }
            "control_cancel_request" => {
                let id = frame["request_id"].as_str().unwrap_or_default();
                self.resolve(id, Resolution::Cancelled {}, out);
                true
            }
            "control_response" => {
                self.control_response(&frame["response"], out);
                true
            }
            "rate_limit_event" => {
                let info = &frame["rate_limit_info"];
                let Some(status) = info["status"].as_str() else {
                    return false;
                };
                out.push(CanonicalEvent::RateLimit {
                    limit: RateLimitInfo {
                        status: status.to_owned(),
                        resets_at_ms: info["resetsAt"].as_i64().and_then(|s| s.checked_mul(1000)),
                        windows: plan_windows(info),
                    },
                });
                true
            }
            // Claude took a user message off its queue: the prompt's turn
            // starts here, before the echo, which can come late (`/compact`
            // echoes after compacting).
            "command_lifecycle" => {
                if frame["state"] == "started"
                    && let Some(uuid) = frame["command_uuid"].as_str()
                    && self.turn.is_none()
                    && self.prompts.insert(uuid.to_owned())
                {
                    self.start_prompt_turn(uuid, out);
                }
                true
            }
            // The conversation was dropped for a new one, which Claude
            // reports under a new session ID from the next frame on.
            "conversation_reset" => {
                let cause = match frame["trigger"].as_str() {
                    Some("clear") => ResetCause::Clear,
                    Some("plan_mode_exit") => ResetCause::PlanExit,
                    Some("fresh_session") => ResetCause::FreshSession,
                    Some("onboarding") => ResetCause::Onboarding,
                    _ => ResetCause::Other,
                };
                self.context_turn = self.turn;
                self.prompt_cache = None;
                out.push(CanonicalEvent::ContextReset { cause });
                true
            }
            "tool_progress" => {
                // A heartbeat can name the call as its parent.
                if ["tool_use_id", "parent_tool_use_id"]
                    .iter()
                    .filter_map(|&key| frame[key].as_str())
                    .any(|id| {
                        self.tool_tasks
                            .get(id)
                            .and_then(|task| self.tasks.get(task))
                            .map_or_else(
                                || {
                                    self.turn.is_some()
                                        && self.tools.get(id) == Some(&ToolResultState::Pending)
                                },
                                |task| task.state.status == TaskStatus::Running,
                            )
                    })
                {
                    out.push(CanonicalEvent::WorkObserved {});
                }
                true
            }
            "keep_alive" => true,
            _ => false,
        }
    }

    fn system(&mut self, frame: &Value, subtype: &str, out: &mut Vec<CanonicalEvent>) -> bool {
        report_speed(frame, out);
        if matches!(subtype, "init" | "commands_changed")
            && let Some(commands) = self.commands.frame(frame)
        {
            out.push(CanonicalEvent::Commands { commands });
        }
        match subtype {
            // Commands loaded or unloaded mid-run, such as a plugin's.
            "commands_changed" => {}
            // Sent again at the start of every turn, with the model and
            // permission mode in use, and the commands in force.
            "init" => {
                if let Some(model) = frame["model"].as_str() {
                    self.set_model(model, out);
                }
                if let Some(mode) = frame["permissionMode"].as_str() {
                    self.set_mode(mode, out);
                }
            }
            // Sent when the permission mode changes, as approving a plan
            // does, and as a compaction starts and ends.
            "status" => {
                if let Some(mode) = frame["permissionMode"].as_str() {
                    self.set_mode(mode, out);
                }
                if frame["status"] == "compacting" {
                    if self.turn.is_none()
                        && let Some(uuid) = self.pending_idle_compacts.pop_front()
                        && self.prompts.insert(uuid.clone())
                    {
                        self.start_prompt_turn(&uuid, out);
                    }
                    self.context_turn = self.turn;
                    out.push(CanonicalEvent::Compacting {});
                }
                // A success is told by the boundary that follows it.
                if frame["compact_result"] == "failed" {
                    out.push(CanonicalEvent::CompactFailed {
                        message: text(&frame["compact_error"]),
                    });
                }
            }
            "compact_boundary" => {
                if self.turn.is_none()
                    && let Some(uuid) = self.pending_idle_compacts.pop_front()
                    && self.prompts.insert(uuid.clone())
                {
                    self.start_prompt_turn(&uuid, out);
                }
                self.context_turn = self.turn;
                self.prompt_cache = None;
                let meta = &frame["compact_metadata"];
                out.push(CanonicalEvent::Compacted {
                    pre_tokens: meta["pre_tokens"].as_u64(),
                    post_tokens: meta["post_tokens"].as_u64(),
                });
            }
            "task_started" => self.task_started(frame, out),
            "task_updated" => {
                let patch = &frame["patch"];
                if let Some(task) = frame["task_id"]
                    .as_str()
                    .and_then(|id| self.tasks.get_mut(&TaskId(id.to_owned())))
                    && let Some(backgrounded) = patch["is_backgrounded"].as_bool()
                    && task.state.backgrounded != backgrounded
                {
                    task.state.backgrounded = backgrounded;
                    out.push(CanonicalEvent::TaskUpdated {
                        task: task.state.clone(),
                    });
                }
                self.task_status(frame, patch["status"].as_str(), out);
            }
            "task_notification" => {
                let status = frame["status"].as_str();
                self.task_status(frame, status, out);
                self.subagent_reported(frame, out);
                // Claude starts a turn for what finished on its own, and
                // for a command it stopped at its time limit. That one's
                // frame reads like one the host stopped, which gets no
                // turn: only a turn that starts without a prompt tells
                // them apart. A background subagent gets a turn however it
                // ended, once no turn is open. The tasks of a subagent's
                // own calls get none.
                let task = (frame["task_id"].as_str())
                    .and_then(|id| self.tasks.get(&TaskId(id.to_owned())));
                match task {
                    Some(task) if task.state.parent.is_some() => {}
                    Some(task) if task.state.kind == TaskKind::Subagent => {
                        if task.state.backgrounded && !self.relays.contains(&task.state.id) {
                            self.relays.push_back(task.state.id.clone());
                        }
                    }
                    _ => {
                        if self.turn.is_none()
                            && let Some(id) = frame["task_id"].as_str()
                        {
                            let id = Some(TaskId(id.to_owned()));
                            match status {
                                Some("completed" | "failed") => self.woken_by = id,
                                Some("stopped") => self.stopped = id,
                                _ => {}
                            }
                        }
                    }
                }
            }
            "task_progress" => self.task_progress(frame, out),
            // A git command of the agent's changed the repository.
            "vcs_state_changed" => {
                let Some(kind) = frame["kind"].as_str() else {
                    return false;
                };
                out.push(CanonicalEvent::Noted {
                    notice: Notice::Vcs {
                        kind: kind.to_owned(),
                        branch: text(&frame["branch"]),
                        cwd: text(&frame["cwd"]),
                    },
                });
            }
            // A command of the agent's opened, merged or otherwise acted on
            // a pull request.
            "code_change_published" => {
                let (Some(url), Some(identifier)) =
                    (text(&frame["url"]), text(&frame["identifier"]))
                else {
                    return false;
                };
                out.push(CanonicalEvent::Noted {
                    notice: Notice::Published {
                        provider: text(&frame["provider"]).unwrap_or_default(),
                        url,
                        repo: text(&frame["repo"]).unwrap_or_default(),
                        identifier,
                        action: text(&frame["action"]),
                        branch: text(&frame["branch"]),
                    },
                });
            }
            "notification" => self.notification(frame, out),
            "hook_response" => {
                let failed = frame["outcome"] == "error"
                    || frame["exit_code"].as_i64().is_some_and(|c| c != 0);
                if failed && frame["hook_event"] == "Stop" {
                    let said = [&frame["stderr"], &frame["output"], &frame["stdout"]]
                        .into_iter()
                        .filter_map(|v| v.as_str())
                        .map(str::trim)
                        .find(|s| !s.is_empty());
                    let name = frame["hook_name"].as_str().unwrap_or("Stop hook");
                    let said = match said {
                        Some(said) => format!("{name}:\n{said}"),
                        None => match frame["exit_code"].as_i64() {
                            Some(code) => format!("{name}: exit code {code}"),
                            None => format!("{name} failed"),
                        },
                    };
                    self.hook_errors.push(said);
                }
            }
            // A notice Claude shows on its own line, as a hook's feedback.
            "informational" => {
                let Some(content) = text(&frame["content"]) else {
                    return false;
                };
                let warn = frame["level"] == "warning";
                note(content, warn, None, out);
            }
            // Claude switched models for the turn, or kept one that refused.
            "model_fallback"
            | "model_consent_fallback"
            | "model_refusal_fallback"
            | "model_refusal_no_fallback" => {
                let Some(content) = text(&frame["content"]) else {
                    return false;
                };
                note(content, subtype != "model_consent_fallback", None, out);
            }
            "memory_recall" => {
                let paths: Vec<&str> = (frame["memories"].as_array().into_iter().flatten())
                    .filter_map(|m| m["path"].as_str())
                    .collect();
                if !paths.is_empty() {
                    let n = paths.len();
                    let text = format!("Recalled {n} memor{}", if n == 1 { "y" } else { "ies" });
                    note(text, false, Some(paths.join("\n")), out);
                }
            }
            "instruction_size_warning" => {
                let (Some(total), Some(limit)) = (
                    frame["total_chars"].as_u64(),
                    frame["total_limit_chars"].as_u64(),
                ) else {
                    return false;
                };
                let text = format!("Instruction files are long: {total} characters, over {limit}");
                note(text, true, None, out);
            }
            "file_attachments_missing" => {
                let n = frame["missing"].as_array().map_or(0, Vec::len);
                let text = match n {
                    1 => "An attachment didn't reach the agent".to_owned(),
                    n => format!("{n} attachments didn't reach the agent"),
                };
                note(text, true, None, out);
            }
            "plugin_install" => {
                if frame["status"] == "failed" {
                    let name = frame["name"].as_str().unwrap_or("A plugin");
                    let error = frame["error"].as_str().map(str::to_owned);
                    note(format!("{name} didn't install"), true, error, out);
                }
            }
            "api_retry" => {
                if frame["parent_tool_use_id"].is_null() {
                    out.push(CanonicalEvent::ProviderRetry {
                        retry: Some(chasm_model::ProviderRetry::new(
                            frame["attempt"].as_u64(),
                            frame["max_retries"].as_u64(),
                            frame["retry_delay_ms"].as_f64(),
                            text(&frame["error"])
                                .filter(|s| s != "unknown")
                                .or_else(|| text(&frame["error"]["message"]))
                                .or_else(|| {
                                    frame["error_status"].as_u64().map(|s| format!("HTTP {s}"))
                                }),
                        )),
                    });
                }
            }
            // The background task list repeats what the task frames say; a
            // denied tool call's result tells of it. The rest is transient
            // state or for other hosts.
            "background_tasks_changed"
            | "thinking_tokens"
            | "session_state_changed"
            | "hook_started"
            | "hook_progress"
            | "permission_denied"
            | "permission_check_status"
            | "post_turn_summary"
            | "task_summary"
            | "session_metadata"
            | "session_title_changed"
            | "elicitation_complete"
            | "files_persisted"
            | "mirror_error"
            | "feedback_draft_queued"
            | "dev_intent"
            | "per_turn_effort_changed"
            | "control_request_progress"
            | "turn_preempted"
            | "peer_message_hold" => {}
            _ if subtype.starts_with("ui_") => {}
            _ => return false,
        }
        true
    }

    /// A notification Claude shows in its terminal, once per key a turn:
    /// a warning for an error, with the output of the Stop hooks that
    /// failed when it tells of them.
    fn notification(&mut self, frame: &Value, out: &mut Vec<CanonicalEvent>) {
        let Some(text) = frame["text"].as_str() else {
            return;
        };
        let key = frame["key"].as_str().unwrap_or_default();
        if !key.is_empty() && !self.notified.insert(key.to_owned()) {
            return;
        }
        let warn = matches!(frame["color"].as_str(), Some("error" | "warning"))
            || key.contains("error")
            || key.contains("failed");
        let detail = (key == "stop-hook-error" && !self.hook_errors.is_empty())
            .then(|| self.hook_errors.join("\n\n"));
        note(without_key_hint(text).to_owned(), warn, detail, out);
    }

    fn user(&mut self, frame: &Value, at: &StdoutLine<'_>, out: &mut Vec<CanonicalEvent>) -> bool {
        // Claude serializes queued task notifications as replayed user
        // messages. Their origin distinguishes them from a user who quotes
        // the same markup; the system task frames carry the task state.
        if frame["origin"]["kind"] == "task-notification" {
            return true;
        }
        let content = &frame["message"]["content"];
        let results: Vec<&Value> = content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "tool_result")
            .collect();
        if !results.is_empty() {
            for block in results {
                self.tool_result(frame, block, at, out);
            }
            return true;
        }
        let text = tools::content_text(content);
        if frame["parent_tool_use_id"].is_string() {
            // A subagent's prompt, which its subagent item already holds.
            return true;
        }
        let command_output = COMMAND_OUTPUT.iter().any(|start| text.starts_with(start));
        if (frame["isSynthetic"] == true || frame["isMeta"] == true)
            && frame["isCompactSummary"] != true
            && !command_output
            && !text.trim().is_empty()
            && let Some(uuid) = frame["uuid"].as_str()
            && let Some(call) = self.skill_call(frame)
        {
            let id = ItemId::skill_instructions(uuid);
            let parent = Some(ItemId::tool(self.run.seq, &call));
            let body = ItemBody::SkillInstructions { text };
            let item = self.item(id, ScopeId::Main {}, parent, body, ItemStatus::Complete, at);
            out.push(CanonicalEvent::ItemCompleted { item });
            return true;
        }
        if command_output
            || frame["isSynthetic"] == true
            || frame["isCompactSummary"] == true
            || frame["isMeta"] == true
        {
            return true;
        }
        if frame["isReplay"] == true {
            return self.prompt(frame, &text, at, out);
        }
        // The turn's result reports the interrupt.
        if text.starts_with(INTERRUPTED) {
            return true;
        }
        false
    }

    /// The `Skill` call whose instructions user message `frame` carries:
    /// the one it names, or the first loaded whose instructions haven't
    /// come.
    fn skill_call(&mut self, frame: &Value) -> Option<String> {
        match frame["sourceToolUseID"].as_str() {
            Some(call) => {
                let named = self.skill_calls.contains(call).then(|| call.to_owned());
                self.skill_loaded.retain(|loaded| loaded != call);
                named
            }
            None => self.skill_loaded.pop_front(),
        }
    }

    /// The echo of a user message: the prompt of the running turn or one
    /// sent into it, or a prompt whose start Claude didn't report.
    fn prompt(
        &mut self,
        frame: &Value,
        text: &str,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) -> bool {
        let Some(uuid) = frame["uuid"].as_str() else {
            return false;
        };
        // Echoed again.
        if !self.finals.insert(uuid.to_owned()) {
            return true;
        }
        if self.prompts.insert(uuid.to_owned()) && self.turn.is_none() {
            self.start_prompt_turn(uuid, out);
        }
        let text = command_prompt(text).unwrap_or_else(|| text.to_owned());
        // A context command's notice tells all it did, and Chasm's own idle
        // compaction never shows as a user prompt bubble.
        if crate::protocol::is_idle_compact_uuid(uuid)
            || (self.turn.is_some()
                && self.context_turn == self.turn
                && Harness::Claude.context_command(&text).is_some())
        {
            return true;
        }
        let id = ItemId::user(uuid);
        let body = ItemBody::UserMessage {
            attachments: Vec::new(),
            text,
            action: None,
            source: None,
            steers: None,
        };
        let item = self.item(id, ScopeId::Main {}, None, body, ItemStatus::Complete, at);
        out.push(CanonicalEvent::ItemCompleted { item });
        true
    }

    fn assistant(
        &mut self,
        frame: &Value,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) -> bool {
        let message = &frame["message"];
        let (Some(blocks), Some(message_id)) =
            (message["content"].as_array(), message["id"].as_str())
        else {
            return false;
        };
        let uuid = frame["uuid"].as_str();
        if let Some(uuid) = uuid
            && !self.finals.insert(uuid.to_owned())
        {
            return true;
        }
        let (scope, parent) = self.scope(frame);
        // Claude's own stand-in reply to a prompt it couldn't send for
        // want of a login, "Not logged in · Please run /login": the turn
        // ends signed out, which says so itself.
        if parent.is_none() && frame["error"] == "authentication_failed" {
            self.ensure_turn(out);
            self.signed_out = true;
            return true;
        }
        if parent.is_none() {
            self.ensure_turn(out);
            self.measure(message, message_id, at.at_ms(), out);
            self.skill_loaded.clear();
        }
        // An interrupt cut the message short; this is what it got to.
        let status = if frame["aborted"] == true {
            ItemStatus::Interrupted
        } else {
            ItemStatus::Complete
        };
        let mut known = true;
        for block in blocks {
            let next = self.blocks.entry(message_id.to_owned()).or_default();
            let index = *next;
            *next += 1;
            let text = |key| block[key].as_str().unwrap_or_default().to_owned();
            let (id, body) = match block["type"].as_str() {
                Some("text") => (
                    ItemId::message_block(self.run.seq, message_id, index),
                    ItemBody::AssistantText {
                        text: text("text"),
                        // A subagent's text is on a side chain, not the session's.
                        resume_at: uuid.filter(|_| parent.is_none()).map(str::to_owned),
                    },
                ),
                Some("thinking") => (
                    ItemId::message_block(self.run.seq, message_id, index),
                    ItemBody::Reasoning {
                        text: text("thinking"),
                    },
                ),
                Some("redacted_thinking") => (
                    ItemId::message_block(self.run.seq, message_id, index),
                    ItemBody::Reasoning {
                        text: String::new(),
                    },
                ),
                Some("tool_use") if let Some(tool_id) = block["id"].as_str() => {
                    let name = block["name"].as_str().unwrap_or_default();
                    let body = tools::body(name, &block["input"]);
                    self.note_tool(tool_id, accepts_result(&body));
                    if matches!(body, ItemBody::Subagent { .. }) {
                        self.subagent_calls.insert(tool_id.to_owned());
                    }
                    if let ScopeId::Agent { task } = &scope {
                        self.step_started(task, tool_id, name, &block["input"], out);
                    }
                    if parent.is_none() && name == "Skill" {
                        self.skill_calls.insert(tool_id.to_owned());
                    }
                    if parent.is_none() && tools::changes_todos(name) {
                        let call = self.todo_calls.entry(tool_id.to_owned()).or_default();
                        call.call = Some((name.to_owned(), block["input"].clone()));
                        self.apply_todo_call(tool_id, out);
                    }
                    (ItemId::tool(self.run.seq, tool_id), body)
                }
                // Kept raw with the whole frame.
                _ => {
                    known = false;
                    continue;
                }
            };
            let item = self.item(id, scope.clone(), parent.clone(), body, status, at);
            out.push(CanonicalEvent::ItemCompleted { item });
        }
        known
    }

    fn stream_event(
        &mut self,
        frame: &Value,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) -> bool {
        let event = &frame["event"];
        let key = frame["parent_tool_use_id"].as_str().map(str::to_owned);
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => {
                let Some(id) = event["message"]["id"].as_str() else {
                    return false;
                };
                // The call's input is known from its start.
                if key.is_none() {
                    self.measure(&event["message"], id, at.at_ms(), out);
                }
                self.streaming.insert(key, id.to_owned());
                true
            }
            "content_block_start" => {
                let (Some(message), Some(index)) =
                    (self.streaming.get(&key).cloned(), event["index"].as_u64())
                else {
                    return false;
                };
                let block = &event["content_block"];
                let (id, kind) = match block["type"].as_str() {
                    Some("text") => (
                        ItemId::message_block(self.run.seq, &message, index as u32),
                        ItemKind::AssistantText {},
                    ),
                    Some("thinking" | "redacted_thinking") => (
                        ItemId::message_block(self.run.seq, &message, index as u32),
                        ItemKind::Reasoning {},
                    ),
                    Some("tool_use") if let Some(tool_id) = block["id"].as_str() => {
                        let name = block["name"].as_str().unwrap_or_default();
                        if key.is_none() && tools::changes_todos(name) {
                            self.todo_calls.entry(tool_id.to_owned()).or_default();
                        }
                        let kind = tools::kind(name);
                        if kind == (ItemKind::Subagent {}) {
                            self.subagent_calls.insert(tool_id.to_owned());
                        }
                        // Its result can come before its final frame.
                        let takes_result =
                            matches!(kind, ItemKind::ToolCall { .. } | ItemKind::Subagent {});
                        self.note_tool(tool_id, takes_result);
                        (ItemId::tool(self.run.seq, tool_id), kind)
                    }
                    // Its final frame says what it is.
                    _ => return true,
                };
                let (scope, parent) = self.scope(frame);
                if parent.is_none() {
                    self.ensure_turn(out);
                }
                self.open.entry(id.clone()).or_insert(at.at_ms());
                let blocks = self.streamed.entry(message).or_default();
                if let Some((_, existing)) = blocks.iter_mut().find(|(i, _)| *i == index) {
                    *existing = id.clone();
                } else {
                    blocks.push((index, id.clone()));
                }
                out.push(CanonicalEvent::ItemStarted {
                    id: id.clone(),
                    kind,
                    scope,
                    parent,
                });
                for key in ["text", "thinking"] {
                    if let Some(text) = block[key].as_str().filter(|t| !t.is_empty()) {
                        out.push(CanonicalEvent::ItemDelta {
                            id: id.clone(),
                            delta: Delta::Text {
                                text: text.to_owned(),
                            },
                        });
                    }
                }
                true
            }
            "content_block_delta" => {
                let delta = &event["delta"];
                let delta = match delta["type"].as_str() {
                    Some("text_delta") => delta["text"].as_str().map(|text| Delta::Text {
                        text: text.to_owned(),
                    }),
                    Some("thinking_delta") => delta["thinking"].as_str().map(|text| Delta::Text {
                        text: text.to_owned(),
                    }),
                    Some("input_json_delta") => {
                        delta["partial_json"]
                            .as_str()
                            .map(|partial_json| Delta::ToolInput {
                                partial_json: partial_json.to_owned(),
                            })
                    }
                    // The thinking block's signature, and citations, which
                    // the final frame carries.
                    Some("signature_delta" | "citations_delta") => return true,
                    _ => return false,
                };
                let Some(delta) = delta else {
                    return false;
                };
                let item = event["index"]
                    .as_u64()
                    .and_then(|index| self.streamed_item(key.as_deref(), index));
                let empty = matches!(&delta,
                    Delta::Text { text } | Delta::ToolInput { partial_json: text } if text.is_empty());
                // A block whose start chasm doesn't stream has no item.
                if let Some(id) = item
                    && !empty
                {
                    out.push(CanonicalEvent::ItemDelta {
                        id: id.clone(),
                        delta,
                    });
                }
                true
            }
            "message_stop" => {
                if let Some(message) = self.streaming.remove(&key) {
                    self.streamed.remove(&message);
                }
                true
            }
            "content_block_stop" | "message_delta" => true,
            _ => false,
        }
    }

    fn result(&mut self, frame: &Value, out: &mut Vec<CanonicalEvent>) {
        report_speed(frame, out);
        // A turn's instructions come in the turn.
        self.skill_loaded.clear();
        let usage = &frame["usage"];
        let tokens = |key: &str| usage[key].as_u64().unwrap_or(0);
        let total_cost = frame["total_cost_usd"].as_f64();
        let cost = total_cost.map(|total| total - self.cost);
        if let Some(total) = total_cost {
            self.cost = total;
        }
        let counts = [
            tokens("input_tokens"),
            tokens("output_tokens"),
            tokens("cache_read_input_tokens"),
            tokens("cache_creation_input_tokens"),
        ];
        if let Some(models) = frame["modelUsage"].as_object() {
            for (model, usage) in models {
                if let Some(window) = usage["contextWindow"].as_u64().filter(|w| *w > 0) {
                    self.windows.insert(model.clone(), window);
                }
            }
        }
        let window = self.model.as_deref().and_then(|m| self.window(m));
        if let Some(window) = window {
            out.push(CanonicalEvent::Context {
                model: None,
                tokens: None,
                window: Some(window),
            });
        }
        // A turn that made no model call, such as `/compact`, reports none:
        // the last turn's usage still describes the context.
        if counts.iter().any(|&n| n > 0) {
            out.push(CanonicalEvent::Usage {
                usage: UsageSnapshot {
                    input_tokens: counts[0],
                    output_tokens: counts[1],
                    cache_read_tokens: counts[2],
                    cache_creation_tokens: counts[3],
                    context_window: window,
                    cost_usd: cost,
                },
            });
        }
        if self.idle_compact_uuid.is_none()
            && let Some(cache) = &mut self.prompt_cache
            && let Some(ttl) = cache_ttl_ms(usage)
        {
            cache.ttl_ms = Some(ttl);
        }
        let signed_out = std::mem::take(&mut self.signed_out);
        let outcome = if result_aborted(frame) {
            TurnOutcome::Interrupted {}
        } else if signed_out && result_error(frame).is_some() {
            TurnOutcome::SignedOut {}
        } else if let Some(message) = result_error(frame) {
            TurnOutcome::Error { message }
        } else {
            TurnOutcome::Completed {}
        };
        // A run that failed or was interrupted before any output, such as a
        // resume of a missing session, still reports it in a turn.
        if !matches!(outcome, TurnOutcome::Completed {}) {
            self.ensure_turn(out);
        }
        self.woken_by = None;
        self.stopped = None;
        let settled_idle = self.idle_compact_uuid.take().or_else(|| {
            let uuid = frame["user_message_uuid"].as_str()?;
            crate::protocol::is_idle_compact_uuid(uuid).then(|| uuid.to_owned())
        });
        if let Some(uuid) = settled_idle {
            self.pending_idle_compacts.retain(|u| u != &uuid);
            self.settled_idle_compacts.push(uuid);
        }
        if let Some(turn) = self.turn.take() {
            out.push(CanonicalEvent::TurnEnded { turn, outcome });
        }
    }

    fn control_request(
        &mut self,
        frame: &Value,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let request = &frame["request"];
        let subtype = request["subtype"].as_str().unwrap_or_default();
        // Raw dialogs from shims without private interactions were never
        // declared by this client. Only the declaring client can answer.
        if subtype == "request_user_dialog" {
            return;
        }
        let Some(provider) = frame["request_id"].as_str() else {
            out.push(CanonicalEvent::Raw {
                at: at.position(self.run.seq),
                json: raw_json(at.bytes()),
            });
            return;
        };
        let tool = request["tool_name"].as_str().unwrap_or_default();
        let input = &request["input"];
        let (asked, req) = match subtype {
            "can_use_tool"
                if tool == "AskUserQuestion"
                    && let Some(questions) = tools::questions(input) =>
            {
                (Asked::Question, Request::Question { questions })
            }
            "can_use_tool" if tool != "AskUserQuestion" => (
                Asked::Approval,
                Request::Approval {
                    tool: tool.to_owned(),
                    input: input.clone(),
                    item: request["tool_use_id"]
                        .as_str()
                        .map(|id| ItemId::tool(self.run.seq, id)),
                    always: Some(allow_rules(&request["permission_suggestions"]))
                        .filter(|rules| !rules.is_empty())
                        .map(|rules| AlwaysOffer::Rules { rules }),
                    options: None,
                    // A subagent's own call names the subagent's task.
                    subagent: text(&request["agent_id"]).map(TaskId),
                    flagged: flagged(request),
                },
            ),
            _ => (
                Asked::Unsupported,
                Request::Unsupported {
                    subtype: subtype.to_owned(),
                    raw: raw_json(at.bytes()),
                },
            ),
        };
        self.requests.insert(provider.to_owned(), asked);
        out.push(CanonicalEvent::RequestOpened {
            id: self.request_id(provider),
            req,
        });
    }

    /// Claude echoes the answer chasm wrote to one of its requests. Other
    /// responses answer chasm's own requests and say nothing new.
    fn control_response(&mut self, response: &Value, out: &mut Vec<CanonicalEvent>) {
        let id = response["request_id"].as_str().unwrap_or_default();
        let Some(&asked) = self.requests.get(id) else {
            // chasm's own requests are named `chasm-…`: a context probe, an
            // `initialize` asking for commands, a `get_settings`, answered
            // with the effort the next turn takes, a `set_model`, answered
            // with the model it resolved to, a `set_permission_mode`,
            // answered with the mode, or an `apply_flag_settings` giving
            // an effort, answered with nothing.
            let mode_reply = self.mode_request.as_ref().filter(|(key, _)| key == id);
            let current_reply = mode_reply.is_some();
            if let Some((_, mode)) = mode_reply {
                let key = id.strip_prefix("chasm-restore-");
                let restoring = key.is_some();
                let accepted = response["subtype"] == "success"
                    && response["response"]["mode"] == mode.as_str();
                if !accepted {
                    let reason = response["error"]
                        .as_str()
                        .unwrap_or("Claude did not confirm the permission mode");
                    if mode == "auto" {
                        out.push(CanonicalEvent::AutoUnavailable {
                            code: response["error_code"].as_str().map(str::to_owned),
                            reason: reason
                                .strip_prefix("Cannot set permission mode to auto: ")
                                .unwrap_or(reason)
                                .to_owned(),
                        });
                    }
                    let action = if restoring {
                        "Requesting Default instead."
                    } else {
                        "Choose a mode to release queued prompts."
                    };
                    out.push(CanonicalEvent::AgentError {
                        message: format!("{reason}. {action}"),
                    });
                }
                out.push(CanonicalEvent::ModeAnswered {
                    id: key.unwrap_or(id).to_owned(),
                    accepted,
                    restoring,
                });
            }
            let effort = self.efforts.remove(id);
            if id.starts_with("chasm-set-speed-") && response["subtype"] == "error" {
                let reason = response["error"].as_str().unwrap_or("request failed");
                out.push(CanonicalEvent::AgentError {
                    message: format!(
                        "Claude couldn't change speed: {reason}. Choose a speed to retry."
                    ),
                });
            }
            if id.starts_with("chasm-speed-") {
                out.push(CanonicalEvent::ChoiceAnswered {});
                if response["subtype"] != "success" {
                    out.push(CanonicalEvent::AgentError {
                        message: "Claude couldn't verify the speed setting".into(),
                    });
                }
            }
            if id.starts_with("chasm-") && response["subtype"] == "success" {
                let answer = &response["response"];
                if id.starts_with("chasm-check-model-")
                    && let Some(model) = crate::applied_model(answer)
                {
                    out.push(CanonicalEvent::ModelSwitched {
                        model: model.to_owned(),
                    });
                    self.set_model(model, out);
                }
                report_speed(answer, out);
                let models = crate::listed_models(answer);
                if !models.is_empty() {
                    out.push(CanonicalEvent::Models { models });
                    let unsupported: Vec<_> = answer["models"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|m| m["supportsAutoMode"] == false)
                        .flat_map(|m| [m["value"].as_str(), m["resolvedModel"].as_str()])
                        .flatten()
                        .map(str::to_owned)
                        .collect();
                    if !unsupported.is_empty() {
                        out.push(CanonicalEvent::AutoUnsupported {
                            models: unsupported,
                        });
                    }
                }
                if answer["effective"]["permissions"]["disableAutoMode"] == "disable" {
                    out.push(CanonicalEvent::AutoUnavailable {
                        code: Some("auto_mode_settings".into()),
                        reason: "Disabled by Claude settings".into(),
                    });
                }
                // initialize can name the active mode before the first turn.
                if let Some(mode) = answer["current_permission_mode"].as_str() {
                    self.set_mode(mode, out);
                }
                if let Some(effort) = effort.or_else(|| crate::applied_effort(answer)) {
                    out.push(CanonicalEvent::Effort { effort });
                } else if let Some(mode) = answer["mode"].as_str()
                    && (self.mode_request.is_none() || current_reply)
                {
                    self.set_mode(mode, out);
                } else if let Some(split) = context_split(answer) {
                    out.push(split);
                } else if let Some(commands) = crate::initialize_commands(answer) {
                    if let Some(commands) = self.commands.described(commands) {
                        out.push(CanonicalEvent::Commands { commands });
                    }
                } else if let Some(model) = answer["model"].as_str().filter(|m| !m.is_empty()) {
                    out.push(CanonicalEvent::ModelSwitched {
                        model: model.to_owned(),
                    });
                    self.set_model(model, out);
                }
            }
            return;
        };
        let answer = &response["response"];
        let message = |key: &str, v: &Value| v[key].as_str().map(str::to_owned);
        let how = if response["subtype"] == "error" && asked == Asked::Unsupported {
            Resolution::Refused {}
        } else if response["subtype"] == "error" {
            Resolution::Denied {
                action: None,
                message: message("error", response),
                sent_back: false,
            }
        } else {
            match answer["behavior"].as_str() {
                Some("allow") if asked == Asked::Question => Resolution::Answered {
                    action: None,
                    answers: tools::answers(&answer["updatedInput"]),
                },
                Some("allow") => {
                    let rules = granted_rules(&answer["updatedPermissions"]);
                    Resolution::Approved {
                        action: None,
                        always: !rules.is_empty(),
                        rules,
                        mode: set_mode(&answer["updatedPermissions"]),
                    }
                }
                Some("deny") => Resolution::Denied {
                    action: None,
                    message: message("message", answer),
                    // Only chasm's own answers say that no person gave them.
                    sent_back: answer["decisionClassification"] == DECIDED_BY_HOST,
                },
                _ => return,
            }
        };
        // Rules the answer allows for the rest of the session, which chasm
        // keeps across its runs; Claude keeps those saved to settings.
        let rules = match &how {
            Resolution::Approved { .. } => {
                let updates = answer["updatedPermissions"]
                    .as_array()
                    .into_iter()
                    .flatten();
                let session = updates.filter(|u| u["destination"] == "session").cloned();
                allow_rules(&Value::Array(session.collect()))
            }
            _ => Vec::new(),
        };
        self.resolve(id, how, out);
        if !rules.is_empty() {
            out.push(CanonicalEvent::RulesAllowed { rules });
        }
    }

    fn resolve(&mut self, provider: &str, how: Resolution, out: &mut Vec<CanonicalEvent>) {
        if self.requests.remove(provider).is_some() {
            out.push(CanonicalEvent::RequestResolved {
                id: self.request_id(provider),
                how,
            });
        }
    }

    fn note_tool(&mut self, id: &str, takes_result: bool) {
        let reported = if takes_result {
            ToolResultState::Pending
        } else {
            ToolResultState::NoResult
        };
        let state = self.tools.entry(id.to_owned()).or_insert(reported);
        if *state != ToolResultState::Received {
            *state = reported;
        }
    }

    fn tool_result(
        &mut self,
        frame: &Value,
        block: &Value,
        at: &StdoutLine<'_>,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let Some(tool_id) = block["tool_use_id"].as_str() else {
            return;
        };
        // The frame's `tool_use_result` is its one result's.
        let single = frame["message"]["content"]
            .as_array()
            .is_some_and(|blocks| blocks.len() == 1);
        let applied = if single {
            &frame["tool_use_result"]
        } else {
            &Value::Null
        };
        let (mut result, cut) = tools::result(block);
        if frame["parent_tool_use_id"].is_null()
            && let Some(call) = self.todo_calls.get_mut(tool_id)
        {
            call.result = Some(
                (result.outcome == ToolOutcome::Success)
                    .then(|| (applied.clone(), result.preview.clone())),
            );
            self.apply_todo_call(tool_id, out);
        }
        // Todo lists and plans have no result to show, and a call from
        // before this run, such as one a crash cut off, has no item here.
        let Some(state) = self
            .tools
            .get_mut(tool_id)
            .filter(|state| **state != ToolResultState::NoResult)
        else {
            // A subagent's such call still ends its step.
            if self.steps.contains_key(tool_id) {
                self.step_ended(tool_id, result.outcome, &[], out);
            }
            return;
        };
        *state = ToolResultState::Received;
        let kind = frame["tool_result_meta"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|meta| meta["id"] == tool_id)
            .and_then(|meta| meta["non_execution_kind"].as_str());
        let interrupted = match kind {
            Some(kind) => kind == "user-rejected",
            None => result.preview.starts_with(TOOL_INTERRUPTED),
        };
        if result.outcome == ToolOutcome::Error && interrupted {
            result.outcome = ToolOutcome::Interrupted;
        }
        if cut {
            result.full = Some(at.position(self.run.seq));
        }
        result.images = chasm_model::output_images(
            &chasm_model::encoded_images(&block["content"]),
            &at.position(self.run.seq),
        );
        if result.outcome == ToolOutcome::Success {
            result.patch = tools::patch(applied);
            if frame["parent_tool_use_id"].is_null() && self.skill_calls.contains(tool_id) {
                self.skill_loaded.push_back(tool_id.to_owned());
            }
        }
        self.step_ended(tool_id, result.outcome, &result.patch, out);
        let subagent = self.subagent_calls.contains(tool_id);
        if subagent && self.launched(tool_id, applied, &result) {
            self.subagent_launched(tool_id, applied, &result, out);
            return;
        }
        if frame["parent_tool_use_id"].is_null() {
            self.ensure_turn(out);
        }
        if subagent {
            self.subagent_result(tool_id, applied, out);
        }
        // A foreground task ends with its call.
        if let Some(task) = self
            .tool_tasks
            .get(tool_id)
            .and_then(|id| self.tasks.get_mut(id))
            && !task.state.backgrounded
            && task.state.status == TaskStatus::Running
        {
            task.state.status = match result.outcome {
                ToolOutcome::Success => TaskStatus::Completed,
                ToolOutcome::Error => TaskStatus::Failed,
                ToolOutcome::Interrupted => TaskStatus::Stopped,
            };
            out.push(CanonicalEvent::TaskUpdated {
                task: task.state.clone(),
            });
        }
        out.push(CanonicalEvent::ItemResult {
            id: ItemId::tool(self.run.seq, tool_id),
            result,
        });
    }

    /// Reports a main-scope message's input as the context's size: what
    /// the model was given, cached or not, which is where the next call
    /// starts.
    fn measure(&mut self, message: &Value, id: &str, at_ms: i64, out: &mut Vec<CanonicalEvent>) {
        if self.measured.as_deref() == Some(id) {
            return;
        }
        if let Some(model) = message["model"].as_str() {
            self.set_model(model, out);
        }
        let usage = &message["usage"];
        let tokens: u64 = [
            "input_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]
        .iter()
        .filter_map(|key| usage[key].as_u64())
        .sum();
        // A synthetic message, such as the reply to an interrupt, made no
        // call.
        if tokens == 0 {
            return;
        }
        self.measured = Some(id.to_owned());
        if self.idle_compact_uuid.is_none()
            && (usage["cache_read_input_tokens"].as_u64().unwrap_or(0) > 0
                || usage["cache_creation_input_tokens"].as_u64().unwrap_or(0) > 0)
        {
            let prev_ttl = self.prompt_cache.and_then(|c| c.ttl_ms);
            self.prompt_cache = Some(chasm_model::PromptCache {
                at_ms,
                ttl_ms: cache_ttl_ms(usage).or(prev_ttl),
            });
        }
        out.push(CanonicalEvent::Context {
            model: None,
            tokens: Some(tokens),
            window: None,
        });
    }

    /// Reports a change of the model that makes the main agent's calls,
    /// with its window if a result has reported it. `system/init` names
    /// the configured model; a call can use another, as plan mode does.
    fn set_model(&mut self, model: &str, out: &mut Vec<CanonicalEvent>) {
        // `<synthetic>` names no model: Claude's own messages, such as an
        // error it reports as a reply, carry it.
        if self.model.as_deref() == Some(model) || model == SYNTHETIC_MODEL {
            return;
        }
        self.model = Some(model.to_owned());
        out.push(CanonicalEvent::Context {
            model: Some(model.to_owned()),
            tokens: None,
            window: self.window(model),
        });
    }

    /// `model`'s context window, also known by its ID without a window
    /// tag such as `[1m]`, or in another provider's form of it.
    fn window(&self, model: &str) -> Option<u64> {
        let base = model.split_once('[').map_or(model, |(base, _)| base);
        let canonical = chasm_model::canonical_model_id(base);
        self.windows
            .get(model)
            .or_else(|| self.windows.get(base))
            .or_else(|| {
                (self.windows.iter())
                    .find(|(id, _)| {
                        let id = id.split_once('[').map_or(id.as_str(), |(base, _)| base);
                        chasm_model::canonical_model_id(id) == canonical
                    })
                    .map(|(_, window)| window)
            })
            .copied()
    }

    /// Reports what a task list call did once its call and result are both
    /// known.
    fn apply_todo_call(&mut self, tool_id: &str, out: &mut Vec<CanonicalEvent>) {
        let Some(TodoCall {
            call: Some(_),
            result: Some(_),
        }) = self.todo_calls.get(tool_id)
        else {
            return;
        };
        let TodoCall { call, result } = self.todo_calls.remove(tool_id).unwrap();
        let ((name, input), Some((applied, text))) = (call.unwrap(), result.unwrap()) else {
            return;
        };
        if let Some(op) = tools::todo_op(&name, &input, &applied, &text) {
            out.push(CanonicalEvent::Todos { op });
        }
    }

    fn task_started(&mut self, frame: &Value, out: &mut Vec<CanonicalEvent>) {
        let Some(id) = frame["task_id"].as_str().map(|id| TaskId(id.to_owned())) else {
            return;
        };
        let tool_id = frame["tool_use_id"].as_str();
        let state = TaskState {
            id: id.clone(),
            kind: match frame["task_type"].as_str() {
                Some("local_bash") => TaskKind::Bash,
                Some("local_agent" | "remote_agent") => TaskKind::Subagent,
                _ => TaskKind::Other,
            },
            description: frame["description"].as_str().unwrap_or_default().to_owned(),
            status: TaskStatus::Running,
            item: tool_id.map(|id| ItemId::tool(self.run.seq, id)),
            started_ms: None,
            backgrounded: frame["is_backgrounded"] == true,
            // A subagent's own call's task names the subagent's.
            parent: text(&frame["parent_task_id"]).map(TaskId),
            model: None,
            agent_type: text(&frame["subagent_type"]),
            progress: Default::default(),
            tape: Default::default(),
        };
        self.tasks.insert(
            id.clone(),
            Task {
                state: state.clone(),
                files: Vec::new(),
            },
        );
        // The reducer links the subagent item to its task.
        out.push(CanonicalEvent::TaskUpdated { task: state });
        if let Some(tool_id) = tool_id {
            self.tool_tasks.insert(tool_id.to_owned(), id);
        }
    }

    fn task_status(&mut self, frame: &Value, status: Option<&str>, out: &mut Vec<CanonicalEvent>) {
        let Some(id) = frame["task_id"].as_str() else {
            return;
        };
        let status = match status {
            Some("running" | "pending") => TaskStatus::Running,
            Some("completed") => TaskStatus::Completed,
            Some("failed") => TaskStatus::Failed,
            Some("killed" | "stopped" | "cancelled") => TaskStatus::Stopped,
            _ => return,
        };
        let Some(task) = self.tasks.get_mut(&TaskId(id.to_owned())) else {
            return;
        };
        if task.state.status != status {
            task.state.status = status;
            out.push(CanonicalEvent::TaskUpdated {
                task: task.state.clone(),
            });
        }
    }

    /// What a running task says it is doing: what it does now, the tool
    /// it used last, and its tool calls and tokens so far.
    fn task_progress(&mut self, frame: &Value, out: &mut Vec<CanonicalEvent>) {
        let Some(task) = text(&frame["task_id"]).map(TaskId) else {
            return;
        };
        let usage = &frame["usage"];
        let progress = TaskProgress {
            activity: text(&frame["description"]),
            tool: text(&frame["last_tool_name"]),
            steps: count(&usage["tool_uses"]),
            tokens: usage["total_tokens"].as_u64(),
        };
        if !progress.is_empty() {
            out.push(CanonicalEvent::TaskProgress { task, progress });
        }
    }

    /// What a subagent's task notification tells of its end: the report
    /// a completed one gave, or the error a failed one ended with, and
    /// what its work came to. A stopped one's `summary` is only its
    /// description.
    fn subagent_reported(&mut self, frame: &Value, out: &mut Vec<CanonicalEvent>) {
        let Some(id) = text(&frame["task_id"]).map(TaskId) else {
            return;
        };
        let Some(task) = (self.tasks.get(&id)).filter(|t| t.state.kind == TaskKind::Subagent)
        else {
            return;
        };
        if let Some(item) = task.state.item.clone()
            && let Some(file) = text(&frame["output_file"])
        {
            let agent = AgentInfo {
                output_file: Some(file),
                ..Default::default()
            };
            out.push(CanonicalEvent::SubagentInfo { id: item, agent });
        }
        let text = match frame["status"].as_str() {
            Some("completed" | "failed") => text(&frame["summary"]),
            _ => None,
        };
        let usage = &frame["usage"];
        let stats = SubagentStats {
            duration_ms: usage["duration_ms"].as_i64(),
            steps: count(&usage["tool_uses"]),
            tokens: usage["total_tokens"].as_u64(),
            files: task.files.clone(),
            ..Default::default()
        };
        Self::report(id, text, stats, out);
    }

    /// Tells what a subagent's report holds, unless it holds nothing.
    fn report(
        task: TaskId,
        text: Option<String>,
        stats: SubagentStats,
        out: &mut Vec<CanonicalEvent>,
    ) {
        if text.is_some() || !stats.is_empty() {
            out.push(CanonicalEvent::SubagentReported { task, text, stats });
        }
    }

    /// Whether `result` of `Agent` call `tool_id` only acknowledges a
    /// launch into the background: it says so, or, with nothing to say
    /// either way, the call's task runs in the background.
    fn launched(&self, tool_id: &str, applied: &Value, result: &ToolResult) -> bool {
        let background = (self.tool_tasks.get(tool_id))
            .and_then(|task| self.tasks.get(task))
            .is_some_and(|task| task.state.kind == TaskKind::Subagent && task.state.backgrounded);
        result.outcome == ToolOutcome::Success
            && (applied["status"] == "async_launched"
                || applied["isAsync"] == true
                || (applied.is_null() && background))
    }

    /// The subagent's model, type, ID and output file, as `Agent` call
    /// result `applied` tells them.
    fn launch_info(applied: &Value) -> AgentInfo {
        AgentInfo {
            model: text(&applied["resolvedModel"]),
            agent_type: text(&applied["agentType"]),
            agent_id: text(&applied["agentId"]),
            output_file: text(&applied["outputFile"]),
            ..Default::default()
        }
    }

    /// A background launch's acknowledgement goes to the subagent's launch
    /// details instead of being its call's result, so that its task's end
    /// makes its report.
    fn subagent_launched(
        &mut self,
        tool_id: &str,
        applied: &Value,
        result: &ToolResult,
        out: &mut Vec<CanonicalEvent>,
    ) {
        let agent = AgentInfo {
            background: true,
            launch_ack: Some(result.preview.clone()),
            ..Self::launch_info(applied)
        };
        let id = ItemId::tool(self.run.seq, tool_id);
        out.push(CanonicalEvent::SubagentInfo { id, agent });
    }

    /// What the result of `Agent` call `tool_id`, a subagent that reports
    /// in it, tells of the subagent: its model, type and ID, and what its
    /// work came to.
    fn subagent_result(&mut self, tool_id: &str, applied: &Value, out: &mut Vec<CanonicalEvent>) {
        let agent = Self::launch_info(applied);
        if !agent.is_empty() {
            let id = ItemId::tool(self.run.seq, tool_id);
            out.push(CanonicalEvent::SubagentInfo { id, agent });
        }
        let task = (self.tool_tasks.get(tool_id).cloned())
            .or_else(|| text(&applied["agentId"]).map(TaskId));
        let Some(task) = task else {
            return;
        };
        let stats = SubagentStats {
            duration_ms: applied["totalDurationMs"].as_i64(),
            steps: count(&applied["totalToolUseCount"]),
            tokens: applied["totalTokens"].as_u64(),
            files: (self.tasks.get(&task)).map_or_else(Vec::new, |t| t.files.clone()),
            ..Default::default()
        };
        Self::report(task, None, stats, out);
    }

    /// Tells subagent call `tool_id` of `task` as a step under way, unless
    /// its result has come.
    fn step_started(
        &mut self,
        task: &TaskId,
        tool_id: &str,
        name: &str,
        input: &Value,
        out: &mut Vec<CanonicalEvent>,
    ) {
        if self.steps.contains_key(tool_id)
            || self.tools.get(tool_id) == Some(&ToolResultState::Received)
        {
            return;
        }
        let edit = tools::edit_stat(name, input);
        self.steps.insert(tool_id.to_owned(), (task.clone(), edit));
        out.push(CanonicalEvent::TaskStep {
            task: task.clone(),
            step: ItemId::tool(self.run.seq, tool_id),
            kind: Some(tools::step_kind(name)),
            state: StepState::Running,
        });
    }

    /// Tells the end of subagent call `tool_id`, if it was told as a step,
    /// and counts the files an edit it applied changed: by the `patch` its
    /// result reports, else by its input.
    fn step_ended(
        &mut self,
        tool_id: &str,
        outcome: ToolOutcome,
        patch: &[Hunk],
        out: &mut Vec<CanonicalEvent>,
    ) {
        let Some((task, edit)) = self.steps.remove(tool_id) else {
            return;
        };
        if outcome == ToolOutcome::Success
            && let Some(mut edit) = edit
            && let Some(slot) = self.tasks.get_mut(&task)
        {
            if !patch.is_empty() {
                let lines = patch.iter().flat_map(|hunk| &hunk.lines);
                let (added, removed) =
                    lines.fold((0u32, 0u32), |(a, r), line| match line.as_bytes().first() {
                        Some(b'+') => (a.saturating_add(1), r),
                        Some(b'-') => (a, r.saturating_add(1)),
                        _ => (a, r),
                    });
                (edit.added, edit.removed) = (added, removed);
            }
            match slot.files.iter_mut().find(|f| f.path == edit.path) {
                Some(file) => {
                    file.added = file.added.saturating_add(edit.added);
                    file.removed = file.removed.saturating_add(edit.removed);
                }
                None => slot.files.push(edit),
            }
        }
        out.push(CanonicalEvent::TaskStep {
            task,
            step: ItemId::tool(self.run.seq, tool_id),
            kind: None,
            state: match outcome {
                ToolOutcome::Success => StepState::Done,
                _ => StepState::Failed,
            },
        });
    }

    /// Starts a turn for main-scope output that arrives with none open:
    /// Claude woke up for a finished background task, or continued after a
    /// resume.
    fn ensure_turn(&mut self, out: &mut Vec<CanonicalEvent>) {
        if self.turn.is_none() {
            let ended = (self.woken_by.take())
                .or_else(|| self.relays.pop_front())
                .or_else(|| self.stopped.take());
            let cause = match ended {
                Some(task) => TurnCause::Task { task },
                None => TurnCause::Resume {},
            };
            self.start_turn(cause, out);
        }
    }

    /// Starts the turn of the user message `uuid`.
    fn start_prompt_turn(&mut self, uuid: &str, out: &mut Vec<CanonicalEvent>) {
        self.woken_by = None;
        self.stopped = None;
        let cause = if crate::protocol::is_idle_compact_uuid(uuid) {
            self.pending_idle_compacts.retain(|u| u != uuid);
            self.idle_compact_uuid = Some(uuid.to_owned());
            TurnCause::Compact { idle: true }
        } else {
            TurnCause::Prompt {
                action: None,
                message: Some(uuid.to_owned()),
            }
        };
        self.start_turn(cause, out);
    }

    fn start_turn(&mut self, cause: TurnCause, out: &mut Vec<CanonicalEvent>) {
        self.turns += 1;
        let turn = TurnId {
            run: self.run.seq,
            n: self.turns,
        };
        self.turn = Some(turn);
        self.notified.clear();
        self.hook_errors.clear();
        out.push(CanonicalEvent::TurnStarted { turn, cause });
    }

    /// Item `id` in its final form. Its time is that of its first evidence:
    /// its stream start, or this line.
    fn item(
        &mut self,
        id: ItemId,
        scope: ScopeId,
        parent: Option<ItemId>,
        body: ItemBody,
        status: ItemStatus,
        at: &StdoutLine<'_>,
    ) -> Item {
        let at_ms = self.open.remove(&id).unwrap_or(at.at_ms());
        Item {
            id,
            scope,
            parent,
            turn: self.turn,
            status,
            at_ms,
            body,
        }
    }

    /// The scope and parent of a frame's items: a subagent's own, under its
    /// tool call, when the frame has a `parent_tool_use_id`.
    fn scope(&self, frame: &Value) -> (ScopeId, Option<ItemId>) {
        let Some(parent) = frame["parent_tool_use_id"].as_str() else {
            return (ScopeId::Main {}, None);
        };
        let task = frame["agent_id"]
            .as_str()
            .map(|id| TaskId(id.to_owned()))
            .or_else(|| self.tool_tasks.get(parent).cloned())
            .unwrap_or_else(|| TaskId(parent.to_owned()));
        (
            ScopeId::Agent { task },
            Some(ItemId::tool(self.run.seq, parent)),
        )
    }

    fn request_id(&self, provider: &str) -> RequestId {
        RequestId {
            run: self.run.seq,
            provider: provider.to_owned(),
        }
    }
}

/// Whether an item takes a tool result: todo lists and plans don't.
fn accepts_result(body: &ItemBody) -> bool {
    matches!(body, ItemBody::ToolCall { .. } | ItemBody::Subagent { .. })
}

/// A slash command's or skill's prompt as typed, from the `<command-name>`
/// and `<command-args>` tags Claude Code echoes it as. The echo's tags
/// (with `<command-message>`) come in any order; text that doesn't open
/// with one of them isn't an echo.
pub fn command_prompt(text: &str) -> Option<String> {
    let start = text.trim_start();
    if !["<command-name>", "<command-message>", "<command-args>"]
        .iter()
        .any(|tag| start.starts_with(tag))
    {
        return None;
    }
    let tag = |name: &str| {
        let open = format!("<{name}>");
        let start = text.find(&open)? + open.len();
        let end = start + text[start..].find(&format!("</{name}>"))?;
        Some(text[start..end].trim())
    };
    let name = tag("command-name")?;
    Some(match tag("command-args").filter(|args| !args.is_empty()) {
        Some(args) => format!("{name} {args}"),
        None => name.to_owned(),
    })
}

/// What a permission answer's `decisionClassification` says when the host
/// decided by itself, with nobody asked.
pub const DECIDED_BY_HOST: &str = "config";

/// Why Claude's safety check holds a shell command that Claude may be able
/// to write so that the check can verify it: a delete of what the check
/// can't pin down, or a command it couldn't finish checking.
///
/// `classifier_approvable` is there only when a safety check asks, by
/// itself or for one part of a compound command (`subcommandResults`), and
/// false when a person has to answer it. Left to the user are the checks
/// that no rewriting answers, or that the user set up: other tools' (files
/// Claude protects, a file sent to a connector, a message to another
/// machine), those `decision_reason_code` names otherwise (reads outside
/// the working directories), and calls an ask rule or a hook asks about as
/// well.
fn flagged(request: &Value) -> Option<String> {
    let shell = matches!(
        request["tool_name"].as_str(),
        Some("Bash" | "PowerShell" | "Monitor")
    );
    let check = matches!(
        request["decision_reason_type"].as_str(),
        Some("safetyCheck" | "subcommandResults")
    ) && request["classifier_approvable"] == false
        && matches!(
            request["decision_reason_code"].as_str(),
            None | Some("wide_removal")
        );
    let asked_otherwise = !request["matched_ask_rule"].is_null()
        || request["hook_asked"] == true
        || request["requires_user_interaction"] == true;
    (shell && check && !asked_otherwise)
        .then(|| text(&request["decision_reason"]))
        .flatten()
}

/// The allow rules among a `can_use_tool` request's suggested permission
/// updates. Its other suggestions, such as a mode or a directory, aren't
/// rules for calls like this one. A rule that doesn't read as one voids
/// them all: granting a part, or a tool without its constraint, would
/// allow something other than what was offered.
fn allow_rules(suggestions: &Value) -> Vec<PermissionRule> {
    let Some(suggestions) = suggestions.as_array() else {
        return Vec::new();
    };
    suggestions
        .iter()
        .filter(|s| s["type"] == "addRules" && s["behavior"] == "allow")
        .map(|s| s["rules"].as_array().ok_or(()))
        .flat_map(|rules| match rules {
            Ok(rules) => rules.iter().map(allow_rule).collect::<Vec<_>>(),
            Err(()) => vec![None],
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

/// The allow rules an answer's `updatedPermissions` add, wherever they are
/// kept, skipping any it doesn't read.
fn granted_rules(updates: &Value) -> Vec<PermissionRule> {
    updates
        .as_array()
        .into_iter()
        .flatten()
        .filter(|u| u["type"] == "addRules" && u["behavior"] == "allow")
        .flat_map(|u| u["rules"].as_array().into_iter().flatten())
        .filter_map(allow_rule)
        .collect()
}

/// The mode a permission answer's updates put Claude in, as a plan's
/// approval may.
fn set_mode(updates: &Value) -> Option<chasm_model::AgentMode> {
    (updates.as_array().into_iter().flatten())
        .filter(|u| u["type"] == "setMode")
        .find_map(|u| chasm_model::AgentMode::parse(u["mode"].as_str()?))
}

/// One suggested rule: a tool, and the constraint on its calls if it has
/// one.
fn allow_rule(rule: &Value) -> Option<PermissionRule> {
    let tool = rule.get("toolName")?.as_str().filter(|t| !t.is_empty())?;
    let content = match rule.get("ruleContent") {
        None | Some(Value::Null) => None,
        Some(Value::String(content)) if !content.is_empty() => Some(content.clone()),
        Some(_) => return None,
    };
    Some(PermissionRule {
        tool: tool.to_owned(),
        content,
    })
}

/// A `get_context_usage` answer as a [`CanonicalEvent::ContextSplit`]:
/// the conversation is its `messages` category, and everything else in use
/// (system prompt, tools, memory, skills, ...) is the system part. Free
/// space, the compaction reserve and deferred tools take no room yet.
fn context_split(answer: &Value) -> Option<CanonicalEvent> {
    let categories = answer["categories"].as_array()?;
    let tokens = answer["totalTokens"].as_u64()?;
    let mut messages = 0;
    for c in categories {
        let id = c["id"].as_str().unwrap_or_default();
        let name = c["name"].as_str().unwrap_or_default();
        let used = match c["kind"].as_str() {
            Some(kind) => kind == "used",
            None => {
                c["isDeferred"] != true
                    && !matches!(id, "free_space" | "autocompact_buffer")
                    && !matches!(name, "Free space" | "Autocompact buffer")
            }
        };
        if used && (id == "messages" || name == "Messages") {
            messages += c["tokens"].as_u64().unwrap_or(0);
        }
    }
    let compacts_at = (answer["isAutoCompactEnabled"] == true)
        .then(|| answer["autoCompactThreshold"].as_u64())
        .flatten();
    Some(CanonicalEvent::ContextSplit {
        tokens,
        system: tokens.saturating_sub(messages),
        window: answer["maxTokens"].as_u64().filter(|w| *w > 0),
        compacts_at,
    })
}

/// The plan usage windows a `rate_limit_info` reports: each of
/// `unifiedWindows` it names, else the one its `rateLimitType` names, with
/// its top-level `utilization`. A window without a utilization is left
/// out.
pub fn plan_windows(info: &Value) -> Vec<PlanWindow> {
    let window = |span, w: &Value| {
        let used = w["utilization"]
            .as_f64()
            .filter(|u| u.is_finite() && *u >= 0.)?;
        Some(PlanWindow {
            span,
            used_pct: (used * 100.).round().min(f64::from(u16::MAX)) as u16,
            resets_at_ms: w["resetsAt"].as_i64().and_then(|s| s.checked_mul(1000)),
            group: None,
        })
    };
    let spans = [
        ("five_hour", PlanSpan::FiveHours),
        ("seven_day", PlanSpan::SevenDays),
    ];
    let unified: Vec<_> = (spans.iter())
        .filter_map(|(name, span)| window(*span, &info["unifiedWindows"][name]))
        .collect();
    if !unified.is_empty() {
        return unified;
    }
    (spans.iter())
        .find(|(name, _)| info["rateLimitType"] == *name)
        .and_then(|(_, span)| window(*span, info))
        .into_iter()
        .collect()
}

/// The prompt cache lifetime reported on a Claude usage object, in ms:
/// 1 hour for subscriptions (`ephemeral_1h_input_tokens`), 5 minutes for API
/// keys (`ephemeral_5m_input_tokens`), or `None` when neither was written.
fn cache_ttl_ms(usage: &Value) -> Option<i64> {
    let created = &usage["cache_creation"];
    if created["ephemeral_1h_input_tokens"].as_u64().unwrap_or(0) > 0 {
        Some(60 * 60 * 1_000)
    } else if created["ephemeral_5m_input_tokens"].as_u64().unwrap_or(0) > 0 {
        Some(5 * 60 * 1_000)
    } else {
        None
    }
}

fn deserialize_present<'de, D>(de: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let _ = serde::de::IgnoredAny::deserialize(de)?;
    Ok(true)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[derive(Deserialize)]
struct FastStreamEvent<'a> {
    #[serde(borrow, rename = "type")]
    kind: Cow<'a, str>,
    #[serde(borrow, default)]
    session_id: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    parent_tool_use_id: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "deserialize_present")]
    chasm_withheld: bool,
    #[serde(default, deserialize_with = "deserialize_present")]
    chasm_interaction: bool,
    #[serde(borrow)]
    event: FastContentBlockDelta<'a>,
}

#[derive(Deserialize)]
struct FastContentBlockDelta<'a> {
    #[serde(borrow, rename = "type")]
    kind: Cow<'a, str>,
    #[serde(default)]
    index: Option<u64>,
    #[serde(borrow)]
    delta: FastDelta<'a>,
}

#[derive(Deserialize)]
struct FastDelta<'a> {
    #[serde(borrow, rename = "type")]
    kind: Cow<'a, str>,
    #[serde(borrow, default)]
    text: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    thinking: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    partial_json: Option<Cow<'a, str>>,
}

impl Mapper {
    fn streamed_item(&self, parent: Option<&str>, index: u64) -> Option<&ItemId> {
        let message = match parent {
            None => self.streaming.get(&None)?,
            Some(parent) => self
                .streaming
                .iter()
                .find_map(|(k, v)| (k.as_deref() == Some(parent)).then_some(v))?,
        };
        self.streamed
            .get(message.as_str())?
            .iter()
            .find_map(|(i, id)| (*i == index).then_some(id))
    }

    /// Typed fast path for high-frequency `stream_event` `content_block_delta`
    /// lines. Falls back to `Value` for any unexpected shape or interaction frame.
    fn try_fast_stream_delta(&mut self, text: &[u8], out: &mut Vec<CanonicalEvent>) -> bool {
        if !contains_bytes(text, b"content_block_delta") {
            return false;
        }
        let Ok(frame) = serde_json::from_slice::<FastStreamEvent<'_>>(text) else {
            return false;
        };
        if frame.chasm_withheld
            || frame.chasm_interaction
            || frame.kind != "stream_event"
            || frame.event.kind != "content_block_delta"
        {
            return false;
        }
        let delta = match frame.event.delta.kind.as_ref() {
            "text_delta" => {
                let Some(text) = frame.event.delta.text else {
                    return false;
                };
                Delta::Text {
                    text: text.into_owned(),
                }
            }
            "thinking_delta" => {
                let Some(text) = frame.event.delta.thinking else {
                    return false;
                };
                Delta::Text {
                    text: text.into_owned(),
                }
            }
            "input_json_delta" => {
                let Some(partial_json) = frame.event.delta.partial_json else {
                    return false;
                };
                Delta::ToolInput {
                    partial_json: partial_json.into_owned(),
                }
            }
            "signature_delta" | "citations_delta" => {
                self.run.ensure(frame.session_id.as_deref(), out);
                return true;
            }
            _ => return false,
        };
        self.run.ensure(frame.session_id.as_deref(), out);
        let empty = matches!(&delta,
            Delta::Text { text } | Delta::ToolInput { partial_json: text } if text.is_empty());
        if !empty
            && let Some(index) = frame.event.index
            && let Some(id) = self.streamed_item(frame.parent_tool_use_id.as_deref(), index)
        {
            out.push(CanonicalEvent::ItemDelta {
                id: id.clone(),
                delta,
            });
        }
        true
    }
}

#[cfg(test)]
mod tests;

/// A string field's text, if it has any.
fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

/// A count Claude reports, if it is one.
fn count(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|n| u32::try_from(n).ok())
}

/// Shows `text` as a note, a warning if `warn`, with `detail` on demand.
fn note(text: String, warn: bool, detail: Option<String>, out: &mut Vec<CanonicalEvent>) {
    out.push(CanonicalEvent::Noted {
        notice: Notice::Note { text, warn, detail },
    });
}

/// `text` without a closing hint at a key of Claude's terminal, as
/// " · ctrl+o to see", which means nothing outside it.
fn without_key_hint(text: &str) -> &str {
    match text.rsplit_once(" · ") {
        Some((head, hint))
            if hint.split_once(" to ").is_some_and(|(key, _)| {
                !key.contains(' ')
                    && (key.contains('+')
                        || matches!(key, "esc" | "enter" | "return" | "tab" | "space"))
            }) =>
        {
            head.trim_end()
        }
        _ => text,
    }
}
