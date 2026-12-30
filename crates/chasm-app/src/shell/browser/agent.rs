//! What an agent does with its chat's browser through `chasm browser`:
//! reads the page, acts on it and captures it, on the page the user sees.
//! Each call is answered once, through chasmd, whatever becomes of it.
use std::time::{Duration, Instant};

use super::*;
use crate::remote_files::ServerStore;
use crate::sync::state::{BrowserCallEnded, BrowserCalled};
use chasm_protocol::{BrowserCommand, BrowserReply, PageSight, PageSize, PageTheme};
use futures_lite::future;
use gpui::{AsyncWindowContext, WeakEntity};
use serde_json::json;

/// Reads and acts on the page in Chasm's own script world.
const AGENT: &str = include_str!("agent.js");
/// Runs an agent's code, as an async function standing where [`SLOT`]
/// does, in the page's world.
const EVAL: &str = include_str!("eval.js");
const SLOT: &str = "__CHASM_EVAL__";
/// Finds the first of `args.forms` that parses, without running any, in
/// Chasm's world, where a failed parse doesn't reach the page's console.
/// Answers -1 when the page won't let code be compiled from text.
const PARSES: &str = r#"
for (const [i, form] of args.forms.entries()) {
    try {
        new Function(`return (${form}\n)`);
        return JSON.stringify({ ok: true, text: String(i) });
    } catch (e) {
        if (!(e instanceof SyntaxError)) return JSON.stringify({ ok: true, text: "-1" });
        if (i === args.forms.length - 1) return JSON.stringify({ ok: false, error: `${e.name}: ${e.message}` });
    }
}
"#;
/// Reads what `console.js` kept, in the page's world.
const CONSOLE: &str = r#"
const read = window[Symbol.for("chasm.console")];
if (!read) return JSON.stringify({ ok: false, error: "The page's console isn't recorded. Reload the page and try again." });
const { entries, dropped } = read(args.clear);
const lines = entries.map((e) => `[${e.level}] ${e.text}`);
if (dropped) lines.unshift(`(${dropped} older messages were dropped)`);
return JSON.stringify({ ok: true, text: lines.length ? lines.join("\n") : "No console messages." });
"#;
/// Readies a page for its picture, in Chasm's world, unless the user can
/// see it.
const SETTLE: &str = include_str!("settle.js");
/// Looks once for what a wait is for, in Chasm's world.
const LOOK: &str = include_str!("wait.js");
/// What a screenshot holds still while it captures: only the page's size,
/// so a page that animates can still be captured.
const VIEWPORT: &str = "JSON.stringify({ width: innerWidth, height: innerHeight, elements: [] })\0";

/// How long a call may take in all, but for one that waits by its own
/// limit, which ends before chasmd stops waiting for its answer.
const CALL_WAIT: Duration = Duration::from_secs(25);
/// How long a call waits for a page that is loading.
const LOAD_WAIT: Duration = Duration::from_secs(15);
/// How long a script may run before the call gives up on it.
const SCRIPT_WAIT: Duration = Duration::from_secs(10);
/// How long after an action a navigation it started is looked for.
const NAVIGATION_GRACE: Duration = Duration::from_millis(300);
/// How often a wait looks at the page at most, and how much longer than a
/// look took it leaves the page alone, so a slow page isn't kept busy.
const LOOKS: Duration = Duration::from_millis(100);
const LOOK_SHARE: u32 = 4;
/// How long the look at the end of a wait's limit may take.
const LAST_LOOK: Duration = Duration::from_secs(1);
/// How long a page may take to turn light or dark.
const THEME_WAIT: Duration = Duration::from_secs(6);

const NO_BROWSER: &str =
    "No browser is open beside this chat. Open one with `chasm browser open <port or URL>`.";
/// No pane shows a page in this app.
pub(super) const NOT_HERE: &str = "The Chasm app on Windows has no browser. Test the page another way, such as with curl or a \
     headless browser.";
const CLOSED: &str = "The browser closed.";
const AWAY: &str = "The app's connection to this server's ports is down, so the page can't be \
                    used now. Try again in a moment.";

type Answer = Result<String, String>;
type Reply = Result<BrowserReply, String>;

/// The most an answer holds, well inside what one message to chasmd may.
const MAX_ANSWER: usize = 1 << 20;

