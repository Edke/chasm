//! Claude Code: stream-json in and out over the shim's pipes, with
//! permission prompts asked over stdio and chasm's writes echoed back.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use chasm_claude::protocol::user_message;
use chasm_model::AlwaysOffer;
use chasm_model::PromptContent;
use chasm_model::{
    ActionId, AgentMode, CommandKind, Request, RunMapper, RunSeq, TaskId, TurnCause,
};
use chasm_protocol::QuestionAnswer;
use memchr::memmem;
use rusqlite::Connection;
use serde_json::{Value, json};

use self::transcript::{Found, Transcript};
use super::{Choice, ForkAt, HarnessDriver, Launch, Observer, Reply};
use crate::Shared;
use crate::claude_jsonl;
use crate::outbox;
use crate::resume::Check;
use crate::source::RunSource;

/// Overrides the `claude` chasmd runs; by default it is the first on the
/// child's `PATH`.
pub const CLAUDE_BIN_ENV: &str = "CHASM_CLAUDE_BIN";
/// A stdout line with this is a `result` frame, which ends a turn. A
/// nested match only costs an extra sync.
const RESULT_KEY: &str = r#""type":"result""#;

mod title;
mod transcript;

pub(crate) struct Claude;

/// Whether claude takes `key` from chasmd's environment: its config
/// directory and its `ANTHROPIC_*` login and API settings.
pub(crate) fn inherits(key: &str) -> bool {
    key == "CLAUDE_CONFIG_DIR" || key.starts_with("ANTHROPIC_")
}

impl HarnessDriver for Claude {
    fn unavailable(&self, env: &BTreeMap<String, String>) -> Option<String> {
        super::find_bin("claude", std::env::var_os(CLAUDE_BIN_ENV).as_deref(), env)
            .err()
            .map(|e| format!("claude is not installed ({e})"))
    }

    fn argv(
        &self,
        env: &BTreeMap<String, String>,
        plugins: &crate::plugin::Plugins,
        launch: Launch<'_>,
    ) -> Result<Vec<String>, String> {
        let mut argv = claude_argv(std::env::var_os(CLAUDE_BIN_ENV).as_deref(), env)?;
        if !launch.probe && claude_in_chrome_default_enabled(env) {
            argv.push("--chrome".to_owned());
        }
        argv.extend(plugin_args(plugins));
        // Claude refuses to start if the file isn't there.
        if let Some(hint) = plugins.hint() {
            argv.extend(["--append-system-prompt-file".to_owned(), hint]);
        }
        if let Some(id) = launch.resume {
            argv.extend(["--resume".to_owned(), id.to_owned()]);
            // A new session with the conversation through that entry, or
            // all of it; `id` is left as it is.
            match launch.fork_at {
                Some(ForkAt::Reply(at)) => argv.extend([
                    "--fork-session".to_owned(),
                    "--resume-session-at".to_owned(),
                    at.to_owned(),
                ]),
                Some(ForkAt::Whole) => argv.push("--fork-session".to_owned()),
                None => {}
            }
        }
        argv.extend([
            "--settings".to_owned(),
            allow_settings(
                &plugins.texts_dir(),
                launch.allow_rules,
                launch.disable_idle_compact,
            ),
        ]);
        Ok(argv)
    }

    fn inherits(&self, key: &str) -> bool {
        inherits(key)
    }

    fn sync_markers(&self) -> Vec<String> {
        vec![RESULT_KEY.to_owned()]
    }

    fn redactions(&self) -> Vec<chasm_run::session_dir::Redaction> {
        // An initialize response can repeat outstanding requests, including
        // their OAuth URLs. Keep only the initialization data chasm consumes.
        [
            "/response/pending_user_dialog_requests",
            "/response/pending_elicitation_requests",
            "/response/response/pending_user_dialog_requests",
            "/response/response/pending_elicitation_requests",
        ]
        .map(|field| chasm_run::session_dir::Redaction {
            when: field.into(),
            keep: vec![
                "/type".into(),
                "/response/request_id".into(),
                "/response/subtype".into(),
                "/response/response/commands".into(),
                "/response/response/user_output_styles_dir".into(),
                "/response/response/agents".into(),
                "/response/response/models".into(),
                "/response/response/fast_mode_state".into(),
                "/response/response/fast_mode_disabled_reason".into(),
                "/response/response/current_permission_mode".into(),
                "/response/response/model".into(),
            ],
        })
        .into()
    }

    fn mapper(&self, run: RunSeq) -> Box<dyn RunMapper> {
        Box::new(chasm_claude::Mapper::new(run))
    }

    fn tool_image(&self, line: &[u8], id: &str, index: usize) -> Option<Vec<u8>> {
        chasm_claude::tool_image(line, id, index)
    }

    fn tool_output(&self, line: &[u8], id: &str) -> Option<String> {
        chasm_claude::tool_output(line, id)
    }

    fn valid_native_id(&self, id: &str) -> bool {
        provider_session_id(id)
    }

    fn prompt(
        &self,
        _intent: &str,
        action: ActionId,
        content: &[PromptContent],
        _session: Option<&str>,
        _harness_env: &BTreeMap<String, String>,
        _mode: AgentMode,
    ) -> Option<Vec<u8>> {
        Some(user_message(content, Some(&action.user_uuid())).into_bytes())
    }

    fn interrupt(
        &self,
        intent: &str,
        cause: &TurnCause,
        _session: Option<&str>,
        _turn: Option<&str>,
    ) -> Option<Vec<u8>> {
        Some(control_request(intent, interrupt_request(cause)))
    }

    fn stop_task(&self, intent: &str, task: &TaskId) -> Option<Vec<u8>> {
        Some(control_request(
            intent,
            json!({"subtype": "stop_task", "task_id": task.0}),
        ))
    }

    /// Claude starts a turn when a background subagent ends, however it
    /// ended, and when a background command completes or fails.
    fn wakes_for_tasks(&self) -> bool {
        true
    }

    fn probe_context(&self, intent: &str) -> Option<Vec<u8>> {
        Some(control_request(
            intent,
            json!({"subtype": "get_context_usage", "detail": "summary"}),
        ))
    }

    fn idle_compact_window(
        &self,
        last_turn_end_ms: i64,
        context_tokens: u64,
        cache: Option<chasm_model::PromptCache>,
    ) -> Option<super::IdleCompactWindow> {
        idle_compact_window(last_turn_end_ms, context_tokens, cache)
    }

