use super::*;

impl ChatView {
    /// Several tool calls as one sentence; open, the calls follow as rows.
    /// While any runs, the header names it instead, with how long it has
    /// run and how many are done, and its last line shows below.
    pub(in crate::chat::rows) fn run(
        &mut self,
        row: &Row,
        members: &[&TimelineRow],
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = &row.key;
        let worked = if matches!(row.key, RowKey::Run(..)) {
            row.worked
        } else {
            None
        };
        let open = self.model.is_open(key);
        let dirs = self.dirs();
        // A fold sums up the subagents it holds too.
        let sentence = run_sentence(members, self.harness(), self.calls_cut());
        let denied = crate::control::targets_enabled()
            && members.iter().any(|m| {
                matches!(
                    m.item.body,
                    ItemBody::Request {
                        req: Request::Approval { .. },
                        resolution: Some(Resolution::Denied {
                            sent_back: false,
                            ..
                        }),
                        ..
                    }
                )
            });
        // Thoughts in the run show only when it opens.
        let members: Vec<&TimelineRow> = (members.iter().copied())
            .filter(|m| matches!(m.item.body, ItemBody::ToolCall { .. }))
            .collect();
        let members = members.as_slice();
        let states: Vec<ToolState> = members
            .iter()
            .map(|m| match &m.item.body {
                ItemBody::ToolCall { result, .. } => {
                    match self.call_state(m.item.status, result.as_ref()) {
                        ToolState::Running if self.answered_call(key, m, cx) => ToolState::Done,
                        state => state,
                    }
                }
                _ => ToolState::Done,
            })
            .collect();
        let count = |state| states.iter().filter(|s| **s == state).count();
        let interrupted = count(ToolState::Interrupted);
        let running: Vec<&Item> = members
            .iter()
            .zip(&states)
            .filter(|(_, s)| **s == ToolState::Running)
            .map(|(m, _)| &m.item)
            .collect();
        let counts =
            |line: Div| {
                line.children((interrupted > 0).then(|| {
                    dotted(format!("{interrupted} interrupted"), style::wait()).flex_none()
                }))
            };
        let inline_thumbs = self.run_inline_images(row, ix, cx);
        let Some(first) = running.first() else {
            let line = div().flex().items_center().min_w_0();
            // A finished turn says how long it worked, then what it ran;
            // one call names what it did, as a run's sentence would only
            // count it.
            let line = match (worked, members) {
                (Some(ms), _) => line
                    .child(div().flex_none().child(format!(
                        "Worked for {}",
                        crate::chat::dock::duration(ms / 1000)
                    )))
                    .child(dotted(ellipsis(lowercase_first(&sentence)), style::faint()).min_w_0()),
                (None, [one]) => line.child(what_call_did(one, states[0], self.harness(), &dirs)),
                (None, _) => line.child(ellipsis(sentence)),
            };
            return fold_header(open, cx.listener(toggle(key)))
                .child(counts(line))
                .children(inline_thumbs)
                .when(denied && !open, |d| {
                    d.children(crate::control::maybe_target(|| "approval-fold"))
                })
                .into_any_element();
        };
        let done = count(ToolState::Done);
        let since_ms = running.iter().map(|i| i.at_ms).min().unwrap_or(first.at_ms);
        let what = match running.as_slice() {
            [one] => {
                let ItemBody::ToolCall {
                    tool, name, input, ..
                } = &one.body
                else {
                    unreachable!("a run holds tool calls");
                };
                if let Some(patch) = Patch::of(&one.body) {
                    div().child(patch.summary(ToolState::Running))
                } else if *tool == ToolKind::Agents {
                    div()
                        .min_w_0()
                        .child(ellipsis(agents_call(name, input, true)))
                } else {
                    div()
                        .flex()
                        .items_center()
                        .gap(style::space::S5)
                        .min_w_0()
                        .child(div().flex_none().child(self.doing(tool_verb(*tool))))
                        .child(
                            ellipsis(match tool {
                                ToolKind::Mcp => tool_title(name),
                                _ => tool_arg(*tool, input, &dirs),
                            })
                            .text_color(style::soft())
                            .beside(style::ty::CAPTION.mono(), style::ty::LABEL),
                        )
                }
            }
            many => {
                let commands = many.iter().all(|i| {
                    matches!(
                        i.body,
                        ItemBody::ToolCall {
                            tool: ToolKind::Bash,
                            ..
                        }
                    )
                });
                let what = if commands { "commands" } else { "tools" };
                div()
                    .min_w_0()
                    .child(format!("{} {} {what}", self.doing("Running"), many.len()))
            }
        };
        // The time shows from two seconds, taking no room before.
        let color = match self.as_of {
            AsOf::Now => style::run(),
            AsOf::Lost(_) => style::faint(),
        };
        let time = ui::timed(
            ElementId::Name(format!("run-time-{}", first.id).into()),
            self.as_of,
            div().flex_none().text_color(color),
            move |el, now| match now - since_ms {
                ms @ 2000.. => el.ml(style::space::S8).child(whole_secs(ms)),
                _ => el,
            },
        );
        let spinner = ui::working(style::icon::I11, self.as_of);
        let header = foldable(fold_row(spinner), cx.listener(toggle(key)))
            .child(counts(
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .child(what)
                    .child(time)
                    .children(
                        (done > 0)
                            .then(|| dotted(format!("{done} done"), style::faint()).flex_none()),
                    ),
            ))
            .children(inline_thumbs);
        // One line under the header: what the call printed last, or the
        // commands when several run.
        let lines: Vec<String> = match running.as_slice() {
            [one] => match &one.body {
                ItemBody::ToolCall {
                    live_tail: Some(tail),
                    ..
                } => last_printed(tail, 1),
                _ => Vec::new(),
            },
            many => many
                .iter()
                .filter_map(|i| match &i.body {
                    body if let Some(patch) = Patch::of(body) => {
                        Some(patch.summary(ToolState::Running))
                    }
                    ItemBody::ToolCall {
                        tool: ToolKind::Bash,
                        input,
                        ..
                    } => Some(format!("$ {}", tool_arg(ToolKind::Bash, input, &dirs))),
                    ItemBody::ToolCall {
                        tool: ToolKind::Agents,
                        name,
                        input,
                        ..
                    } => Some(agents_call(name, input, true)),
                    ItemBody::ToolCall {
                        tool, name, input, ..
                    } => Some(format!(
                        "{} {}",
                        tool_verb(*tool),
                        match tool {
                            ToolKind::Mcp => tool_title(name),
                            _ => tool_arg(*tool, input, &dirs),
                        }
                    )),
                    _ => None,
                })
                .collect(),
        };
        div()
            .debug_selector(|| "run-working".to_owned())
            .flex()
            .flex_col()
            .child(header)
            .when(!open && !lines.is_empty(), |d| {
                d.child(
                    div()
                        .my(style::space::S2)
                        .ml(style::r(7.))
                        .pl(style::r(14.))
                        .border_l_1()
                        .border_color(style::border())
                        .ty(style::ty::CAPTION.code())
                        .text_color(style::muted())
                        .children(lines.into_iter().map(ellipsis)),
                )
            })
            .into_any_element()
    }