fn reply(hub: &Entity<SyncHub>, call: u64, answer: Reply, cx: &mut App) {
    let bound = |mut text: String| {
        if text.len() > MAX_ANSWER {
            text.truncate(text.floor_char_boundary(MAX_ANSWER));
            text.push_str("… (cut at 1 MiB)");
        }
        text
    };
    let result = answer
        .map(|reply| BrowserReply {
            text: bound(reply.text),
            log: bound(reply.log),
            picture: reply.picture,
        })
        .map_err(bound);
    hub.update(cx, |hub, _| hub.browser_reply(call, result));
}

impl Shell {
    pub(in crate::shell) fn browser_call(
        &mut self,
        called: &BrowserCalled,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let BrowserCalled { call, request } = called.clone();
        if cfg!(windows) {
            return reply(&self.hub, call, Err(NOT_HERE.into()), cx);
        }
        let worktree = self.browser_worktree(request.session);
        match self.browsers.get(&request.session).cloned() {
            Some(browser) => browser.update(cx, |b, cx| {
                b.worktree = worktree;
                b.agent_call(call, request.command, window, cx)
            }),
            None => reply(&self.hub, call, Err(NO_BROWSER.into()), cx),
        }
    }

    /// Ends the wait that nobody waits for any more, if `ended` is one.
    pub(in crate::shell) fn browser_call_ended(&self, ended: BrowserCallEnded, cx: &mut App) {
        for browser in self.browsers.values() {
            browser.update(cx, |b, _| b.waits.remove(&ended.0));
        }
    }
}

impl Browser {
    /// Refuses what could change the page while the user marks an area on
    /// it, and all but a reload while the page waits for the user to
    /// answer its dialog, as its scripts wait too. A reload cancels it.
    pub(super) fn free_for(&self, command: &BrowserCommand) -> Result<(), &'static str> {
        if self.dialog.is_some() && !matches!(command, BrowserCommand::Reload {}) {
            return Err(
                "The page is showing the user a dialog (alert, confirm or prompt) and waits \
                 for their answer. Try again once they answer it, or run `chasm browser \
                 reload`, which cancels it.",
            );
        }
        let reads = matches!(
            command,
            BrowserCommand::Snapshot {}
                | BrowserCommand::Console { .. }
                | BrowserCommand::Wait { .. }
        );
        if !reads && matches!(self.mode, Mode::Capturing | Mode::Frozen { .. }) {
            return Err(
                "The user is marking an area of this page. Try again once they send or \
                        put away their note.",
            );
        }
        Ok(())
    }

    /// Whether the page is in view, where it keeps the size and theme it
    /// shows with and refuses another `size` or `theme`. A pane never
    /// painted, as when the window draws nothing, isn't.
    pub(super) fn allows_look(
        &self,
        size: Option<PageSize>,
        theme: Option<PageTheme>,
    ) -> Result<bool, String> {
        let pane = self.bounds.get().size;
        if self.hidden() || pane.width <= px(0.) || pane.height <= px(0.) {
            return Ok(false);
        }
        let side = |p: Pixels| f32::from(p).round() as u32;
        let shown = (side(pane.width), side(pane.height));
        match size {
            Some(size) if <(u32, u32)>::from(size) != shown => Err(format!(
                "The page is in view beside its chat at {}x{}, and another size would change it \
                 before the user's eyes. Leave out --size, or try again once the user views \
                 something else.",
                shown.0, shown.1
            )),
            _ if theme.is_some_and(|theme| is_dark(theme) != self.dark) => Err(format!(
                "The page is in view beside its chat in {}, and the other theme would change it \
                 before the user's eyes. Leave out --theme, or try again once the user views \
                 something else.",
                if self.dark { "dark" } else { "light" }
            )),
            _ => Ok(true),
        }
    }

    /// Why the page an agent asked about isn't there to look at, if so.
    fn not_shown(&self, cx: &App) -> Option<String> {
        if self.away(cx).is_some() {
            return Some(AWAY.into());
        }
        match self.status.as_deref() {
            None => None,
            Some(NOT_LOCAL) if self.loaded => None,
            Some(LOADING) => Some("The page is still loading.".into()),
            Some(trouble) => Some(format!("The page didn't load: {trouble}")),
        }
    }

    pub(super) fn agent_call(
        &mut self,
        call: u64,
        command: BrowserCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let hub = self.owner_host.hub().clone();
        if let Err(busy) = self.free_for(&command) {
            return reply(&hub, call, Err(busy.into()), cx);
        }
        // An address an agent opened waits for its chat to show; a call
        // needs the page now, which loads it out of sight.
        if let Some(url) = self.pending.take() {
            self.navigate(url.as_str(), cx);
        }
        if self.page.is_none() {
            let none = "The browser beside this chat shows no page yet. Open one with \
                        `chasm browser open <port or URL>`.";
            return reply(&hub, call, Err(none.into()), cx);
        }
        // Until it is answered, the page's dialogs are the agent's doing.
        self.agent_calls += 1;
        #[cfg(target_os = "macos")]
        if self.agent_calls == 1 {
            self.host.set_active(true);
        }
        // Dropped with the browser, or once the agent is gone.
        let (waiting, ended) = async_channel::bounded::<()>(1);
        if command.wait_limit().is_some() {
            self.waits.insert(call, waiting);
        }
        cx.spawn_in(window, async move |this, cx| {
            // An eval's value stays as the agent's code made it.
            let value = matches!(command, BrowserCommand::Eval { .. });
            let mut answer = match (command.wait_limit(), command) {
                (Some(limit), BrowserCommand::Wait { what, gone, .. }) => {
                    let waited = wait(&this, &what, gone, limit, cx);
                    future::or(waited, async {
                        let _ = ended.recv().await;
                        Err(CLOSED.into())
                    })
                    .await
                }
                (_, command) => answer(&this, command, cx).await,
            };
            let answered = this.update(cx, |b, _| {
                b.waits.remove(&call);
                b.agent_calls -= 1;
                #[cfg(target_os = "macos")]
                if b.agent_calls == 0 {
                    b.host.set_active(false);
                }
                b.agent_ended = Some(Instant::now());
                match &mut answer {
                    Ok(reply) => {
                        reply.log = b.text_there(&reply.log);
                        if !value {
                            reply.text = b.text_there(&reply.text);
                        }
                    }
                    Err(trouble) => *trouble = b.text_there(trouble),
                }
                let told = b.take_answered();
                (told.iter().map(|line| b.text_there(line))).collect::<Vec<_>>()
            });
            if let Ok(answered) = answered
                && !answered.is_empty()
            {
                let told = |text: &mut String| {
                    for line in &answered {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(line);
                    }
                };
                match &mut answer {
                    Ok(reply) => told(&mut reply.text),
                    Err(trouble) => told(trouble),
                }
            }
            gpui::AsyncApp::update(cx, |cx| reply(&hub, call, answer, cx));
        })
        .detach();
    }
}