    fn idle_compact(&self, intent: &str) -> Option<Vec<u8>> {
        let uuid = chasm_claude::protocol::idle_compact_uuid(outbox::req_id(intent));
        Some(user_message(&[PromptContent::Text("/compact".into())], Some(&uuid)).into_bytes())
    }

    fn idle_compact_matches(&self, req_id: u128, uuid: &str) -> bool {
        chasm_claude::protocol::idle_compact_uuid(req_id) == uuid
    }

    /// Claude's `initialize` answers with its commands and agents; it
    /// takes one at any point of a run. Its `get_settings` after it
    /// answers with the effort the run starts on, which Claude reports
    /// nowhere else.
    fn list_commands(&self, intent: &str, interactions: bool) -> Option<Vec<u8>> {
        let mut init = json!({"subtype":"initialize"});
        if interactions {
            init["supportedDialogKinds"] = json!(chasm_shim_protocol::CLAUDE_DIALOGS);
        }
        let mut payload = control_request(intent, init);
        payload.extend(get_settings(intent));
        Some(payload)
    }

    /// Claude started with no session kept and no hooks or MCP servers,
    /// asked only `initialize`, which lists the commands, skills and
    /// agents without a turn, then `get_settings`, which tells the model
    /// and effort a session starts on, then switched to each other model
    /// `initialize` lists and asked again, as a session started on one runs
    /// at an effort of its own; it exits once its input ends. Without an
    /// answer, the commands and skills of its directories.
    fn command_probe(
        &self,
        env: &BTreeMap<String, String>,
        _plugins: &crate::plugin::Plugins,
        cwd: &Path,
    ) -> Option<crate::slash::Probe> {
        use crate::slash::{Listing, Probe, Read, Started};
        const ID: &str = "chasm-commands";
        const SETTINGS: &str = "chasm-settings";
        const MODEL: &str = "chasm-model";
        let (cwd, config) = (cwd.to_owned(), crate::harness::claude_config(env));
        let project_skills = cwd.join(".claude/skills");
        let user_skills = config.join("skills");
        let mut listed: Option<Vec<chasm_model::AgentCommand>> = None;
        let mut models = Vec::new();
        let mut started: Vec<Started> = Vec::new();
        // The models still to ask about, last first.
        let mut unasked: Vec<String> = Vec::new();
        fn done(
            listed: &mut Option<Vec<chasm_model::AgentCommand>>,
            started: &mut Vec<Started>,
            models: &mut Vec<chasm_model::ModelOption>,
        ) -> Read {
            Read::Done(Listing {
                commands: listed.take().unwrap_or_default(),
                started: std::mem::take(started),
                models: std::mem::take(models),
            })
        }
        Some(Probe {
            args: [
                "--no-session-persistence",
                "--strict-mcp-config",
                "--settings",
                r#"{"disableAllHooks":true}"#,
            ]
            .map(str::to_owned)
            .to_vec(),
            own_args: false,
            input: line(json!({
                "type": "control_request",
                "request_id": ID,
                "request": {"subtype": "initialize"},
            })),
            read: Box::new(move |frame| {
                let response = &frame["response"];
                if frame["type"] != "control_response" {
                    // Its output ended before the last answer.
                    return match frame.is_null() && listed.is_some() {
                        true => done(&mut listed, &mut started, &mut models),
                        false => Read::More,
                    };
                }
                let answer = &response["response"];
                let settings = || {
                    line(json!({
                        "type": "control_request",
                        "request_id": SETTINGS,
                        "request": {"subtype": "get_settings"},
                    }))
                };
                if response["request_id"] == ID {
                    models = chasm_claude::listed_models(answer);
                    unasked = models.iter().rev().map(|m| m.id.clone()).collect();
                }
                // The next model the picker offers that no answer covers.
                let mut next = |listed: &mut Option<_>, started: &mut Vec<Started>| {
                    while let Some(model) = unasked.pop() {
                        if !started
                            .iter()
                            .any(|s| crate::slash::same_model(&models, &model, &s.model))
                        {
                            return Read::Write(line(json!({
                                "type": "control_request",
                                "request_id": MODEL,
                                "request": {"subtype": "set_model", "model": model},
                            })));
                        }
                    }
                    done(listed, started, &mut models)
                };
                if response["request_id"] == SETTINGS {
                    if let Some(model) = chasm_claude::applied_model(answer) {
                        started.push(Started {
                            model: model.to_owned(),
                            effort: chasm_claude::applied_effort(answer).flatten(),
                        });
                    }
                    // Without the model it starts on, the others' answers
                    // would stand in for it.
                    if started.is_empty() {
                        return done(&mut listed, &mut started, &mut models);
                    }
                    return next(&mut listed, &mut started);
                }
                if response["request_id"] == MODEL {
                    return match response["subtype"] == "success" {
                        true => Read::Write(settings()),
                        false => next(&mut listed, &mut started),
                    };
                }
                if response["request_id"] != ID {
                    return Read::More;
                }
                match chasm_claude::initialize_commands(answer) {
                    Some(mut commands) if !commands.is_empty() => {
                        // `initialize` doesn't tell a skill from a command;
                        // the skill directories do, the user's where Claude
                        // says its configuration is.
                        let user_skills = claude_jsonl::answered_config(answer)
                            .map_or_else(|| user_skills.clone(), |c| c.join("skills"));
                        let skills = crate::slash::disk::claude_skills(&[
                            project_skills.clone(),
                            user_skills,
                        ]);
                        for command in &mut commands {
                            if command.kind == CommandKind::Command
                                && skills.contains(&command.name)
                            {
                                command.kind = CommandKind::Skill;
                            }
                        }
                        listed = Some(commands);
                        Read::Write(settings())
                    }
                    _ => Read::Failed(format!("initialize answered {response}")),
                }
            }),
            fallback: Box::new(move || crate::slash::disk::claude(&cwd, &config)),
        })
    }

    fn command_sources(&self, env: &BTreeMap<String, String>, cwd: &Path) -> Vec<PathBuf> {
        crate::slash::disk::claude_sources(cwd, &crate::harness::claude_config(env))
    }

