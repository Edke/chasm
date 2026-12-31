use super::*;
use crate::chat::agent_report::{self, AgentReport};
use crate::chat::sender;
use crate::chat::workers::Line;

impl ChatView {
    /// A prompt the user or Chasm sent.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::chat::rows) fn render_user_message(
        &mut self,
        key: &RowKey,
        item: &Item,
        action: Option<chasm_model::ActionId>,
        source: Option<&chasm_model::PromptSource>,
        text: &str,
        attachments: &[chasm_model::Attachment],
        open: bool,
        instructions: Option<&TimelineRow>,
        ix: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // A prompt Chasm sent to the main conversation can be rewound to.
        // Its actions show in the chat that takes input, beside the
        // bubble, so they take no room.
        let rewindable = action.is_some()
            && !self.is_side_chat()
            && item.status == ItemStatus::Complete
            && item.scope == (ScopeId::Main {});
        // The agent pane only reads.
        let actions = (self.mode == crate::chat::Mode::Active
            && !self.agent_pane_drawing()
            && !text.is_empty())
        .then(|| {
            let rewind = rewindable.then(|| item.id.clone());
            self.prompt_actions(item, rewind, text, &group_name("prompt", key), cx)
        });
        if let Some((session, request)) = agent_report::on_request(source) {
            let harness = self.harness();
            let line = self.workers.update(cx, |workers, cx| {
                let outcome = match workers.line(session, request, cx) {
                    Line::Missing => return None,
                    Line::Loading => None,
                    Line::Known(outcome) => Some(outcome),
                };
                Some(workers.report_line(session, action, outcome.as_deref(), harness, cx))
            });
            // One chasmd knows nothing of reads as the agent got it.
            if let Some(line) = line {
                return line.into_any_element();
            }
        }
        if let Some(report) = AgentReport::folding(text, source) {
            return self.report_card(key, item, &report, actions, open, ix, cx);
        }
        let sender = source.map(|source| Sender::of(source, action));
        self.user(
            key,
            text,
            attachments,
            sender,
            actions,
            open,
            instructions,
            ix,
            window,
            cx,
        )
    }

    /// A prompt; one another agent sent is outlined in the accent colour
    /// under a link to the sender, and one Chasm sent is labelled so.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::chat) fn user(
        &mut self,
        key: &RowKey,
        text: &str,
        attachments: &[chasm_model::Attachment],
        from: Option<Sender>,
        actions: Option<AnyElement>,
        open: bool,
        instructions: Option<&TimelineRow>,
        ix: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (thumbnails, pasted) = {
            for a in attachments {
                self.keep_file(a, cx);
            }
            let here: Vec<bool> = attachments.iter().map(|a| self.has_file(a, cx)).collect();
            let me = cx.entity().downgrade();
            let opened = |i: usize| self.pasted.contains_key(&(key.clone(), i));
            let toggled = key.clone();
            let agent = match key {
                RowKey::Item(chasm_model::ScopeId::Agent { task }, _) => Some(task.clone()),
                _ => None,
            };
            let (viewed, shown) = (me.clone(), attachments.to_vec());
            let (asked, sent) = (me.clone(), attachments.to_vec());
            let (opening, files) = (me.clone(), attachments.to_vec());
            let thumbs = crate::chat::attachments::thumbnails(
                attachments,
                &|i, a| (!here[i]).then(|| unavailable_attachment(a, ix, i)),
                &opened,
                move |i, cx| {
                    me.update(cx, |this, cx| {
                        if !this.dragged(cx) {
                            this.toggle_pasted(toggled.clone(), i, cx)
                        }
                    })
                    .ok();
                },
                move |i, window, cx| {
                    viewed
                        .update(cx, |this, cx| {
                            if !this.dragged(cx) {
                                this.open_image_in(agent.clone(), shown[i].clone(), window, cx)
                            }
                        })
                        .ok();
                },
                move |i, cx| {
                    opening
                        .update(cx, |this, cx| {
                            if !this.dragged(cx) {
                                this.open_file(&files[i], cx)
                            }
                        })
                        .ok();
                },
                move |i, at, cx| {
                    asked
                        .update(cx, |this, cx| this.ask_sent_menu(&sent[i], at, cx))
                        .ok();
                },
                window,
                cx,
            );
            let panels = self.pasted_panels(key, attachments, ix, cx);
            (thumbs, panels)
        };
        // A wake-up's prompt shows the agent's own words as the body,
        // between the line that says which wake it is and the one that says
        // how to end it.
        let reply = chasm_model::async_questions::display(text);
        let text = reply.as_deref().unwrap_or(text);
        // A browser note shows its comment. The layout sent with each crop
        // opens from a line under the bubble. One sent with the layout in
        // its text shows the same.
        let mut layouts: Vec<(usize, String)> = (attachments.iter().filter(|a| a.is_image()))
            .enumerate()
            .filter_map(|(i, a)| Some((i + 1, a.layout()?.to_owned())))
            .collect();
        // Each marked-up image's callouts likewise.
        let mut callouts: Vec<(usize, Vec<String>)> = (attachments.iter())
            .filter(|a| a.is_image())
            .enumerate()
            .filter(|(_, a)| !a.callouts().is_empty())
            .map(|(i, a)| (i + 1, a.callouts().to_vec()))
            .collect();
        let note = (layouts.is_empty() && callouts.is_empty())
            .then(|| chasm_model::browser_note::parse(text))
            .flatten();
        let text = match note {
            Some(note) => {
                layouts = (note.layouts.iter())
                    .map(|(image, layout)| (*image, (*layout).to_owned()))
                    .collect();
                callouts = note.callouts;
                note.comment
            }
            None => text,
        };
        let full = text;
        let (head, text, foot) = match &from {
            Some(Sender::Chasm(chasm_model::ChasmSource::Wakeup { .. }, _)) => {
                let (head, body, foot) = crate::chat::wakeups::wake_parts(text);
                (Some(head), body, foot)
            }
            Some(Sender::Chasm(chasm_model::ChasmSource::Automation { prompt, .. }, _)) => {
                (None, prompt.as_str(), None)
            }
            // The sender's label says who sent it, which the header the
            // agent got with it says again.
            Some(Sender::Agent(..)) => (None, chasm_model::without_agent_header(text), None),
            _ => (None, text, None),
        };
        let lines = text.lines().count();
        let folded = folded_prompt(text);
        let long = folded.is_some();
        let shown = match folded.filter(|_| !open) {
            Some(shown) => shown,
            None => text.to_owned(),
        };
        let body = (!full.is_empty()).then(|| {
            // Copying the whole prompt copies it as typed.
            let source = SharedString::from(shown.clone());
            (self.row_selection()).update(cx, |s, _| s.set_source(ix * 2, Some(source)));
            self.prompt_doc(ix, key, &shown, cx)
        });
        let kind = match &from {
            Some(Sender::Agent(..)) => Bubble::Agent,
            Some(Sender::Chasm(..)) => Bubble::Chasm,
            None => Bubble::User,
        };
        let aside = |text: &str, top: bool| {
            let line = div()
                .ty(style::ty::CAPTION)
                .text_color(style::faint())
                .child(SharedString::from(text.to_owned()));
            match top {
                true => line.mb(style::r(6.)),
                false => line.mt(style::r(6.)),
            }
        };
        let waiting = match key {
            RowKey::Item(ScopeId::Main {}, id) => self.waits_on(id, cx),
            _ => None,
        };
        let clock = |why: &'static str| {
            div()
                .id("steer-clock")
                .debug_selector(|| "steer-clock".to_owned())
                .absolute()
                .left(style::r(-23.))
                .bottom(style::r(11.))
                .size(style::icon::I14)
                .child(icon(Icon::Clock, style::icon::I14).text_color(style::muted()))
                .tooltip_beside(move |_, cx| crate::tooltip::text(why, cx))
        };
        let bubble = prompt_bubble(kind)
            .debug_selector(|| "prompt-bubble".to_owned())
            .relative()
            .children(waiting.map(clock))
            .children(head.map(|head| aside(head, true)))
            .children(body)
            .children(foot.map(|foot| aside(foot, false)))
            .children(long.then(|| {
                div()
                    .id("more")
                    .mt(style::r(3.))
                    .ty(style::ty::LABEL)
                    .text_color(style::accent())
                    .cursor_pointer()
                    .on_click(cx.listener(toggle(key)))
                    .child(if open {
                        "Show less".to_owned()
                    } else {
                        format!("Show more · {lines} lines")
                    })
            }))
            .children(self.earlier_runs(key, &from, cx));
        // The actions go in the room beside the bubble, by its last line.
        let bubble = (!full.is_empty()).then(|| {
            div()
                .flex()
                .w_full()
                .justify_end()
                .items_end()
                .gap(style::space::S4)
                .children(actions)
                .child(bubble)
        });
        let sender = from.map(|from| match from {
            Sender::Agent(session, prompt) => div()
                .id("from")
                .max_w_full()
                .truncate()
                .ty(style::ty::LABEL)
                .text_color(style::accent())
                .cursor_pointer()
                .tooltip(|_, cx| crate::tooltip::text("Go to where it was sent", cx))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    sender::show(session, prompt, cx);
                }))
                .child(format!("from {}", self.sender_name(session, cx))),
            Sender::Chasm(reason, prompt) => {
                let glyph = match &reason {
                    chasm_model::ChasmSource::RateLimit {} => Icon::Refresh,
                    chasm_model::ChasmSource::Wakeup { .. } => Icon::Clock,
                    chasm_model::ChasmSource::Ci {} | chasm_model::ChasmSource::Report { .. } => {
                        Icon::Agent
                    }
                    chasm_model::ChasmSource::Moved { .. } => Icon::Branch,
                    chasm_model::ChasmSource::Watch {} => Icon::Search,
                    chasm_model::ChasmSource::Automation { .. } => Icon::Automation,
                    chasm_model::ChasmSource::Device {} => Icon::Device,
                };
                let label = match &reason {
                    chasm_model::ChasmSource::Wakeup {
                        name: Some(name),
                        once,
                        run,
                        ..
                    } => div()
                        .id("reason")
                        .flex()
                        .items_center()
                        .gap(style::space::S4)
                        .child("Wake-up")
                        .child(
                            div()
                                .text_color(style::text2())
                                .child(SharedString::from(name.clone()))
                                .beside(style::ty::CAPTION.mono(), style::ty::LABEL),
                        )
                        .children((!once).then(|| format!("· run {run}"))),
                    reason => div()
                        .id("reason")
                        .min_w_0()
                        .truncate()
                        .when_some(reported(reason), |d, session| {
                            to_report(d, session, prompt, cx)
                        })
                        .child(sender::reason(reason, |id| self.sender_name(id, cx))),
                };
                div()
                    .id("from")
                    .max_w_full()
                    .flex()
                    .items_center()
                    .gap(style::space::S5)
                    .ty(style::ty::LABEL)
                    .text_color(style::muted())
                    .child(chasm_chip())
                    .child(icon(glyph, style::icon::I11).text_color(style::muted()))
                    .child(label)
            }
        });
        // A typed skill says it loaded under the prompt, with what the
        // agent received with it.
        let skill = self.typed_skill_line(key, full, attachments.len(), instructions, ix, cx);
        let mut paragraph = attachments.len() + LAYOUT_PARAGRAPH;
        // Numbered as the agent got them, where the prompt has more images
        // than the one crop.
        let numbered = attachments.iter().filter(|a| a.is_image()).count() > 1
            || (layouts.iter().map(|(image, _)| image))
                .chain(callouts.iter().map(|(image, _)| image))
                .any(|image| *image != 1);
        let mut layout: Vec<AnyElement> = (layouts.iter())
            .map(|(image, layout)| {
                let body = self.select_body(ix, 1);
                let select = Select {
                    state: body.state,
                    // Past the pasted texts', the skill line's and the
                    // layouts' before it paragraphs.
                    key: (body.body, paragraph),
                    color: body.color,
                    registry: None,
                };
                paragraph += crate::chat::browser_note::paragraphs(layout);
                self.layout_line(key, *image, numbered, layout, select, cx)
            })
            .collect();
        for (image, list) in &callouts {
            let body = self.select_body(ix, 1);
            let select = Select {
                state: body.state,
                key: (body.body, paragraph),
                color: body.color,
                registry: None,
            };
            paragraph += list.len();
            layout.push(self.callouts_line(key, *image, numbered, list, select, cx));
        }
        let prompt_group = group_name("prompt", key);
        let landing = match key {
            RowKey::Item(_, id) => self.landing_progress(id, cx),
            _ => None,
        };
        if landing.is_some() {
            window.request_animation_frame();
        }
        div()
            .group(prompt_group.clone())
            .when_some(landing, |d, t| {
                // Offset, not margin: the row's height never animates.
                d.relative()
                    .top(px(style::motion::LAND_RISE * (1. - t)))
                    .opacity(t)
            })
            .child(Hover::probe(prompt_group))
            .flex()
            .flex_col()
            .items_end()
            .gap(style::space::S6)
            .children(sender)
            .children(thumbnails.map(|chips| {
                if let Some(why) = waiting.filter(|_| full.is_empty()) {
                    div()
                        .relative()
                        .child(chips)
                        .child(clock(why))
                        .into_any_element()
                } else {
                    chips
                }
            }))
            .children(pasted)
            .children(bubble)
            .children(skill)
            .children(layout)
            .into_any_element()
    }

    /// The line in the first prompt of an automation's run, `from` it, that
    /// opens to the earlier results the agent was told with it.
    fn earlier_runs(
        &self,
        key: &RowKey,
        from: &Option<Sender>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Some(Sender::Chasm(chasm_model::ChasmSource::Automation { earlier, .. }, _)) = from
        else {
            return None;
        };
        if earlier.is_empty() {
            return None;
        }
        let open = (self.disclosed).contains(&(key.clone(), super::Disclosure::Earlier));
        let toggled = key.clone();
        let now = crate::times::now_ms();
        let list = open.then(|| {
            div()
                .debug_selector(|| "earlier-runs-list".to_owned())
                .flex()
                .flex_col()
                .gap(style::space::S4)
                .children(sender::earlier(earlier, now).into_iter().map(|(at, what)| {
                    div()
                        .flex()
                        .gap(style::space::S8)
                        .children(at.map(|at| {
                            div()
                                .flex_none()
                                .text_color(style::faint())
                                .child(SharedString::from(at))
                        }))
                        .child(div().min_w_0().child(SharedString::from(what)))
                }))
        });
        let line = div()
            .id("earlier-runs")
            .debug_selector(|| "earlier-runs".to_owned())
            .relative()
            .children(crate::control::maybe_target(|| "earlier-runs"))
            .flex()
            .items_center()
            .gap(style::space::S4)
            .cursor_pointer()
            .hover(|s| s.text_color(style::text()))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if !this.dragged(cx) {
                    this.toggle_disclosure(toggled.clone(), super::Disclosure::Earlier, cx)
                }
            }))
            .child(ui::chevron(open, style::icon::I12))
            .child("Also told how earlier runs ended");
        Some(
            div()
                .mt(style::space::S8)
                .pt(style::space::S6)
                .border_t_1()
                .border_dashed()
                .border_color(style::border())
                .flex()
                .flex_col()
                .gap(style::space::S6)
                .ty(style::ty::CAPTION)
                .text_color(style::muted())
                .child(line)
                .children(list)
                .into_any_element(),
        )
    }

    /// The card of report `report` chasm sent on another agent, on row
    /// `key` as row `ix`: a header that says who and what happened, then
    /// the gist of what it says, or with `open`, all of it, selectable as
    /// the prompt's text is, and a link that folds and unfolds it.
    #[allow(clippy::too_many_arguments)]
    fn report_card(
        &mut self,
        key: &RowKey,
        item: &Item,
        report: &AgentReport,
        actions: Option<AnyElement>,
        open: bool,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use agent_report::What;
        let id = &item.id;
        let on = match &item.body {
            ItemBody::UserMessage {
                source: Some(chasm_model::PromptSource::Chasm { reason }),
                action,
                ..
            } => reported(reason).map(|session| (session, *action)),
            _ => None,
        };
        let (glyph, tone) = match report.what {
            What::Finished => (Icon::ReportBack, style::run()),
            What::Merged => (Icon::Branch, style::run()),
            What::Failed => (Icon::StatusFailed, style::fail()),
            What::Waiting => (Icon::StatusAsk, style::ask()),
        };
        let failed = report.what == What::Failed;
        let head = div()
            .flex()
            .items_center()
            .gap(style::space::S8)
            .h(style::height::H32)
            .px(style::space::S10)
            .whitespace_nowrap()
            .bg(match failed {
                true => style::mix(style::fail(), 0.05, style::panel()),
                false => style::panel(),
            })
            .ty(style::ty::LABEL)
            .child(icon(glyph, style::icon::I13).text_color(tone))
            .child(
                div().flex_1().min_w_0().flex().child(
                    ellipsis(report.head.clone())
                        .id("report-on")
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(style::strong())
                        .when_some(on, |d, (session, prompt)| to_report(d, session, prompt, cx)),
                ),
            )
            .child(chasm_chip());
        let body = if open {
            // Copying the whole report copies it as sent.
            let source = SharedString::from(report.body.to_owned());
            (self.row_selection()).update(cx, |s, _| s.set_source(ix * 2, Some(source)));
            self.prompt_doc(ix, key, report.body, cx)
        } else {
            crate::chat::subagent_cards::paragraph(report.gist.clone()).into_any_element()
        };
        let read = crate::chat::subagent_cards::link(
            format!("agent-report-read-{id}"),
            if open {
                "Hide report"
            } else {
                "Read the report"
            },
            false,
        )
        .debug_selector(|| "agent-report-read".to_owned())
        .when_some(
            crate::control::maybe_target(|| format!("agent-report-read-{ix}")),
            |d, t| d.child(t),
        )
        .on_click(cx.listener(toggle(key)));
        let card = div()
            .debug_selector(|| "agent-report".to_owned())
            .w(relative(0.8))
            .flex()
            .flex_col()
            .border_1()
            .border_color(match failed {
                true => style::mix(style::fail(), 0.35, style::border()),
                false => style::border(),
            })
            .rounded(style::radius::R8)
            .overflow_hidden()
            .child(head)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(style::space::S9)
                    .px(style::space::S12)
                    .pt(style::space::S9)
                    .pb(style::space::S10)
                    .border_t_1()
                    .border_color(style::border())
                    .text_color(style::text2())
                    .child(body)
                    .child(div().flex().justify_end().child(read)),
            );
        let group = group_name("prompt", key);
        div()
            .group(group.clone())
            .child(Hover::probe(group))
            .flex()
            .w_full()
            .justify_end()
            .items_end()
            .gap(style::space::S4)
            .children(actions)
            .child(card)
            .into_any_element()
    }

    /// `text` as a prompt's markup, in row `ix`, which is `key`'s.
    pub(in crate::chat) fn prompt_doc(
        &mut self,
        ix: usize,
        key: &RowKey,
        text: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let doc = self.prompt_docs.get(text);
        let decorations = self.prompt_decorations(&doc, cx);
        chasm_markup_view::render_decorated(
            &doc,
            &self.markup_prompt,
            body_id("prompt", key, 0),
            Some(self.select_body(ix, 0)),
            &|text: &str| decorations.get(&text.as_ptr()).cloned(),
        )
    }

    /// How far into landing prompt `id` is, from 0 to 1 eased out, while
    /// it still moves: only a prompt this view saw go out, and not with
    /// reduced motion.
    pub(in crate::chat) fn landing_progress(
        &self,
        id: &chasm_model::ItemId,
        cx: &App,
    ) -> Option<f32> {
        let at = self.landing.get(id)?;
        if cx.reduce_motion() || at.elapsed() >= style::motion::LAND {
            return None;
        }
        Some(ui::ease_out(
            at.elapsed().as_secs_f32() / style::motion::LAND.as_secs_f32(),
        ))
    }

    /// The skill line under prompt `text` on row `key`, if it starts a
    /// skill: its text is paragraphs of the row's second body, after the
    /// prompt's `pasted` texts.
    pub(in crate::chat::rows) fn typed_skill_line(
        &mut self,
        key: &RowKey,
        text: &str,
        pasted: usize,
        instructions: Option<&TimelineRow>,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let RowKey::Item(scope, id) = key else {
            return None;
        };
        // A prompt on its way hasn't started anything yet.
        if self
            .sent
            .iter()
            .any(|p| chasm_model::ItemId::for_action(p.id) == *id)
        {
            return None;
        }
        let typed = self.model.typed_skill(text)?;
        let skill = crate::chat::skill::Skill {
            // Past the `/` or `$` it is typed with.
            name: &typed[1..],
            args: None,
            state: crate::chat::skill::State::Typed,
            instructions,
        };
        let body = self.select_body(ix, 1);
        let select = Select {
            state: body.state,
            key: (body.body, pasted),
            color: body.color,
            registry: None,
        };
        let open = RowKey::Skill(scope.clone(), id.clone());
        Some(self.skill_line(&skill, &open, key, select, cx))
    }

    /// Copies the whole of pasted text `blob`, saying on its button that it
    /// couldn't when its file can't be read.
    pub(in crate::chat) fn copy_pasted(
        &mut self,
        blob: &chasm_model::BlobId,
        cx: &mut Context<Self>,
    ) {
        let of = CopyOf::Pasted(blob.clone());
        match crate::chat::attachments::pasted_text(blob, cx) {
            Some(text) => self.copied(of, text, cx),
            None => self.copy_failed(of, cx),
        }
    }

    /// The contents of the prompt's pasted texts that are open, each under
    /// the chips, its text paragraph of body 1 of row `ix`.
    pub(in crate::chat::rows) fn pasted_panels(
        &mut self,
        key: &RowKey,
        attachments: &[chasm_model::Attachment],
        ix: usize,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut out = Vec::new();
        for (i, a) in attachments.iter().enumerate() {
            let (Some(slot), Some(blob)) = (self.pasted.get_mut(&(key.clone(), i)), a.blob())
            else {
                continue;
            };
            let shown = crate::chat::attachments::TextPreview::for_chip(slot, blob, cx);
            let body = self.select_body(ix, 1);
            let select = Select {
                state: body.state,
                key: (body.body, i),
                color: body.color,
                registry: None,
            };
            let text = crate::chat::attachments::pasted_body(&shown, Some(select));
            let text = self.capped(key, Well::Pasted(i), text, false, cx);
            let of = CopyOf::Pasted(blob.clone());
            let copy = self.copy_control(
                "pasted-copy",
                "Copy",
                of.clone(),
                {
                    let blob = blob.clone();
                    move |this, cx| this.copy_pasted(&blob, cx)
                },
                cx,
            );
            out.push(
                crate::chat::attachments::pasted_panel(a, copy, &shown, text).into_any_element(),
            );
        }
        out
    }

    /// What can be done with prompt `item`, shown while the pointer is on
    /// its row's `group` or while its Copy says it copied: copy its `text`,
    /// rewind to before it if `rewind`, which sends it back to the
    /// composer; then when it was sent. chasmd rewinds only between turns,
    /// so while one runs or waits on the user, Edit from here is dimmed and
    /// says so.
    pub(in crate::chat::rows) fn prompt_actions(
        &self,
        item: &Item,
        rewind: Option<chasm_model::ItemId>,
        text: &str,
        group: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let of = CopyOf::Prompt(item.id.clone());
        let (copied, since) = self.copy_glyph(&of);
        let attachments = match &item.body {
            ItemBody::UserMessage { attachments, .. } => attachments.as_slice(),
            _ => &[],
        };
        let source = chasm_model::async_questions::display(text)
            .unwrap_or_else(|| chasm_model::browser_note::shown_with(text, attachments).to_owned());
        let copy = copy_action_button("copy-prompt", copied, since)
            .tooltip_beside(move |_, cx| {
                crate::tooltip::text(if copied { "Copied" } else { "Copy prompt" }, cx)
            })
            .on_click(
                cx.listener(move |this, _, _, cx| this.copied(of.clone(), source.clone(), cx)),
            );
        let busy = matches!(
            self.status,
            Some(crate::chat::model::Status::Working { .. } | crate::chat::model::Status::Waiting)
        );
        let edit = rewind.map(|to| {
            let tip = if busy {
                "Edit from here: available when the agent is idle"
            } else {
                "Edit from here: go back to before this prompt and edit it"
            };
            action_button("rewind", Icon::Pencil, false)
                .tooltip_beside(move |_, cx| crate::tooltip::text(tip, cx))
                .when(busy, |d| d.opacity(0.45).cursor_default())
                .when(!busy, |d| {
                    d.on_click(cx.listener(move |this, _, window, cx| {
                        this.open_rewind(Some(to.clone()), window, cx)
                    }))
                })
        });
        // With an ID, it keeps its hover state and is drawn again as
        // the pointer comes and goes.
        div()
            .id("prompt-actions")
            .flex()
            .flex_none()
            .items_center()
            .gap(style::r(2.))
            .mb(style::r(2.))
            .when(!copied, |d| Hover::revealed(d, group))
            .child(copy)
            .children(edit)
            // The clock occupies the timestamp's space without moving the actions.
            .child(
                action_time(item.at_ms)
                    .when(self.waits_on(&item.id, cx).is_some(), |d| d.invisible()),
            )
            .into_any_element()
    }

    /// What prompt `id`, sent into the running turn, waits for before the
    /// agent takes it up, if it does.
    fn waits_on(&self, id: &chasm_model::ItemId, cx: &App) -> Option<&'static str> {
        if self.steer_clocks.get(id).is_some_and(Option::is_none) {
            return Some("Waiting for Codex");
        }
        let sent =
            |p: &crate::actions::prompts::Pending| chasm_model::ItemId::for_action(p.id) == *id;
        (self.asking(cx) && self.sent.iter().any(sent)).then_some("Waiting for your answer")
    }

    /// Whether the rewind `notice` shows can be undone: nothing was sent
    /// since and no later rewind followed it.
    pub(in crate::chat::rows) fn undoable(&self, notice: &chasm_model::ItemId, cx: &App) -> bool {
        let hub = self.hub.read(cx);
        let Some(view) = self.view(hub, &ScopeId::Main {}) else {
            return false;
        };
        let mut seen = false;
        for r in view.rows.values() {
            match &r.item.body {
                _ if r.item.id == *notice => seen = true,
                ItemBody::UserMessage { .. }
                | ItemBody::Notice {
                    notice: Notice::Rewound { .. },
                } if seen => return false,
                _ => {}
            }
        }
        seen
    }

    /// How the runs of plain text in prompt `doc` that mention files,
    /// sessions or commands show, by the address of their text in `doc`, which tells
    /// apart runs that read the same.
    pub(in crate::chat) fn prompt_decorations(
        &self,
        doc: &markup::Document,
        cx: &mut Context<Self>,
    ) -> HashMap<*const u8, Vec<Segment>> {
        let mut runs = Vec::new();
        crate::chat::markdown::plain_runs(&doc.blocks, &mut runs);
        // A command is only one at the start of the prompt.
        let first = match doc.blocks.first() {
            Some(markup::Block::Paragraph(spans)) => spans.first().map(|s| s.text.as_ptr()),
            _ => None,
        };
        let mut out = HashMap::new();
        for run in runs {
            let command = first == Some(run.as_ptr());
            if !crate::chat::mentions::tokens(run).is_empty() {
                out.insert(run.as_ptr(), self.prompt_segments(run, command, cx));
            }
        }
        out
    }

    /// A sent prompt's text: a mention of a file, a folder or a session
    /// as a chip naming it, which opens it, and a command the agent has in
    /// its color.
    /// Without `command`, the text isn't the prompt's start, where a
    /// command would be.
    pub(in crate::chat::rows) fn prompt_segments(
        &self,
        text: &str,
        command: bool,
        cx: &mut Context<Self>,
    ) -> Vec<Segment> {
        use crate::chat::mentions::{self, Token};
        let mut found = mentions::tokens(text);
        found.retain(|t| command || !matches!(t.kind, Token::Command(_)));
        if found.is_empty() {
            return vec![Segment {
                text: SharedString::from(text.to_owned()),
                ..Segment::default()
            }];
        }
        let harness = self.harness();
        let commands: Vec<_> = self.prompt_commands(cx).cloned().collect();
        let commands = &commands[..];
        let plain = |s: &str| Segment {
            text: SharedString::from(s.to_owned()),
            ..Segment::default()
        };
        let mut out = Vec::new();
        let mut at = 0;
        for token in found {
            let segment = match &token.kind {
                Token::Command(typed)
                    if let Some(command) = mentions::command(commands, typed, harness) =>
                {
                    vec![command_chip(
                        &text[token.range.clone()],
                        command.kind == chasm_model::CommandKind::Skill,
                        self.zoom,
                    )]
                }
                Token::Path(path) => {
                    let Some(segments) = self.mention_segments(path, cx) else {
                        continue;
                    };
                    segments
                }
                Token::Worktree(w) => crate::chat::worktree_mention::segments(w, self.zoom),
                Token::Git(r) => crate::chat::git_mention::segments(r, self.zoom),
                Token::Github(m) => crate::chat::github_mention::segments(m, self.zoom),
                Token::Session(id) => crate::chat::session_mention::segments(*id, self.zoom, cx),
                _ => continue,
            };
            out.push(plain(&text[at..token.range.start]));
            out.extend(segment);
            at = token.range.end;
        }
        out.push(plain(&text[at..]));
        out.retain(|s| !s.text.is_empty());
        out
    }

    /// Mention `path`'s chip in a sent prompt, which opens as a link to
    /// the file or folder does, and has its menu.
    pub(in crate::chat::rows) fn mention_segments(
        &self,
        path: &str,
        cx: &mut Context<Self>,
    ) -> Option<Vec<Segment>> {
        use crate::chat::file_mention;
        let facts = self.facts.as_ref()?;
        let home = self.home(cx);
        let m = file_mention::resolve(path, std::path::Path::new(&facts.cwd), home.as_deref())?;
        // What a server has there isn't asked.
        let (kind, (open, menu)) = match self.is_remote(cx) {
            true => (
                None,
                crate::chat::file_links::server_mention_actions(m.path.clone(), cx.weak_entity()),
            ),
            false => (
                file_mention::kind(&m.path, cx),
                crate::chat::file_links::mention_actions(m.path.clone(), cx.weak_entity()),
            ),
        };
        let look = m.look(kind).editable();
        Some(file_mention::segments(&look, self.zoom, open, Some(menu)))
    }

    pub(in crate::chat::rows) fn sender_name(
        &self,
        session: chasm_model::SessionId,
        cx: &App,
    ) -> String {
        let rows = match self.hub.read(cx).view(&self.index.lease) {
            Some((crate::chat::View::Index(rows), _)) => Some(rows),
            _ => None,
        };
        sender::name(rows, session)
    }
}