async fn answer(
    this: &WeakEntity<Browser>,
    command: BrowserCommand,
    cx: &mut AsyncWindowContext,
) -> Reply {
    let deadline = Instant::now() + CALL_WAIT;
    if !matches!(command, BrowserCommand::Reload {}) {
        loaded(this, deadline, cx).await?;
    }
    // The user may have started marking an area meanwhile.
    this.read_with(cx, |b, _| b.free_for(&command))
        .map_err(|_| CLOSED)??;
    if let BrowserCommand::Reload {} = command {
        this.update(cx, |b, cx| b.reload(cx)).map_err(|_| CLOSED)?;
        loaded(this, deadline, cx).await?;
        let url = this
            .read_with(cx, |b, _| b.host.url())
            .map_err(|_| CLOSED)?;
        return Ok(text(format!("Reloaded {}.", url.unwrap_or_default())));
    }
    let answer = match command {
        BrowserCommand::Snapshot {} => {
            let args = json!({ "op": "snapshot" });
            script(this, &agent(this, args, cx)?, false, deadline, cx).await
        }
        BrowserCommand::Click { target } => {
            act(
                this,
                json!({ "op": "click", "target": target }),
                deadline,
                cx,
            )
            .await
        }
        BrowserCommand::Fill { target, text } => {
            let args = json!({ "op": "fill", "target": target, "text": text });
            act(this, args, deadline, cx).await
        }
        BrowserCommand::Press { target, key } => {
            let args = json!({ "op": "press", "target": target, "key": key });
            act(this, args, deadline, cx).await
        }
        BrowserCommand::Eval { expression } => return eval(this, &expression, deadline, cx).await,
        BrowserCommand::Console { clear } => {
            let body = with(json!({ "clear": clear }), CONSOLE);
            let blocked = this
                .read_with(cx, |b, _| b.server.as_ref()?.blocked())
                .map_err(|_| CLOSED)?;
            let console = script(this, &body, true, deadline, cx).await;
            console.map(|console| match blocked {
                Some(blocked) => format!("{console}\n({blocked})"),
                None => console,
            })
        }
        BrowserCommand::Screenshot { size, theme } => {
            return screenshot(this, size, theme, deadline, cx).await;
        }
        BrowserCommand::Reload {} | BrowserCommand::Wait { .. } => {
            unreachable!("answered above")
        }
    };
    answer.map(text)
}