    /// Claude answers a model with the model the alias resolved to, which
    /// its next turn uses, and a mode with the mode. An effort goes to
    /// its flag settings, which take the efforts its models list. A model
    /// may run at an effort of its own, which `get_settings` after it
    /// answers with.
    fn choose(&self, intent: &str, choice: Choice<'_>, _session: Option<&str>) -> Option<Vec<u8>> {
        let request = match choice {
            Choice::Model(model) => json!({"subtype": "set_model", "model": model}),
            Choice::Mode(mode) => json!({"subtype": "set_permission_mode", "mode": mode.as_str()}),
            Choice::Speed(tier) => json!({
                "subtype": "apply_flag_settings",
                "settings": {"fastMode": tier == "fast"},
            }),
            Choice::Effort(effort) => json!({
                "subtype": "apply_flag_settings",
                "settings": {"effortLevel": effort},
            }),
        };
        let mut payload = if matches!(choice, Choice::Speed(_)) {
            line(json!({
                "type": "control_request",
                "request_id": format!("chasm-set-speed-{}", outbox::req_id(intent)),
                "request": request,
            }))
        } else {
            control_request(intent, request)
        };
        if matches!(choice, Choice::Model(_)) {
            payload.extend(get_settings(intent));
        } else if matches!(choice, Choice::Speed(_)) {
            payload.extend(read_speed(intent));
        }
        Some(payload)
    }

    /// Approving `ExitPlanMode` approves the plan, and Claude leaves plan
    /// mode to carry it out.
    fn ends_plan(&self, tool: &str) -> bool {
        tool == "ExitPlanMode"
    }

    fn reply(&self, provider: &str, _req: &Request, reply: Reply<'_>) -> Option<Vec<u8>> {
        Some(match reply {
            Reply::Refuse => line(json!({
                "type": "control_response",
                "response": {
                    "subtype": "error",
                    "request_id": provider,
                    "error": "chasm doesn't support this request",
                },
            })),
            Reply::Deny { message } => control_success(
                provider,
                json!({
                    "behavior": "deny",
                    "message": message.unwrap_or(chasm_model::DENIED_WITHOUT_MESSAGE),
                }),
            ),
            Reply::Approve { input, mode: None } => control_success(
                provider,
                json!({"behavior": "allow", "updatedInput": input}),
            ),
            // As Claude Code's own plan approval does: the mode applies
            // as the plan is approved, before the plan's first call.
            Reply::Approve {
                input,
                mode: Some(mode),
            } => control_success(
                provider,
                json!({
                    "behavior": "allow",
                    "updatedInput": input,
                    "updatedPermissions": [{
                        "type": "setMode",
                        "mode": mode.as_str(),
                        "destination": "session",
                    }],
                }),
            ),
            Reply::ApproveAlways {
                input,
                offer: AlwaysOffer::Rules { rules },
            } if !rules.is_empty() => control_success(
                provider,
                json!({
                    "behavior": "allow",
                    "updatedInput": input,
                    "updatedPermissions": [session_rules(rules)],
                }),
            ),
            Reply::ApproveAlways { .. } => return None,
            Reply::Answer { questions, answers } => control_success(
                provider,
                json!({"behavior": "allow", "updatedInput": answer_input(questions, answers)}),
            ),
        })
    }

    fn send_back(&self, provider: &str, reason: &str) -> Option<Vec<u8>> {
        Some(control_success(
            provider,
            json!({
                "behavior": "deny",
                "message": sent_back(reason),
                "decisionClassification": chasm_claude::DECIDED_BY_HOST,
            }),
        ))
    }

    fn resume_check(
        &self,
        shared: &Shared,
        session: &str,
        native: &str,
    ) -> Result<(Check, String, Option<u64>), String> {
        check(shared, session, native)
    }

    /// Claude forks at any entry of the transcript it resumes since its
    /// latest compaction, or all of it, which has to be on disk: a
    /// transcript Claude's cleanup removed is restored from the copy the
    /// session's last run with it left. Claude loads a compacted
    /// transcript from its newest `compact_boundary` on, so an entry
    /// before that is one it can't find.
    fn fork_check(
        &self,
        shared: &Shared,
        profile: &crate::profile::Profile,
        session: &str,
        native: &str,
        at: ForkAt<'_>,
    ) -> Result<(), String> {
        let path = transcript(shared, profile, session, native)?;
        let ForkAt::Reply(at) = at else {
            return Ok(());
        };
        match Entries::open(path)?.find(at)? {
            Some(found) if !found.compacted => Ok(()),
            Some(_) => Err(
                "the conversation was compacted since, and Claude can't go back past that".into(),
            ),
            None => Err("Claude's transcript no longer has that point".into()),
        }
    }

    /// The entry before the prompt's, or `None` where Claude no longer
    /// loads it: a compaction came after it.
    fn rewind_point(
        &self,
        shared: &Shared,
        session: &str,
        native: &str,
        prompt: &super::Prompt<'_>,
    ) -> Result<Option<String>, String> {
        let mut entries = Entries::open(own_transcript(shared, session, native)?)?;
        let prompt = entries
            .find(&prompt.action.user_uuid())?
            .ok_or("the agent's transcript has no entry for that prompt")?;
        // Continuing at the entry before it leaves the prompt out.
        let Some(before) = prompt.entry["parentUuid"].as_str() else {
            return Ok(None);
        };
        let loaded = entries.find(before)?.is_some_and(|e| !e.compacted);
        Ok(loaded.then(|| before.to_owned()))
    }

    /// Claude takes a prompt sent during a turn into it at the next tool
    /// call. With none left it finishes the turn, and the prompt starts
    /// the next: its entry then follows a finished turn's.
    fn own_turn(
        &self,
        shared: &Shared,
        session: &str,
        native: &str,
        prompt: &super::Prompt<'_>,
    ) -> Result<Option<super::OwnTurn>, String> {
        let mut entries = Entries::open(own_transcript(shared, session, native)?)?;
        let uuid = prompt.action.user_uuid();
        let entry = |uuid: &str| Ok(entries.find(uuid)?.map(|found| found.entry));
        if !follows_finished_turn(&uuid, entry)? {
            return Ok(None);
        }
        let from = turn_before_ends(shared, session, prompt, &uuid)
            .map_err(|e| format!("cannot read run {}: {e}", prompt.run))?;
        Ok(Some(super::OwnTurn { from }))
    }

    fn capture(
        &self,
        db: &Connection,
        source: &RunSource,
        config: &chasm_config::Config,
        session: &str,
        run: RunSeq,
        provider: Option<&str>,
    ) -> Result<(), String> {
        claude_jsonl::capture(db, source, config, session, run, provider)
    }

    // Claude names a prompt's turn by the user message it took off its
    // stdin queue, which only chasm writes to; a turn Claude starts on its
    // own (a resume, a finished task) has no message.
    fn title_during_turn(&self, cause: &TurnCause) -> bool {
        matches!(
            cause,
            TurnCause::Prompt {
                message: Some(_),
                ..
            }
        )
    }