/// The text of a prompt from `source` its bubble draws: a wake-up's and
/// an automation's own words, an agent's without the header that names it, as the
/// bubble's label does, and a folding report's without the header its
/// card's says again.
pub(in crate::chat) fn bubble_text<'a>(
    text: &'a str,
    source: Option<&'a chasm_model::PromptSource>,
) -> &'a str {
    if let Some(report) = AgentReport::folding(text, source) {
        return report.body;
    }
    match source {
        Some(chasm_model::PromptSource::Chasm {
            reason: chasm_model::ChasmSource::Wakeup { .. },
        }) => crate::chat::wakeups::wake_parts(text).1,
        Some(chasm_model::PromptSource::Chasm {
            reason: chasm_model::ChasmSource::Automation { prompt, .. },
        }) => prompt,
        Some(chasm_model::PromptSource::Agent { .. }) => chasm_model::without_agent_header(text),
        _ => text,
    }
}

/// The label that says chasm sent a prompt, not a person.
fn chasm_chip() -> Div {
    div()
        .flex_none()
        .px(style::space::S5)
        .rounded(style::radius::R4)
        .border_1()
        .border_color(style::border())
        .bg(style::panel2())
        .ty(style::ty::CAPTION)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(style::text2())
        .child("Chasm")
}

/// Who sent a prompt the user didn't.
#[derive(Clone)]
pub(in crate::chat) enum Sender {
    /// The agent of this Chasm session, with the action that sent it.
    Agent(chasm_model::SessionId, Option<chasm_model::ActionId>),
    /// Chasm itself, for this reason, with the action that sent it.
    Chasm(chasm_model::ChasmSource, Option<chasm_model::ActionId>),
}