fn text(text: String) -> BrowserReply {
    BrowserReply {
        text,
        ..Default::default()
    }
}

/// The ways `code` may be meant, as async functions, in the order they
/// are tried: an expression; statements whose last line or statement is
/// the value; statements that `return` it.
fn eval_forms(code: &str) -> Vec<String> {
    let mut forms = vec![format!("async () => (\n{code}\n)")];
    if let Some(split) = code.rfind([';', '\n']) {
        let (first, last) = (&code[..split], code[split + 1..].trim());
        if !last.is_empty() {
            forms.push(format!(
                "async () => {{\n{first}\n;return (\n{last}\n);\n}}"
            ));
        }
    }
    forms.push(format!("async () => {{\n{code}\n}}"));
    forms
}

/// Runs the agent's code in the first form of it that parses, so nothing
/// runs twice, and answers with its value and what it logged.
async fn eval(
    this: &WeakEntity<Browser>,
    code: &str,
    deadline: Instant,
    cx: &mut AsyncWindowContext,
) -> Reply {
    let code = code.trim().trim_end_matches(';').trim_end();
    if code.is_empty() {
        return Err("Give JavaScript to evaluate.".into());
    }
    let (before, after) = EVAL.split_once(SLOT).expect("eval.js has its slot");
    let forms = eval_forms(code);
    let check = with(json!({ "forms": forms }), PARSES);
    let first = script(this, &check, false, deadline, cx).await?;
    let first = first.parse::<usize>().unwrap_or(0);
    let mut forms = forms.into_iter().skip(first).peekable();
    let raw = loop {
        let form = forms.next().expect("one form is left");
        let ran = run(this, &format!("{before}{form}{after}"), true, deadline, cx).await;
        match ran {
            // eval.js catches whatever the code throws, so the host fails
            // with a SyntaxError only when the script didn't parse, which
            // the check above can't see when the page forbids compiling.
            Err(trouble) if trouble.contains("SyntaxError") && forms.peek().is_some() => {}
            ran => break ran?,
        }
    };
    let envelope = envelope(this, &raw, cx)?;
    let field = |name| envelope[name].as_str().unwrap_or_default().to_owned();
    let log = field("log");
    if envelope["ok"] == true {
        Ok(BrowserReply {
            text: field("text"),
            log,
            picture: None,
        })
    } else if log.is_empty() {
        Err(field("error"))
    } else {
        Err(format!("{}\nThe console got:\n{log}", field("error")))
    }
}

/// Waits for a page that is loading, then fails unless it loaded.
pub(super) async fn loaded(
    this: &WeakEntity<Browser>,
    deadline: Instant,
    cx: &mut AsyncWindowContext,
) -> Result<(), String> {
    let until = deadline.min(Instant::now() + LOAD_WAIT);
    loop {
        let (status, loaded, away) = this
            .read_with(cx, |b, cx| {
                (b.status.clone(), b.loaded, b.away(cx).is_some())
            })
            .map_err(|_| CLOSED)?;
        if away && Instant::now() >= until {
            return Err(AWAY.into());
        }
        match status.as_deref() {
            _ if away => {}
            None => return Ok(()),
            Some(NOT_LOCAL) if loaded => return Ok(()),
            // On Linux a frame of the loading page may be the one refused.
            Some(LOADING | NOT_LOCAL) if Instant::now() < until => {}
            Some(LOADING) => return Err("The page is still loading.".into()),
            Some(trouble) => return Err(format!("The page didn't load: {trouble}")),
        }
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
    }
}

