use std::fs;
use std::io::BufReader;
use std::os::unix::fs::PermissionsExt;

use chasm_core::ipc::IpcStream;
use chasm_model::config::BarSide;
use chasm_model::status_bar::{Shape, words};
use chasm_protocol::queue::Limits;
use chasm_protocol::{ServerMsg, wire};
use chasm_run::sample;

use super::*;

const WAIT: Duration = Duration::from_secs(30);

/// Short enough to wait for.
fn times() -> Times {
    Times {
        linger: Duration::from_millis(500),
        look: Duration::from_millis(50),
        settle: Duration::from_millis(20),
        gap: Duration::from_millis(100),
        hold: Duration::from_millis(150),
        again: Duration::from_secs(2),
        first_retry: Duration::from_millis(100),
        steady: Duration::from_millis(500),
        proven: Duration::from_millis(1500),
    }
}

/// The status bar's thread over a home of its own.
struct Bar {
    home: tempfile::TempDir,
    settings: Arc<Settings>,
    bar: StatusBar,
}

impl Bar {
    fn new() -> Self {
        Self::with(times())
    }

    fn with(times: Times) -> Self {
        let home = tempfile::tempdir().unwrap();
        let settings = Arc::new(Settings::at(home.path().join("config.yaml"), "test-items"));
        let (bar, rx) = StatusBar::channel();
        bar.spawn_with(settings.clone(), rx, times);
        Self {
            home,
            settings,
            bar,
        }
    }

    fn folder(&self) -> PathBuf {
        self.home.path().join("statusbar")
    }

    /// Saves `text` as a file of the folder, replacing it whole, and lists
    /// it for the bar if it is new.
    fn save(&self, file: &str, text: &str, mode: u32) {
        if !self.folder().join(file).exists() {
            self.arrange(file, BarMove::Show { side: None });
        }
        fs::create_dir_all(self.folder()).unwrap();
        let temp = self.home.path().join("saving");
        fs::write(&temp, text).unwrap();
        fs::set_permissions(&temp, fs::Permissions::from_mode(mode)).unwrap();
        fs::rename(&temp, self.folder().join(file)).unwrap();
    }

    fn program(&self, file: &str, text: &str) {
        self.save(file, &format!("#!/bin/sh\n{text}\n"), 0o755);
    }

    /// Moves `file` in the config's status bar.
    fn arrange(&self, file: &str, to: BarMove) {
        let path = self.home.path().join("config.yaml");
        let text = fs::read_to_string(&path).unwrap_or_default();
        let entry = BarEntry::Program(file.to_owned());
        let text =
            chasm_config::with_status_bar(&text, "test-items", self.home.path(), &entry, &to);
        fs::write(path, text.unwrap()).unwrap();
        self.settings.reload();
        self.bar.look();
    }

    /// The pid a program wrote to `name` outside the folder.
    fn pid(&self, name: &str) -> i32 {
        let path = self.home.path().join(name);
        let mut pid = None;
        until(&format!("a pid in {name}"), || {
            pid = fs::read_to_string(&path)
                .ok()
                .and_then(|t| t.trim().parse().ok());
            pid.is_some()
        });
        fs::remove_file(&path).unwrap();
        pid.unwrap()
    }

    fn click(&self, file: &str, id: &str) -> Result<(), String> {
        let (file, id) = (file.to_owned(), id.to_owned());
        self.bar
            .ask(|reply| Msg::Click { file, id, reply })
            .unwrap()
    }

    /// The user goes to the main worktree of `project`.
    fn go_to(&self, project: &str) {
        self.bar.tell(Msg::Focus(focus(project)));
    }

    fn restart(&self, file: &str) -> Result<(), String> {
        let file = file.to_owned();
        self.bar.ask(|reply| Msg::Restart { file, reply }).unwrap()
    }
}

impl Drop for Bar {
    fn drop(&mut self) {
        self.bar.stop().wait();
    }
}

fn focus(project: &str) -> Focus {
    Focus {
        project: Some(project.to_owned()),
        path: Some(format!("/code/{project}")),
        worktree: Some(format!("/code/{project}")),
        branch: None,
    }
}

/// Asks for the focus, then has `answer` run for each it is told, as `$at`,
/// with the project's name in `$p`. `show FOCUS TEXT` prints a picture.
fn asking(answer: &str) -> String {
    format!(
        "show() {{ echo \"{{\\\"focus\\\": $1, \\\"bar\\\": [\\\"$2\\\"], \\\"card\\\": [\\\"$2\\\"]}}\"; }}\n\
         show true ready\n\
         while read -r line; do\n\
         at=${{line#'{{\"focus\":'}}; at=${{at%'}}'}}; p=${{at#*'\"project\":\"'}}; p=${{p%%'\"'*}}\n\
         {answer}\ndone"
    )
}

fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Whether there is such a process, not only a zombie of one.
fn lives(pid: i32) -> bool {
    sample::proc(pid).is_some_and(|p| !p.zombie)
}

/// A connection holding the topic.
struct Client {
    conn: Arc<Conn>,
    msgs: Receiver<ServerMsg>,
    rows: BTreeMap<String, StatusItemRow>,
    /// The updates of any item so far.
    updates: usize,
}

impl Client {
    /// Subscribed, with its first snapshot.
    fn new(bar: &Bar) -> Self {
        let (stream, peer) = IpcStream::pair().unwrap();
        let conn = Arc::new(Conn::new(stream, Limits::default()));
        let writer = conn.clone();
        thread::spawn(move || writer.run_writer());
        let (tx, msgs) = mpsc::channel();
        thread::spawn(move || {
            let mut peer = BufReader::new(peer);
            while let Ok(Some(msg)) = wire::read::<ServerMsg>(&mut peer) {
                let _ = tx.send(msg);
            }
        });
        bar.bar.tell(Msg::Subscribe {
            conn: conn.clone(),
            sub: SubId(1),
        });
        let mut client = Self {
            conn,
            msgs,
            rows: BTreeMap::new(),
            updates: 0,
        };
        let first = client.msgs.recv_timeout(WAIT).expect("a snapshot");
        client.apply(first);
        client
    }

    fn apply(&mut self, msg: ServerMsg) {
        let item = |row| match row {
            Row::StatusItem(item) => (item.file.clone(), *item),
            other => panic!("{other:?}"),
        };
        match msg {
            ServerMsg::Snapshot {
                body: TopicSnapshot::StatusBar { rows },
                ..
            } => self.rows = rows.into_iter().map(item).collect(),
            ServerMsg::Delta { ops, .. } => {
                for op in ops {
                    match op {
                        Op::Upsert(row) => {
                            self.updates += 1;
                            let (file, row) = item(*row);
                            self.rows.insert(file, row);
                        }
                        Op::Remove(Key::StatusItem { file }) => {
                            self.rows.remove(&file).expect("a row to remove");
                        }
                        other => panic!("{other:?}"),
                    }
                }
            }
            other => panic!("{other:?}"),
        }
    }

    fn wait(&mut self, what: &str, cond: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !cond(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.msgs.recv_timeout(left) {
                Ok(msg) => self.apply(msg),
                Err(_) => panic!("timed out waiting for {what}: {:#?}", self.rows),
            }
        }
    }

    /// Applies what comes for `time`.
    fn follow(&mut self, time: Duration) {
        let deadline = Instant::now() + time;
        while let Ok(msg) =
            (self.msgs).recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            self.apply(msg);
        }
    }

    fn row(&self, file: &str) -> &StatusItemRow {
        &self.rows[file]
    }

    fn shows(&self, file: &str) -> Option<String> {
        let picture = self.rows.get(file)?.picture.as_ref()?;
        Some(words(&picture.bar))
    }

    fn wait_shows(&mut self, file: &str, text: &str) {
        self.wait(text, |c| c.shows(file).as_deref() == Some(text));
    }

    fn wait_failed(&mut self, file: &str) -> String {
        self.wait("a failure", |c| c.error(file).is_some());
        self.error(file).unwrap()
    }

    fn error(&self, file: &str) -> Option<String> {
        match &self.rows.get(file)?.state {
            StatusItemState::Failed { error, .. } => Some(error.clone()),
            _ => None,
        }
    }

    fn close(self, bar: &Bar) {
        self.conn.close();
        bar.bar.tell(Msg::Closed(self.conn.id));
    }
}

fn runs(row: &StatusItemRow) -> bool {
    matches!(row.state, StatusItemState::Running { .. })
}

/// Prints `text`, having written its pid and that of a program it leaves
/// running, and goes on for good.
fn leaving_one(home: &Path, text: &str) -> String {
    let home = home.display();
    format!(
        "sleep 600 &\necho $! > {home}/kept; mv {home}/kept {home}/child\n\
         echo $$ > {home}/kept; mv {home}/kept {home}/pid\n\
         echo '{{\"bar\": [\"{text}\"]}}'\nwait"
    )
}