impl Sender {
    pub(in crate::chat::rows) fn of(
        source: &chasm_model::PromptSource,
        prompt: Option<chasm_model::ActionId>,
    ) -> Self {
        match source {
            chasm_model::PromptSource::Agent { session, .. } => Self::Agent(*session, prompt),
            chasm_model::PromptSource::Chasm { reason } => Self::Chasm(reason.clone(), prompt),
        }
    }
}

/// The session a prompt chasm sent for `reason` reports on.
fn reported(reason: &chasm_model::ChasmSource) -> Option<chasm_model::SessionId> {
    match reason {
        chasm_model::ChasmSource::Report { session, .. } => Some(*session),
        _ => None,
    }
}

/// `label`, of report `prompt` on `session`, as a link to the turn it is on.
fn to_report(
    label: gpui::Stateful<gpui::Div>,
    session: chasm_model::SessionId,
    prompt: Option<chasm_model::ActionId>,
    cx: &mut Context<ChatView>,
) -> gpui::Stateful<gpui::Div> {
    label
        .cursor_pointer()
        .hover(|s| s.underline())
        .tooltip(|_, cx| crate::tooltip::text("Go to the turn it reports on", cx))
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            sender::show(session, prompt, cx);
        }))
}

/// How a prompt's bubble stands out from the user's own.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Bubble {
    /// The user's: filled.
    User,
    /// Another agent's: outlined in the accent colour.
    Agent,
    /// chasm's: unfilled and dashed, never a person's words.
    Chasm,
}