    fn observer(
        &self,
        source: &std::sync::Arc<RunSource>,
        session: &str,
        profile: &crate::profile::Profile,
        _conversations: Vec<String>,
    ) -> Option<Box<dyn Observer>> {
        Some(Box::new(title::Transcript::new(
            source.clone(),
            session,
            profile.claude_dir(),
        )))
    }
}

/// Claude's command line: stream-json in and out with partial messages,
/// user messages echoed back, and permission prompts asked over stdio.
/// Bypassing permissions is allowed, not entered, so a session can be
/// switched to it between turns like to any other mode; Claude refuses
/// that switch in a run launched without it.
/// `claude` is [`CLAUDE_BIN_ENV`], resolved against chasmd's directory, or
/// the first `claude` in an absolute directory on the `PATH` in `env`. It
/// is absolute, since the agent starts in the session's directory, and the
/// intent records what ran.
pub(crate) fn claude_argv(
    override_bin: Option<&OsStr>,
    env: &BTreeMap<String, String>,
) -> Result<Vec<String>, String> {
    let program = super::find_bin("claude", override_bin, env)?;
    Ok([
        program.as_str(),
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        // Hooks' output too, as what a failed Stop hook wrote.
        "--include-hook-events",
        "--replay-user-messages",
        "--permission-prompt-tool",
        "stdio",
        "--allow-dangerously-skip-permissions",
    ]
    .map(str::to_owned)
    .to_vec())
}

/// `--plugin-dir` and chasm's Claude plugin, [`crate::plugin::CLAUDE`].
fn plugin_args(plugins: &crate::plugin::Plugins) -> Vec<String> {
    plugins
        .arg(&crate::plugin::CLAUDE)
        .map(|dir| vec!["--plugin-dir".to_owned(), dir])
        .unwrap_or_default()
}

/// Whether Claude's config file (`$CLAUDE_CONFIG_DIR/.claude.json`, else
/// `$HOME/.claude.json`) has Claude in Chrome enabled by default. Claude
/// ignores that setting in `-p` mode unless `--chrome` is passed explicitly.
fn claude_in_chrome_default_enabled(env: &BTreeMap<String, String>) -> bool {
    #[derive(serde::Deserialize)]
    struct ClaudeConfig {
        #[serde(default, rename = "claudeInChromeDefaultEnabled")]
        claude_in_chrome_default_enabled: Option<bool>,
    }
    let Ok(file) = std::fs::File::open(crate::account::claude_config_file(env)) else {
        return false;
    };
    serde_json::from_reader::<_, ClaudeConfig>(std::io::BufReader::new(file))
        .ok()
        .and_then(|c| c.claude_in_chrome_default_enabled)
        .unwrap_or(false)
}

/// The stream-json line of a prompt, carrying `action`'s message UUID.
fn line(value: Value) -> Vec<u8> {
    let mut line = value.to_string().into_bytes();
    line.push(b'\n');
    line
}

fn control_success(request: &str, response: Value) -> Vec<u8> {
    line(json!({
        "type": "control_response",
        "response": {"subtype": "success", "request_id": request, "response": response},
    }))
}

/// A control request chasm sends Claude. Its `request_id` derives from the
/// intent, so writing the intent again is the same request.
fn control_request(intent_id: &str, request: Value) -> Vec<u8> {
    line(json!({
        "type": "control_request",
        "request_id": request_id(intent_id),
        "request": request,
    }))
}

pub(crate) fn check_speed(intent: &str) -> Vec<u8> {
    let mut payload = line(json!({
        "type":"control_request", "request_id":format!("chasm-check-model-{}",outbox::req_id(intent)),
        "request":{"subtype":"get_settings"}
    }));
    payload.extend(read_speed(intent));
    payload
}

fn read_speed(intent: &str) -> Vec<u8> {
    line(json!({
        "type": "control_request",
        "request_id": format!("chasm-speed-{}", outbox::req_id(intent)),
        "request": {"subtype":"initialize"},
    }))
}

/// The `get_settings` request following another of intent `intent_id`.
fn get_settings(intent_id: &str) -> Vec<u8> {
    control_request(
        &format!("{intent_id}:settings"),
        json!({"subtype": "get_settings"}),
    )
}

/// A refused restoration requests Default, unlike a live switch.
pub(crate) fn restore_auto(intent: &str) -> Vec<u8> {
    line(json!({
        "type":"control_request",
        "request_id":format!("chasm-restore-{}", request_id(intent)),
        "request":{"subtype":"set_permission_mode","mode":"auto"}
    }))
}

/// The ID of the control request chasm writes for intent `intent_id`.
pub(crate) fn request_id(intent_id: &str) -> String {
    format!("chasm-{:032x}", outbox::req_id(intent_id))
}

/// An interrupt of a turn with `cause`. A prompt's turn is named by its
/// user message, so Claude stops it and spares any later prompt's turn the
/// interrupt reaches after this one ended, as one decided against a stale
/// view of the session or delivered late would. A turn no prompt started
/// can't be named: whatever turn runs when it arrives is stopped.
fn interrupt_request(cause: &TurnCause) -> Value {
    match cause {
        TurnCause::Prompt {
            message: Some(uuid),
            ..
        } => json!({"subtype": "interrupt", "for_user_message_uuids": [uuid]}),
        _ => json!({"subtype": "interrupt"}),
    }
}

/// What Claude is told of a command its safety check flagged, for
/// `reason`, and chasm sent back.
fn sent_back(reason: &str) -> String {
    format!(
        "Chasm sent this command back automatically; the user hasn't seen it or refused it. \
         It wasn't run: Claude Code flagged it as possibly dangerous. Its reason:\n\n\
         {reason}\n\n\
         Double-check that the command is safe. If it is, rewrite it so the check can verify \
         it, for example with literal paths or \"${{VAR:?}}\" and each delete as a simple \
         command of its own, then carry on. Don't hide or disguise a delete to get past the \
         check. If it can't be written that way, ask the user."
    )
}