    /// Whether `call` asks questions the user has answered, as the request
    /// after it in the transcript says: its result is only the agent
    /// taking the answer, so the user is done with it.
    fn answered_call(&self, key: &RowKey, call: &TimelineRow, cx: &App) -> bool {
        let RowKey::Run(scope, _) = key else {
            return false;
        };
        let ItemBody::ToolCall {
            input,
            result: None,
            ..
        } = &call.item.body
        else {
            return false;
        };
        let Some(asked) = tool_questions(input) else {
            return false;
        };
        let Some(view) = self.view(self.hub.read(cx), scope) else {
            return false;
        };
        let after = (
            std::ops::Bound::Excluded(call.pos),
            std::ops::Bound::Unbounded,
        );
        view.rows
            .range(after)
            .find_map(|(_, row)| match &row.item.body {
                ItemBody::Request {
                    req: Request::Question { questions },
                    resolution,
                    ..
                } => Some(
                    matches!(resolution, Some(Resolution::Answered { .. }))
                        && questions.len() == asked.len()
                        && (questions.iter().zip(&asked)).all(|(q, a)| q.question == a.text),
                ),
                _ => None,
            })
            == Some(true)
    }
}

/// What a finished call did, as a run of it alone names it: a verb, then
/// its argument in code.
pub(in crate::chat::rows) fn what_call_did(
    row: &TimelineRow,
    state: ToolState,
    harness: chasm_model::Harness,
    dirs: &[String],
) -> Div {
    let ItemBody::ToolCall {
        tool,
        name,
        input,
        result,
        ..
    } = &row.item.body
    else {
        return div();
    };
    let failed = row.item.status == ItemStatus::Interrupted
        || matches!(state, ToolState::Failed | ToolState::Interrupted);
    if *tool == ToolKind::Agents {
        return div()
            .min_w_0()
            .child(ellipsis(agents_call(name, input, false)));
    }
    if let Some(patch) = Patch::of(&row.item.body) {
        return div().child(patch.summary(state));
    }
    let verb = match call_summary(harness, *tool, result.as_ref(), failed) {
        CallSummary::Denied => "Permission denied for",
        CallSummary::CommandFailed => "Command failed",
        summary => done_verb(*tool, name, summary == CallSummary::Failed),
    };
    step_line(verb, call_arg(*tool, name, input, dirs))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallSummary {
    Finished,
    Failed,
    Denied,
    CommandFailed,
}

fn call_summary(
    harness: chasm_model::Harness,
    tool: ToolKind,
    result: Option<&ToolResult>,
    failed: bool,
) -> CallSummary {
    if permission_denied(harness, result) {
        CallSummary::Denied
    } else if harness == chasm_model::Harness::OpenCode
        && tool == ToolKind::Bash
        && result
            .and_then(|r| r.exit_code)
            .is_some_and(|code| code != 0)
    {
        CallSummary::CommandFailed
    } else if failed {
        CallSummary::Failed
    } else {
        CallSummary::Finished
    }
}

/// What a finished call of `tool` named `name` did, as a past-tense verb.
pub(in crate::chat::rows) fn done_verb(tool: ToolKind, name: &str, failed: bool) -> &'static str {
    match tool {
        ToolKind::Agents => "Managed",
        ToolKind::Other if name == TOOL_SEARCH => "Looked up",
        ToolKind::Bash => "Ran",
        ToolKind::Read => "Read",
        ToolKind::Edit | ToolKind::Write if failed => "Tried to edit",
        ToolKind::Edit | ToolKind::Write => "Edited",
        ToolKind::Glob | ToolKind::Grep | ToolKind::WebSearch => "Searched",
        ToolKind::WebFetch => "Fetched",
        ToolKind::Skill => "Used",
        ToolKind::Mcp | ToolKind::Other => "Called",
    }
}