/// The most of the column's width a prompt's bubble takes.
const BUBBLE_SHARE: f32 = 0.8;
/// The space on each side of a bubble's text, before `style::r`.
const BUBBLE_PAD: f32 = 13.;

/// The widest the text of a prompt's bubble gets in a column `column`
/// wide.
pub(in crate::chat) fn bubble_room(column: gpui::Pixels, rem: gpui::Pixels) -> gpui::Pixels {
    let borders = px(2.);
    let frame = style::r(BUBBLE_PAD).to_pixels(rem) * 2. + borders;
    (column * BUBBLE_SHARE - frame).max(px(0.))
}

/// The bubble a prompt's text sits in.
pub fn prompt_bubble(kind: Bubble) -> Div {
    let bubble = div()
        .max_w(relative(BUBBLE_SHARE))
        .px(style::r(BUBBLE_PAD))
        .py(style::r(8.))
        .border_1()
        .border_color(match kind {
            Bubble::Agent => style::accent(),
            Bubble::User => style::border(),
            Bubble::Chasm => style::edge(),
        });
    let bubble = match kind {
        Bubble::Chasm => bubble.border_dashed().text_color(style::text2()),
        _ => bubble.bg(style::panel2()),
    };
    bubble
        .rounded_tl(px(12.))
        .rounded_tr(px(12.))
        .rounded_bl(px(12.))
        .rounded_br(px(4.))
        .ty(style::ty::BODY)
}