/// The answer to a `Question` request: Claude's own input back, with the
/// chosen labels (and any free text) per question.
fn answer_input(questions: &[chasm_model::Question], answers: &[QuestionAnswer]) -> Value {
    let questions_json: Vec<Value> = questions
        .iter()
        .map(|q| {
            let mut v = json!({
                "question": q.question,
                "options": q.options.iter().map(|o| {
                    let mut option = json!({"label": o.label});
                    if let Some(d) = &o.description {
                        option["description"] = json!(d);
                    }
                    option
                }).collect::<Vec<_>>(),
                "multiSelect": q.multi_select,
            });
            if let Some(h) = &q.header {
                v["header"] = json!(h);
            }
            v
        })
        .collect();
    let mut map = serde_json::Map::new();
    for a in answers {
        let mut parts = a.labels.clone();
        parts.extend(a.text.clone().filter(|t| !t.is_empty()));
        map.insert(a.question.clone(), json!(parts.join(", ")));
    }
    json!({"questions": questions_json, "answers": map})
}

/// Whether `id` can be a Claude session ID: a UUID's characters, which
/// pass to `claude --resume` as one argument.
fn provider_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('-')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// A permission update adding `rules` as allow rules for the rest of the
/// run, as Claude's own "don't ask again" adds them, but kept to the
/// session rather than written to a settings file.
fn session_rules(rules: &[chasm_model::PermissionRule]) -> Value {
    let rules: Vec<Value> = rules
        .iter()
        .map(|r| match &r.content {
            Some(content) => json!({"toolName": r.tool, "ruleContent": content}),
            None => json!({"toolName": r.tool}),
        })
        .collect();
    json!({"type": "addRules", "rules": rules, "behavior": "allow", "destination": "session"})
}

/// Settings allowing the agent to read the files in `texts`, where the
/// texts it gets by file are, and calls by `rules`, which Claude doesn't
/// keep across runs: a session rule lives as long as its process. A `Read`
/// rule covers Claude's file tools and the shell commands it knows to only
/// read, such as `grep`; naming the directory as an additional one covers
/// only the tools.
fn allow_settings(
    texts: &Path,
    rules: &[chasm_model::PermissionRule],
    disable_idle_compact: bool,
) -> String {
    // A rule's path is absolute after two slashes, and names a Windows
    // drive as a directory.
    let mut path = texts.display().to_string();
    if cfg!(windows) {
        path = format!("/{}", path.replace('\\', "/").replacen(':', "", 1));
    }
    let texts = chasm_model::PermissionRule {
        tool: "Read".into(),
        content: Some(format!("/{path}/**")),
    };
    let allow: Vec<String> = std::iter::once(&texts)
        .chain(rules)
        .map(rule_string)
        .collect();
    let mut settings = json!({"permissions": {"allow": allow}});
    if disable_idle_compact {
        settings["idleCompaction"] = json!(false);
    }
    settings.to_string()
}

/// Minimum context size (tokens) for idle compaction of a Claude chat.
pub(crate) const IDLE_COMPACT_MIN_TOKENS: u64 = 200_000;
/// Prompt cache lifetime for subscription Claude chats (1 hour).
pub(crate) const CACHE_1H_MS: i64 = 60 * 60 * 1_000;
/// Idle duration before compacting a warm 1-hour Claude cache (55 minutes).
const IDLE_COMPACT_AFTER_MS: i64 = 55 * 60 * 1_000;
/// Safety margin before the 1-hour cache expiry so compaction still hits cache.
const IDLE_COMPACT_MARGIN_MS: i64 = 60 * 1_000;

fn test_u64_env(var: &str) -> Option<u64> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n > 0)
}

/// Computes the idle-compaction window for a Claude run.
///
/// Only runs whose latest main-scope request created a 1-hour cache
/// (`ephemeral_1h_input_tokens > 0`) are eligible; 5-minute API-key caches
/// and requests without a reported TTL are skipped.
pub(crate) fn idle_compact_window(
    last_turn_end_ms: i64,
    context_tokens: u64,
    cache: Option<chasm_model::PromptCache>,
) -> Option<super::IdleCompactWindow> {
    let min_tokens =
        test_u64_env("CHASM_TEST_IDLE_COMPACT_MIN_TOKENS").unwrap_or(IDLE_COMPACT_MIN_TOKENS);
    if context_tokens <= min_tokens {
        return None;
    }
    let cache = cache?;
    // Skip 5-minute API-key caches and unknown TTLs.
    if cache.ttl_ms? < CACHE_1H_MS {
        return None;
    }
    let ttl_ms = test_u64_env("CHASM_TEST_IDLE_COMPACT_TTL_MS")
        .and_then(|n| i64::try_from(n).ok())
        .unwrap_or(CACHE_1H_MS);
    let after_ms = test_u64_env("CHASM_TEST_IDLE_COMPACT_AFTER_MS")
        .and_then(|n| i64::try_from(n).ok())
        .unwrap_or(IDLE_COMPACT_AFTER_MS);
    let margin_ms = IDLE_COMPACT_MARGIN_MS.min((ttl_ms - after_ms).max(0) / 2);
    let expires_ms = cache.at_ms.saturating_add(ttl_ms);
    let latest_ms = expires_ms.saturating_sub(margin_ms);
    let start_ms = last_turn_end_ms.max(cache.at_ms).saturating_add(after_ms);
    if start_ms >= latest_ms {
        return None;
    }
    Some(super::IdleCompactWindow {
        start_ms,
        latest_ms,
        expires_ms,
    })
}

/// `rule` in Claude's settings syntax, `Tool` or `Tool(content)`, with the
/// content's backslashes and parentheses escaped.
fn rule_string(rule: &chasm_model::PermissionRule) -> String {
    match &rule.content {
        None => rule.tool.clone(),
        Some(content) => {
            let escaped = content
                .replace('\\', "\\\\")
                .replace('(', "\\(")
                .replace(')', "\\)");
            format!("{}({escaped})", rule.tool)
        }
    }
}

/// Lookups in the transcript at a path, their errors said.
struct Entries {
    path: PathBuf,
    transcript: Transcript<std::fs::File>,
}

impl Entries {
    fn open(path: PathBuf) -> Result<Self, String> {
        let transcript = Transcript::open(&path).map_err(|e| unreadable(&path, &e))?;
        Ok(Self { path, transcript })
    }

    fn find(&mut self, uuid: &str) -> Result<Option<Found>, String> {
        self.transcript
            .find(uuid)
            .map_err(|e| unreadable(&self.path, &e))
    }
}

/// That the transcript at `path`, which the log names, can't be read.
fn unreadable(path: &Path, e: &std::io::Error) -> String {
    eprintln!("chasmd: cannot read {}: {e}", path.display());
    format!("Claude's transcript can't be read: {e}")
}