/// Waits until the loaded page shows `what`, or doesn't any more if `gone`.
/// Only a wait that can't succeed fails before `limit`: a page that loads,
/// fails to or doesn't answer may yet show it.
async fn wait(
    this: &WeakEntity<Browser>,
    what: &PageSight,
    gone: bool,
    limit: Duration,
    cx: &mut AsyncWindowContext,
) -> Reply {
    let deadline = Instant::now() + limit;
    let expected = match what {
        PageSight::Element { target } => target.trim().to_owned(),
        PageSight::Text { text } if text.trim().is_empty() => {
            return Err("Give the text to wait for.".into());
        }
        PageSight::Text { text } => format!("\"{}\"", text.replace('"', "\\\"")),
    };
    let expected = format!("Expected {expected}{}", if gone { " gone" } else { "" });
    loop {
        let began = Instant::now();
        let last = began >= deadline;
        let seen = look(this, what, last, deadline + LAST_LOOK, cx).await?;
        // Read after the look: one that a new page came in between of is
        // looked at again.
        let trouble = this
            .read_with(cx, |b, cx| b.not_shown(cx))
            .map_err(|_| CLOSED)?;
        if let Some(seen) = &seen
            && trouble.is_none()
        {
            if seen["lost"] == true && !gone {
                return Err(format!(
                    "{expected}: no. It is not on the page any more. Take a new snapshot."
                ));
            }
            let holds = match gone {
                true => seen["shows"] == false && seen["complete"] == true,
                false => seen["shows"] == true,
            };
            if holds {
                return Ok(text(format!("Waited.\n{expected}: yes.")));
            }
        }
        if last {
            let unseen = seen.as_ref().and_then(|s| s["unseen"].as_str());
            let why = match (trouble, unseen) {
                (Some(trouble), _) => format!(" {trouble}"),
                (None, _) if seen.is_none() => " The page didn't answer.".into(),
                (None, Some(unseen)) if !gone => format!(" {unseen}"),
                _ => String::new(),
            };
            return Err(format!(
                "It didn't come within {} s.\n{expected}: no.{why}",
                limit.as_secs_f64()
            ));
        }
        let pause = LOOKS.max(began.elapsed() * LOOK_SHARE);
        let left = deadline.saturating_duration_since(Instant::now());
        cx.background_executor().timer(pause.min(left)).await;
    }
}

/// What `wait.js` says of the page now, `None` if the page doesn't answer,
/// as while it goes elsewhere, or why waiting is no use.
async fn look(
    this: &WeakEntity<Browser>,
    what: &PageSight,
    why: bool,
    deadline: Instant,
    cx: &mut AsyncWindowContext,
) -> Result<Option<serde_json::Value>, String> {
    let given = this
        .read_with(cx, |b, _| b.refs_given)
        .map_err(|_| CLOSED)?;
    let args = match what {
        PageSight::Element { target } => json!({ "target": target, "given": given, "why": why }),
        PageSight::Text { text } => json!({ "text": text, "given": given, "why": why }),
    };
    let looked = run(this, &with(args, LOOK), false, deadline, cx).await;
    #[cfg(test)]
    let looked = match this.read_with(cx, |b, _| b.sight) {
        Ok(Some(sight)) => Ok(sight.to_owned()),
        _ => looked,
    };
    let Ok(raw) = looked else {
        // Which is also how a closed browser answers.
        return this
            .read_with(cx, |_, _| None)
            .map_err(|_| CLOSED.to_owned());
    };
    let seen = envelope(this, &raw, cx)?;
    if seen["ok"] == true {
        Ok(Some(seen))
    } else {
        Err(seen["error"].as_str().unwrap_or_default().to_owned())
    }
}

/// `body` after a line that defines `args`.
fn with(args: serde_json::Value, body: &str) -> String {
    format!("const args = {args};\n{body}")
}

/// The driver, to do what `args` says.
fn agent(
    this: &WeakEntity<Browser>,
    mut args: serde_json::Value,
    cx: &mut AsyncWindowContext,
) -> Result<String, String> {
    args["given"] = this
        .read_with(cx, |b, _| b.refs_given)
        .map_err(|_| CLOSED)?
        .into();
    Ok(with(args, AGENT))
}

/// Runs `body` as an async function in the page's world or chasm's, for
/// the text its envelope holds.
async fn script(
    this: &WeakEntity<Browser>,
    body: &str,
    page: bool,
    deadline: Instant,
    cx: &mut AsyncWindowContext,
) -> Answer {
    let raw = run(this, body, page, deadline, cx).await?;
    let envelope = envelope(this, &raw, cx)?;
    let field = |name| envelope[name].as_str().unwrap_or_default().to_owned();
    if envelope["ok"] == true {
        Ok(field("text"))
    } else {
        Err(field("error"))
    }
}

