//! Automations: runs that fall due, are missed, overlap and wait, what
//! comes of them, and a chasmd that dies on the way, against a real chasmd
//! with a clock the tests move and fake-claude agents.

use crate::support;

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chasm_client::ctl::Request as Ctl;
use chasm_client::{TopicHandle, View};
use chasm_model::{AgentMode, Harness, ItemBody, RunState, SessionId, TurnState};
use chasm_protocol::{
    ActResult, Action, AutomationChange, AutomationDetail, AutomationId, AutomationLate,
    AutomationNoticeKind, AutomationOutcome, AutomationPause, AutomationPlace, AutomationRow,
    AutomationRunId, AutomationRunRef, Created, FetchBody, FetchReq, NewAutomation, ProjectId,
    Rejection, Repeat, ReportKind, Row, SendMode, SessionRole, Topic, WakeupCadence,
};
use support::app::App;
use support::live::Live;
use support::wait_until;

pub(crate) const MINUTE: i64 = 60_000;
pub(crate) const DAY: i64 = 24 * 60 * MINUTE;
/// Within this chasmd would have ended a run that is over.
const SETTLED: Duration = Duration::from_millis(400);

pub(crate) struct Rig {
    pub(crate) live: Live,
    pub(crate) app: App,
    pub(crate) index: TopicHandle,
    pub(crate) project: ProjectId,
    pub(crate) dir: PathBuf,
    ahead: i64,
}

impl Rig {
    pub(crate) fn new() -> Self {
        Self::with(|home| {
            fs::create_dir(home.join("work")).unwrap();
            Vec::new()
        })
    }

