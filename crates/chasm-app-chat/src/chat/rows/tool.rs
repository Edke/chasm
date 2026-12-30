use super::*;
use chasm_model::{TaskKind, TaskStatus};

pub(super) mod card;
pub(super) mod details;
pub(super) mod input;
pub(super) mod title;

/// Avoid flashing a well for output that arrives just before completion.
pub(in crate::chat::rows) const LIVE_TAIL_DELAY: Duration = Duration::from_millis(300);

impl ChatView {
    /// Time from the first printable output, even if the card is open or
    /// offscreen. Dropping a finished call's entry cancels its timer.
    pub(in crate::chat) fn sync_live_tails(&mut self, cx: &Context<Self>) {
        self.live_tails
            .retain(|id, _| self.model.streaming_calls.contains_key(id));
        for (id, scope) in &self.model.streaming_calls {
            if self.live_tails.contains_key(id) {
                continue;
            }
            let Some(row) = self.view(self.hub.read(cx), scope).and_then(|v| v.get(id)) else {
                continue;
            };
            if let ItemBody::ToolCall {
                live_tail: Some(tail),
                ..
            } = &row.item.body
                && !markup::terminal::plain_output(tail).trim().is_empty()
            {
                let wait = cx.background_executor().timer(LIVE_TAIL_DELAY);
                let call = id.clone();
                let task = cx.spawn(async move |this, cx| {
                    wait.await;
                    this.update(cx, |this, cx| this.reveal_live_tail(call, cx))
                        .ok();
                });
                self.live_tails.insert(id.clone(), Some(task));
            }
        }
    }

    pub(in crate::chat::rows) fn reveal_live_tail(
        &mut self,
        call: chasm_model::ItemId,
        cx: &mut Context<Self>,
    ) {
        let Some(timer) = self.live_tails.get_mut(&call) else {
            return;
        };
        *timer = None;
        // The item revision hasn't changed. Find the card anew: a live
        // row keeps its key as its first member changes.
        if let Some(ix) = self.rows.iter().position(|row| match &row.key {
            RowKey::Live(..) => row.members.first() == Some(&call),
            RowKey::Item(_, id) => *id == call,
            _ => false,
        }) {
            self.list.remeasure_items(ix..ix + 1);
            cx.notify();
        } else if self.agent_pane_remeasure(&call) {
            cx.notify();
        }
    }