/// A call as one line of a [`fold_row`]: what it does or did, then what
/// on.
pub(in crate::chat::rows) fn step_line(verb: &'static str, arg: String) -> Div {
    div()
        .flex()
        .items_center()
        .gap(style::space::S5)
        .min_w_0()
        .child(div().flex_none().child(verb))
        .child(
            ellipsis(arg)
                .text_color(style::soft())
                .beside(style::ty::CAPTION.mono(), style::ty::LABEL),
        )
}

impl ChatView {
    /// `verb`, what a call is doing, or was when its machine was last heard:
    /// "Reading", "Was reading".
    fn doing(&self, verb: &'static str) -> SharedString {
        match self.as_of {
            AsOf::Now => verb.into(),
            AsOf::Lost(_) => format!("Was {}", verb.to_lowercase()).into(),
        }
    }
}

/// What a running call of `tool` is doing, as a folded run names it.
pub(in crate::chat::rows) fn tool_verb(tool: ToolKind) -> &'static str {
    match tool {
        ToolKind::Bash => "Running",
        ToolKind::Read => "Reading",
        ToolKind::Edit => "Editing",
        ToolKind::Write => "Writing",
        ToolKind::Glob | ToolKind::Grep | ToolKind::WebSearch => "Searching",
        ToolKind::WebFetch => "Fetching",
        ToolKind::Skill => "Loading",
        ToolKind::Mcp => "Calling",
        ToolKind::Agents => "Managing",
        ToolKind::Other => "Working on",
    }
}