    /// `make` makes the project `work` in the home directory it is given,
    /// and says what chasmd's environment has besides.
    pub(crate) fn with(make: impl FnOnce(&Path) -> Vec<(&'static str, OsString)>) -> Self {
        Self::start(None, make)
    }

    /// [`Self::new`] with a chasmd that dies at `point`.
    fn dying(point: &'static str) -> Self {
        Self::start(Some(point), |home| {
            fs::create_dir(home.join("work")).unwrap();
            Vec::new()
        })
    }

    pub(crate) fn start(
        dies_at: Option<&'static str>,
        make: impl FnOnce(&Path) -> Vec<(&'static str, OsString)>,
    ) -> Self {
        let vars = [
            ("CHASM_TEST_SCHEDULE_MS", "50"),
            ("CHASM_TEST_WAKE_GRACE_MS", "300"),
        ];
        let mut live = Live::unstarted(&["### respond\n"; 12], &vars);
        live.os_vars.push((
            chasm_core::clock::TEST_SHIFT_ENV,
            live.env.home.path().join("shift").into_os_string(),
        ));
        let home = fs::canonicalize(live.env.home.path()).unwrap();
        live.os_vars.extend(make(&home));
        live.vars
            .extend(dies_at.map(|point| ("CHASM_TEST_KILL_AT", point)));
        live.start();
        let dir = home.join("work");
        let mut app = App::new(&live);
        let index = app.subscribe(Topic::Index {});
        let project = match app.act(Action::OpenProject {
            path: dir.to_str().unwrap().into(),
        }) {
            ActResult::Done {
                created: Some(Created::Project { project, .. }),
                ..
            } => project,
            other => panic!("{other:?}"),
        };
        Self {
            live,
            app,
            index,
            project,
            dir,
            ahead: 0,
        }
    }

    /// Moves the clock on by `ms`, as a sleep does.
    pub(crate) fn sleep(&mut self, ms: i64) {
        self.ahead += ms;
        let next = self.live.env.home.path().join("shift.next");
        fs::write(&next, self.ahead.to_string()).unwrap();
        fs::rename(next, self.live.env.home.path().join("shift")).unwrap();
        // Until then chasmd may go by the time it last read.
        std::thread::sleep(chasm_core::clock::REREAD);
    }

    /// Has chasmd start again after `down` ran while it was dead.
    pub(crate) fn restart(&mut self, down: impl FnOnce(&mut Self)) {
        self.live.kill9();
        self.back(down);
    }

    pub(crate) fn back(&mut self, down: impl FnOnce(&mut Self)) {
        down(self);
        // The one before goes first, or chasmd counts it as an app that
        // left just now.
        self.app = App::new(&self.live);
        self.live.start();
        self.index = self.app.subscribe(Topic::Index {});
    }

    pub(crate) fn new_automation(&self, prompt: &str) -> NewAutomation {
        NewAutomation {
            name: "Night check".into(),
            prompt: prompt.into(),
            project: self.project.clone(),
            place: AutomationPlace::Checkout,
            // From now, so no test depends on the time it runs at.
            repeat: Repeat::Every {
                every_ms: DAY as u64,
            },
            harness: Harness::Claude,
            mode: None,
            model: None,
            effort: None,
            paused: false,
            made_in: None,
        }
    }

    #[track_caller]
    pub(crate) fn add(&mut self, prompt: &str) -> AutomationId {
        let automation = Box::new(self.new_automation(prompt));
        match self.app.act(Action::AddAutomation { automation }) {
            ActResult::Done {
                created: Some(Created::Automation { automation }),
                ..
            } => automation.id,
            other => panic!("{other:?}"),
        }
    }

    /// A prompt whose turn goes on until [`Self::finish`].
    pub(crate) fn held(&self) -> String {
        format!(
            "run while [ -d '{}' ] && [ ! -e '{}' ]; do sleep 0.02; done",
            self.dir.display(),
            self.dir.join("go").display()
        )
    }

    /// An agent that `session`'s prompted with `text`, at work on it.
    #[track_caller]
    fn worker(&mut self, session: SessionId, text: String) -> SessionId {
        let worker = match self.app.act(Action::NewSession {
            parent: Some(session),
            harness: Harness::Claude,
            cwd: self.dir.to_str().unwrap().into(),
            resume: None,
            fork: false,
            ask_approvals: false,
            model: None,
            effort: None,
            mode: None,
            last_picked: false,
        }) {
            ActResult::Done {
                created: Some(Created::Session { session, .. }),
                ..
            } => session,
            other => panic!("{other:?}"),
        };
        self.done(Action::Send {
            session: worker,
            text,
            attachments: Vec::new(),
            mode: SendMode::Queue,
            consumes_draft_rev: None,
            from: Some(session),
            no_report: false,
        });
        let live = &self.live;
        wait_until("the worker's turn", || {
            matches!(
                live.live_state(&worker.to_string()).turn,
                TurnState::Running { .. }
            )
        });
        worker
    }

    pub(crate) fn wake_up(&mut self, session: SessionId) {
        let now = support::live::now_ns() as i64 / 1_000_000 + self.ahead;
        self.done(Action::AddWakeup {
            session,
            prompt: "done".into(),
            name: None,
            cadence: WakeupCadence::At {
                at_ms: now + 10 * MINUTE,
            },
            expires_in_ms: None,
            max_runs: None,
            from: Some(session),
        });
    }

    fn kill_agent(&self, session: SessionId) {
        let child = self.live.dir(&session.to_string(), "1").join("child.json");
        let child: serde_json::Value = serde_json::from_slice(&fs::read(child).unwrap()).unwrap();
        // SAFETY: a signal to the fake agent this test started.
        unsafe { libc::kill(child["pid"].as_i64().unwrap() as i32, libc::SIGKILL) };
    }

    #[track_caller]
    fn turn_ended(&self, session: SessionId) {
        wait_until("the turn to end", || {
            let now = self.live.live_state(&session.to_string());
            matches!(now.turn, TurnState::Idle {}) && now.last_turn_end.is_some()
        });
    }

    pub(crate) fn finish(&self) {
        fs::write(self.dir.join("go"), "").unwrap();
    }

    #[track_caller]
    pub(crate) fn done(&mut self, action: Action) {
        let result = self.app.act(action);
        assert!(
            matches!(result, ActResult::Done { .. }),
            "{result:?}\n{}",
            self.live.log()
        );
    }

    #[track_caller]
    pub(crate) fn refused(&mut self, action: Action) -> Rejection {
        match self.app.act(action) {
            ActResult::Rejected { reason } => reason,
            other => panic!("{other:?}"),
        }
    }

    pub(crate) fn detail(&mut self, id: &AutomationId) -> Option<AutomationDetail> {
        match self.app.fetch(FetchReq::Automation {
            automation: id.clone(),
            before: None,
            limit: 50,
        }) {
            Ok(FetchBody::Automation { automation }) => Some(*automation),
            Err(_) => None,
            Ok(other) => panic!("{other:?}"),
        }
    }

    #[track_caller]
    pub(crate) fn until(
        &mut self,
        what: &str,
        id: &AutomationId,
        cond: impl Fn(&AutomationDetail) -> bool,
    ) -> AutomationDetail {
        let mut last = None;
        for _ in 0..1000 {
            last = self.detail(id);
            if let Some(detail) = last.take_if(|d| cond(d)) {
                return detail;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("no {what}: {last:#?}\n{}", self.live.log());
    }

    /// Waits for the automation's `n`th run to be going, and its chat to
    /// run a turn.
    #[track_caller]
    pub(crate) fn going(&mut self, id: &AutomationId, n: usize) -> SessionId {
        let detail = self.until("run", id, |d| {
            d.runs.len() == n && d.runs[0].session.is_some()
        });
        let session = detail.runs[0].session.unwrap();
        let live = &self.live;
        wait_until("its turn", || {
            matches!(
                live.live_state(&session.to_string()).turn,
                TurnState::Running { .. }
            )
        });
        session
    }

    #[track_caller]
    pub(crate) fn ended(&mut self, id: &AutomationId, n: usize) -> AutomationDetail {
        self.until("end of the run", id, |d| {
            d.runs.len() == n && d.runs[0].outcome.is_some()
        })
    }

    pub(crate) fn report(&mut self, session: SessionId, kind: ReportKind, text: &str) {
        self.done(Action::ReportAutomation {
            session,
            kind,
            text: text.into(),
        });
    }

    pub(crate) fn row(&self, id: &AutomationId) -> Option<AutomationRow> {
        let View::Index(rows) = &self.app.store.get(self.index)?.view else {
            return None;
        };
        rows.values().find_map(|r| match r {
            Row::Automation(a) if a.id == *id => Some((**a).clone()),
            _ => None,
        })
    }

    pub(crate) fn say(&mut self, session: SessionId, text: &str) {
        self.done(prompt(session, text));
    }

    /// Prompts a chasmd that dies of it, maybe before its answer is sent.
    pub(crate) fn last_words(&mut self, session: SessionId, text: &str) {
        let id = chasm_client::new_action_id();
        self.app.client.act_with_id(id, prompt(session, text));
        self.live.wait_exit();
    }

    /// The first prompt `session`'s agent got.
    pub(crate) fn told(&self, session: SessionId) -> String {
        (self.live.timeline(&session.to_string()).into_iter())
            .find_map(|(_, item)| match item.body {
                ItemBody::UserMessage { text, .. } => Some(text),
                _ => None,
            })
            .expect("a prompt")
    }

    pub(crate) fn sessions(&self) -> i64 {
        self.count("SELECT count(*) FROM sessions")
    }

    pub(crate) fn count(&self, sql: &str) -> i64 {
        self.live.env.db().query_row(sql, [], |r| r.get(0)).unwrap()
    }
}

fn prompt(session: SessionId, text: &str) -> Action {
    Action::Send {
        session,
        text: text.into(),
        attachments: Vec::new(),
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    }
}

pub(crate) fn reported(kind: ReportKind, text: &str) -> Option<AutomationOutcome> {
    Some(AutomationOutcome::Reported {
        kind,
        text: text.into(),
    })
}

pub(crate) fn code(outcome: &Option<AutomationOutcome>) -> &str {
    match outcome {
        Some(AutomationOutcome::Failed { code, .. }) => code,
        other => panic!("{other:?}"),
    }
}

/// A run that falls due works in a chat of its own, with its settings, ends with what its
/// agent said last, and has its process stopped. The next one is told of
/// it, and a reply to it changes nothing of it.
#[test]
fn a_due_run_reports_and_the_next_one_is_told() {
    let mut rig = Rig::new();
    let held = rig.held();
    let mut automation = Box::new(rig.new_automation(&held));
    automation.mode = Some(AgentMode::Plan);
    automation.model = Some("opus".into());
    automation.effort = Some("high".into());
    let id = match rig.app.act(Action::AddAutomation { automation }) {
        ActResult::Done {
            created: Some(Created::Automation { automation }),
            ..
        } => automation.id,
        other => panic!("{other:?}"),
    };
    let row = rig.detail(&id).unwrap().row;
    let due = row.next_ms.unwrap();
    assert_eq!((row.latest, row.paused), (None, None));

    rig.sleep(DAY);
    let first = rig.going(&id, 1);
    let made: (String, String, String) = (rig.live.env.db())
        .query_row(
            "SELECT mode, model, effort FROM sessions WHERE session_id = ?1",
            [first.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(made, ("plan".into(), "opus".into(), "high".into()));
    let told = rig.told(first);
    assert!(told.starts_with("<chasm-automation-run>"), "{told}");
    assert!(told.contains("This is the first run."), "{told}");
    assert!(told.contains(&format!("\n\n{held}\n\n<chasm-automation-report>")));
    let index = rig.index;
    (rig.app).wait("its row", |app| app.summary(index, first).is_some());
    let summary = rig.app.summary(index, first).unwrap();
    assert_eq!(summary.role, SessionRole::AutomationRun {});
    let going = rig.detail(&id).unwrap().runs[0].id.clone();
    let of = AutomationRunRef {
        automation: id.clone(),
        run: going.clone(),
    };
    assert_eq!(summary.run_of, Some(of));
    // One going isn't seen by being opened: how it ends is news.
    rig.done(Action::MarkAutomationRunSeen { run: going });
    assert_eq!(summary.title.as_deref(), Some("Night check"));

    rig.report(first, ReportKind::Quiet, "nothing yet");
    rig.report(first, ReportKind::Attention, "2 crashes\n in cart.js");
    assert_eq!(rig.detail(&id).unwrap().runs[0].outcome, None);
    rig.finish();
    let ended = rig.ended(&id, 1);
    let run = &ended.runs[0];
    let said = reported(ReportKind::Attention, "2 crashes in cart.js");
    assert_eq!((run.due_ms, &run.outcome), (Some(due), &said));
    assert_eq!((run.skipped, run.seen), (0, false));
    let live = &rig.live;
    wait_until("its process to be stopped", || {
        matches!(
            live.live_state(&first.to_string()).run,
            RunState::Ended { .. }
        )
    });
    // The index's row has it as its latest.
    let (index, wanted) = (rig.index, run.clone());
    rig.app.wait("the row", |app| match app.store.get(index) {
        Some(topic) => matches!(&topic.view, View::Index(rows) if rows.values().any(|r|
            matches!(r, Row::Automation(a) if a.latest.as_ref() == Some(&wanted)))),
        None => false,
    });

    // It is over: it takes no other result, and a reply starts nothing new.
    assert!(matches!(
        rig.refused(Action::ReportAutomation {
            session: first,
            kind: ReportKind::Quiet,
            text: "late".into()
        }),
        Rejection::BadAutomation { .. }
    ));
    rig.say(first, "done");
    let live = &rig.live;
    wait_until("the reply's turn", || {
        (live.live_state(&first.to_string()).last_turn_end).is_some_and(|e| e.turn.run.0 == 2)
    });
    assert_eq!(rig.detail(&id).unwrap().runs[0], *run);

    rig.sleep(DAY);
    let second = rig.until("second run", &id, |d| {
        d.runs.len() == 2 && d.runs[0].session.is_some()
    });
    let second = second.runs[0].session.unwrap();
    // The finding stays beside the run now going until it is opened.
    let index_has = |rig: &mut Rig, wanted: Option<AutomationRunId>| {
        let index = rig.index;
        rig.app
            .wait("the finding", |app| match app.store.get(index) {
                Some(topic) => matches!(&topic.view, View::Index(rows) if rows.values().any(|r|
                matches!(r, Row::Automation(a)
                    if a.finding.as_ref().map(|r| &r.id) == wanted.as_ref()))),
                None => false,
            });
    };
    index_has(&mut rig, Some(run.id.clone()));
    rig.done(Action::MarkAutomationRunSeen {
        run: run.id.clone(),
    });
    index_has(&mut rig, None);
    assert!(rig.detail(&id).unwrap().runs[1].seen);
    let live = &rig.live;
    wait_until("its prompt", || {
        !live.timeline(&second.to_string()).is_empty()
    });
    let told = rig.told(second);
    let line = format!(
        "attention: 2 crashes in cart.js (the user replied: chasm agent read {})",
        first
    );
    assert!(told.contains(&line), "{told}");
}

/// Times missed while the machine slept or chasmd was down make one run,
/// for the last of them.
#[test]
fn missed_times_make_one_run() {
    let mut rig = Rig::new();
    let id = rig.add("done");
    let due = rig.detail(&id).unwrap().row.next_ms.unwrap();
    rig.sleep(3 * DAY + MINUTE * 5);
    let run = rig.ended(&id, 1).runs.remove(0);
    assert_eq!(run.due_ms, Some(due + 2 * DAY));
    assert_eq!(run.late, Some(AutomationLate::Asleep));
    assert_eq!(run.skipped, 0);
    assert_eq!(code(&run.outcome), "no_result");

    rig.restart(|rig| rig.sleep(2 * DAY));
    let detail = rig.ended(&id, 2);
    assert_eq!(detail.runs[0].due_ms, Some(due + 4 * DAY));
    assert_eq!(detail.runs[0].late, Some(AutomationLate::Down));
    // The same failure again: failing since the first.
    let failing = detail.row.failing.unwrap();
    assert_eq!(failing.code, "no_result");
    assert_eq!((Some(failing.since_ms), failing.times), (run.ended_ms, 2));
}

/// A run still going at the next due times holds them up: they start
/// nothing and are counted on it. The user is told of that once.
#[test]
fn a_run_going_on_skips_the_next_ones() {
    let mut rig = Rig::new();
    let held = rig.held();
    let id = rig.add(&held);
    let due = rig.detail(&id).unwrap().row.next_ms.unwrap();
    rig.sleep(DAY);
    let session = rig.going(&id, 1);
    rig.sleep(DAY);
    rig.until("a skip", &id, |d| d.runs[0].skipped == 1);
    let overrun = rig.untold(&id, &[AutomationNoticeKind::Overrun]);
    rig.tell(&id, &overrun);
    rig.sleep(DAY);
    let detail = rig.until("another", &id, |d| d.runs[0].skipped == 2);
    rig.untold(&id, &[]);
    assert_eq!(detail.runs.len(), 1);
    assert_eq!(detail.runs[0].overrun_ms, Some(due + DAY));
    // Asked for, it doesn't start another either.
    let going = rig.app.act(Action::RunAutomation {
        automation: id.clone(),
    });
    assert!(
        matches!(&going, ActResult::Done { created: Some(Created::AutomationRun { run, held: Some(_) }), .. }
            if *run == detail.runs[0].id),
        "{going:?}"
    );
    rig.report(session, ReportKind::Quiet, "all well");
    rig.finish();
    rig.ended(&id, 1);
    rig.sleep(DAY);
    assert_eq!(rig.ended(&id, 2).runs[0].skipped, 0);
}

/// A run that waits for a wake-up of its own or for work in the background
/// isn't over. A repeating wake-up would never let it be.
#[test]
fn a_waiting_run_is_not_over() {
    let mut rig = Rig::new();
    let held = rig.held();
    let id = rig.add(&held);
    rig.sleep(DAY);
    let session = rig.going(&id, 1);
    let now = support::live::now_ns() as i64 / 1_000_000 + rig.ahead;
    let wake = |cadence| Action::AddWakeup {
        session,
        prompt: "done".into(),
        name: None,
        cadence,
        expires_in_ms: None,
        max_runs: None,
        from: Some(session),
    };
    let every = WakeupCadence::Every { every_ms: 600_000 };
    match rig.refused(wake(every)) {
        Rejection::BadWakeup { reason } => assert!(reason.contains("--in"), "{reason}"),
        other => panic!("{other:?}"),
    }
    rig.done(wake(WakeupCadence::At {
        at_ms: now + 10 * MINUTE,
    }));
    rig.report(session, ReportKind::Quiet, "said too early");
    rig.finish();
    let live = &rig.live;
    let idle = |turns: u32| {
        (live.live_state(&session.to_string()).last_turn_end).is_some_and(|end| end.turn.n >= turns)
    };
    wait_until("the turn to end", || idle(1));

    // Work left in the background wakes its agent once it ends.
    let gate = rig.dir.join("background");
    let background = rig.add(&format!(
        "background while [ -d '{}' ] && [ ! -e '{}' ]; do sleep 0.02; done",
        rig.dir.display(),
        gate.display()
    ));
    rig.done(Action::RunAutomation {
        automation: background.clone(),
    });
    let detail = rig.until("chat", &background, |d| {
        d.runs.first().is_some_and(|r| r.session.is_some())
    });
    let working = detail.runs[0].session.unwrap();
    let live = &rig.live;
    wait_until("the turn to end", || {
        live.live_state(&working.to_string())
            .last_turn_end
            .is_some()
    });
    rig.report(working, ReportKind::Quiet, "it goes on");

    std::thread::sleep(SETTLED);
    assert_eq!(rig.detail(&id).unwrap().runs[0].outcome, None);
    assert_eq!(rig.detail(&background).unwrap().runs[0].outcome, None);
    rig.sleep(11 * MINUTE);
    let run = rig.ended(&id, 1).runs.remove(0);
    assert_eq!(run.outcome, reported(ReportKind::Quiet, "said too early"));
    let ended = rig.live.live_state(&session.to_string()).last_turn_end;
    assert_eq!(ended.unwrap().turn.n, 2);
    fs::write(gate, "").unwrap();
    rig.ended(&background, 1);
}

/// Paused, the schedule starts nothing, a run going on isn't stopped and
/// one can be asked for. Resumed, it goes on from its next time.
#[test]
fn a_paused_automation_runs_only_when_asked() {
    let mut rig = Rig::new();
    let held = rig.held();
    let id = rig.add(&held);
    let pause = |paused| Action::PauseAutomation {
        automation: id.clone(),
        paused,
    };
    rig.done(Action::RunAutomation {
        automation: id.clone(),
    });
    let session = rig.going(&id, 1);
    rig.done(pause(true));
    let row = rig.detail(&id).unwrap().row;
    assert_eq!(
        (row.next_ms, row.paused),
        (None, Some(AutomationPause::User {}))
    );
    rig.report(session, ReportKind::Quiet, "done anyway");
    rig.finish();
    let run = rig.ended(&id, 1).runs.remove(0);
    assert_eq!(run.due_ms, None);
    assert_eq!(run.outcome, reported(ReportKind::Quiet, "done anyway"));

    rig.sleep(3 * DAY);
    rig.done(Action::RunAutomation {
        automation: id.clone(),
    });
    let detail = rig.ended(&id, 2);
    assert!(detail.runs.iter().all(|r| r.due_ms.is_none()));
    rig.done(pause(false));
    let next = rig.detail(&id).unwrap().row.next_ms.unwrap();
    let now = support::live::now_ns() as i64 / 1_000_000 + rig.ahead;
    assert!((now..=now + DAY).contains(&next), "{next}");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rig.detail(&id).unwrap().runs.len(), 2);
}

/// A change is saved whole or not at all, and a new time counts from now.
/// One made from an older state is refused, and a new name moves no due time.
#[test]
fn a_change_counts_from_now() {
    let mut rig = Rig::new();
    let id = rig.add("done");
    let change = |change| Action::ChangeAutomation {
        automation: id.clone(),
        base: None,
        change: Box::new(change),
    };
    rig.sleep(DAY / 2);
    rig.done(change(AutomationChange {
        name: Some("Noon check".into()),
        repeat: Some(Repeat::Every {
            every_ms: 2 * DAY as u64,
        }),
        ..AutomationChange::default()
    }));
    let detail = rig.detail(&id).unwrap();
    let now = support::live::now_ns() as i64 / 1_000_000 + rig.ahead;
    let left = detail.row.next_ms.unwrap() - now;
    assert!((2 * DAY - MINUTE..=2 * DAY).contains(&left), "{left}");
    assert_eq!(
        (detail.row.name.as_str(), detail.prompt.as_str()),
        ("Noon check", "done")
    );
    for bad in [
        AutomationChange {
            name: Some("Other".into()),
            repeat: Some(Repeat::Cron {
                cron: "0 0 31 2 *".into(),
            }),
            ..AutomationChange::default()
        },
        AutomationChange {
            place: Some(AutomationPlace::Worktree),
            ..AutomationChange::default()
        },
    ] {
        assert!(matches!(
            rig.refused(change(bad)),
            Rejection::BadAutomation { .. }
        ));
    }
    assert_eq!(rig.detail(&id).unwrap(), detail);
    for given in ["max", ""] {
        rig.done(change(AutomationChange {
            effort: Some(given.into()),
            ..AutomationChange::default()
        }));
        let now = rig.detail(&id).unwrap().row.effort;
        match given {
            "" => assert_eq!(now, detail.row.effort),
            _ => assert_eq!(now.as_deref(), Some(given)),
        }
    }

    let before = rig.detail(&id).unwrap().row;
    let named = |base, name: &str| Action::ChangeAutomation {
        automation: id.clone(),
        base,
        change: Box::new(AutomationChange {
            name: Some(name.into()),
            ..AutomationChange::default()
        }),
    };
    rig.sleep(MINUTE);
    rig.done(named(Some(before.rev), "Mine"));
    let row = rig.detail(&id).unwrap().row;
    assert_eq!((row.name.as_str(), row.next_ms), ("Mine", before.next_ms));
    assert_ne!(row.rev, before.rev);
    assert_eq!(
        rig.refused(named(Some(before.rev), "Theirs")),
        Rejection::AutomationChanged {}
    );
}

/// A deleted automation is hidden at once and can be brought back whole for
/// a minute. Then its runs and their chats go, a run going on stopped.
#[test]
fn a_deleted_automation_comes_back_or_goes_for_good() {
    let mut rig = Rig::new();
    let held = rig.held();
    let id = rig.add(&held);
    rig.sleep(DAY);
    let session = rig.going(&id, 1);
    let delete = || Action::DeleteAutomation {
        automation: id.clone(),
    };
    let undo = || Action::UndoDeleteAutomation {
        automation: id.clone(),
    };
    let before = rig.detail(&id).unwrap();
    rig.done(delete());
    assert_eq!((rig.row(&id), rig.detail(&id)), (None, None));
    rig.sleep(MINUTE / 2);
    rig.done(undo());
    assert_eq!(rig.detail(&id).unwrap(), before);
    assert!(rig.row(&id).is_some());
    // It still works, for it was never stopped.
    assert!(matches!(
        rig.live.live_state(&session.to_string()).turn,
        TurnState::Running { .. }
    ));

    rig.done(delete());
    let answer = rig.app.act(Action::ReportAutomation {
        session,
        kind: ReportKind::Quiet,
        text: "all well".into(),
    });
    assert!(format!("{answer:?}").contains("was deleted"), "{answer:?}");
    // Undo isn't offered any more, and the run goes first.
    rig.sleep(MINUTE / 6);
    let live = &rig.live;
    wait_until("the run's stop", || {
        !matches!(
            live.live_state(&session.to_string()).turn,
            TurnState::Running { .. }
        )
    });
    assert_eq!(rig.count("SELECT count(*) FROM automations"), 1);
    rig.sleep(MINUTE);
    let live = &rig.live;
    let count = |sql: &str| -> i64 { live.env.db().query_row(sql, [], |r| r.get(0)).unwrap() };
    wait_until("the purge", || {
        count("SELECT count(*) FROM automations") == 0
    });
    assert_eq!(count("SELECT count(*) FROM automation_runs"), 0);
    assert_eq!(count("SELECT count(*) FROM sessions"), 0);
    assert_eq!(count("SELECT count(*) FROM automation_notices"), 0);
    assert_eq!(rig.refused(undo()), Rejection::Expired {});
    // Its chat is told apart from one that never was.
    let gone = rig.refused(Action::Restore { session });
    assert!(format!("{gone:?}").contains("was deleted"), "{gone:?}");
}

/// A chasmd that dies at any step between claiming a run and its chat's
/// start neither loses the run nor starts it twice.
#[test]
fn a_run_survives_a_crash_as_it_starts() {
    for point in ["automation-started", "launch-recorded"] {
        let mut rig = Rig::dying(point);
        let id = rig.add("done");
        rig.sleep(DAY);
        rig.live.wait_exit();
        rig.live.vars.retain(|(k, _)| *k != "CHASM_TEST_KILL_AT");
        rig.back(|_| ());
        let detail = rig.ended(&id, 1);
        assert_eq!(code(&detail.runs[0].outcome), "no_result", "{point}");
        assert_eq!(rig.sessions(), 1, "{point}");
    }
}

/// A chasmd that dies in the middle of a run finds it again, though its work
/// ended meanwhile.
#[test]
fn a_run_survives_a_crash_in_the_middle() {
    let mut rig = Rig::new();
    let held = rig.held();
    let id = rig.add(&held);
    rig.sleep(DAY);
    let session = rig.going(&id, 1);
    rig.report(session, ReportKind::Unable, "no answer");
    rig.restart(|rig| rig.finish());
    let detail = rig.ended(&id, 1);
    let run = &detail.runs[0];
    assert_eq!(run.outcome, reported(ReportKind::Unable, "no answer"));
    assert_eq!(run.session, Some(session));
    assert_eq!(detail.row.failing.unwrap().code, "unable");
}

/// A prompt that waited behind the turn an agent died in goes to nobody,
/// so the run is over.
#[test]
fn a_prompt_left_by_a_dead_agent_holds_up_nothing() {
    let mut rig = Rig::new();
    let held = rig.held();
    let id = rig.add(&held);
    rig.sleep(DAY);
    let session = rig.going(&id, 1);
    rig.say(session, "done");
    rig.kill_agent(session);
    let run = rig.ended(&id, 1).runs.remove(0);
    assert_eq!(code(&run.outcome), "agent_died");
}

/// A worker's wake-up that owes the run a report keeps it open, from being
/// armed until the report is taken.
#[test]
fn a_run_waits_for_its_worker_to_wake() {
    let mut rig = Rig::new();
    let held = rig.held();
    let id = rig.add(&held);
    rig.sleep(DAY);
    let session = rig.going(&id, 1);
    let worker = rig.worker(session, held);
    let now = support::live::now_ns() as i64 / 1_000_000 + rig.ahead;
    rig.done(Action::AddWakeup {
        session: worker,
        prompt: "done".into(),
        name: None,
        cadence: WakeupCadence::At {
            at_ms: now + 20 * MINUTE,
        },
        expires_in_ms: None,
        max_runs: None,
        from: Some(worker),
    });
    rig.finish();
    let live = &rig.live;
    wait_until("the turns to end", || {
        [session, worker].iter().all(|s| {
            let live = live.live_state(&s.to_string());
            live.last_turn_end.is_some() && !matches!(live.turn, TurnState::Running { .. })
        })
    });
    std::thread::sleep(SETTLED);
    assert_eq!(rig.detail(&id).unwrap().runs[0].outcome, None);
    rig.sleep(21 * MINUTE);
    rig.ended(&id, 1);
    let told = |s: SessionId| {
        let end = rig.live.live_state(&s.to_string()).last_turn_end;
        end.unwrap().turn.n
    };
    // The run's agent took the report of each of the worker's turns.
    assert_eq!((told(worker), told(session)), (2, 3));
}

/// A run that its usage limit stopped goes on after the reset, also when
/// the machine slept long past it.
#[test]
fn a_limited_run_goes_on_however_long_the_machine_slept() {
    let mut rig = Rig::new();
    let id = rig.add("rate-limit 30");
    rig.sleep(DAY);
    let detail = rig.until("run", &id, |d| {
        d.runs.first().is_some_and(|run| run.session.is_some())
    });
    let session = detail.runs[0].session.unwrap().to_string();
    let live = &rig.live;
    wait_until("the limit", || {
        live.live_state(&session).limited_turn().is_some()
    });
    rig.sleep(DAY / 2);
    // As chasmd does by itself every few seconds.
    wait_until("it to go on", || {
        rig.live.ctl(Ctl::AutoContinue { now_ms: None });
        rig.count("SELECT count(*) FROM auto_continues") != 0
    });
}

/// Stopping a run that waits for a wake-up ends it, whatever it reported,
/// and lets the next start; the wake-up doesn't come. The user stopping a
/// run's turn or archiving its chat ends it as stopped too, which says
/// nothing of whether the job can be done.
#[test]
fn a_waiting_run_can_be_stopped() {
    let mut rig = Rig::new();
    let held = rig.held();
    let id = rig.add(&held);
    rig.sleep(DAY);
    let session = rig.going(&id, 1);
    let now = support::live::now_ns() as i64 / 1_000_000 + rig.ahead;
    rig.done(Action::AddWakeup {
        session,
        prompt: "done".into(),
        name: None,
        cadence: WakeupCadence::At {
            at_ms: now + 10 * MINUTE,
        },
        expires_in_ms: None,
        max_runs: None,
        from: Some(session),
    });
    rig.report(session, ReportKind::Attention, "so far");
    rig.finish();
    let live = &rig.live;
    wait_until("the turn to end", || {
        live.live_state(&session.to_string())
            .last_turn_end
            .is_some()
    });
    let run = rig.detail(&id).unwrap().runs[0].id.clone();
    rig.done(Action::StopAutomationRun { run: run.clone() });
    let detail = rig.detail(&id).unwrap();
    assert_eq!(detail.runs[0].outcome, Some(AutomationOutcome::Stopped {}));
    rig.done(Action::StopAutomationRun { run });
    assert_eq!(rig.detail(&id).unwrap(), detail);
    let live = &rig.live;
    wait_until("its process to be stopped", || {
        matches!(
            live.live_state(&session.to_string()).run,
            RunState::Ended { .. }
        )
    });
    rig.sleep(DAY);
    rig.ended(&id, 2);
    assert_eq!(
        rig.count("SELECT count(*) FROM schedules WHERE ended IS NULL"),
        0
    );
    let prompts = rig.count(&format!(
        "SELECT count(*) FROM prompts WHERE session_id = '{session}'"
    ));
    assert_eq!(prompts, 1);

    let interrupted = rig.add("work");
    rig.done(Action::RunAutomation {
        automation: interrupted.clone(),
    });
    let session = rig.going(&interrupted, 1);
    let TurnState::Running { turn, .. } = rig.live.live_state(&session.to_string()).turn else {
        panic!("no turn runs");
    };
    rig.done(Action::Interrupt { session, turn });
    let detail = rig.ended(&interrupted, 1);
    assert_eq!(detail.runs[0].outcome, Some(AutomationOutcome::Stopped {}));
    assert_eq!(detail.row.failing, None);

    // Though it still waits for a wake-up.
    fs::remove_file(rig.dir.join("go")).unwrap();
    let archived = rig.add(&held);
    rig.done(Action::RunAutomation {
        automation: archived.clone(),
    });
    let session = rig.going(&archived, 1);
    rig.wake_up(session);
    rig.finish();
    rig.turn_ended(session);
    rig.done(Action::Archive {
        session,
        force: false,
    });
    let detail = rig.ended(&archived, 1);
    assert_eq!(detail.runs[0].outcome, Some(AutomationOutcome::Stopped {}));
}

/// Thirty days after the last message in a run's chat the chat goes, and
/// the run's line stays, also where chasmd dies on the way.
#[test]
fn an_old_runs_chat_goes_and_its_line_stays() {
    let mut rig = Rig::new();
    let id = rig.add("done");
    rig.sleep(DAY);
    let session = rig.ended(&id, 1).runs[0].session.unwrap();
    rig.done(Action::PauseAutomation {
        automation: id.clone(),
        paused: true,
    });
    rig.sleep(29 * DAY);
    rig.say(session, "respond");
    let live = &rig.live;
    wait_until("the reply", || {
        live.timeline(&session.to_string())
            .iter()
            .filter(|(_, i)| matches!(i.body, ItemBody::UserMessage { .. }))
            .count()
            == 2
    });
    // Counted from the reply.
    rig.sleep(29 * DAY);
    std::thread::sleep(SETTLED);
    assert_eq!(rig.sessions(), 1);

    let mut line = rig.detail(&id).unwrap().runs;
    let trashed = ("CHASM_TEST_KILL_AT", "run-chat-trashed");
    rig.live.vars.push(trashed);
    rig.restart(|_| ());
    rig.sleep(2 * DAY);
    rig.live.wait_exit();
    assert_eq!(rig.sessions(), 1);
    rig.live.vars.retain(|v| *v != trashed);
    rig.back(|_| ());
    let live = &rig.live;
    wait_until("the chat to go", || {
        let count = "SELECT count(*) FROM sessions";
        live.env
            .db()
            .query_row(count, [], |r| r.get::<_, i64>(0))
            .unwrap()
            == 0
    });
    line[0].chat_deleted = true;
    assert_eq!(rig.detail(&id).unwrap().runs, line);

    // The next run isn't sent to read a chat that is gone.
    rig.done(Action::RunAutomation {
        automation: id.clone(),
    });
    let second = rig.ended(&id, 2).runs[0].session.unwrap();
    let told = rig.told(second);
    assert!(
        told.contains("say how it went (the user replied)\n"),
        "{told}"
    );
    assert!(!told.contains("chasm agent read"), "{told}");
}

/// Without its project's folder a run fails, and the automation pauses and
/// says why until the folder is back.
#[test]
fn a_gone_folder_pauses_the_automation() {
    let mut rig = Rig::new();
    let id = rig.add("done");
    let away = rig.dir.with_extension("away");
    fs::rename(&rig.dir, &away).unwrap();
    rig.sleep(DAY);
    let detail = rig.ended(&id, 1);
    assert_eq!(code(&detail.runs[0].outcome), "folder_gone");
    assert!(matches!(
        detail.row.paused,
        Some(AutomationPause::FolderGone { .. })
    ));
    let told = rig.untold(&id, &[AutomationNoticeKind::Paused]);
    rig.tell(&id, &told);
    let resume = || Action::PauseAutomation {
        automation: id.clone(),
        paused: false,
    };
    assert!(matches!(
        rig.refused(resume()),
        Rejection::BadAutomation { .. }
    ));
    fs::rename(&away, &rig.dir).unwrap();
    // Nothing keeps it from going on but the user.
    rig.until("the folder", &id, |d| {
        d.row.paused == Some(AutomationPause::User {})
    });
    let row = rig.detail(&id).unwrap().row;
    assert_eq!(row.failing, None);
    assert!(row.folder_back());
    rig.done(resume());
    assert_eq!(rig.detail(&id).unwrap().row.paused, None);
    rig.untold(&id, &[]);

    // The user's own pause stays theirs.
    rig.done(Action::PauseAutomation {
        automation: id.clone(),
        paused: true,
    });
    fs::rename(&rig.dir, &away).unwrap();
    rig.done(Action::RunAutomation {
        automation: id.clone(),
    });
    let paused = rig.ended(&id, 2).row.paused;
    assert_eq!(paused, Some(AutomationPause::User {}));
}