    /// A tool call's card; open, its header's argument and its wells are
    /// paragraphs of row `ix`'s selection.
    pub(in crate::chat::rows) fn tool(
        &mut self,
        key: &RowKey,
        row: &TimelineRow,
        ix: usize,
        place: Place,
        inline_thumbs: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let under_run = place == Place::UnderRun;
        let item = &row.item;
        let ItemBody::ToolCall {
            tool,
            name,
            input,
            result,
            live_tail,
            ended_ms,
        } = &item.body
        else {
            return div().into_any_element();
        };
        if *tool == ToolKind::Agents {
            return self.agents_line(key, row, cx);
        }
        let state = self.call_state(item.status, result.as_ref());
        let patch = Patch::of(&item.body);
        // Its input still streams in, so it hasn't started running.
        let pending = state == ToolState::Running && item.status == ItemStatus::Streaming;
        let still = !opens(*tool, state, result.as_ref());
        let open = self.model.is_open(key) && !still;
        let edit = Edit {
            id: &item.id,
            rev: row.rev,
            cumulative: None,
            tool: *tool,
            input,
            result: result.as_ref(),
        };
        let shown = self.card_header(&edit, name, patch.as_ref(), state, under_run, open);
        let text = |text: String, color: Rgba| div().text_color(color).child(text);
        let diffed = match tool {
            ToolKind::Edit | ToolKind::Write => self.diffs.counts(&edit),
            _ => None,
        };
        // Status reads in gray; only the slot's icon is coloured.
        let took = |what: String| match ended_ms {
            Some(end) => format!("{what}{DOT}{}", whole_secs(*end - item.at_ms)),
            None => what,
        };
        let left_running = self.left_running_since(item, cx);
        let annotation = match state {
            // The call that started it is over, but the command isn't.
            ToolState::Done if let Some(since) = left_running => {
                running_for(format!("tool-time-{}", item.id), self.as_of, since)
            }
            ToolState::Running if pending => text("Preparing".to_owned(), style::faint()),
            ToolState::Running => {
                running_for(format!("tool-time-{}", item.id), self.as_of, item.at_ms)
            }
            ToolState::Interrupted => text(took("Interrupted".to_owned()), style::faint()),
            ToolState::Failed if permission_denied(self.harness(), result.as_ref()) => {
                text("Permission denied".to_owned(), style::faint())
            }
            ToolState::Failed => {
                let what = match result.as_ref().and_then(|r| r.exit_code) {
                    Some(code) if code != 0 => format!("Exit {code}"),
                    _ => "Failed".to_owned(),
                };
                text(took(what), style::faint())
            }
            // An edit shows what it changed: "+3 −1", or "+3".
            ToolState::Done if let Some((added, removed)) = diffed => div()
                .flex()
                .gap(style::space::S4)
                .child(text(format!("+{added}"), style::run()))
                .when(removed > 0, |d| {
                    d.child(text(format!("−{removed}"), style::fail()))
                }),
            ToolState::Done if patch.is_some() => div(),
            ToolState::Done if let Some(n) = shown_images(row) => text(
                format!("{n} image{}", if n == 1 { "" } else { "s" }),
                style::faint(),
            ),
            ToolState::Done if still => text(took("No output".to_owned()), style::faint()),
            // A tool search says what it found.
            ToolState::Done if name == TOOL_SEARCH => {
                let found = result.as_ref().map_or(0, |r| {
                    let none = r.preview.starts_with("No matching");
                    if none { 0 } else { printed(&r.preview).len() }
                });
                let what = match found {
                    0 => "No match".to_owned(),
                    1 => "1 tool".to_owned(),
                    n => format!("{n} tools"),
                };
                text(what, style::faint())
            }
            ToolState::Done => {
                let n = result.as_ref().map_or(0, |r| printed(&r.preview).len());
                let lines = format!("{n} line{}", if n == 1 { "" } else { "s" });
                // A command says how long it took.
                let lines = if *tool == ToolKind::Bash {
                    took(lines)
                } else {
                    lines
                };
                text(lines, style::faint())
            }
        };
        let slot = self.glyph_slot(&item.id, state == ToolState::Running, state.outcome(), cx);
        let head_group = group_name("tool-head", key);
        // A command copies as it was run, lines and all.
        let command = (*tool == ToolKind::Bash)
            .then(|| input.get("command").and_then(|c| c.as_str()))
            .flatten()
            .filter(|c| !c.is_empty())
            .map(|command| {
                let (id, command) = (item.id.clone(), command.to_owned());
                self.copy_button(
                    "copy-command",
                    &head_group,
                    CopyOf::Command(item.id.clone()),
                    move |this, cx| this.copied(CopyOf::Command(id.clone()), command.clone(), cx),
                    cx,
                )
            });
        let header = div()
            .id("tool")
            .debug_selector(|| "tool-head".to_owned())
            .group(head_group.clone())
            .child(Hover::probe(head_group.clone()))
            .flex()
            .items_center()
            .gap_2()
            .h(style::height::H28)
            .px(style::space::S10)
            .when(!still, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(style::panel()))
                    .on_click(cx.listener(toggle(key)))
            })
            .when(open, |d| d.bg(style::panel()))
            // A row that doesn't open keeps the chevron's width, so its
            // command lines up with the rows around it.
            .child(if still {
                div().flex_none().size(style::icon::I12).into_any_element()
            } else {
                ui::chevron(open, style::icon::I12).into_any_element()
            })
            .child(slot)
            // A card that doesn't open has nothing below its header to
            // open for, so its header is selectable as an open one's.
            .children(shown.title.map(|title| {
                if open || still {
                    selectable_name_of(title, self.select_at(ix, 0))
                } else {
                    name_of(title)
                }
            }))
            .child(match shown.arg {
                // The header already names the work, or its details are below.
                None => div().flex_1().into_any_element(),
                Some(arg) if open || still => {
                    selectable_summary_of(arg, self.select_at(ix, 1)).into_any_element()
                }
                Some(arg) => summary_of(arg).into_any_element(),
            })
            .children(command)
            .children(inline_thumbs)
            .child(
                annotation
                    .flex_none()
                    .when(left_running.is_some(), |d| {
                        d.debug_selector(|| "tool-left-running".to_owned())
                    })
                    .beside(style::ty::CAPTION, style::ty::LABEL),
            );
        let mut card = div()
            .flex()
            .flex_col()
            .border_1()
            .border_color(style::border())
            .rounded(style::radius::R8)
            .overflow_hidden()
            .child(header);
        // It never opens by itself: a call that shows because it is the
        // latest keeps the height it ran with.
        if (open || place != Place::Latest)
            && let Some(result) = self.device_result(item, cx)
        {
            card = card.child(result);
        }
        if open {
            let live = live_tail.as_deref().filter(|_| state == ToolState::Running);
            card = card.children(self.tool_details(
                key,
                name,
                &edit,
                patch.as_ref(),
                state,
                pending,
                live,
                ix,
                cx,
            ));
        } else if state == ToolState::Running
            && matches!(self.live_tails.get(&item.id), Some(None))
            && let Some(tail) = live_tail.as_deref().map(|t| last_printed(t, 2))
            && !tail.is_empty()
        {
            card = card.child(live_tail_well(tail));
        }
        card.into_any_element()
    }

    /// Since when the command that call `item` started has run, while it
    /// does: one in the background outlives its call.
    pub(in crate::chat) fn left_running_since(&self, item: &Item, cx: &App) -> Option<i64> {
        let tasks = &self.live_ref(cx)?.state.tasks;
        let task = tasks.iter().find(|t| {
            t.kind == TaskKind::Bash
                && t.status == TaskStatus::Running
                && t.item.as_ref() == Some(&item.id)
        })?;
        Some(task.started_ms.unwrap_or(item.at_ms))
    }

    /// A run's latest call while its turn runs, as its card, with the
    /// thought after it, if any, as a line below.
    pub(in crate::chat::rows) fn live(
        &mut self,
        scope: &ScopeId,
        call: &TimelineRow,
        thought: Option<&TimelineRow>,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // The card opens as the call does wherever else it shows.
        let key = RowKey::Item(scope.clone(), call.item.id.clone());
        let inline_thumbs = self.live_inline_images(scope, call, ix, cx);
        let card = self.tool(&key, call, ix, Place::Latest, inline_thumbs, cx);
        let Some(Item {
            id: thought_id,
            body: ItemBody::Reasoning { text },
            status,
            ..
        }) = thought.map(|t| &t.item)
        else {
            return card;
        };
        let words = thought_line(text);
        let brain = icon(Icon::Brain, style::icon::I12)
            .text_color(style::faint())
            .into_any_element();
        let streaming = *status == ItemStatus::Streaming;
        let glyph = self.glyph_slot(thought_id, streaming, Some(brain), cx);
        div()
            .flex()
            .flex_col()
            .child(card)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(style::height::H24)
                    .mt(style::space::S2)
                    .ml(style::r(7.))
                    .pl(style::r(14.))
                    .border_l_1()
                    .border_color(style::border())
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(glyph)
                    .child(ellipsis(words).italic()),
            )
            .into_any_element()
    }

    /// An item's status glyph in one fixed slot, so what follows stays put:
    /// a spinner while it runs, then `outcome`, if any. A spinner this view
    /// sees appear fades in, and one it sees end fades into `outcome`.
    pub(in crate::chat) fn glyph_slot(
        &mut self,
        id: &chasm_model::ItemId,
        running: bool,
        outcome: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let changed = match self.glyphs.get(id) {
            Some(&(was, at)) if was == running => Some(at),
            Some(_) => {
                let now = std::time::Instant::now();
                self.glyphs.insert(id.clone(), (running, now));
                Some(now)
            }
            None if running => {
                let now = std::time::Instant::now();
                self.glyphs.insert(id.clone(), (true, now));
                Some(now)
            }
            // It ended before this view drew it.
            None => None,
        };
        let changed =
            changed.filter(|at| !cx.reduce_motion() && at.elapsed() < style::motion::GLYPH);
        let slot = div().flex_none().relative().size(style::icon::I12);
        // Spinners are drawn by the view's spinner layer, so they fade
        // only through an ink frame, not a div's opacity.
        let layer = |glyph: AnyElement, opacity: f32| {
            div().absolute().inset_0().child(crate::icons::ink_frame(
                opacity,
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(glyph),
            ))
        };
        let as_of = self.as_of;
        let spinner = || ui::working(style::icon::I10, as_of);
        let Some(at) = changed else {
            let glyph = if running { Some(spinner()) } else { outcome };
            return slot
                .children(glyph.map(|g| layer(g, 1.)))
                .into_any_element();
        };
        let t = ui::ease_out(at.elapsed().as_secs_f32() / style::motion::GLYPH.as_secs_f32());
        let layers = if running {
            vec![layer(spinner(), t)]
        } else {
            let mut layers = vec![layer(spinner(), 1. - t)];
            layers.extend(outcome.map(|o| layer(o, t)));
            layers
        };
        // The animation only asks for frames: each draws the fade as far
        // along as the clock is.
        slot.children(layers)
            .with_animation(
                ElementId::Name(format!("glyph-{id}-{running}").into()),
                gpui::Animation::new(style::motion::GLYPH),
                |el, _| el,
            )
            .into_any_element()
    }
}