/// Runs `body` as an async function in the page's world or chasm's, for
/// what it returned, or why the host couldn't run it.
async fn run(
    this: &WeakEntity<Browser>,
    body: &str,
    page: bool,
    deadline: Instant,
    cx: &mut AsyncWindowContext,
) -> Answer {
    if body.contains('\0') {
        return Err("The script holds a NUL character.".into());
    }
    let running = this
        .read_with(cx, |b, _| b.host.run(body, page))
        .map_err(|_| CLOSED)?;
    let wait = SCRIPT_WAIT.min(deadline.saturating_duration_since(Instant::now()));
    let timer = cx.background_executor().timer(wait);
    future::or(running, async {
        timer.await;
        Err(format!(
            "The page didn't answer within {} s.",
            wait.as_secs()
        ))
    })
    .await
}

/// A script's answer, `{ok: true, text}` or `{ok: false, error}`, noting
/// the refs it gave.
fn envelope(
    this: &WeakEntity<Browser>,
    raw: &str,
    cx: &mut AsyncWindowContext,
) -> Result<serde_json::Value, String> {
    let envelope: serde_json::Value = serde_json::from_str(raw)
        .map_err(|_| "The page's script answered with something unreadable.".to_owned())?;
    if let Some(given) = envelope["given"].as_u64() {
        this.update(cx, |b, _| b.refs_given = b.refs_given.max(given))
            .map_err(|_| CLOSED)?;
    }
    Ok(envelope)
}

/// Acts on the page, then says where it went if the action navigated.
async fn act(
    this: &WeakEntity<Browser>,
    args: serde_json::Value,
    deadline: Instant,
    cx: &mut AsyncWindowContext,
) -> Answer {
    let state = |b: &Browser| (b.host.url(), b.status.as_deref() == Some(NOT_LOCAL));
    let ((before, refused), stays) = this
        .read_with(cx, |b, _| (state(b), b.stays()))
        .map_err(|_| CLOSED)?;
    let mut text = script(this, &agent(this, args, cx)?, false, deadline, cx).await?;
    cx.background_executor().timer(NAVIGATION_GRACE).await;
    let settled = loaded(this, deadline, cx).await;
    let ((after, refuses), stayed) = this
        .read_with(cx, |b, _| (state(b), b.stays()))
        .map_err(|_| CLOSED)?;
    if let Err(trouble) = settled {
        text.push_str(&format!("\n{trouble}"));
    } else if stayed.0 != stays.0 {
        text.push_str(&format!(
            "\nIt tried to leave the page, which stayed. {}",
            stayed.1
        ));
    } else if refuses && !refused {
        text.push_str(&format!(
            "\nIt tried to leave the page, which stayed. {NOT_LOCAL}"
        ));
    } else if after != before
        && let Some(url) = after
    {
        text.push_str(&format!("\nThe page is now at {url}."));
    }
    Ok(text)
}

/// Captures the page, in view or not, and writes it to a new PNG,
/// answering with its path. Only a page out of view is laid out at `size`
/// or has its animations finished: nothing changes one the user sees.
/// For a chat on a server, it puts the PNG there instead.
async fn screenshot(
    this: &WeakEntity<Browser>,
    size: Option<PageSize>,
    theme: Option<PageTheme>,
    deadline: Instant,
    cx: &mut AsyncWindowContext,
) -> Reply {
    let (in_view, dark) = this
        .update_in(cx, |b, window, _| {
            let in_view = b.allows_look(size, theme)?;
            if in_view {
                return Ok((true, None));
            }
            b.host.stage(size, window);
            // Said again, as the page's process may have started anew.
            let dark = theme.map(is_dark).or(b.host.theme());
            if dark.is_some() {
                b.host.set_theme(dark);
            }
            Ok::<_, String>((false, dark))
        })
        .map_err(|_| CLOSED)??;
    let args = json!({
        "size": size.filter(|_| !in_view).map(<(u32, u32)>::from),
        "inView": in_view,
    });
    let answer = async {
        if let Some(dark) = dark {
            themed(this, dark, deadline, cx).await?;
        }
        script(this, &with(args, SETTLE), false, deadline, cx).await?;
        capture(this, size, theme, deadline, cx).await
    }
    .await;
    if !in_view {
        let _ = this.read_with(cx, |b, _| b.host.unstage());
    }
    answer
}

fn is_dark(theme: PageTheme) -> bool {
    theme == PageTheme::Dark
}