/// How many entries of hooks and notes are looked past for the end of the
/// turn before a prompt.
const NOTES_AFTER_A_TURN: usize = 32;

/// Whether the entry `prompt` of a transcript, whose entries `entry`
/// looks up, comes right after a turn that finished: its reply called no
/// tool, or the user interrupted it.
fn follows_finished_turn(
    prompt: &str,
    mut entry: impl FnMut(&str) -> Result<Option<Value>, String>,
) -> Result<bool, String> {
    let Some(mut at) = entry(prompt)?.filter(|e| e["type"] == "user") else {
        return Ok(false);
    };
    for _ in 0..NOTES_AFTER_A_TURN {
        let Some(before) = at["parentUuid"].as_str() else {
            return Ok(false);
        };
        let Some(before) = entry(before)? else {
            return Ok(false);
        };
        match before["type"].as_str() {
            Some("assistant") => {
                return Ok(before["message"]["stop_reason"]
                    .as_str()
                    .is_some_and(|why| !matches!(why, "tool_use" | "pause_turn")));
            }
            Some("user") => {
                let content = &before["message"]["content"];
                let text = content.as_str().or_else(|| content[0]["text"].as_str());
                return Ok(text.is_some_and(|t| t.starts_with(chasm_claude::INTERRUPTED)));
            }
            Some("system") if before["subtype"] != "compact_boundary" => at = before,
            Some("attachment") => at = before,
            _ => return Ok(false),
        }
    }
    Ok(false)
}