/// What a prompt too long to show whole shows while folded.
/// It is the start of the text, so offsets in it are the text's. A code block
/// of which it would show no line that says something isn't in it.
pub fn folded_prompt(text: &str) -> Option<String> {
    fold_after(text, USER_LINES)
}

/// The first `lines` lines of `text`, if it has more.
pub(crate) fn fold_after(text: &str, lines: usize) -> Option<String> {
    if text.lines().count() <= lines {
        return None;
    }
    let end = (text.match_indices('\n').nth(lines - 1)).map_or(text.len(), |(i, _)| i);
    let end = match empty_block(&text[..end]) {
        Some(at) if !text[..at].trim().is_empty() => text[..at].trim_end().len(),
        _ => end,
    };
    Some(text[..end].trim_end_matches('\r').to_owned())
}

/// Where a code block starts that `text` ends in, if it has only blank lines
/// there. A diff's have a sign, and a quoted block's a `>`.
fn empty_block(text: &str) -> Option<usize> {
    let mut open: Option<(usize, usize, char, bool)> = None;
    // The open one is in a quote.
    let mut in_quote = false;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let quoted = line.trim_start().starts_with('>');
        if in_quote && !quoted {
            open = None;
        }
        if open.is_none() {
            in_quote = quoted;
        }
        let said = match in_quote {
            true => line.trim_start_matches(['>', ' ']).trim(),
            false => line.trim(),
        };
        let mark = said.chars().next().filter(|c| matches!(c, '`' | '~'));
        let run = mark.map_or(0, |mark| said.chars().take_while(|c| *c == mark).count());
        match &mut open {
            // Backticks after them make it code within a line.
            None if run >= 3 && (mark == Some('~') || !said[run..].contains('`')) => {
                open = mark.map(|mark| (at, run, mark, true));
            }
            None => {}
            Some((_, fence, of, _)) if run >= *fence && mark == Some(*of) && said.len() == run => {
                open = None;
            }
            Some((.., empty)) => *empty &= matches!(said, "" | "+" | "-"),
        }
        at += line.len();
    }
    open.filter(|(.., empty)| *empty).map(|(at, ..)| at)
}