#[test]
fn a_program_is_shown_and_ends_with_what_it_started_once_nobody_looks() {
    let bar = Bar::new();
    let home = bar.home.path().to_owned();
    bar.program("disk.sh", &leaving_one(&home, "81%"));
    // One that ignores being asked to end, as does what it started.
    let deaf = leaving_one(&home.join("deaf"), "deaf");
    fs::create_dir(home.join("deaf")).unwrap();
    bar.program(
        "deaf.sh",
        &format!("trap '' TERM\n{deaf}\nwhile :; do sleep 1; done"),
    );
    // And one that starts something in a group of its own.
    let apart = leaving_one(&home.join("apart"), "apart");
    fs::create_dir(home.join("apart")).unwrap();
    bar.program("apart.sh", &format!("set -m\n{apart}"));
    let mut client = Client::new(&bar);
    assert!(runs(client.row("disk.sh")), "{:?}", client.rows);
    let path = bar.folder().join("disk.sh").display().to_string();
    assert_eq!(client.row("disk.sh").path, path);
    for (file, text) in [
        ("disk.sh", "81%"),
        ("deaf.sh", "deaf"),
        ("apart.sh", "apart"),
    ] {
        client.wait_shows(file, text);
    }
    let pids = [
        "pid",
        "child",
        "deaf/pid",
        "deaf/child",
        "apart/pid",
        "apart/child",
    ];
    let pids = pids.map(|name| bar.pid(name));
    assert!(pids.iter().all(|pid| lives(*pid)));

    let left = Instant::now();
    client.close(&bar);
    until("all of them to end", || !pids.iter().any(|pid| lives(*pid)));
    assert!(left.elapsed() >= times().linger);
    // The programs themselves are reaped.
    for at in [0, 2, 4] {
        until("no zombie", || sample::proc(pids[at]).is_none());
    }
}

#[test]
fn a_client_that_comes_back_soon_finds_the_same_program_and_its_picture() {
    let bar = Bar::with(Times {
        linger: Duration::from_secs(20),
        ..times()
    });
    let home = bar.home.path().to_owned();
    bar.program("disk.sh", &leaving_one(&home, "81%"));
    let mut client = Client::new(&bar);
    client.wait_shows("disk.sh", "81%");
    let pid = bar.pid("pid");
    let row = client.row("disk.sh").clone();
    client.close(&bar);
    thread::sleep(Duration::from_millis(300));
    let again = Client::new(&bar);
    assert_eq!(*again.row("disk.sh"), row);
    assert!(lives(pid));
    assert!(!home.join("pid").exists(), "it was started again");
}

#[test]
fn an_edit_a_restart_leaving_the_bar_and_a_removal_each_end_the_program() {
    let bar = Bar::new();
    let home = bar.home.path().to_owned();
    bar.program("disk.sh", &leaving_one(&home, "one"));
    let mut client = Client::new(&bar);
    client.wait_shows("disk.sh", "one");
    let gone = |pids: [i32; 2]| {
        until("the old program to end", || {
            !pids.iter().any(|pid| lives(*pid))
        });
    };
    let mut pids = [bar.pid("pid"), bar.pid("child")];

    bar.program("disk.sh", &leaving_one(&home, "two"));
    // The old picture stays until there is a new one.
    client.wait("the new picture", |c| {
        assert!(c.shows("disk.sh").is_some());
        c.shows("disk.sh").as_deref() == Some("two")
    });
    gone(pids);
    pids = [bar.pid("pid"), bar.pid("child")];

    bar.restart("disk.sh").unwrap();
    let new = [bar.pid("pid"), bar.pid("child")];
    assert_ne!(new[0], pids[0]);
    gone(pids);
    pids = new;

    bar.arrange("disk.sh", BarMove::Hide {});
    client.wait("it to be off", |c| {
        c.row("disk.sh").state == StatusItemState::Off {}
    });
    assert_eq!(client.row("disk.sh").picture, None);
    gone(pids);
    assert!(bar.restart("disk.sh").is_err());
    assert!(bar.click("disk.sh", "x").is_err());
    let right = Some(BarSide::Right);
    bar.arrange("disk.sh", BarMove::Show { side: right });
    client.wait_shows("disk.sh", "two");
    pids = [bar.pid("pid"), bar.pid("child")];

    fs::remove_file(bar.folder().join("disk.sh")).unwrap();
    client.wait("it to go", |c| c.rows.is_empty());
    gone(pids);
}