/// The `obs_seq` after the last turn result Claude gives between taking
/// `prompt` and echoing it as `uuid`, if it gives one.
fn turn_before_ends(
    shared: &Shared,
    session: &str,
    prompt: &super::Prompt<'_>,
    uuid: &str,
) -> std::io::Result<Option<u64>> {
    let source = shared.engine().source();
    let run = prompt.run;
    // Where the lines numbered after the prompt's write begin.
    let (mut log, mut from, mut start) = (Default::default(), 0, 0);
    loop {
        let (mut read, mut after) = (0, false);
        let end = source.visit_idx(session, run, &mut log, from, 4096, &mut |r| {
            read += 1;
            after |= r.obs_seq > prompt.seq;
            if !after {
                start = r.out_offset;
            }
        })?;
        if after || read == 0 {
            break;
        }
        from = end.valid_len;
    }
    // Where the result's line ends, once one was seen.
    let mut result = None;
    let mut echoed = false;
    let mut end = start;
    let mut line = Vec::new();
    source.read_out(session, run, start, None, &mut |_, chunk| {
        for part in chunk.split_inclusive(|&b| b == b'\n') {
            if echoed {
                break;
            }
            line.extend_from_slice(part);
            end += part.len() as u64;
            if !line.ends_with(b"\n") {
                continue;
            }
            if memmem::find(&line, br#""result""#).is_some()
                || memmem::find(&line, uuid.as_bytes()).is_some()
            {
                let frame: Value = serde_json::from_slice(&line).unwrap_or_default();
                if frame["type"] == "result" {
                    result = Some(end);
                } else if frame["type"] == "user" && frame["uuid"].as_str() == Some(uuid) {
                    echoed = true;
                }
            }
            line.clear();
        }
        Ok(())
    })?;
    let Some(result) = result.filter(|_| echoed) else {
        return Ok(None);
    };
    let mut seq = None;
    while seq.is_none() {
        let mut read = 0;
        let end = source.visit_idx(session, run, &mut log, from, 4096, &mut |r| {
            read += 1;
            if r.out_offset == result {
                seq = Some(r.obs_seq + 1);
            }
        })?;
        if read == 0 {
            break;
        }
        from = end.valid_len;
    }
    Ok(seq)
}

/// [`transcript`] of `sid` in the profile `session` has now.
fn own_transcript(shared: &Shared, session: &str, sid: &str) -> Result<PathBuf, String> {
    let profile = crate::profile::of_session_now(shared, session)?;
    transcript(shared, &profile, session, sid)
}

/// Where Claude keeps the transcript of `sid`, a provider session of
/// `session` in `profile` ([`claude_jsonl::locate`]), put back from the
/// latest copy if it is gone.
fn transcript(
    shared: &Shared,
    profile: &crate::profile::Profile,
    session: &str,
    sid: &str,
) -> Result<PathBuf, String> {
    let source = shared.engine().source().clone();
    let own = profile.claude_dir();
    let session = Some(session).filter(|s| !s.is_empty());
    if let Some(found) = claude_jsonl::locate(source.as_ref(), session, sid, &own)
        .map_err(|e| format!("cannot look for the transcript of {sid}: {e}"))?
    {
        return Ok(found);
    }
    let session = session.unwrap_or_default();
    let copy = claude_jsonl::latest(&shared.db(), session, sid)
        .map_err(|e| e.to_string())?
        .ok_or("Claude's transcript of the conversation is gone, and Chasm has no copy of it")?;
    match restore(&copy)? {
        // Claude wrote it again meanwhile: what it wrote is the transcript.
        claude_jsonl::Restore::Restored | claude_jsonl::Restore::Present => Ok(copy.source_path),
        claude_jsonl::Restore::Mismatch => Err(mismatch(&copy)),
    }
}

/// Whether the transcript of `sid` is on disk, or was put back there.
pub(super) fn has_transcript(
    shared: &Shared,
    profile: &crate::profile::Profile,
    session: &str,
    sid: &str,
) -> bool {
    transcript(shared, profile, session, sid).is_ok()
}

/// [`claude_jsonl::restore`] of `copy`, its error said.
fn restore(copy: &claude_jsonl::Recorded) -> Result<claude_jsonl::Restore, String> {
    claude_jsonl::restore(copy).map_err(|e| {
        eprintln!(
            "chasmd: cannot restore {} from {}: {e}",
            copy.source_path.display(),
            copy.copy_path.display()
        );
        format!("Claude's transcript is gone and can't be put back: {e}")
    })
}

/// That `copy`, which the log names, is gone or isn't what its run
/// recorded.
fn mismatch(copy: &claude_jsonl::Recorded) -> String {
    eprintln!(
        "chasmd: the copy {} is not what run {} recorded",
        copy.copy_path.display(),
        copy.run
    );
    "Claude's transcript is gone, and Chasm's copy of it is damaged".to_owned()
}

/// Checks Claude's transcript of `sid` against the latest copy, restoring
/// it if it is gone. See [`crate::resume`].
fn check(
    shared: &Shared,
    session: &str,
    sid: &str,
) -> Result<(Check, String, Option<u64>), String> {
    let recorded = claude_jsonl::latest(&shared.db(), session, sid).map_err(|e| e.to_string())?;
    let Some(copy) = recorded else {
        return Ok((
            Check::Unavailable,
            "Chasm has no copy of Claude's transcript to check it against".to_owned(),
            None,
        ));
    };
    let read = |copy: &claude_jsonl::Recorded| {
        claude_jsonl::digest(&copy.source_path).map_err(|e| unreadable(&copy.source_path, &e))
    };
    let mut live = read(&copy)?;
    if live.is_none() {
        match restore(&copy)? {
            claude_jsonl::Restore::Restored => {
                return Ok((
                    Check::Restored,
                    format!("restored from run {}", copy.run),
                    None,
                ));
            }
            claude_jsonl::Restore::Mismatch => {
                return Ok((Check::Unavailable, mismatch(&copy), None));
            }
            // Claude wrote it again meanwhile, which is checked as found.
            claude_jsonl::Restore::Present => live = read(&copy)?,
        }
    }
    match live {
        None => Ok((
            Check::Unavailable,
            "Claude's transcript went as Chasm put it back".to_owned(),
            None,
        )),
        Some((len, sha)) if len == copy.len && sha == copy.sha256 => Ok((
            Check::Match,
            format!("as run {} left it", copy.run),
            Some(len),
        )),
        Some((len, _)) => {
            eprintln!(
                "chasmd: session {session}: {} changed since run {} ended ({} bytes then, {len} \
                 now)",
                copy.source_path.display(),
                copy.run,
                copy.len
            );
            Ok((
                Check::Diverged,
                "Claude's transcript changed outside Chasm since the last run. Fork the session \
                 to go on from it as it is now"
                    .to_owned(),
                Some(len),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::fs;

    use super::*;

    /// Claude resumes a compacted transcript from its newest boundary, so
    /// only entries after it can be forked at; a subagent's boundary
    /// doesn't count.
    #[test]
    fn fork_entries_before_a_compaction_are_out_of_reach() {
        let transcript = [
            r#"{"type":"user","uuid":"u1","parentUuid":null}"#,
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1"}"#,
            r#"{"type":"system","subtype":"compact_boundary","uuid":"b1","parentUuid":null,"isSidechain":true}"#,
            r#"{"type":"assistant","uuid":"a2","parentUuid":"a1"}"#,
            r#"{"type":"system","subtype":"compact_boundary","uuid":"b2","parentUuid":null,"logicalParentUuid":"a2"}"#,
            r#"{"type":"user","uuid":"u3","parentUuid":"b2"}"#,
        ]
        .join("\n");
        let compacted = |text: &str, uuid| {
            Transcript::new(std::io::Cursor::new(text), text.len() as u64)
                .find(uuid)
                .unwrap()
                .map(|found| found.compacted)
        };
        assert_eq!(compacted(&transcript, "a1"), Some(true));
        assert_eq!(compacted(&transcript, "a2"), Some(true));
        assert_eq!(compacted(&transcript, "b2"), Some(false));
        assert_eq!(compacted(&transcript, "u3"), Some(false));
        assert_eq!(compacted(&transcript, "zz"), None);
        let uncompacted = transcript.lines().take(4).collect::<Vec<_>>().join("\n");
        assert_eq!(compacted(&uncompacted, "a1"), Some(false));
    }

    /// A prompt starts a turn where the entry before it, past what hooks
    /// noted, ends one: a reply that calls no tool, or an interrupt.
    #[test]
    fn a_prompt_after_a_finished_turn_starts_its_own() {
        let entries = json!([
            {"type": "assistant", "uuid": "tool", "message": {"stop_reason": "tool_use"}},
            {"type": "user", "uuid": "result", "parentUuid": "tool",
             "message": {"content": [{"type": "tool_result", "content": "ok"}]}},
            {"type": "assistant", "uuid": "last", "message": {"stop_reason": "end_turn"}},
            {"type": "system", "subtype": "stop_hook_summary", "uuid": "hook",
             "parentUuid": "last"},
            {"type": "user", "uuid": "stopped",
             "message": {"content": [{"type": "text", "text": "[Request interrupted by user]"}]}},
            {"type": "system", "subtype": "compact_boundary", "uuid": "boundary",
             "parentUuid": null},
        ]);
        let after = |parent: &str| {
            let prompt = json!({"type": "user", "uuid": "p", "parentUuid": parent});
            follows_finished_turn("p", |uuid| {
                Ok(std::iter::once(&prompt)
                    .chain(entries.as_array().unwrap())
                    .find(|e| e["uuid"] == uuid)
                    .cloned())
            })
            .unwrap()
        };
        assert!(after("last") && after("hook") && after("stopped"));
        assert!(!after("tool") && !after("result") && !after("boundary") && !after("gone"));
    }

    #[test]
    fn answers_keep_claudes_question_shape() {
        let option = |label: &str, description: Option<&str>| chasm_model::QuestionOption {
            label: label.into(),
            description: description.map(Into::into),
        };
        let questions = [chasm_model::Question {
            id: None,
            question: "Which color do you prefer?".into(),
            header: Some("Color".into()),
            options: vec![option("Red", Some("warm")), option("Blue", None)],
            multi_select: false,
        }];
        let input = answer_input(
            &questions,
            &[QuestionAnswer {
                question: "Which color do you prefer?".into(),
                labels: vec!["Red".into()],
                text: None,
            }],
        );
        assert_eq!(
            input,
            json!({"questions": [{"question": "Which color do you prefer?", "header": "Color",
                "options": [{"label": "Red", "description": "warm"}, {"label": "Blue"}],
                "multiSelect": false}],
                "answers": {"Which color do you prefer?": "Red"}})
        );
    }

    #[test]
    fn a_prompt_line_carries_its_actions_uuid() {
        let action: ActionId = "01JF0000000000000000000000".parse().unwrap();
        let line = Claude
            .prompt(
                "",
                action,
                &[PromptContent::Text("hi".into())],
                None,
                &BTreeMap::new(),
                AgentMode::Default,
            )
            .unwrap();
        let v: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(v["uuid"], action.user_uuid());
        assert_eq!(v["message"]["content"], "hi");
        assert!(line.ends_with(b"\n"));
        let image = PromptContent::Image {
            media_type: "image/png".into(),
            data: "iVBORw==".into(),
        };
        let line = Claude
            .prompt(
                "",
                action,
                &[image, PromptContent::Text("what?".into())],
                None,
                &BTreeMap::new(),
                AgentMode::Default,
            )
            .unwrap();
        let v: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(
            v["message"]["content"][0]["source"]["media_type"],
            "image/png"
        );
        assert_eq!(v["message"]["content"][1]["text"], "what?");
    }

    #[test]
    fn fast_is_an_explicit_flag_followed_by_a_state_read() {
        for (tier, on) in [("fast", true), (chasm_model::STANDARD, false)] {
            let bytes = Claude.choose("i", Choice::Speed(tier), None).unwrap();
            let requests: Vec<_> = serde_json::Deserializer::from_slice(&bytes)
                .into_iter::<Value>()
                .map(Result::unwrap)
                .collect();
            assert_eq!(
                requests[0]["request"],
                json!({"subtype":"apply_flag_settings","settings":{"fastMode":on}})
            );
            assert_eq!(requests[1]["request"], json!({"subtype":"initialize"}));
            assert_ne!(requests[0]["request_id"], requests[1]["request_id"]);
        }
    }

    #[test]
    #[cfg(unix)]
    fn kept_rules_go_back_as_settings_in_claude_syntax() {
        let rule = |tool: &str, content: Option<&str>| chasm_model::PermissionRule {
            tool: tool.into(),
            content: content.map(str::to_owned),
        };
        let settings = allow_settings(
            Path::new("/d/my data/pastes"),
            &[
                rule("WebSearch", None),
                rule("Bash", Some("python3 -c 'print(1)' \\ x")),
            ],
            false,
        );
        let v: Value = serde_json::from_str(&settings).unwrap();
        assert_eq!(
            v,
            json!({"permissions": {"allow": [
                "Read(//d/my data/pastes/**)",
                "WebSearch",
                "Bash(python3 -c 'print\\(1\\)' \\\\ x)",
            ]}})
        );
        let disabled: Value =
            serde_json::from_str(&allow_settings(Path::new("/d/my data/pastes"), &[], true))
                .unwrap();
        assert_eq!(disabled["idleCompaction"], json!(false));
    }

    #[cfg(unix)]
    #[test]
    fn claude_argv_streams_json_with_stdio_permission_prompts() {
        let tmp = tempfile::tempdir().unwrap();
        let env = BTreeMap::from([(
            "PATH".to_owned(),
            format!("relative:{}", tmp.path().display()),
        )]);
        assert!(claude_argv(None, &env).is_err());
        assert!(claude_argv(Some(tmp.path().join("claude").as_os_str()), &env).is_err());
        let bin = tmp.path().join("claude");
        fs::write(&bin, "").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(claude_argv(None, &env).unwrap()[0], bin.to_str().unwrap());
        let argv = claude_argv(Some(bin.as_os_str()), &BTreeMap::new()).unwrap();
        assert_eq!(
            argv.join(" "),
            format!(
                "{} -p --input-format stream-json --output-format stream-json --verbose \
                 --include-partial-messages --include-hook-events --replay-user-messages \
                 --permission-prompt-tool stdio \
                 --allow-dangerously-skip-permissions",
                bin.display()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_argv_honors_claude_in_chrome_default_enabled() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("claude");
        fs::write(&bin, "").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

        let home = tmp.path().join("home");
        let profile_dir = tmp.path().join("profile-claude");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&profile_dir).unwrap();
        let plugins = crate::plugin::Plugins::new(tmp.path().join("plugins"));

        let base_env = BTreeMap::from([
            ("PATH".to_owned(), tmp.path().display().to_string()),
            ("HOME".to_owned(), home.display().to_string()),
        ]);

        // Missing .claude.json: no --chrome.
        let argv = Claude.argv(&base_env, &plugins, Launch::default()).unwrap();
        assert!(!argv.iter().any(|a| a == "--chrome"), "{argv:?}");

        // Explicitly disabled in ~/.claude.json: no --chrome.
        fs::write(
            home.join(".claude.json"),
            r#"{"claudeInChromeDefaultEnabled":false}"#,
        )
        .unwrap();
        let argv = Claude.argv(&base_env, &plugins, Launch::default()).unwrap();
        assert!(!argv.iter().any(|a| a == "--chrome"), "{argv:?}");

        // Enabled in ~/.claude.json: passes --chrome on fresh and resumed runs,
        // but not on command probes.
        fs::write(
            home.join(".claude.json"),
            r#"{"claudeInChromeDefaultEnabled":true,"other":{"nested":[1,2,3]}}"#,
        )
        .unwrap();
        let argv = Claude.argv(&base_env, &plugins, Launch::default()).unwrap();
        assert!(argv.iter().any(|a| a == "--chrome"), "{argv:?}");

        let resumed = Claude
            .argv(
                &base_env,
                &plugins,
                Launch {
                    resume: Some("session-123"),
                    ..Launch::default()
                },
            )
            .unwrap();
        assert!(resumed.iter().any(|a| a == "--chrome"), "{resumed:?}");

        let probe = Claude
            .argv(
                &base_env,
                &plugins,
                Launch {
                    probe: true,
                    ..Launch::default()
                },
            )
            .unwrap();
        assert!(!probe.iter().any(|a| a == "--chrome"), "{probe:?}");

        // CLAUDE_CONFIG_DIR overrides HOME.
        let mut profile_env = base_env.clone();
        profile_env.insert(
            chasm_model::Harness::CLAUDE_CONFIG_ENV.to_owned(),
            profile_dir.display().to_string(),
        );
        fs::write(
            profile_dir.join(".claude.json"),
            r#"{"claudeInChromeDefaultEnabled":false}"#,
        )
        .unwrap();
        let argv = Claude
            .argv(&profile_env, &plugins, Launch::default())
            .unwrap();
        assert!(!argv.iter().any(|a| a == "--chrome"), "{argv:?}");

        fs::write(
            profile_dir.join(".claude.json"),
            r#"{"claudeInChromeDefaultEnabled":true}"#,
        )
        .unwrap();
        let argv = Claude
            .argv(&profile_env, &plugins, Launch::default())
            .unwrap();
        assert!(argv.iter().any(|a| a == "--chrome"), "{argv:?}");

        // Malformed .claude.json falls back cleanly without failing launch.
        fs::write(profile_dir.join(".claude.json"), "{not json").unwrap();
        let argv = Claude
            .argv(&profile_env, &plugins, Launch::default())
            .unwrap();
        assert!(!argv.iter().any(|a| a == "--chrome"), "{argv:?}");
    }
}