/// What a run's row names a call by: the tool of an MCP call or another
/// tool Chasm doesn't know, else what the call works on.
pub(in crate::chat::rows) fn call_arg(
    tool: ToolKind,
    name: &str,
    input: &serde_json::Value,
    dirs: &[String],
) -> String {
    match tool {
        ToolKind::Mcp => tool_title(name),
        ToolKind::Other if name != TOOL_SEARCH => name.to_owned(),
        _ => tool_arg(tool, input, dirs),
    }
}

/// "Read 2 files, searched once and ran 3 commands", for a session of
/// `harness`.
/// `cut` where the calls still open will never finish, their agent
/// having ended.
pub(in crate::chat) fn run_sentence(
    members: &[&TimelineRow],
    harness: chasm_model::Harness,
    cut: bool,
) -> String {
    let agents: Vec<&str> = (members.iter())
        .filter_map(|m| match &m.item.body {
            ItemBody::Subagent { description, .. } => Some(description.as_str()),
            _ => None,
        })
        .collect();
    // A Codex subagent, or one its call only launched, goes on past the
    // call that started it.
    let started = harness == chasm_model::Harness::Codex
        || members.iter().any(|m| m.item.subagent_launched());
    let calls = members.iter().filter_map(|m| {
        let ItemBody::ToolCall {
            tool,
            name,
            input,
            result,
            ..
        } = &m.item.body
        else {
            return None;
        };
        // An edit that failed or was cancelled changed nothing.
        let failed = m.item.status == ItemStatus::Interrupted
            || result
                .as_ref()
                .map_or(cut, |r| r.outcome != ToolOutcome::Success);
        Some((
            *tool,
            name.as_str(),
            input,
            call_summary(harness, *tool, result.as_ref(), failed),
        ))
    });
    work_sentence(calls, &agents, started)
}

/// Tool calls as one sentence ("Read 2 files and ran 3 commands"), each
/// call its tool, its name, its input and whether it failed.
pub fn calls_sentence<'a>(
    calls: impl IntoIterator<Item = (ToolKind, &'a str, &'a serde_json::Value, bool)>,
) -> String {
    work_sentence(
        calls.into_iter().map(|(tool, name, input, failed)| {
            (
                tool,
                name,
                input,
                if failed {
                    CallSummary::Failed
                } else {
                    CallSummary::Finished
                },
            )
        }),
        &[],
        false,
    )
}