/// Waits until the page out of view sees the theme it was given, which
/// takes the engine a moment, or gives that up.
async fn themed(
    this: &WeakEntity<Browser>,
    dark: bool,
    deadline: Instant,
    cx: &mut AsyncWindowContext,
) -> Result<(), String> {
    const SEES: &str = "return String(matchMedia('(prefers-color-scheme: dark)').matches)";
    let until = deadline.min(Instant::now() + THEME_WAIT);
    loop {
        let sees = run(this, SEES, false, deadline, cx).await?;
        // The page came into view, which ended it.
        let ended = this
            .read_with(cx, |b, _| b.host.theme().is_none())
            .map_err(|_| CLOSED)?;
        if sees == dark.to_string() || ended {
            return Ok(());
        }
        if Instant::now() >= until {
            this.read_with(cx, |b, _| b.host.set_theme(None))
                .map_err(|_| CLOSED)?;
            let theme = if dark { "dark" } else { "light" };
            return Err(format!(
                "The page didn't turn {theme}. Try again, or leave out --theme."
            ));
        }
        cx.background_executor()
            .timer(Duration::from_millis(30))
            .await;
    }
}

/// Captures the page as it is, unless it came into view at another size
/// than `size` or in another theme than `theme`.
async fn capture(
    this: &WeakEntity<Browser>,
    size: Option<PageSize>,
    theme: Option<PageTheme>,
    deadline: Instant,
    cx: &mut AsyncWindowContext,
) -> Reply {
    let mut retries = super::CAPTURE_RETRIES;
    let frame = loop {
        let capture = this
            .update_in(cx, |b, window, _| {
                b.allows_look(size, theme)?;
                Ok::<_, String>(b.host.freeze(window, VIEWPORT))
            })
            .map_err(|_| CLOSED)??;
        let timer = cx
            .background_executor()
            .timer(deadline.saturating_duration_since(Instant::now()));
        let outcome = future::or(capture, async {
            timer.await;
            capture::Freeze::Failed
        })
        .await;
        match outcome {
            capture::Freeze::Ready(frame) => break frame,
            capture::Freeze::Changed
                if retries > 0 && Instant::now() + super::CAPTURE_RETRY_WAIT < deadline =>
            {
                retries -= 1;
                cx.background_executor()
                    .timer(super::CAPTURE_RETRY_WAIT)
                    .await;
            }
            _ => return Err("The page couldn't be captured. Try again.".into()),
        }
    };
    let image = frame.image.clone();
    let (remote, store) = this
        .read_with(cx, |b, cx| (b.server.is_some(), b.takes_files(cx)))
        .map_err(|_| CLOSED)?;
    let saved = cx.background_spawn(async move { save(&image, remote, store) });
    let timer = cx
        .background_executor()
        .timer(deadline.saturating_duration_since(Instant::now()));
    future::or(saved, async {
        timer.await;
        Err(
            "The screenshot didn't reach this server in time. Try again, or read the page with \
             `chasm browser snapshot`."
                .into(),
        )
    })
    .await
}

/// Writes the capture to a new file here, or puts it on the server that
/// `store` is of, for a `remote` chat.
pub(super) fn save(image: &gpui::RenderImage, remote: bool, store: Option<ServerStore>) -> Reply {
    let bytes = capture::png(image)?;
    match store {
        Some(store) => Ok(BrowserReply {
            picture: Some(store.put_picture(&bytes)?),
            ..Default::default()
        }),
        None if remote => Err("The app isn't connected to this server any more.".into()),
        None => match chasm_core::pictures::new_png(&bytes) {
            Ok(path) => Ok(text(path.display().to_string())),
            Err(e) => Err(format!("Cannot write the screenshot: {e}")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_code_is_tried_as_an_expression_then_as_statements() {
        assert_eq!(
            eval_forms("const a = 1;\nconst b = 2;\na + b"),
            [
                "async () => (\nconst a = 1;\nconst b = 2;\na + b\n)",
                "async () => {\nconst a = 1;\nconst b = 2;\n;return (\na + b\n);\n}",
                "async () => {\nconst a = 1;\nconst b = 2;\na + b\n}",
            ]
        );
        assert_eq!(eval_forms("document.title").len(), 2);
        assert_eq!(
            eval_forms("if (x) {\n  y()\n}")[1],
            "async () => {\nif (x) {\n  y()\n;return (\n}\n);\n}"
        );
    }
}