#[test]
fn a_folder_made_later_is_found_and_only_programs_in_it_are_items() {
    let bar = Bar::new();
    let mut client = Client::new(&bar);
    assert!(client.rows.is_empty());
    // As the config file's watcher does.
    until("the thread to wait for a folder", || {
        bar.bar.no_folder.load(Ordering::Relaxed)
    });
    bar.bar.look_for_folder(&bar.settings);
    assert!(bar.bar.no_folder.load(Ordering::Relaxed));
    let show = "echo '{\"bar\": [\"up\"]}'; exec sleep 600";
    bar.program("up.sh", show);
    bar.program(".hidden.sh", show);
    bar.program("up.sh~", show);
    bar.save("penguin.svg", "<svg/>", 0o644);
    bar.save("helper.py", "import json\n", 0o644);
    fs::create_dir(bar.folder().join("data")).unwrap();
    std::os::unix::fs::symlink("up.sh", bar.folder().join("link")).unwrap();
    bar.arrange("link", BarMove::Show { side: None });
    bar.save(
        "forgot.sh",
        "#!/bin/sh\necho '{\"bar\": [\"yes\"]}'; exec sleep 600\n",
        0o644,
    );
    bar.bar.look_for_folder(&bar.settings);
    client.wait("the items", |c| c.rows.len() == 3);
    client.wait_shows("up.sh", "up");
    client.wait_shows("link", "up");
    let path = bar.folder().join("forgot.sh");
    let run = format!("not executable: run chmod +x {}", path.display());
    assert_eq!(client.wait_failed("forgot.sh"), run);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    client.wait_shows("forgot.sh", "yes");
    // And gone as a whole.
    fs::remove_dir_all(bar.folder()).unwrap();
    client.wait("them to go", |c| c.rows.is_empty());
    until("the thread to wait again", || {
        bar.bar.no_folder.load(Ordering::Relaxed)
    });
}

/// The thread waits for a program that prints as it is ended, rather than
/// look again and again for what to do.
#[test]
fn the_last_words_of_an_ending_program_leave_nothing_to_do() {
    let bar = Bar::new();
    let trap = "trap 'echo \"{\\\"bar\\\": [\\\"bye\\\"]}\"' TERM";
    bar.program(
        "slow.sh",
        &format!("{trap}\necho '{{\"bar\": [\"up\"]}}'\nwhile :; do sleep 0.05; done"),
    );
    // Each line is taken as it comes.
    let times = Times {
        gap: Duration::ZERO,
        ..Times::default()
    };
    let (tx, rx) = mpsc::channel();
    let mut worker = Worker::new(bar.settings.clone(), tx, Arc::default(), times);
    worker.awake = true;
    worker.look(Instant::now(), true);
    worker.step(Instant::now());
    let line = |worker: &mut Worker| {
        let msg = rx.recv_timeout(WAIT).unwrap();
        assert!(matches!(msg, Msg::Line { .. }));
        worker.handle(msg);
        worker.step(Instant::now());
    };
    line(&mut worker);
    worker.sleep(Instant::now());
    worker.step(Instant::now());
    line(&mut worker);
    let next = worker.next().expect("the time to kill it");
    assert!(next > Instant::now() + program::GRACE / 4);
}

/// This process's memory, in bytes.
fn memory() -> u64 {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .unwrap();
    let kb: u64 = String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    kb * 1024
}

#[test]
fn a_flood_of_lines_is_thinned_out_to_the_last_one() {
    let bar = Bar::new();
    bar.program(
        "flood.sh",
        "i=0\nwhile [ $i -lt 20000 ]; do i=$((i+1)); echo \"{\\\"bar\\\": [\\\"$i\\\"]}\"; done\n\
         echo '{\"bar\": [\"last\"]}'\nexec sleep 600",
    );
    // These go on for as long as they are let.
    bar.program("endless.sh", "exec tr '\\0' x < /dev/zero");
    bar.program("bytes.sh", "exec tr '\\0' '\\377' < /dev/zero");
    bar.program("many.sh", "exec yes '{\"bar\": [\"many\"]}'");
    let started = Instant::now();
    let mut client = Client::new(&bar);
    client.wait("their first lines", |c| {
        c.shows("many.sh").is_some()
            && ["endless.sh", "bytes.sh"]
                .iter()
                .all(|f| !c.row(f).warnings.is_empty())
    });
    let before = memory();
    client.wait_shows("flood.sh", "last");
    client.wait("more than ten updates", |c| c.updates > 10);
    let grown = memory().saturating_sub(before);
    assert!(grown < 30 << 20, "grew by {grown} bytes");
    // Two of the four go on printing lines, and each of the four starts.
    let most = 2 * (started.elapsed().as_millis() / 100) as usize + 12;
    assert!(client.updates <= most, "{} of {most}", client.updates);
    assert!(client.updates > 10, "{}", client.updates);
    for file in ["endless.sh", "bytes.sh"] {
        let row = client.row(file);
        assert_eq!(
            row.warnings,
            ["the line is over 256 KB, the most it can be"]
        );
        assert!(runs(row));
    }
}