/// How many images a call showed the agent, if it showed nothing else.
fn shown_images(row: &TimelineRow) -> Option<usize> {
    let images = crate::chat::model::images(row);
    let ItemBody::ToolCall {
        tool,
        result: Some(result),
        ..
    } = &row.item.body
    else {
        return None;
    };
    let only = *tool == ToolKind::Read
        || printed(&result.preview)
            .iter()
            .all(|line| line == "[image]");
    (!images.is_empty() && only).then_some(images.len())
}

/// Where a tool call's card is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::chat::rows) enum Place {
    /// On a row of its own, in a group that the user opened.
    Row,
    /// Below the header of a run that it is the only call of.
    UnderRun,
    /// At the end of a running turn, as its latest call.
    Latest,
}

/// The lines of `output` that print something, as a terminal shows them:
/// each line as last drawn, without escape sequences, trimmed.
pub(in crate::chat::rows) fn printed(output: &str) -> Vec<String> {
    markup::terminal::plain_output(output)
        .lines()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

/// The last `n` lines `output` printed.
pub(in crate::chat::rows) fn last_printed(output: &str, n: usize) -> Vec<String> {
    let lines = printed(output);
    lines[lines.len().saturating_sub(n)..].to_vec()
}

/// A running call's last two lines (`.ttail`), in a well two lines high
/// however many it has, so it doesn't grow line by line.
pub(in crate::chat::rows) fn live_tail_well(lines: Vec<String>) -> Div {
    let line = style::ty::CAPTION.code().line;
    div()
        .debug_selector(|| "live-tail".to_owned())
        .flex()
        .flex_col()
        .h(gpui::Rems(line.0 * 2. + style::r(9.).0))
        .pt(style::space::S4)
        .px(style::space::S10)
        .border_t_1()
        .border_color(style::border())
        .bg(style::well())
        .ty(style::ty::CAPTION.code())
        .text_color(style::muted())
        .children(lines.into_iter().map(ellipsis))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::chat) enum ToolState {
    Running,
    Done,
    Failed,
    /// The run ended before a result arrived, or the user stopped it.
    Interrupted,
}

impl ToolState {
    /// The glyph of a call that didn't end well.
    pub(in crate::chat) fn outcome(self) -> Option<AnyElement> {
        let (glyph, size, tone) = match self {
            Self::Running | Self::Done => return None,
            Self::Failed => (Icon::X, style::icon::I11, style::fail()),
            Self::Interrupted => (Icon::Square, style::icon::I12, style::wait()),
        };
        Some(icon(glyph, size).text_color(tone).into_any_element())
    }
}

pub(in crate::chat) fn tool_state(status: ItemStatus, result: Option<&ToolResult>) -> ToolState {
    match result.map(|r| r.outcome) {
        Some(ToolOutcome::Success) => ToolState::Done,
        Some(ToolOutcome::Error) => ToolState::Failed,
        Some(ToolOutcome::Interrupted) => ToolState::Interrupted,
        None if status == ItemStatus::Interrupted => ToolState::Interrupted,
        None => ToolState::Running,
    }
}

pub(in crate::chat::rows) fn permission_denied(
    harness: chasm_model::Harness,
    result: Option<&ToolResult>,
) -> bool {
    harness == chasm_model::Harness::OpenCode
        && result.is_some_and(chasm_opencode::permission_denied)
}

/// Whether a call's card opens: a finished command that printed nothing
/// has nothing to open.
pub(in crate::chat::rows) fn opens(
    tool: ToolKind,
    state: ToolState,
    result: Option<&ToolResult>,
) -> bool {
    let still = tool == ToolKind::Bash
        && state == ToolState::Done
        && result.is_some_and(|r| r.full.is_none() && r.preview.trim().is_empty());
    !still
}
