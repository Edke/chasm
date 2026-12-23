//! Run-scoped MCP controls beside the composer.
use super::{ChatView, Mode, heartbeats::button, ui::spinner};
use crate::icons::{Icon, icon};
use crate::style::{self, Typed as _};
use chasm_model::{Harness, RunSeq, RunState};
use chasm_protocol::{BrowserAuth, FetchBody, FetchId, FetchReq, McpKey, McpServer, McpStatus};
use chasm_ui::menu::anchored_menu;
use chasm_ui::tip::Beside as _;
use gpui::{AnyElement, Context, SharedString, Task, Window, div, prelude::*};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Panel {
    run: Option<RunSeq>,
    open: bool,
    hovered: bool,
    pending: Option<FetchId>,
    signing_in: bool,
    /// The user asked for the refresh in flight, so the popover shows it;
    /// the polls behind an open popover stay quiet.
    refreshing: bool,
    waiting: Option<(McpKey, Instant)>,
    callback_expected: bool,
    error: Option<&'static str>,
    poll: Option<Task<()>>,
    attempts: usize,
}

impl ChatView {
    pub(super) fn sync_mcp(&mut self, cx: &mut Context<Self>) {
        self.sync_interactions(cx);
        let run = self
            .live_ref(cx)
            .and_then(|l| {
                let RunState::Running { run } = l.state.run else {
                    return None;
                };
                match self.facts.as_ref()?.harness {
                    Harness::Claude => Some(run),
                    Harness::Codex if l.state.ready_session(run).is_some() => Some(run),
                    Harness::Pi
                        if l.state.ready_session(run).is_some()
                            && l.state.commands.iter().any(|c| c.name == "mcp") =>
                    {
                        Some(run)
                    }
                    _ => None,
                }
            })
            .filter(|_| self.mode == Mode::Active);
        if run != self.mcp.run {
            self.mcp = Panel {
                run,
                ..Default::default()
            };
            if run.is_some() {
                self.mcp_request(None, None, cx);
            }
            return;
        }
        if self.live_ref(cx).is_none_or(|live| live.mcp.is_empty()) {
            self.mcp.open = false;
        }
        if let Some((key, _)) = &self.mcp.waiting
            && let Some(live) = self.live_ref(cx)
        {
            let row = live.mcp.iter().find(|r| &r.key == key);
            if row.is_none_or(|r| {
                r.sign_in_failed
                    || matches!(
                        r.status,
                        McpStatus::Connected | McpStatus::Disabled | McpStatus::Failed
                    )
            }) {
                self.mcp.waiting = None;
            }
        }
        self.mcp_poll(cx);
    }