#[test]
fn a_line_that_cannot_be_read_keeps_the_picture_and_says_why() {
    let bar = Bar::new();
    // Each line waits until the one before has been published.
    bar.program(
        "odd.sh",
        "echo '{\"bar\": [\"good\"]}'; read x; echo nonsense; read x\n\
         printf '{\"bar\": [\"b\\377d\"]}\\n'; read x; exec sleep 600",
    );
    let mut client = Client::new(&bar);
    client.wait_shows("odd.sh", "good");
    assert!(client.row("odd.sh").warnings.is_empty());
    let printed = client.row("odd.sh").printed_ms;
    bar.click("odd.sh", "next").unwrap();
    client.wait("a warning", |c| !c.row("odd.sh").warnings.is_empty());
    let row = client.row("odd.sh");
    assert!(row.warnings[0].contains("nonsense"), "{row:?}");
    assert!(runs(row) && row.printed_ms == printed);
    assert_eq!(client.shows("odd.sh").as_deref(), Some("good"));
    bar.click("odd.sh", "next").unwrap();
    client.wait_shows("odd.sh", "b\u{fffd}d");
    assert_eq!(
        client.row("odd.sh").warnings,
        ["some of the line isn't UTF-8 text"]
    );
}

#[test]
fn a_click_reaches_the_program_and_one_that_does_not_read_holds_nothing_up() {
    let bar = Bar::new();
    let echo = "echo '{\"bar\": [\"ready\"]}'\nread -r line\n\
                printf '%s' \"$line\" > ../clicked; echo '{\"bar\": [\"clicked\"]}'\nexec sleep 600";
    bar.program("echo.sh", echo);
    bar.program("deaf.sh", "echo '{\"bar\": [\"deaf\"]}'; exec sleep 600");
    let mut client = Client::new(&bar);
    client.wait_shows("echo.sh", "ready");
    client.wait_shows("deaf.sh", "deaf");
    let id = "x".repeat(1000);
    let started = Instant::now();
    let refused = (0..2000).find_map(|_| bar.click("deaf.sh", &id).err());
    assert_eq!(refused.as_deref(), Some("it doesn't read its clicks"));
    assert!(started.elapsed() < Duration::from_secs(5));
    bar.click("echo.sh", "wa\"ke").unwrap();
    client.wait_shows("echo.sh", "clicked");
    let clicked = fs::read_to_string(bar.home.path().join("clicked")).unwrap();
    assert_eq!(clicked, r#"{"click":"wa\"ke"}"#);
    assert!(bar.click("nothing.sh", "x").is_err());
    // Its writer, stuck, doesn't keep it from ending.
    let stopping = Instant::now();
    bar.bar.stop().wait();
    assert!(stopping.elapsed() < Duration::from_secs(2));
}

#[test]
fn only_an_item_that_asks_is_told_where_the_user_is() {
    let bar = Bar::new();
    bar.program(
        "asks.sh",
        &asking("echo \"$line\" >> ../asks; show true \"$p\""),
    );
    bar.program(
        "plain.sh",
        "echo '{\"bar\": [\"plain\"]}'\nwhile read -r line; do echo \"$line\" >> ../plain; done",
    );
    let mut client = Client::new(&bar);
    client.wait_shows("asks.sh", "ready");
    client.wait_shows("plain.sh", "plain");
    // Nobody has said where the user is, so the first picture stays.
    client.follow(Duration::from_millis(400));
    assert_eq!(client.shows("asks.sh").as_deref(), Some("ready"));
    for project in ["a", "b"] {
        bar.go_to(project);
        client.wait_shows("asks.sh", project);
    }
    // The same again is no change.
    bar.go_to("b");
    bar.bar.tell(Msg::Focus(Focus::default()));
    let heard = |name| fs::read_to_string(bar.home.path().join(name)).unwrap_or_default();
    until("three lines", || heard("asks").lines().count() == 3);
    let at = |p| {
        format!(
            r#"{{"focus":{{"project":"{p}","path":"/code/{p}","worktree":"/code/{p}","branch":null}}}}"#
        )
    };
    let nowhere = r#"{"focus":{"project":null,"path":null,"worktree":null,"branch":null}}"#;
    assert_eq!(
        heard("asks"),
        format!("{}\n{}\n{nowhere}\n", at("a"), at("b"))
    );
    bar.click("plain.sh", "x").unwrap();
    until("the click", || !heard("plain").is_empty());
    assert_eq!(heard("plain"), "{\"click\":\"x\"}\n");
    assert_eq!(client.shows("plain.sh").as_deref(), Some("plain"));

    // One that starts later is told at once.
    bar.go_to("c");
    client.wait_shows("asks.sh", "c");
    bar.restart("asks.sh").unwrap();
    client.wait_shows("asks.sh", "ready");
    client.wait_shows("asks.sh", "c");
}

#[test]
fn a_prompt_answer_takes_the_old_picture_s_place_at_once() {
    let bar = Bar::with(Times {
        gap: Duration::from_secs(2),
        hold: Duration::from_secs(10),
        ..times()
    });
    bar.go_to("a");
    bar.program("asks.sh", &asking("show \"$at\" \"$p\""));
    let mut client = Client::new(&bar);
    client.wait_shows("asks.sh", "ready");
    let went = Instant::now();
    for project in ["b", "a", "b", "c"] {
        bar.go_to(project);
        client.wait(project, |c| {
            assert_ne!(c.shows("asks.sh").as_deref(), Some(""), "it blinked");
            c.shows("asks.sh").as_deref() == Some(project)
        });
    }
    assert!(went.elapsed() < Duration::from_secs(4), "it waited");
}

#[test]
fn an_item_is_hidden_until_it_prints_for_where_the_user_is() {
    // The answer an item is hidden for doesn't wait for the gap.
    let bar = Bar::with(Times {
        gap: Duration::from_secs(2),
        ..times()
    });
    let home = bar.home.path().to_owned();
    let wait = |name| {
        format!("while [ -d \"$PWD\" ] && [ ! -e ../{name} ]; do sleep 0.01; done; rm -f ../{name}")
    };
    // On `b` it answers for `a` once more, late, and then for `b`.
    let answer = format!(
        "[ \"$p\" = b ] && {{ {}; show \"$was\" late; {}; }}\nshow \"$at\" \"$p\"; was=$at",
        wait("late"),
        wait("go")
    );
    bar.program("slow.sh", &asking(&answer));
    let mut client = Client::new(&bar);
    client.wait_shows("slow.sh", "ready");
    bar.go_to("a");
    client.wait_shows("slow.sh", "a");
    for early in [true, false] {
        bar.go_to("b");
        if early {
            fs::write(home.join("late"), "").unwrap();
        }
        let hidden = |c: &Client| {
            assert_ne!(c.shows("slow.sh").as_deref(), Some("late"));
            c.shows("slow.sh").as_deref() == Some("")
        };
        client.wait("it to be hidden", hidden);
        if !early {
            fs::write(home.join("late"), "").unwrap();
            client.follow(Duration::from_millis(300));
            assert!(hidden(&client));
        }
        let row = client.row("slow.sh");
        assert!(row.picture.as_ref().unwrap().card.is_empty());
        assert!(runs(row) && row.warnings.len() == 1, "{row:?}");
        let hidden = Instant::now();
        fs::write(home.join("go"), "").unwrap();
        client.wait_shows("slow.sh", "b");
        assert!(hidden.elapsed() < Duration::from_millis(1500), "it waited");
        assert!(client.row("slow.sh").warnings.is_empty());
        bar.go_to("a");
        client.wait_shows("slow.sh", "a");
    }
}

#[test]
fn how_a_program_ended_is_told_in_words() {
    let bar = Bar::with(Times {
        again: Duration::from_millis(500),
        ..times()
    });
    let failing = [
        (
            "code.sh",
            "echo 'Traceback:' >&2; echo \"KeyError: 'cpu'\" >&2; exit 1",
            "exited with 1: KeyError: 'cpu'",
        ),
        ("quiet.sh", "exit 3", "exited with 3"),
        ("signal.sh", "kill -9 $$", "was stopped by signal 9"),
        ("silent.sh", "exit 0", "ended without printing a line"),
        (
            "drew.sh",
            "echo '{\"bar\": [\"drew\"]}'; exit 2",
            "exited with 2",
        ),
    ];
    for (file, text, _) in failing {
        bar.program(file, text);
    }
    bar.program("words.sh", "echo hello; exit 0");
    bar.program("once.sh", "echo '{\"bar\": [\"once\"]}'");
    // The last line needs no end.
    bar.program("cut.sh", "printf '{\"bar\": [\"cut\"]}'");
    bar.save("missing.py", "#!/usr/bin/nopython\n", 0o755);
    bar.save("bare.py", "print('{}')\n", 0o755);
    bar.save("empty.py", "", 0o755);
    bar.save("crlf.sh", "#!/bin/sh\r\necho\r\n", 0o755);
    let mut client = Client::new(&bar);
    for (file, _, error) in failing {
        assert_eq!(client.wait_failed(file), error, "{file}");
    }
    let StatusItemState::Failed {
        stderr, again_ms, ..
    } = &client.row("code.sh").state
    else {
        panic!()
    };
    assert_eq!(stderr.as_deref(), Some("Traceback:\nKeyError: 'cpu'"));
    assert!(again_ms.is_some());
    assert_eq!(client.shows("drew.sh").as_deref(), Some("drew"));
    let words = client.wait_failed("words.sh");
    assert!(
        words.starts_with("ended without a line to show: ") && words.contains("hello"),
        "{words}"
    );
    for (file, error) in [
        (
            "missing.py",
            "can't start: its first line names /usr/bin/nopython, which isn't there",
        ),
        (
            "bare.py",
            "can't start: its first line must name what runs it, such as #!/usr/bin/env python3",
        ),
        ("empty.py", "can't start: the file is empty"),
        (
            "crlf.sh",
            "can't start: its lines end as Windows writes them (CRLF); save it with Unix line ends (LF)",
        ),
    ] {
        assert_eq!(client.wait_failed(file), error);
    }
    for (file, text) in [("once.sh", "once"), ("cut.sh", "cut")] {
        client.wait(file, |c| {
            matches!(c.row(file).state, StatusItemState::Waiting { .. })
        });
        assert_eq!(client.shows(file).as_deref(), Some(text));
    }
    let first = client.row("once.sh").printed_ms;
    client.wait("its next run", |c| c.row("once.sh").printed_ms > first);
}

#[test]
fn a_program_that_prints_and_then_fails_looks_well_only_once_it_lasts() {
    let bar = Bar::new();
    bar.program(
        "bad.sh",
        "echo x >> ../runs; echo '{\"bar\": [\"up\"]}'; sleep 0.2\n\
         [ -e ../mended ] || exit 1; exec sleep 600",
    );
    let started = Instant::now();
    let mut client = Client::new(&bar);
    client.wait_failed("bad.sh");
    let count =
        |home: &Path| fs::read_to_string(home.join("runs")).map_or(0, |text| text.lines().count());
    let home = bar.home.path().to_owned();
    client.wait("four runs", |c| {
        assert!(c.error("bad.sh").is_some(), "it looked well in between");
        count(&home) >= 4
    });
    // Three runs of 200 ms lie between them, and waits of 100, 200 and 400 ms.
    assert!(started.elapsed() >= Duration::from_millis(1300));
    fs::write(home.join("mended"), "").unwrap();
    client.wait("it lasts", |c| runs(c.row("bad.sh")));
    assert_eq!(client.shows("bad.sh").as_deref(), Some("up"));
}

#[test]
fn the_wait_doubles_up_to_a_limit_and_starts_over_after_a_long_run() {
    let times = Times::default();
    let mut item = Item::new("a.sh", None, &None);
    let now = Instant::now();
    let waits = (0..8).map(|_| {
        item.failed(String::new(), None, times, now);
        (item.start_at.unwrap() - now).as_secs()
    });
    assert_eq!(waits.collect::<Vec<_>>(), [1, 2, 4, 8, 16, 32, 60, 60]);

    // A run of `again` counts as having worked.
    let bar = Bar::with(Times {
        again: Duration::from_millis(400),
        first_retry: Duration::from_millis(1),
        ..self::times()
    });
    let env = BTreeMap::new();
    let (tx, rx) = mpsc::channel();
    bar.program("long.sh", "exec sleep 600");
    let path = bar.folder().join("long.sh");
    let program = Program::start(&path, &bar.folder(), &env, 1, &tx).unwrap();
    program.kill();
    let Ok(Msg::Ended { status, .. }) = rx.recv_timeout(WAIT) else {
        panic!()
    };
    let later = program.started + times.again;
    item.program = Some(program);
    item.ended(status, &bar.folder(), times, later);
    assert_eq!((item.start_at.unwrap() - later).as_secs(), 1);
}

#[test]
fn an_svg_is_read_with_the_line_and_again_when_it_changes() {
    let bar = Bar::new();
    let home = bar.home.path().to_owned();
    bar.save("a.svg", "<svg>1</svg>", 0o644);
    bar.program(
        "draw.sh",
        &leaving_one(&home, "x").replace("[\"x\"]", "[{\"svg\": \"a.svg\"}]"),
    );
    // None of these is waited for.
    let named = ["pipe.svg", "zero.svg", "big.svg", "none.svg"];
    let pieces = named
        .map(|name| format!("{{\"svg\": \"{name}\"}}"))
        .join(", ");
    bar.program(
        "odd.sh",
        &format!("echo '{{\"bar\": [\"odd\", {pieces}]}}'; exec sleep 600"),
    );
    let pipe = bar.folder().join("pipe.svg");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    std::os::unix::fs::symlink("/dev/zero", bar.folder().join("zero.svg")).unwrap();
    bar.save("big.svg", &"x".repeat(70_000), 0o644);

    let svg = |c: &Client| match &c.rows["draw.sh"].picture.as_ref()?.bar.first()?.shape {
        Shape::Svg { svg, .. } => Some(svg.clone()),
        _ => None,
    };
    let mut client = Client::new(&bar);
    client.wait("the drawing", |c| svg(c).as_deref() == Some("<svg>1</svg>"));
    client.wait_shows("odd.sh", "odd");
    let warnings = &client.row("odd.sh").warnings;
    assert_eq!(warnings.len(), 4, "{warnings:?}");
    let pid = bar.pid("pid");
    let printed = client.row("draw.sh").printed_ms;
    bar.save("a.svg", "<svg>2</svg>", 0o644);
    client.wait("the new one", |c| svg(c).as_deref() == Some("<svg>2</svg>"));
    assert_eq!(client.row("draw.sh").printed_ms, printed);
    assert!(lives(pid));
    assert!(!home.join("pid").exists(), "it was started again");
    // One that comes later is drawn then.
    bar.save("none.svg", "<svg/>", 0o644);
    client.wait("one warning less", |c| c.row("odd.sh").warnings.len() == 3);
}

#[test]
fn programs_run_in_their_folder_with_the_channel_and_no_other_chasm_variable() {
    let bar = Bar::new();
    let cli = bar.home.path().join("cli");
    fs::create_dir(&cli).unwrap();
    let chasm = cli.join("chasm");
    fs::write(&chasm, "#!/bin/sh\necho matching\n").unwrap();
    fs::set_permissions(&chasm, fs::Permissions::from_mode(0o755)).unwrap();
    // SAFETY: nextest gives this test a process, and the thread that reads
    // the environment does so only for the program saved below.
    unsafe { std::env::set_var(crate::launch::CLI_BIN_ENV, &chasm) };
    bar.program(
        "env.sh",
        "pwd > ../cwd; env | grep ^CHASM_ > ../env; chasm > ../found\n\
         echo '{\"bar\": [\"ok\"]}'; exec sleep 600",
    );
    let mut client = Client::new(&bar);
    client.wait_shows("env.sh", "ok");
    let read = |name| fs::read_to_string(bar.home.path().join(name)).unwrap();
    assert_eq!(read("env"), "CHASM_CHANNEL=test-items\n");
    // `chasm` is the one matching this chasmd.
    assert_eq!(read("found"), "matching\n");
    let cwd = PathBuf::from(read("cwd").trim());
    assert_eq!(
        fs::canonicalize(cwd).unwrap(),
        fs::canonicalize(bar.folder()).unwrap()
    );
}

/// Between messages the thread sleeps until told, unless items may change.
#[test]
fn the_thread_wakes_by_itself_only_while_there_is_something_to_look_at() {
    let bar = Bar::new();
    let settings = bar.settings.clone();
    let mut worker = Worker::new(settings, bar.bar.tx.clone(), Arc::default(), times());
    assert_eq!(worker.next(), None);
    let now = Instant::now();
    // Somebody looks, and there is no folder.
    worker.awake = true;
    worker.look(now, true);
    assert_eq!(worker.next(), None);
    assert!(worker.no_folder.load(Ordering::Relaxed));
    fs::create_dir(bar.folder()).unwrap();
    worker.look(now, true);
    assert!(worker.next().is_some());
    // Nobody does any more.
    worker.sleep(now);
    assert_eq!(worker.next(), None);
}
