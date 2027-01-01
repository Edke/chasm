//! The pane beside a chat on the server `build-box`, whose ports a fake
//! forwards.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use chasm_client::tunnel::ForwardError;
use chasm_client::{ConnState, Event as ClientEvent};
use chasm_core::channel::Channel;
use chasm_protocol::{Job, JobOwner, JobRole, Port, ProjectId, WorktreeRef};
use gpui::{Modifiers, TestAppContext, VisualTestContext, point, size};

use super::*;
use crate::fixtures as jobs;
use crate::fixtures::FakeForwards;
use crate::hosts::{HostRegistry, ServerId, ServerRecord};
use crate::resources::Latest;

struct Fixture {
    pane: Entity<Browser>,
    hub: Entity<SyncHub>,
    forwards: Arc<FakeForwards>,
    host: crate::hosts::HostId,
    _home: tempfile::TempDir,
}

fn owner() -> SessionId {
    format!("{:026}", 1).parse().unwrap()
}

fn worktree(path: &str) -> WorktreeRef {
    WorktreeRef {
        project: ProjectId("shop".into()),
        path: path.into(),
    }
}

/// A job in the worktree at `path` that listens on `ports`.
fn job(pid: i32, path: &str, ports: &[u16]) -> Job {
    let mut job = jobs::job(JobOwner::Stray {}, JobRole::Command {}, pid, 1);
    job.worktree = Some(worktree(path));
    job.ports = (ports.iter())
        .map(|&port| Port {
            port,
            web: Some(true),
            named_url: None,
        })
        .collect();
    job
}

/// A pane on a chat in `/shop`, whose server's ports go to the ones
/// `offset` above.
fn fixture(offset: u16, cx: &mut TestAppContext) -> (Fixture, VisualTestContext) {
    let home = tempfile::tempdir().unwrap();
    let id = ServerId::parse("srv").unwrap();
    let forwards = Arc::new(FakeForwards {
        offset,
        ..Default::default()
    });
    let handle = cx.update(|cx| {
        chasm_editor::init(cx);
        bind_keys(cx);
        let registry = HostRegistry::init_offline(cx);
        attachments::init(
            ChannelPaths::new(Channel::parse("dev-server").unwrap(), home.path(), 501),
            cx,
        );
        registry.update(cx, |r, cx| {
            let record = ServerRecord::new(id.clone(), "build-box", "dev@build", "store", "stable");
            let handle = r.attach_remote_offline(record, cx).unwrap();
            r.set_forwards(&id, forwards.clone());
            handle
        })
    });
    let hub = handle.hub().clone();
    let host = handle.id().clone();
    connect(&hub, cx);
    let (pane, mut window_cx) =
        cx.add_window_view(|w, cx| Browser::new_for_host(handle, owner(), w, cx));
    let cx = &mut window_cx;
    pane.update(cx, |b, _| b.worktree = Some(worktree("/shop")));
    cx.run_until_parked_with_frame();
    let fixture = Fixture {
        pane,
        hub,
        forwards,
        host,
        _home: home,
    };
    (fixture, window_cx)
}

fn connect(hub: &Entity<SyncHub>, cx: &mut TestAppContext) {
    let events = vec![
        ClientEvent::DaemonReady,
        ClientEvent::State(ConnState::Ready),
    ];
    hub.update(cx, |h, cx| h.apply_events(events, cx));
}

impl Fixture {
    fn hear(&self, event: Event, cx: &mut VisualTestContext) {
        self.pane.update_in(cx, |b, w, cx| b.hear(event, w, cx));
        cx.run_until_parked_with_frame();
    }

    /// Opens `url` as the address field does, and has it load.
    fn open(&self, url: &str, cx: &mut VisualTestContext) {
        assert!(self.pane.update(cx, |b, cx| b.navigate(url, cx)));
        cx.run_until_parked_with_frame();
        self.load(cx);
    }

    /// What the page says as it loads.
    fn load(&self, cx: &mut VisualTestContext) {
        self.hear(Event::Status(Some(LOADING.into())), cx);
        self.hear(Event::Status(None), cx);
    }