/// A mention of `path` in a sent prompt (`.umen`): its icon, and the path
/// in a chip, at text zoom `zoom`.
/// A sent prompt's command (`.uchip`), as typed: a chip in the ask
/// colour, with a book if it starts a skill.
pub(in crate::chat::rows) fn command_chip(typed: &str, skill: bool, zoom: f32) -> Segment {
    Segment {
        text: SharedString::from(typed.to_owned()),
        family: Some(style::mono()),
        features: Some(chasm_ui::tokens::font::code()),
        scale: Some(style::ty::CODE.size.0 / style::ty::BODY.size.0),
        color: Some(style::accent().into()),
        chip: Some(
            chasm_ui::inline_text::Chip {
                background: style::mix(style::accent(), 0.13, style::panel2()).into(),
                border: Some(style::mix(style::accent(), 0.28, style::border()).into()),
                radius: style::radius::R5,
                pad_x: px(5.5),
                pad_top: px(1.),
                pad_bottom: px(1.),
                icon: skill.then(|| chasm_ui::inline_text::Icon {
                    path: Icon::Book.path().into(),
                    size: px(11.),
                    gap: px(4.),
                    color: Some(style::accent().into()),
                }),
                joins_next: false,
            }
            .zoomed(zoom),
        ),
        ..Segment::default()
    }
}