/// [`calls_sentence`], then the subagents `agents` it ran, if any, or,
/// if they go on on their own, `started`.
fn work_sentence<'a>(
    calls: impl IntoIterator<Item = (ToolKind, &'a str, &'a serde_json::Value, CallSummary)>,
    agents: &[&str],
    started: bool,
) -> String {
    struct Group {
        verb: &'static str,
        noun: &'static str,
        calls: usize,
        args: Vec<String>,
    }
    let mut groups: Vec<Group> = Vec::new();
    for (tool, name, input, summary) in calls {
        if tool == ToolKind::Agents {
            // Counted by the subagents it is for.
            let verb = match name {
                "wait" => "waited for",
                "send" => "sent input to",
                "close" => "closed",
                "resume" => "resumed",
                "interrupt" => "interrupted",
                _ => "managed",
            };
            let names = agent_names(input);
            match groups.iter_mut().find(|g| g.verb == verb) {
                Some(g) => {
                    g.calls += 1;
                    for name in names {
                        if !g.args.contains(&name) {
                            g.args.push(name);
                        }
                    }
                }
                None => groups.push(Group {
                    verb,
                    noun: "subagent",
                    calls: 1,
                    args: names,
                }),
            }
            continue;
        }
        let (verb, noun) = match tool {
            ToolKind::Bash if summary == CallSummary::Denied => {
                ("permission denied for", "command")
            }
            _ if summary == CallSummary::Denied => ("permission denied for", "tool call"),
            ToolKind::Bash if summary == CallSummary::CommandFailed => ("ran", "failed command"),
            ToolKind::Agents => unreachable!("counted above"),
            ToolKind::Other if name == TOOL_SEARCH => ("looked up", "tool"),
            ToolKind::Read => ("read", "file"),
            ToolKind::Grep | ToolKind::Glob | ToolKind::WebSearch => ("searched", "time"),
            ToolKind::Edit | ToolKind::Write if summary == CallSummary::Failed => {
                ("tried to edit", "file")
            }
            ToolKind::Edit | ToolKind::Write => ("edited", "file"),
            ToolKind::Bash => ("ran", "command"),
            ToolKind::WebFetch => ("fetched", "page"),
            ToolKind::Skill => ("used", "skill"),
            ToolKind::Mcp => ("called", "MCP tool"),
            ToolKind::Other => ("performed", "other action"),
        };
        // A file read or edited in parts counts once, by its full path.
        let args = match tool {
            ToolKind::Read | ToolKind::Edit | ToolKind::Write => {
                if let Some(paths) = input["file_paths"].as_array() {
                    paths
                        .iter()
                        .filter_map(|path| path.as_str().map(str::to_owned))
                        .collect()
                } else {
                    vec![input["file_path"].as_str().unwrap_or_default().to_owned()]
                }
            }
            _ => vec![tool_arg(tool, input, &[])],
        };
        match groups.iter_mut().find(|g| g.verb == verb && g.noun == noun) {
            Some(g) => {
                g.calls += 1;
                for arg in args {
                    if !g.args.contains(&arg) {
                        g.args.push(arg);
                    }
                }
            }
            None => groups.push(Group {
                verb,
                noun,
                calls: 1,
                args,
            }),
        }
    }
    let agents_part = match (agents, started) {
        ([], _) => None,
        ([one], true) => Some(format!("started subagent {one}")),
        (many, true) => Some(format!("started {} subagents", many.len())),
        (many, false) => Some(format!(
            "ran {} agent{}",
            many.len(),
            if many.len() == 1 { "" } else { "s" }
        )),
    };
    // Subagents that go on on their own were started before the calls
    // managing them.
    let (first, last) = if started {
        (agents_part, None)
    } else {
        (None, agents_part)
    };
    let parts: Vec<String> = first
        .into_iter()
        .chain(groups.iter().map(|g| {
            let n = if matches!(g.noun, "file" | "subagent") {
                g.args.len()
            } else {
                g.calls
            };
            if let ("subagent", [one]) = (g.noun, g.args.as_slice()) {
                format!("{} {one}", g.verb)
            } else if g.verb == "searched" {
                match n {
                    1 => "searched once".to_owned(),
                    2 => "searched twice".to_owned(),
                    n => format!("searched {n} times"),
                }
            } else {
                format!("{} {n} {}{}", g.verb, g.noun, if n == 1 { "" } else { "s" })
            }
        }))
        .chain(last)
        .collect();
    let text = match parts.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    };
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => text,
    }
}