    fn mcp_poll(&mut self, cx: &mut Context<Self>) {
        if self.mcp.run.is_none() || self.mcp.pending.is_some() || self.mcp.poll.is_some() {
            return;
        }
        let waiting = self.mcp.waiting.is_some();
        let connecting = self.live_ref(cx).is_some_and(|l| {
            l.mcp.is_empty() || l.mcp.iter().any(|r| r.status == McpStatus::Connecting)
        });
        if !waiting
            && !self.mcp.open
            && (self.mcp.attempts >= 8 || (!connecting && self.mcp.attempts >= 2))
        {
            return;
        }
        let seconds = if waiting || self.mcp.attempts < 2 {
            2
        } else {
            5
        };
        self.mcp.poll = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(seconds))
                .await;
            this.update(cx, |chat, cx| {
                chat.mcp.poll = None;
                if chat
                    .mcp
                    .waiting
                    .as_ref()
                    .is_some_and(|(_, start)| start.elapsed() >= Duration::from_secs(300))
                {
                    chat.mcp.waiting = None;
                    chat.mcp.error = Some("Sign-in timed out. Try again.");
                }
                chat.mcp_request(None, None, cx);
            })
            .ok();
        }));
    }

    fn mcp_request(
        &mut self,
        sign_in: Option<McpKey>,
        callback: Option<BrowserAuth>,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = self.mcp.run else { return };
        if self.mcp.pending.is_some() && (sign_in.is_none() || self.mcp.signing_in) {
            return;
        }
        self.mcp.poll = None;
        let manual = callback.is_some();
        self.mcp.signing_in = sign_in.is_some();
        if self.mcp.signing_in {
            self.mcp.waiting = None;
            self.mcp.callback_expected = false;
            self.mcp.error = None;
        }
        let req = FetchReq::Mcp {
            session: self.session,
            run,
            sign_in: sign_in.clone(),
            callback,
        };
        let me = cx.weak_entity();
        self.mcp.pending = Some(self.hub.update(cx, |hub, _| {
            hub.fetch_then(req, me, move |chat, id, body, cx| {
                if chat.mcp.pending != Some(id) || chat.mcp.run != Some(run) {
                    return;
                }
                chat.mcp.pending = None;
                chat.mcp.signing_in = false;
                chat.mcp.refreshing = false;
                chat.mcp.attempts += 1;
                if let Some(key) = sign_in {
                    match body {
                        Ok(FetchBody::Mcp {
                            browser,
                            callback_expected,
                        }) => {
                            chat.mcp.attempts = 0;
                            if !manual
                                && chat.mcp.open
                                && chat.mode == Mode::Active
                                && let Some(url) = browser
                            {
                                if url_handoff(&url, cx) {
                                    chat.mcp.waiting = Some((key, Instant::now()));
                                    chat.mcp.callback_expected = callback_expected;
                                } else {
                                    chat.mcp.error = Some("Couldn’t open sign-in. Try again.");
                                }
                            }
                        }
                        _ => {
                            chat.mcp.error = Some("Sign-in failed. Try again.");
                        }
                    }
                } else if body.is_err() && chat.mcp.open {
                    chat.mcp.error = Some("Couldn’t refresh MCP servers.");
                } else if chat.mcp.error == Some("Couldn’t refresh MCP servers.") {
                    chat.mcp.error = None;
                }
                chat.sync_mcp(cx);
                cx.notify();
            })
        }));
        cx.notify();
    }

    pub(super) fn mcp_indicator(&self, window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        self.mcp.run?;
        let rows = &self.live_ref(cx)?.mcp;
        if rows.is_empty() {
            return None;
        }
        let attention = rows.iter().any(needs_attention);
        let open = self.mcp.open;
        let mark = div()
            .id("mcp-indicator")
            .flex_none()
            .relative()
            .flex()
            .items_center()
            .gap(style::space::S5)
            .rounded(style::radius::R4)
            .px(style::space::S4)
            .h(style::height::H22)
            .ty(style::ty::LABEL)
            .text_color(if attention {
                style::wait()
            } else {
                style::muted()
            })
            .cursor_pointer()
            .when(open, |d| d.bg(style::hover()))
            .hover(|s| s.bg(style::hover()))
            // The dot says a server needs the user where colour can't.
            .children(attention.then(|| {
                div()
                    .flex_none()
                    .size(style::space::S5)
                    .rounded_full()
                    .bg(style::wait())
            }))
            .child("MCP")
            .on_hover(cx.listener(|this, hover, _, _| this.mcp.hovered = *hover))
            .on_click(cx.listener(|this, _, _, cx| {
                this.mcp.open = !this.mcp.open;
                if this.mcp.open {
                    this.mcp_request(None, None, cx);
                }
                cx.notify();
            }));
        if !open {
            return Some(mark.into_any_element());
        }
        let mut items = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let waiting = self
                .mcp
                .waiting
                .as_ref()
                .is_some_and(|(key, _)| key == &row.key);
            let look = look(row, waiting);
            let key = row.key.clone();
            let sign =
                row.status == McpStatus::NeedsSignIn && row.can_sign_in && !self.mcp.signing_in;
            let name = SharedString::from(row.key.name.clone());
            let label = div()
                .min_w_0()
                .truncate()
                .ty(style::ty::LABEL)
                .text_color(if row.status == McpStatus::Disabled {
                    style::muted()
                } else {
                    style::text()
                })
                .child(name.clone());
            // A name this long is cut short in the row.
            let label = if name.chars().count() > LONG_NAME {
                label
                    .id(("mcp-name", i))
                    .tooltip_beside(move |_, cx| crate::tooltip::text(name.clone(), cx))
                    .into_any_element()
            } else {
                label.into_any_element()
            };
            let mut item = div().flex().flex_col().px(style::space::S8).child(
                div()
                    .flex()
                    .items_center()
                    .gap(style::space::S8)
                    .min_h(style::height::H28)
                    .child(match look.glyph {
                        Some(glyph) => icon(glyph, style::icon::I13)
                            .text_color(look.tone)
                            .into_any_element(),
                        None => spinner(style::icon::I13, look.tone),
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(style::space::S6)
                            .child(label)
                            .children(row.key.environment.clone().map(|env| {
                                div()
                                    .flex_none()
                                    .max_w(style::r(64.))
                                    .truncate()
                                    .ty_beside(style::ty::CAPTION, style::ty::LABEL, cx)
                                    .text_color(style::faint())
                                    .child(env)
                            })),
                    )
                    .child(
                        div()
                            .flex_none()
                            .ty(style::ty::CAPTION)
                            .text_color(look.text)
                            .child(look.label),
                    )
                    .when(sign, |d| {
                        d.child(
                            button(
                                ("mcp-login", i),
                                if waiting || row.sign_in_failed {
                                    "Retry"
                                } else {
                                    "Sign in"
                                },
                            )
                            .text_color(style::text())
                            .on_click(cx.listener(
                                move |chat, _, _, cx| chat.mcp_request(Some(key.clone()), None, cx),
                            )),
                        )
                    }),
            );
            if waiting
                && self.mcp.callback_expected
                && matches!(self.harness(), Harness::Claude | Harness::Pi)
            {
                let key = row.key.clone();
                item = item.child(
                    div()
                        // Under the name, past the glyph.
                        .pl(style::r(13. + 8.))
                        .pb(style::space::S8)
                        .flex()
                        .flex_col()
                        .gap(style::space::S6)
                        .child(
                            div()
                                .whitespace_normal()
                                .ty(style::ty::CAPTION)
                                .text_color(style::faint())
                                .child(
                                    "If the browser lands on a localhost page that won’t load, \
                                     copy that page’s URL.",
                                ),
                        )
                        .child(div().flex().child(
                            button(("mcp-callback", i), "Paste callback URL").on_click(
                                cx.listener(move |chat, _, _, cx| {
                                    let url = cx
                                        .read_from_clipboard()
                                        .and_then(|c| c.text())
                                        .and_then(|s| {
                                            BrowserAuth::try_from(s.trim().to_owned()).ok()
                                        })
                                        .filter(BrowserAuth::is_callback);
                                    if let Some(url) = url {
                                        chat.mcp_request(Some(key.clone()), Some(url), cx);
                                    } else {
                                        chat.mcp.error =
                                            Some("Copy the full localhost callback URL first.");
                                        cx.notify();
                                    }
                                }),
                            ),
                        )),
                );
            }
            items.push(item);
        }
        let busy = self.mcp.pending.is_some() && (self.mcp.refreshing || self.mcp.signing_in);
        let refresh = div()
            .id("mcp-refresh")
            .group("mcp-refresh")
            .flex_none()
            .size(style::height::H22)
            .flex()
            .items_center()
            .justify_center()
            .rounded(style::radius::R5)
            .cursor_pointer()
            .hover(|s| s.bg(style::hover()))
            .tooltip_beside(|_, cx| crate::tooltip::text("Refresh", cx))
            .on_click(cx.listener(|chat, _, _, cx| {
                chat.mcp.refreshing = true;
                chat.mcp_request(None, None, cx)
            }))
            .child(if busy {
                spinner(style::icon::I12, style::muted())
            } else {
                icon(Icon::Refresh, style::icon::I12)
                    .text_color(style::muted())
                    .group_hover("mcp-refresh", |s| s.text_color(style::text()))
                    .into_any_element()
            });
        let room = window.viewport_size().width - chasm_ui::menu::WINDOW_MARGIN * 2.;
        let panel = chasm_ui::menu::panel()
            .id("mcp-panel")
            .w(style::r(WIDTH))
            .max_w(room)
            .max_h(chasm_ui::menu::room(window).min(style::design_px(style::r(340.))))
            .on_mouse_down_out(cx.listener(|chat, _, _, cx| {
                if !chat.mcp.hovered {
                    chat.mcp.open = false;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(style::space::S8)
                    .h(style::height::H28)
                    .pl(style::space::S8)
                    .pr(style::space::S2)
                    .ty(style::ty::CAPTION)
                    .child(
                        div()
                            .flex_none()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(style::text2())
                            .child("MCP servers"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(style::faint())
                            .child(if self.mcp.signing_in {
                                SharedString::from("Signing in…")
                            } else {
                                summary(rows).into()
                            }),
                    )
                    .child(refresh),
            )
            .child(chasm_ui::scroll_edges::shaded(
                div()
                    .id("mcp-rows")
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .children(items),
            ))
            .children(self.mcp.error.map(|s| {
                div()
                    .flex_none()
                    .flex()
                    .items_start()
                    .gap(style::space::S8)
                    .mx(style::space::S8)
                    .mt(style::space::S4)
                    .pt(style::space::S7)
                    .pb(style::space::S5)
                    .border_t_1()
                    .border_color(style::border())
                    .child(
                        div()
                            .flex_none()
                            .h(style::height::H16)
                            .flex()
                            .items_center()
                            .child(icon(Icon::Warn, style::icon::I13).text_color(style::fail())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .ty(style::ty::CAPTION)
                            .text_color(style::fail())
                            .child(s),
                    )
            }));
        Some(
            div()
                .flex_none()
                .relative()
                .child(mark)
                .child(
                    div()
                        .absolute()
                        .top(-style::space::S4)
                        .right_0()
                        .child(anchored_menu(panel).anchor(gpui::Anchor::BottomRight)),
                )
                .into_any_element(),
        )
    }
}

/// The popover's width, in design pixels, where the window has room.
const WIDTH: f32 = 340.;
/// The most characters of a name sure to fit its row whatever follows it.
const LONG_NAME: usize = 18;

/// An account's connectors wait for sign-in until the user wants them, so
/// only a failed sign-in of theirs asks for the user.
fn needs_attention(row: &McpServer) -> bool {
    match row.status {
        McpStatus::Failed => true,
        McpStatus::NeedsSignIn => !row.account || row.sign_in_failed,
        _ => false,
    }
}

/// How a server's state shows in its row. Each state has its own shape
/// and words, so none is told from another by colour alone.
struct Look {
    /// `None` is the spinner.
    glyph: Option<Icon>,
    tone: gpui::Rgba,
    label: &'static str,
    text: gpui::Rgba,
}

fn look(row: &McpServer, waiting: bool) -> Look {
    let look = |glyph, tone, label, text| Look {
        glyph,
        tone,
        label,
        text,
    };
    match row.status {
        McpStatus::Connected => look(
            Some(Icon::StatusDone),
            style::run(),
            "Connected",
            style::muted(),
        ),
        McpStatus::Disabled => look(
            Some(Icon::StatusStopped),
            style::faint(),
            "Disabled",
            style::faint(),
        ),
        McpStatus::Connecting => look(None, style::muted(), "Connecting…", style::muted()),
        McpStatus::Failed => look(
            Some(Icon::StatusFailed),
            style::fail(),
            "Failed",
            style::fail(),
        ),
        McpStatus::NeedsSignIn if row.sign_in_failed => look(
            Some(Icon::StatusFailed),
            style::fail(),
            "Sign-in failed",
            style::fail(),
        ),
        McpStatus::NeedsSignIn if waiting => {
            look(None, style::wait(), "Waiting for sign-in…", style::wait())
        }
        McpStatus::NeedsSignIn if row.account => look(
            Some(Icon::Lock),
            style::muted(),
            "Needs sign-in",
            style::muted(),
        ),
        McpStatus::NeedsSignIn => look(
            Some(Icon::Lock),
            style::wait(),
            "Needs sign-in",
            style::wait(),
        ),
        McpStatus::Unknown => look(
            Some(Icon::StatusAsk),
            style::faint(),
            "Unknown",
            style::faint(),
        ),
    }
}

/// The header's count: what needs the user first, else how many servers
/// are connected.
fn summary(rows: &[McpServer]) -> String {
    let attention = rows.iter().filter(|r| needs_attention(r)).count();
    let connected = (rows.iter())
        .filter(|r| r.status == McpStatus::Connected)
        .count();
    match attention {
        0 if connected == rows.len() => format!("{connected} connected"),
        0 => format!("{connected} of {} connected", rows.len()),
        1 => "1 needs attention".into(),
        n => format!("{n} need attention"),
    }
}

/// Dev control records ordinary links, including their query strings.
/// Authorization URLs must never enter that record.
pub(crate) fn url_handoff(url: &BrowserAuth, _cx: &gpui::App) -> bool {
    let simulate = cfg!(test) || crate::dev_control::enabled();
    #[cfg(target_os = "macos")]
    {
        // GPUI logs the full input if Foundation rejects the URL.
        use objc2_app_kit::NSWorkspace;
        use objc2_foundation::{NSString, NSURL};
        NSURL::URLWithString(&NSString::from_str(url.as_str()))
            .is_some_and(|url| simulate || NSWorkspace::sharedWorkspace().openURL(&url))
    }
    #[cfg(target_os = "linux")]
    {
        // The opener runs off the UI thread and reports a failure as a
        // shell notice that never includes the URL.
        if !simulate {
            crate::shell::open_url(url.as_str(), _cx);
        }
        true
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        // The headless platform has no browser handler.
        let _ = url;
        simulate
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::tests::{asked, facts, running_live};

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn mcp_foundation_rejects_malformed_authority_privately(cx: &mut gpui::TestAppContext) {
        let url = BrowserAuth::try_from("https://foo{bar}/?secret=fixture".to_owned()).unwrap();
        cx.update(|cx| assert!(!url_handoff(&url, cx)));
    }

    fn mount(
        cx: &mut gpui::TestAppContext,
        empty: bool,
    ) -> (gpui::Entity<ChatView>, &mut gpui::VisualTestContext) {
        let mut live = running_live();
        live.state.run = RunState::Running { run: RunSeq(1) };
        if !empty {
            live.mcp.push(chasm_protocol::McpServer {
                key: McpKey {
                    name: "docs".into(),
                    environment: None,
                },
                status: McpStatus::NeedsSignIn,
                can_sign_in: true,
                sign_in_failed: false,
                account: false,
            });
        }
        let (chat, cx) = asked(cx, live);
        chat.update(cx, |chat, cx| {
            chat.facts = Some(facts(Harness::Claude, String::new()));
            chat.sync_mcp(cx);
            chat.mcp.open = true;
        });
        (chat, cx)
    }
    fn server(status: McpStatus, sign_in_failed: bool) -> McpServer {
        McpServer {
            key: McpKey {
                name: "docs".into(),
                environment: None,
            },
            status,
            can_sign_in: true,
            sign_in_failed,
            account: false,
        }
    }

    #[test]
    fn mcp_summary_puts_attention_first() {
        use McpStatus::*;
        let rows =
            |all: &[McpStatus]| -> Vec<_> { all.iter().map(|s| server(*s, false)).collect() };
        assert_eq!(summary(&rows(&[Connected, Connected])), "2 connected");
        assert_eq!(
            summary(&rows(&[Connected, Connecting, Disabled])),
            "1 of 3 connected"
        );
        assert_eq!(summary(&rows(&[Connected, Failed])), "1 needs attention");
        assert_eq!(
            summary(&rows(&[NeedsSignIn, Failed, Connected])),
            "2 need attention"
        );
    }

    #[test]
    fn mcp_account_connectors_wait_quietly() {
        use McpStatus::*;
        let account = |status, failed| McpServer {
            account: true,
            ..server(status, failed)
        };
        assert!(!needs_attention(&account(NeedsSignIn, false)));
        assert!(needs_attention(&account(NeedsSignIn, true)));
        assert!(needs_attention(&account(Failed, false)));
        assert!(needs_attention(&server(NeedsSignIn, false)));
        let rows = [
            account(NeedsSignIn, false),
            account(NeedsSignIn, false),
            server(Connected, false),
        ];
        assert_eq!(summary(&rows), "1 of 3 connected");
        assert_eq!(
            summary(&[account(NeedsSignIn, false), server(NeedsSignIn, false)]),
            "1 needs attention"
        );
    }

    /// No two states share both a glyph and their words.
    #[test]
    fn mcp_states_differ_without_colour() {
        use McpStatus::*;
        let mut seen = std::collections::HashSet::new();
        for (status, failed, waiting) in [
            (Connected, false, false),
            (Disabled, false, false),
            (Connecting, false, false),
            (Failed, false, false),
            (NeedsSignIn, true, false),
            (NeedsSignIn, false, true),
            (NeedsSignIn, false, false),
            (Unknown, false, false),
        ] {
            let look = look(&server(status, failed), waiting);
            assert!(seen.insert(look.label), "{} repeats", look.label);
        }
    }

    #[gpui::test]
    fn mcp_refresh_shows_only_when_asked(cx: &mut gpui::TestAppContext) {
        let (chat, cx) = mount(cx, false);
        let (hub, id) = chat.update(cx, |chat, _| {
            assert!(!chat.mcp.refreshing);
            chat.mcp.refreshing = true;
            (chat.hub.clone(), chat.mcp.pending.unwrap())
        });
        hub.update(cx, |hub, cx| {
            hub.answer(
                id,
                Ok(FetchBody::Mcp {
                    browser: None,
                    callback_expected: false,
                }),
                cx,
            )
        });
        cx.run_until_parked();
        chat.update(cx, |chat, _| assert!(!chat.mcp.refreshing));
    }
    #[gpui::test]
    fn mcp_login_during_refresh(cx: &mut gpui::TestAppContext) {
        let (chat, cx) = mount(cx, false);
        chat.update(cx, |chat, cx| {
            let refresh = chat.mcp.pending.unwrap();
            let key = chat.live_ref(cx).unwrap().mcp[0].key.clone();
            chat.mcp_request(Some(key), None, cx);
            assert_ne!(chat.mcp.pending, Some(refresh));
        });
    }
    #[gpui::test]
    fn mcp_empty_discovery(cx: &mut gpui::TestAppContext) {
        let (chat, cx) = mount(cx, true);
        chat.update(cx, |chat, cx| {
            chat.mcp.pending = None;
            chat.mcp.attempts = 2;
            chat.sync_mcp(cx);
            assert!(!chat.mcp.open && chat.mcp.poll.is_some());
        });
    }
    #[gpui::test]
    fn mcp_rejected_callback(cx: &mut gpui::TestAppContext) {
        let (chat, cx) = mount(cx, false);
        let (hub, id) = chat.update(cx, |chat, cx| {
            chat.mcp.pending = None;
            let key = chat.live_ref(cx).unwrap().mcp[0].key.clone();
            chat.mcp.waiting = Some((key.clone(), Instant::now()));
            chat.mcp_request(
                Some(key),
                Some(BrowserAuth::try_from("http://localhost/?code=fixture".to_owned()).unwrap()),
                cx,
            );
            (chat.hub.clone(), chat.mcp.pending.unwrap())
        });
        hub.update(cx, |hub, cx| {
            hub.answer(id, Err(chasm_protocol::FetchError::NotFound {}), cx)
        });
        cx.run_until_parked();
        chat.update(cx, |chat, _| assert!(chat.mcp.waiting.is_none()));
    }
    #[gpui::test]
    fn mcp_browser_without_callback(cx: &mut gpui::TestAppContext) {
        let (chat, cx) = mount(cx, false);
        let (hub, id) = chat.update(cx, |chat, cx| {
            let key = chat.live_ref(cx).unwrap().mcp[0].key.clone();
            chat.mcp_request(Some(key), None, cx);
            (chat.hub.clone(), chat.mcp.pending.unwrap())
        });
        hub.update(cx, |hub, cx| {
            hub.answer(
                id,
                Ok(FetchBody::Mcp {
                    browser: Some(
                        BrowserAuth::try_from("https://example.invalid/".to_owned()).unwrap(),
                    ),
                    callback_expected: false,
                }),
                cx,
            )
        });
        cx.run_until_parked();
        chat.update(cx, |chat, _| {
            assert!(chat.mcp.waiting.is_some() && !chat.mcp.callback_expected)
        });
    }

    #[gpui::test]
    fn mcp_silent_login(cx: &mut gpui::TestAppContext) {
        let (chat, cx) = mount(cx, false);
        let (hub, id) = chat.update(cx, |chat, cx| {
            chat.mcp.pending = None;
            let key = chat.live_ref(cx).unwrap().mcp[0].key.clone();
            chat.mcp_request(Some(key), None, cx);
            (chat.hub.clone(), chat.mcp.pending.unwrap())
        });
        hub.update(cx, |hub, cx| {
            hub.answer(
                id,
                Ok(FetchBody::Mcp {
                    browser: None,
                    callback_expected: false,
                }),
                cx,
            )
        });
        cx.run_until_parked();
        chat.update(cx, |chat, _| assert!(chat.mcp.waiting.is_none()));
    }
}