/// Human-readable label for a remote attachment whose file isn't on this
/// machine. Returns `(label, copyable_remote_path)`.
pub(crate) fn remote_attachment_summary(
    attachment: &chasm_model::Attachment,
) -> (String, Option<String>) {
    match attachment {
        chasm_model::Attachment::Image {
            name,
            width,
            height,
            ..
        } => {
            let label = match name.as_deref() {
                Some(n) if !n.is_empty() => format!("Image unavailable ({n}, {width}×{height})"),
                _ => format!("Image unavailable ({width}×{height})"),
            };
            (label, None)
        }
        chasm_model::Attachment::Text { lines, bytes, .. } => (
            format!(
                "Large paste unavailable ({lines} lines, {})",
                crate::fmt::bytes(*bytes)
            ),
            None,
        ),
        chasm_model::Attachment::Video { path, bytes, .. }
        | chasm_model::Attachment::File { path, bytes, .. } => {
            let kind = match attachment {
                chasm_model::Attachment::Video { .. } => "Video",
                _ => "File",
            };
            let base = path
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(path);
            (
                format!("{kind} unavailable ({base}, {})", crate::fmt::bytes(*bytes)),
                Some(path.clone()),
            )
        }
    }
}

/// What stands for `attachment` `i` of the prompt on row `ix` when its file
/// isn't on this machine.
fn unavailable_attachment(attachment: &chasm_model::Attachment, ix: usize, i: usize) -> AnyElement {
    let (label, remote_path) = remote_attachment_summary(attachment);
    let glyph = match attachment {
        chasm_model::Attachment::Image { .. } => Icon::Image,
        chasm_model::Attachment::Text { .. }
        | chasm_model::Attachment::Video { .. }
        | chasm_model::Attachment::File { .. } => Icon::File,
    };
    div()
        .flex()
        .items_center()
        .gap(style::space::S6)
        .px(style::space::S8)
        .py(style::space::S4)
        .rounded(style::radius::R6)
        .border_1()
        .border_color(style::border())
        .bg(style::well())
        .ty(style::ty::CAPTION)
        .text_color(style::muted())
        .child(icon(glyph, style::icon::I12).text_color(style::muted()))
        .child(SharedString::from(label))
        .children(remote_path.map(|path| {
            div()
                .id(SharedString::from(format!(
                    "copy-remote-attachment-path-{ix}-{i}"
                )))
                .cursor_pointer()
                .ty(style::ty::CAPTION)
                .text_color(style::accent())
                .on_click(move |_, _, cx| {
                    cx.write_clipboard(
                        gpui::ClipboardKind::Standard,
                        gpui::ClipboardItem::new_string(path.clone()),
                    );
                })
                .child("Copy remote path")
        }))
        .into_any_element()
}