    fn moved(&self, url: &str, sent: bool, cx: &mut VisualTestContext) {
        self.hear(Event::Status(Some(LOADING.into())), cx);
        let url = url.to_owned();
        self.hear(Event::Moved { url, sent }, cx);
    }

    /// The loads since the last call.
    fn loads(&self, cx: &mut VisualTestContext) -> Vec<Option<String>> {
        self.pane.update(cx, |b, _| {
            std::mem::take(&mut b.server.as_mut().unwrap().loads)
        })
    }

    fn page(&self, cx: &VisualTestContext) -> Option<String> {
        self.pane.read_with(cx, |b, _| b.page.clone())
    }

    /// The error, status and notice, and what is said of the server.
    fn said(&self, cx: &VisualTestContext) -> String {
        self.pane.read_with(cx, |b, cx| {
            [
                b.error.clone(),
                b.status.clone(),
                b.notice.clone(),
                b.away(cx),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n")
        })
    }

    fn listen(&self, jobs: Vec<Job>, cx: &mut VisualTestContext) {
        self.pane.update(cx, |b, cx| {
            let latest = Latest {
                jobs: Some(std::rc::Rc::new(jobs::jobs_snapshot(jobs, None))),
                ..Latest::for_host(&self.host, cx)
                    .cloned()
                    .unwrap_or_default()
            };
            Latest::set_for_host(&self.host, latest, cx);
            b.follow(cx);
            cx.notify();
        });
        cx.run_until_parked_with_frame();
    }

    fn forwarded(&self) -> Vec<u16> {
        let mut ports: Vec<u16> = (self.forwards.forwarded.lock().unwrap().iter())
            .map(|f| f.remote)
            .collect();
        ports.sort();
        ports
    }

    fn silence(&self, ports: &[u16]) {
        *self.forwards.silent.lock().unwrap() = ports.to_vec();
    }

    /// The server goes away; with `broken`, so does the connection its
    /// ports go through.
    fn leave(&self, broken: bool, cx: &mut VisualTestContext) {
        if broken {
            *self.forwards.fails.lock().unwrap() =
                Some(ForwardError::Unreachable("timed out".into()));
        }
        let events = vec![ClientEvent::State(ConnState::Disconnected)];
        self.hub.update(cx, |h, cx| h.apply_events(events, cx));
        self.follow(cx);
    }

    fn come_back(&self, cx: &mut VisualTestContext) {
        let broken = self.forwards.fails.lock().unwrap().take().is_some();
        if broken {
            self.forwards.connections.fetch_add(1, Ordering::Relaxed);
        }
        let events = vec![
            ClientEvent::DaemonReady,
            ClientEvent::State(ConnState::Ready),
        ];
        self.hub.update(cx, |h, cx| h.apply_events(events, cx));
        self.follow(cx);
    }

    fn follow(&self, cx: &mut VisualTestContext) {
        self.pane.update(cx, |b, cx| b.follow(cx));
        cx.run_until_parked_with_frame();
    }
}

fn at(url: &str) -> Option<String> {
    Some(url.to_owned())
}

#[gpui::test]
fn an_address_opens_from_its_port_here_and_reads_as_the_server_s(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    f.open("localhost:5173/a?b=c", cx);
    assert_eq!(f.loads(cx), [at("http://localhost:5173/a?b=c")]);
    assert_eq!(f.page(cx).as_deref(), Some("localhost:5173/a?b=c"));
    assert_eq!(f.said(cx), "", "the same number needs no word");
    assert!(cx.debug_bounds("browser-server").is_some());
    f.pane.update(cx, |b, cx| b.reload(cx));
    cx.run_until_parked_with_frame();
    assert_eq!(f.loads(cx), [None]);
}

#[gpui::test]
fn a_port_taken_here_is_told_and_the_address_stays_the_server_s(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    f.listen(vec![job(1, "/shop", &[5173, 3000])], cx);
    f.open("localhost:5173/a", cx);
    assert_eq!(f.loads(cx), [at("http://localhost:5174/a")]);
    assert_eq!(f.page(cx).as_deref(), Some("localhost:5173/a"));
    let said = f.said(cx);
    assert!(said.contains("Port 5173 isn't free"), "{said}");
    assert!(
        said.contains("the page loads from localhost:5174"),
        "{said}"
    );
    assert!(
        said.contains("calls to localhost:3000 are blocked"),
        "{said}"
    );
}

#[gpui::test]
fn only_the_server_s_own_addresses_open(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    assert!(
        !f.pane
            .update(cx, |b, cx| b.navigate("https://example.com", cx))
    );
    cx.run_until_parked_with_frame();
    let said = f.said(cx);
    assert!(said.contains("Enter an address on build-box"), "{said}");
    assert!(f.loads(cx).is_empty());
    assert!(f.forwarded().is_empty());
}

#[gpui::test]
fn nothing_listening_is_told_with_the_server_s_name(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    f.silence(&[5173]);
    f.pane.update(cx, |b, cx| b.navigate("localhost:5173", cx));
    cx.run_until_parked_with_frame();
    assert_eq!(f.said(cx), "Nothing listens on port 5173 on build-box.");
    assert!(f.loads(cx).is_empty());
    // Reload tries it again.
    f.silence(&[]);
    f.pane.update(cx, |b, cx| b.reload(cx));
    cx.run_until_parked_with_frame();
    assert_eq!(f.loads(cx), [at("http://localhost:5173/")]);
}

#[gpui::test]
fn the_worktree_s_ports_are_forwarded_with_the_page(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    let shop = |ports: &[u16]| vec![job(1, "/shop", ports), job(2, "/other", &[8000])];
    f.listen(shop(&[5173, 3000]), cx);
    f.open("localhost:5173", cx);
    assert_eq!(f.forwarded(), [3000, 5173]);
    f.listen(shop(&[5173, 3000, 4000]), cx);
    assert_eq!(f.forwarded(), [3000, 4000, 5173], "a new one as it appears");
    // One the user stops stays stopped.
    f.forwards
        .forwarded
        .lock()
        .unwrap()
        .retain(|f| f.remote != 3000);
    f.follow(cx);
    f.listen(shop(&[5173, 3000, 4000, 4001]), cx);
    assert_eq!(f.forwarded(), [4000, 4001, 5173]);
    assert_eq!(f.loads(cx).len(), 1, "the page stays as it is");
}

#[gpui::test]
fn a_page_that_moves_to_another_port_goes_on_there(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    f.open("localhost:5173", cx);
    f.loads(cx);
    f.moved("http://localhost:3000/login?next=%2F", false, cx);
    assert_eq!(f.loads(cx), [at("http://localhost:3001/login?next=%2F")]);
    f.load(cx);
    assert_eq!(f.page(cx).as_deref(), Some("localhost:3000/login?next=%2F"));
    // It was told where the first page is by that one's port here.
    f.moved("http://localhost:5174/back", false, cx);
    assert_eq!(f.loads(cx), [at("http://localhost:5174/back")]);
    f.load(cx);
    assert_eq!(f.page(cx).as_deref(), Some("localhost:5173/back"));
}

#[gpui::test]
fn a_page_stays_when_nothing_listens_where_it_goes(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    f.open("localhost:5173", cx);
    f.loads(cx);
    f.silence(&[3000]);
    f.moved("http://localhost:3000/login", false, cx);
    assert_eq!(f.said(cx), "Nothing listens on port 3000 on build-box.");
    assert!(f.loads(cx).is_empty());
    assert!(f.pane.read_with(cx, |b, _| b.loaded));
    assert_eq!(f.page(cx).as_deref(), Some("localhost:5173"));
}

#[gpui::test]
fn a_form_s_content_isn_t_dropped_silently(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    f.open("localhost:5173", cx);
    f.loads(cx);
    f.moved("http://localhost:3000/login", true, cx);
    assert!(f.said(cx).contains("send it again"), "{}", f.said(cx));
    assert!(f.loads(cx).is_empty());
    assert_eq!(f.forwarded(), [3000, 5173]);
}

#[gpui::test]
fn new_windows_on_the_server_open_in_the_pane(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    f.open("localhost:5173", cx);
    f.loads(cx);
    f.hear(Event::Open("http://localhost:5174/next".into()), cx);
    assert_eq!(f.loads(cx), [at("http://localhost:5174/next")]);
    assert_eq!(f.page(cx).as_deref(), Some("localhost:5173/next"));
    assert_eq!(cx.platform().opened_url(), None);
}

#[gpui::test]
fn a_page_loads_once_more_after_the_server_was_away(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    f.open("localhost:5173/a", cx);
    f.loads(cx);
    f.leave(true, cx);
    assert!(f.said(cx).contains("Reconnecting to build-box…"));
    // WebKit's own word for it isn't shown.
    f.hear(Event::Status(Some(server::CANNOT_LOAD.into())), cx);
    assert!(!f.said(cx).contains(server::CANNOT_LOAD), "{}", f.said(cx));
    cx.advance_clock(Duration::from_secs(10));
    cx.run_until_parked_with_frame();
    assert!(f.loads(cx).is_empty());

    f.come_back(cx);
    assert_eq!(f.loads(cx).len(), 1);
    f.load(cx);
    assert!(!f.said(cx).contains("Reconnecting"));
    assert_eq!(f.page(cx).as_deref(), Some("localhost:5173/a"));
    for _ in 0..3 {
        f.follow(cx);
    }
    cx.advance_clock(Duration::from_secs(10));
    cx.run_until_parked_with_frame();
    assert!(f.loads(cx).is_empty(), "once");
}

#[gpui::test]
fn a_page_whose_connection_held_goes_on(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    f.open("localhost:5173", cx);
    f.loads(cx);
    f.leave(false, cx);
    assert!(f.said(cx).contains("Reconnecting to build-box…"));
    f.come_back(cx);
    assert!(f.loads(cx).is_empty());
    assert_eq!(f.said(cx), "");
}

#[gpui::test]
fn an_address_opened_while_the_server_is_away_opens_on_its_return(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    f.leave(true, cx);
    f.pane
        .update(cx, |b, cx| b.navigate("localhost:5173/a", cx));
    cx.run_until_parked_with_frame();
    assert!(f.said(cx).contains("Reconnecting to build-box…"));
    assert!(f.loads(cx).is_empty());
    f.come_back(cx);
    assert_eq!(f.loads(cx), [at("http://localhost:5173/a")]);
}

#[gpui::test]
fn a_load_that_fails_is_tried_once_more(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    f.pane.update(cx, |b, cx| b.navigate("localhost:5173", cx));
    cx.run_until_parked_with_frame();
    assert_eq!(f.loads(cx).len(), 1);
    let fail = || Event::Status(Some(server::CANNOT_LOAD.into()));
    f.hear(fail(), cx);
    assert_eq!(f.loads(cx).len(), 1);
    f.hear(fail(), cx);
    assert!(f.loads(cx).is_empty());
    assert_eq!(f.said(cx), server::CANNOT_LOAD);
}

#[gpui::test]
fn notes_name_the_server_s_address_and_their_pictures_go_there(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    f.open("localhost:5173/usage", cx);
    let layout = br#"{"width":600,"height":400,"elements":[]}"#;
    let frame = Frame::new(600, 400, vec![255; 600 * 400 * 4], layout).unwrap();
    f.pane.update(cx, |b, cx| {
        b.mode = Mode::Frozen {
            frame,
            size: size(px(600.), px(400.)),
            drag: None,
            crop: None,
        };
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    let origin = f.pane.read_with(cx, |b, _| b.bounds.get().origin);
    let (from, to) = (point(px(10.), px(10.)), point(px(160.), px(80.)));
    // One kept, and the open one with it, as only several name their page.
    for send in [chasm_editor::secondary!("enter"), "alt-enter"] {
        cx.simulate_mouse_down(origin + from, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(origin + to, MouseButton::Left, Modifiers::none());
        cx.simulate_keystrokes("f i x");
        cx.simulate_keystrokes(send);
        cx.run_until_parked_with_frame();
    }
    let attached = f.forwards.attached.lock().unwrap().clone();
    assert_eq!(attached.len(), 2, "{}", f.said(cx));
    assert!(attached.iter().all(|a| a.starts_with(b"\x89PNG")));
    let sent = f.hub.read_with(cx, |h, _| format!("{:?}", h.acted()));
    assert!(sent.contains("2 notes on localhost:5173/usage"), "{sent}");
    assert!(!sent.contains(":5174"), "{sent}");
}

impl Fixture {
    /// The answer to an agent's `command`.
    fn ask(
        &self,
        command: chasm_protocol::BrowserCommand,
        cx: &mut VisualTestContext,
    ) -> Result<chasm_protocol::BrowserReply, String> {
        (self.pane).update_in(cx, |b, w, cx| b.agent_call(1, command, w, cx));
        cx.run_until_parked_with_frame();
        let answered = self.hub.update(cx, |h, _| h.browser_replies.pop());
        answered.expect("an answer").1
    }
}

const RELOAD: chasm_protocol::BrowserCommand = chasm_protocol::BrowserCommand::Reload {};
const SNAPSHOT: chasm_protocol::BrowserCommand = chasm_protocol::BrowserCommand::Snapshot {};

#[gpui::test]
fn an_agent_s_page_loads_through_the_server_s_port(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    let url = "http://localhost:5173/a".to_owned().try_into().unwrap();
    f.pane.update(cx, |b, cx| b.request(Some(url), None, cx));
    f.pane
        .update_in(cx, |b, w, cx| b.agent_call(1, SNAPSHOT, w, cx));
    cx.run_until_parked_with_frame();
    assert_eq!(f.loads(cx), [at("http://localhost:5174/a")]);
    let answered = f.hub.read_with(cx, |h, _| h.browser_replies.len());
    assert_eq!(answered, 0, "it waits for the page");
}

#[gpui::test]
fn an_agent_can_open_another_page_after_the_first_moved_on(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    let ask = |url: &str, cx: &mut VisualTestContext| {
        let url = url.to_owned().try_into().unwrap();
        f.pane.update(cx, |b, cx| {
            b.request(Some(url), None, cx);
            b.pending.take().is_some()
        })
    };
    f.open("localhost:5173", cx);
    f.moved("http://localhost:3000/login", false, cx);
    f.load(cx);
    assert_eq!(f.page(cx).as_deref(), Some("localhost:3000/login"));
    assert!(ask("http://localhost:5173/", cx));
    // An address being typed is left alone.
    f.pane.update(cx, |b, cx| {
        b.address.update(cx, |e, cx| e.set_text("localhost:9", cx))
    });
    assert!(!ask("http://localhost:5173/", cx));
}

#[gpui::test]
fn an_agent_is_told_what_keeps_a_page_from_opening(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    assert!(f.ask(SNAPSHOT, cx).unwrap_err().contains("no page yet"));
    f.silence(&[5173]);
    f.pane.update(cx, |b, cx| b.navigate("localhost:5173", cx));
    cx.run_until_parked_with_frame();
    let told = f.ask(SNAPSHOT, cx).unwrap_err();
    assert!(told.contains("Nothing listens on port 5173"), "{told}");
}

#[gpui::test]
fn an_agent_sees_only_the_server_s_addresses(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    f.listen(vec![job(1, "/shop", &[5173, 3000])], cx);
    f.open("localhost:5173/a", cx);
    let there = |cx: &mut VisualTestContext| {
        f.pane.read_with(cx, |b, _| {
            b.text_there("App@http://localhost:5174/src/App.tsx:1:2")
        })
    };
    assert_eq!(there(cx), "App@http://localhost:5173/src/App.tsx:1:2");
    let blocked = f
        .pane
        .read_with(cx, |b, _| b.server.as_ref().unwrap().blocked());
    let blocked = blocked.unwrap();
    assert!(blocked.contains("Port 3000 isn't free"), "{blocked}");
    assert!(!blocked.contains("5173"), "{blocked}");

    // What the page did while the agent acted.
    f.pane.update(cx, |b, _| b.agent_calls = 1);
    f.hear(Event::Open("http://shop.localhost:5174/x".into()), cx);
    f.pane.update(cx, |b, _| b.agent_calls = 0);
    f.silence(&[5173]);
    f.pane.update(cx, |b, cx| b.navigate("localhost:5173", cx));
    cx.run_until_parked_with_frame();
    let told = f.ask(SNAPSHOT, cx).unwrap_err();
    assert!(
        told.contains("asked to open http://shop.localhost:5173/x"),
        "{told}"
    );
    assert!(!told.contains("5174"), "{told}");

    // Once the port isn't forwarded any more.
    f.forwards.forwarded.lock().unwrap().clear();
    f.follow(cx);
    assert_eq!(there(cx), "App@http://localhost:5173/src/App.tsx:1:2");
}

#[gpui::test]
fn an_agent_s_screenshot_goes_to_the_server(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    let layout = br#"{"width":2,"height":1}"#;
    let frame = Frame::new(2, 1, vec![255; 8], layout).unwrap();
    let store = |cx: &mut VisualTestContext| f.pane.read_with(cx, |b, cx| b.takes_files(cx));
    let reply = agent::save(&frame.image, true, store(cx)).unwrap();
    let sent = f.forwards.pictures.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].starts_with(b"\x89PNG"));
    assert_eq!(
        reply.picture,
        Some(chasm_core::attachments::id_of(&sent[0]))
    );
    assert_eq!(reply.text, "");
    assert!(f.forwards.attached.lock().unwrap().is_empty());

    f.forwards.outdated.store(true, Ordering::Relaxed);
    let told = agent::save(&frame.image, true, store(cx)).unwrap_err();
    assert!(told.contains("too old"), "{told}");
    assert!(agent::save(&frame.image, true, None).is_err());

    // For a chat here it is a file here.
    let reply = agent::save(&frame.image, false, None).unwrap();
    let bytes = std::fs::read(&reply.text).unwrap();
    std::fs::remove_file(&reply.text).unwrap();
    assert_eq!(bytes, sent[0]);
    assert_eq!(reply.picture, None);
}

#[gpui::test]
fn an_agent_s_reload_waits_for_the_page(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    f.open("localhost:5173/a", cx);
    f.loads(cx);
    f.pane
        .update_in(cx, |b, w, cx| b.agent_call(1, RELOAD, w, cx));
    cx.run_until_parked_with_frame();
    assert_eq!(f.loads(cx), [None]);
    f.load(cx);
    cx.advance_clock(Duration::from_millis(200));
    cx.run_until_parked_with_frame();
    let answered = f.hub.update(cx, |h, _| h.browser_replies.pop());
    assert!(answered.unwrap().1.unwrap().text.starts_with("Reloaded"));
}

const SHOWS: &str = r#"{"ok":true,"shows":true,"complete":true}"#;
const SHOWS_NOT: &str = r#"{"ok":true,"shows":false,"complete":true}"#;
/// As of a new page that has only begun to load.
const EMPTY: &str = r#"{"ok":true,"shows":false,"complete":false}"#;

impl Fixture {
    /// Starts to wait as call `call`.
    fn wait(&self, call: u64, gone: bool, limit_ms: u32, cx: &mut VisualTestContext) {
        let what = chasm_protocol::PageSight::Text {
            text: "Saved".into(),
        };
        let command = chasm_protocol::BrowserCommand::Wait {
            what,
            gone,
            limit_ms,
        };
        (self.pane).update_in(cx, |b, w, cx| b.agent_call(call, command, w, cx));
        cx.run_until_parked_with_frame();
    }

    fn sight(&self, sight: &'static str, cx: &mut VisualTestContext) {
        self.pane.update(cx, |b, _| b.sight = Some(sight));
        cx.advance_clock(Duration::from_secs(1));
        cx.run_until_parked_with_frame();
    }

    /// The calls answered since last asked.
    fn answers(&self, cx: &mut VisualTestContext) -> Vec<(u64, Result<String, String>)> {
        let replies = self
            .hub
            .update(cx, |h, _| std::mem::take(&mut h.browser_replies));
        (replies.into_iter())
            .map(|(call, answer)| (call, answer.map(|reply| reply.text)))
            .collect()
    }
}

#[gpui::test]
fn an_agent_s_wait_goes_on_until_the_page_shows_it(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    f.open("localhost:5173", cx);
    f.sight(SHOWS_NOT, cx);
    f.wait(1, false, 60_000, cx);
    f.wait(2, true, 60_000, cx);
    let said = |text: &str| Ok(text.to_owned());
    assert_eq!(
        f.answers(cx),
        [(2, said("Waited.\nExpected \"Saved\" gone: yes."))],
        "it isn't there already, and the other wait doesn't hold it up"
    );
    // A page on its way elsewhere may still answer for the last one.
    f.hear(Event::Status(Some(LOADING.into())), cx);
    f.sight(SHOWS, cx);
    assert_eq!(f.answers(cx), []);
    f.hear(Event::Status(None), cx);
    f.sight(SHOWS, cx);
    assert_eq!(
        f.answers(cx),
        [(1, said("Waited.\nExpected \"Saved\": yes."))]
    );

    // Nor is all gone from a page that has only begun.
    f.wait(3, true, 60_000, cx);
    f.sight(EMPTY, cx);
    assert_eq!(f.answers(cx), []);
    f.sight(SHOWS_NOT, cx);
    assert_eq!(f.answers(cx).len(), 1);
    assert_eq!(f.pane.read_with(cx, |b, _| b.agent_calls), 0);
}

#[gpui::test]
fn an_agent_s_wait_that_can_t_or_doesn_t_come_says_why(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    f.open("localhost:5173", cx);
    let told = |sight, gone, limit_ms, cx: &mut VisualTestContext| {
        f.sight(sight, cx);
        f.wait(1, gone, limit_ms, cx);
        let mut answers = f.answers(cx);
        assert_eq!(answers.len(), 1, "{sight}");
        answers.remove(0).1.unwrap_err()
    };
    assert_eq!(
        told(SHOWS_NOT, false, 0, cx),
        "It didn't come within 0 s.\nExpected \"Saved\": no."
    );
    assert_eq!(
        told(SHOWS, true, 0, cx),
        "It didn't come within 0 s.\nExpected \"Saved\" gone: no."
    );
    let refused = r#"{"ok":false,"error":"p[ is no selector"}"#;
    assert_eq!(told(refused, false, 60_000, cx), "p[ is no selector");
    let lost = r#"{"ok":true,"shows":false,"complete":true,"lost":true}"#;
    assert!(told(lost, false, 60_000, cx).contains("not on the page any more"));

    f.hear(Event::Status(Some("It refused.".into())), cx);
    let trouble = told(SHOWS, false, 0, cx);
    assert!(
        trouble.contains("The page didn't load: It refused."),
        "{trouble}"
    );
}

#[gpui::test]
fn an_agent_s_wait_ends_with_its_caller_or_the_pane(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;
    f.open("localhost:5173", cx);
    f.sight(SHOWS_NOT, cx);
    for call in [1, 2] {
        f.wait(call, false, 60_000, cx);
    }
    f.pane.update(cx, |b, _| b.waits.remove(&1));
    cx.run_until_parked_with_frame();
    let answered: Vec<_> = f.answers(cx).into_iter().map(|(call, _)| call).collect();
    assert_eq!(answered, [1]);
    // As the pane does when it closes.
    f.pane.update(cx, |b, _| b.waits.clear());
    cx.run_until_parked_with_frame();
    assert_eq!(f.answers(cx), [(2, Err("The browser closed.".into()))]);
}

impl Fixture {
    /// The page's document is new, and calls `ports`.
    fn calls(&self, ports: &[u16], cx: &mut VisualTestContext) {
        self.hear(Event::Called(0), cx);
        for &port in ports {
            self.hear(Event::Called(port), cx);
        }
    }

    fn offered(&self, cx: &VisualTestContext) -> Vec<u16> {
        (self.pane).read_with(cx, |b, _| b.server.as_ref().unwrap().offered())
    }

    fn click_forward(&self, cx: &mut VisualTestContext) {
        let button = cx.debug_bounds("browser-forward-ports").unwrap();
        cx.simulate_click(button.center(), Modifiers::none());
        cx.run_until_parked_with_frame();
    }
}

#[gpui::test]
fn a_port_the_page_couldn_t_reach_is_forwarded_only_on_a_click(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    f.open("localhost:5173", cx);
    f.loads(cx);
    f.calls(&[5173, 8000, 8000], cx);
    assert_eq!(f.offered(cx), [8000]);
    assert_eq!(f.forwarded(), [5173], "a call forwards nothing");
    f.click_forward(cx);
    assert_eq!(f.forwarded(), [5173, 8000]);
    assert_eq!(f.loads(cx), [None], "the page loads again");
    f.calls(&[5173, 8000], cx);
    f.load(cx);
    assert!(f.offered(cx).is_empty());
    assert!(cx.debug_bounds("browser-forward-ports").is_none());
    assert_eq!(f.said(cx), "");
}

#[gpui::test]
fn a_page_that_calls_many_ports_gets_a_few_offered_at_once(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    f.open("localhost:5173", cx);
    f.calls(&(9000..9100).collect::<Vec<_>>(), cx);
    assert_eq!(f.offered(cx), [9000, 9001, 9002]);
    f.click_forward(cx);
    assert_eq!(f.forwarded(), [5173, 9000, 9001, 9002]);
}

#[gpui::test]
fn a_port_that_didn_t_open_is_told_once_the_page_has_the_others(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    f.silence(&[8001]);
    f.open("localhost:5173", cx);
    f.loads(cx);
    f.calls(&[8000, 8001], cx);
    f.click_forward(cx);
    assert_eq!(f.loads(cx), [None]);
    f.calls(&[8000, 8001], cx);
    f.load(cx);
    assert_eq!(f.said(cx), "Nothing listens on port 8001 on build-box.");
    assert_eq!(f.offered(cx), [8001]);
}

#[gpui::test]
fn opening_an_empty_server_browser_loads_its_sole_worktree_server(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(0, cx);
    let cx = &mut cx;
    f.listen(
        vec![job(10, "/shop", &[4387]), job(11, "/other", &[8000])],
        cx,
    );
    f.pane.update_in(cx, |b, w, cx| b.open_or_focus(w, cx));
    cx.run_until_parked_with_frame();
    assert_eq!(f.page(cx).as_deref(), Some("localhost:4387"));
    assert_eq!(f.forwarded(), [4387]);
    assert!(!cx.update(|w, cx| f.pane.read(cx).address.focus_handle(cx).is_focused(w)));
}

#[gpui::test]
fn open_external_uses_forwarded_local_port_and_disables_when_unavailable(cx: &mut TestAppContext) {
    let (f, mut cx) = fixture(1, cx);
    let cx = &mut cx;

    assert_eq!(f.pane.read_with(cx, |b, _| b.external_url()), None);

    // Server port 5173 is forwarded to local port 5174.
    f.open("localhost:5173/app?a=1", cx);
    assert_eq!(
        f.pane.read_with(cx, |b, _| b.external_url()).as_deref(),
        Some("http://localhost:5174/app?a=1")
    );
    let bounds = cx
        .debug_bounds("browser-open-external")
        .expect("open-external button shown");
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked_with_frame();
    assert_eq!(
        cx.platform().opened_url().as_deref(),
        Some("http://localhost:5174/app?a=1")
    );

    // In-page navigation on the forwarded port keeps the local forwarded URL.
    assert_eq!(
        f.pane
            .read_with(cx, |b, _| {
                b.server
                    .as_ref()
                    .unwrap()
                    .external_url(Some("http://localhost:5174/app/next#s".into()))
            })
            .as_deref(),
        Some("http://localhost:5174/app/next#s")
    );

    // Once the port forward is gone, the system browser can no longer open it.
    f.forwards.forwarded.lock().unwrap().clear();
    f.follow(cx);
    assert_eq!(f.pane.read_with(cx, |b, _| b.external_url()), None);
}
