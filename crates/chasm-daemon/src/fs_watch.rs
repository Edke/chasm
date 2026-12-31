//! Waits for a worktree's files to change, so a client showing its changes
//! reads them again. A worktree is watched while clients wait on it, and
//! for a while after, so a client asking again soon misses nothing.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use chasm_catalog::Tools;
use notify::{EventKind, RecursiveMode, Watcher};

/// A change is answered once the files stayed the same this long...
const QUIET: Duration = Duration::from_millis(300);
/// ...or only this long, where none was answered for [`SETTLE`]...
const LONE_QUIET: Duration = Duration::from_millis(100);
/// ...or this long after the waiter saw it, if they keep changing.
const SETTLE: Duration = Duration::from_secs(2);
/// How long a worktree stays watched with no one waiting.
const LINGER: Duration = Duration::from_secs(60);
/// Changes counted together at most.
const BATCH: usize = 4096;
pub(crate) const RETRY: Duration = Duration::from_secs(30);

/// A wait as its client asked it: the connection and its request.
pub(crate) type Asked = (u64, u32);

pub(crate) struct Watches {
    // Callbacks share only the stamps and condition variable. They must
    // never own or join the watcher that calls them.
    registry: Mutex<Registry>,
    state: Arc<Mutex<State>>,
    moved: Arc<Condvar>,
}

#[derive(Default)]
struct Registry {
    watchers: HashMap<PathBuf, notify::RecommendedWatcher>,
    retry: HashSet<PathBuf>,
}

struct Member {
    top: PathBuf,
    directory: Directory,
    linked: Option<Linked>,
    tools: Tools,
}

impl Member {
    fn new(tools: &Tools, top: &Path, directory: Directory) -> Result<Self, String> {
        Ok(Self {
            top: top.to_owned(),
            directory,
            linked: linked_git_dir(top)
                .map_err(|e| format!("cannot watch {}: {e}", top.display()))?,
            tools: tools.clone(),
        })
    }

    fn common(&self) -> PathBuf {
        self.linked
            .as_ref()
            .map_or_else(|| self.top.join(".git"), |l| l.common.clone())
    }
}

fn identity(top: &Path) -> Option<Directory> {
    use chasm_core::os::file_identity;
    Some(Directory {
        top: file_identity(top).ok()?,
        git: file_identity(&top.join(".git")).ok(),
    })
}

type ChangeListener = Box<dyn Fn() + Send + Sync>;

struct State {
    /// Counts the changes seen in every worktree, from when chasmd started:
    /// a worktree watched again starts past what was answered before.
    clock: u64,
    next_sweep: Instant,
    watched: HashMap<PathBuf, Watch>,
    failed: HashMap<PathBuf, FailedWatch>,
    /// The waits asked and not yet ended.
    asked: HashSet<Asked>,
    /// Callbacks woken when any watched checkout's stamp advances.
    listeners: Vec<ChangeListener>,
}

#[derive(PartialEq, Eq, Clone, Copy)]
struct Directory {
    top: (u64, u64),
    git: Option<(u64, u64)>,
}

struct FailedWatch {
    directory: Directory,
    retry_at: Instant,
    error: String,
}

/// A new watch advances the moved and shared counts after an observation gap.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Stamp {
    pub moved: u64,
    pub shared: u64,
    /// A hint that a checkout's HEAD may no longer match the catalog.
    pub heads: u64,
}

/// What a passive stamp read sees without extending a watch's [`LINGER`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Peek {
    Watched(Stamp),
    Dormant,
    Failed,
}

struct Watch {
    member: Option<Arc<Member>>,
    shared: u64,
    heads: u64,
    /// The `clock` at its last change.
    moved: u64,
    /// When it last changed.
    at: Instant,
    /// When a waiter was last told of a change.
    told: Option<Instant>,
    waiters: usize,
    /// When the last waiter left.
    idle_since: Instant,
    /// Local branch names (`refs/heads/<name>`) this checkout cares about
    /// (its own checked-out branch and its resolved target branch). `None`
    /// receives all `refs/heads/*` changes conservatively.
    branches: Option<HashSet<String>>,
}

impl Default for Watches {
    fn default() -> Self {
        let start = (chasm_core::clock::system_ms() as u64).max(1);
        Self {
            registry: Mutex::default(),
            state: Arc::new(Mutex::new(State {
                clock: start,
                next_sweep: Instant::now(),
                watched: HashMap::new(),
                failed: HashMap::new(),
                asked: HashSet::new(),
                listeners: Vec::new(),
            })),
            moved: Arc::default(),
        }
    }
}

impl Watches {
    /// Records the wait `asked` before it starts, so an [`Watches::end`]
    /// that comes first ends it. Its asker ends it once answered.
    pub(crate) fn ask(&self, asked: Asked) {
        self.state.lock().unwrap().asked.insert(asked);
    }

    /// Ends the wait `asked`, if it still waits.
    pub(crate) fn end(&self, asked: Asked) {
        if self.state.lock().unwrap().asked.remove(&asked) {
            self.moved.notify_all();
        }
    }

    /// Waits until the files of the worktree at `top`, or what git
    /// compares them to, changed since `seen` and settled, at most `limit`,
    /// and returns its last change's count. One not watched yet counts as
    /// changed. Files `git` says are ignored don't count. Stops waiting once
    /// `asked` is ended, or soon after `gone` says no one wants the answer.
    pub(crate) fn wait(
        self: &Arc<Self>,
        tools: &Tools,
        top: &Path,
        seen: u64,
        limit: Duration,
        asked: Asked,
        gone: impl Fn() -> bool,
    ) -> Result<u64, String> {
        self.cleanup();
        self.acquire(tools, top, true)?;
        let mut state = self.state.lock().unwrap();
        let until = Instant::now() + limit;
        let mut first: Option<(Instant, Duration)> = None;
        let moved = loop {
            // Watches with a waiter aren't swept.
            let watch = &state.watched[top];
            let now = Instant::now();
            let wait = if !state.asked.contains(&asked) {
                break watch.moved;
            } else if watch.moved != seen {
                // An agent that keeps writing isn't followed write by write:
                // only the first change after a while is told of soon.
                let (first, quiet) = *first.get_or_insert_with(|| {
                    let lone = watch.told.is_none_or(|told| now > told + SETTLE);
                    (now, if lone { LONE_QUIET } else { QUIET })
                });
                let settled = (watch.at + quiet).min(first + SETTLE);
                if now >= settled {
                    let moved = watch.moved;
                    state.watched.get_mut(top).expect("watched").told = Some(now);
                    break moved;
                }
                settled - now
            } else if now >= until || gone() {
                break watch.moved;
            } else {
                (until - now).min(Duration::from_secs(1))
            };
            state = self.moved.wait_timeout(state, wait).unwrap().0;
        };
        state.asked.remove(&asked);
        let watch = state.watched.get_mut(top).expect("watched");
        watch.waiters -= 1;
        if watch.waiters == 0 {
            watch.idle_since = Instant::now();
        }
        Ok(moved)
    }

    /// The count of the last change of the worktree at `top`, watching it
    /// from now, for [`LINGER`] past the last call, if it isn't. A change
    /// counts the moment it is seen, before a waiter is answered, so
    /// what was read after the count was taken is current for as long as
    /// the count is the same.
    pub(crate) fn stamp(self: &Arc<Self>, tools: &Tools, top: &Path) -> Result<u64, String> {
        self.cleanup();
        self.diff_stamp(tools, top).map(|s| s.moved)
    }

    pub(crate) fn diff_stamp(self: &Arc<Self>, tools: &Tools, top: &Path) -> Result<Stamp, String> {
        self.acquire(tools, top, false)
    }

    /// Pin a waiter's watch before releasing the lock. A deleted and
    /// recreated directory needs a new native watch even at the same path.
    fn acquire(&self, tools: &Tools, top: &Path, waiter: bool) -> Result<Stamp, String> {
        let mut registry = self.registry.lock().unwrap();
        self.prepare(&mut registry, tools, [top]);
        self.sample(top, waiter)
    }

    /// Registers a non-blocking callback invoked whenever any watched
    /// checkout's stamp advances.
    pub(crate) fn on_change(&self, listener: impl Fn() + Send + Sync + 'static) {
        self.state
            .lock()
            .unwrap()
            .listeners
            .push(Box::new(listener));
    }

    /// Scopes `refs/heads/<branch>` invalidations for `top` to `branches`
    /// (`None` receives all branch ref changes conservatively).
    pub(crate) fn set_branches(&self, top: &Path, branches: Option<HashSet<String>>) {
        if let Some(watch) = self.state.lock().unwrap().watched.get_mut(top) {
            watch.branches = branches;
        }
    }

    /// Reads current stamps without registering new watches, statting
    /// directories, or resetting [`LINGER`] idle timers.
    pub(crate) fn peek_stamps<'a>(
        &self,
        paths: impl Iterator<Item = Option<&'a Path>>,
    ) -> Vec<Option<Peek>> {
        let state = self.state.lock().unwrap();
        paths
            .map(|p| {
                p.map(|top| {
                    if let Some(watch) = state.watched.get(top)
                        && watch.member.is_some()
                    {
                        Peek::Watched(Stamp {
                            moved: watch.moved,
                            shared: watch.shared,
                            heads: watch.heads,
                        })
                    } else if state.failed.contains_key(top) {
                        Peek::Failed
                    } else {
                        Peek::Dormant
                    }
                })
            })
            .collect()
    }

    /// Register a catalog's new checkouts together so backends such as
    /// FSEvents can start a single stream with all its roots.
    pub(crate) fn diff_stamps<'a>(
        &self,
        tools: &Tools,
        paths: impl Iterator<Item = Option<&'a Path>>,
    ) -> Vec<Option<Stamp>> {
        let paths: Vec<_> = paths.collect();
        let mut registry = self.registry.lock().unwrap();
        self.prepare(&mut registry, tools, paths.iter().flatten().copied());
        paths
            .into_iter()
            .map(|p| p.and_then(|top| self.sample(top, false).ok()))
            .collect()
    }

    fn sample(&self, top: &Path, waiter: bool) -> Result<Stamp, String> {
        let mut state = self.state.lock().unwrap();
        if let Some(watch) = state.watched.get_mut(top)
            && watch.member.is_some()
        {
            watch.idle_since = Instant::now();
            watch.waiters += usize::from(waiter);
            return Ok(Stamp {
                moved: watch.moved,
                shared: watch.shared,
                heads: watch.heads,
            });
        }
        Err(state.failed.get(top).map_or_else(
            || format!("cannot watch {}", top.display()),
            |f| f.error.clone(),
        ))
    }

    fn prepare<'a>(
        &self,
        registry: &mut Registry,
        tools: &Tools,
        paths: impl IntoIterator<Item = &'a Path>,
    ) {
        let mut groups = HashMap::<PathBuf, Vec<Arc<Member>>>::new();
        for top in paths {
            let directory = identity(top);
            let mut state = self.state.lock().unwrap();
            if let Some(watch) = state.watched.get_mut(top)
                && let Some(member) = &watch.member
            {
                if Some(member.directory) == directory {
                    continue;
                }
                groups.entry(member.common()).or_default();
                watch.member = None;
                state.record(top, Change::Shared, &self.moved);
            }
            let Some(directory) = directory else { continue };
            if state
                .failed
                .get(top)
                .is_some_and(|f| f.directory == directory && Instant::now() < f.retry_at)
            {
                continue;
            }
            drop(state);
            match Member::new(tools, top, directory) {
                Ok(member) => groups
                    .entry(member.common())
                    .or_default()
                    .push(Arc::new(member)),
                Err(error) => self.fail(top, directory, error),
            }
        }
        for (common, additions) in groups {
            self.update(registry, &common, &additions);
        }
    }

    fn fail(&self, top: &Path, directory: Directory, error: String) {
        self.state.lock().unwrap().failed.insert(
            top.to_owned(),
            FailedWatch {
                directory,
                retry_at: Instant::now() + RETRY,
                error,
            },
        );
    }

    fn update(&self, registry: &mut Registry, common: &Path, additions: &[Arc<Member>]) {
        let mut members: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .watched
            .values()
            .filter_map(|w| w.member.clone())
            .filter(|m| m.common() == common)
            .collect();
        // A missing sibling must not prevent registration of a live checkout.
        members.retain(|m| {
            if identity(&m.top) == Some(m.directory) {
                return true;
            }
            let mut state = self.state.lock().unwrap();
            state.watched.get_mut(&m.top).unwrap().member = None;
            state.record(&m.top, Change::Shared, &self.moved);
            false
        });
        members.extend_from_slice(additions);
        if members.is_empty() {
            registry.watchers.remove(common);
            registry.retry.remove(common);
            return;
        }

        // Keep the old stream live until its replacement is ready. Joining
        // either stream while holding state could block its callback forever.
        let watcher = match self.watcher(common, &members) {
            Ok(watcher) => watcher,
            Err(error) => {
                if additions.len() > 1 {
                    for member in additions {
                        self.update(registry, common, std::slice::from_ref(member));
                    }
                } else {
                    if let Some(m) = additions.first() {
                        self.fail(&m.top, m.directory, error);
                    }
                    if registry.watchers.contains_key(common) {
                        registry.retry.insert(common.to_owned());
                    }
                }
                return;
            }
        };
        registry.retry.remove(common);
        let old = registry.watchers.insert(common.to_owned(), watcher);
        // A backend may discard queued events on shutdown. Advance every
        // surviving stamp after registration to cover that observation gap.
        let mut state = self.state.lock().unwrap();
        state.clock += 1;
        let moved = state.clock;
        for member in members {
            let top = &member.top;
            state.failed.remove(top);
            let watch = state.watched.entry(top.clone()).or_insert_with(|| Watch {
                member: None,
                moved,
                shared: moved,
                heads: 0,
                at: Instant::now(),
                told: None,
                waiters: 0,
                idle_since: Instant::now(),
                branches: None,
            });
            watch.member = Some(member);
            watch.moved = moved;
            watch.shared = moved;
            watch.at = Instant::now();
        }
        state.notify(&self.moved);
        drop(state);
        drop(old);
    }

    /// Called once per diff polling pass, even when no checkout is followed.
    pub(crate) fn cleanup(&self) {
        self.sweep();
    }

    fn sweep(&self) -> usize {
        let mut registry = self.registry.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        if now < state.next_sweep {
            return 0;
        }
        state.next_sweep = now + Duration::from_secs(1);
        state.failed.retain(|_, failure| now < failure.retry_at);
        let before = state.watched.len();
        let mut dirty = std::mem::take(&mut registry.retry);
        state.watched.retain(|_, watch| {
            if watch.waiters > 0 || watch.idle_since.elapsed() < LINGER {
                return true;
            }
            if let Some(member) = &watch.member {
                dirty.insert(member.common());
            }
            false
        });
        let removed = before - state.watched.len();
        drop(state);
        for common in dirty {
            self.update(&mut registry, &common, &[]);
        }
        removed
    }

    fn watcher(
        &self,
        common: &Path,
        members: &[Arc<Member>],
    ) -> Result<notify::RecommendedWatcher, String> {
        let mut routes = Routes::new(common, members, self.state.clone(), self.moved.clone());
        // Asking git what it ignores takes a while, so not on the backend's
        // thread: what changes meanwhile is asked together after. Windows
        // delivers changes in an I/O completion callback, where running git
        // can block further completions, including pipe reads.
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("watch".into())
            .spawn(move || {
                while let Ok(event) = receive.recv() {
                    let mut waiting = vec![event];
                    waiting.extend(receive.try_iter().take(BATCH - 1));
                    routes.take(&waiting);
                }
            })
            .map_err(|e| e.to_string())?;
        let handler = move |event| {
            let _ = send.send(event);
        };
        // Links aren't followed, as git doesn't. inotify has one watch a
        // directory, whatever it is reached by, so one a link leads to would
        // tell of its changes under the link's path, which git may ignore.
        let config = notify::Config::default().with_follow_symlinks(false);
        let mut watcher =
            notify::RecommendedWatcher::new(handler, config).map_err(|e| e.to_string())?;
        let mut roots: Vec<_> = members.iter().map(|m| m.top.as_path()).collect();
        if !roots.iter().any(|root| common.starts_with(root)) {
            roots.push(common);
        }
        let mut paths = watcher.paths_mut();
        for root in roots {
            paths
                .add(root, RecursiveMode::Recursive)
                .map_err(|e| format!("cannot watch {}: {e}", root.display()))?;
        }
        paths.commit().map_err(|e| e.to_string())?;
        if let Some(m) = members
            .iter()
            .find(|m| identity(&m.top) != Some(m.directory))
        {
            return Err(format!(
                "directory changed while watching {}",
                m.top.display()
            ));
        }
        Ok(watcher)
    }

    /// Counts a change in the worktree at `top`, as its files moving does.
    pub(crate) fn changed(&self, top: &Path) {
        self.record(top, Change::Shared);
    }

    /// Wake the checkout's Changes panel without invalidating sibling stats.
    pub(crate) fn target_retry(&self, top: &Path) {
        self.record(top, Change::Local);
    }

    fn record(&self, top: &Path, change: Change) {
        self.state.lock().unwrap().record(top, change, &self.moved);
    }
}

impl State {
    fn notify(&self, moved: &Condvar) {
        moved.notify_all();
        for listener in &self.listeners {
            listener();
        }
    }

    fn record(&mut self, top: &Path, change: Change, moved: &Condvar) {
        self.clock += 1;
        let clock = self.clock;
        if let Some(watch) = self.watched.get_mut(top) {
            watch.moved = clock;
            if change >= Change::Shared {
                watch.shared = clock;
            }
            if change == Change::Heads {
                watch.heads = clock;
            }
            watch.at = Instant::now();
            self.notify(moved);
        }
    }
}

/// The checkouts one watcher's changes go to.
struct Routes {
    common: PathBuf,
    members: Vec<(Arc<Member>, Ignored)>,
    /// The members by the directories whose changes can be theirs: what
    /// [`classify`] looks for a path under.
    within: HashMap<PathBuf, Vec<usize>>,
    state: Arc<Mutex<State>>,
    moved: Arc<Condvar>,
}

impl Routes {
    fn new(
        common: &Path,
        members: &[Arc<Member>],
        state: Arc<Mutex<State>>,
        moved: Arc<Condvar>,
    ) -> Self {
        let mut within: HashMap<PathBuf, Vec<usize>> = HashMap::new();
        for (at, member) in members.iter().enumerate() {
            let linked = member.linked.iter().flat_map(|l| [&l.own, &l.common]);
            for dir in linked.chain([&member.top]) {
                within.entry(dir.clone()).or_default().push(at);
            }
        }
        Self {
            common: common.to_owned(),
            members: members
                .iter()
                .map(|m| (m.clone(), Ignored::new(&m.tools, &m.top)))
                .collect(),
            within,
            state,
            moved,
        }
    }

    /// For each member, which of `events` can change it, in order: those
    /// under its directories, and those `broadcasts` or an error has for
    /// all. A build in one worktree writes many files, none of them
    /// another's.
    fn sort(
        &self,
        events: &[notify::Result<notify::Event>],
        broadcasts: &[Option<CommonEvent>],
        scopes: Option<&[Option<HashSet<String>>]>,
    ) -> Vec<Vec<usize>> {
        let mut theirs = vec![Vec::new(); self.members.len()];
        for (n, event) in events.iter().enumerate() {
            let mut add = |at: usize| {
                if theirs[at].last() != Some(&n) {
                    theirs[at].push(n);
                }
            };
            match (event, &broadcasts[n]) {
                (_, Some(CommonEvent::All(Change::None))) => {}
                (_, Some(CommonEvent::Branch(branch))) => {
                    for at in 0..self.members.len() {
                        let interested = scopes
                            .and_then(|s| s[at].as_ref())
                            .is_none_or(|set| set.contains(branch));
                        if interested {
                            add(at);
                        }
                    }
                }
                (Ok(event), None) => (event.paths.iter())
                    .flat_map(|path| path.ancestors())
                    .filter_map(|dir| self.within.get(dir))
                    .flatten()
                    .for_each(|&at| add(at)),
                _ => (0..self.members.len()).for_each(add),
            }
        }
        theirs
    }

    fn member_scopes(&self) -> Vec<Option<HashSet<String>>> {
        let state = self.state.lock().unwrap();
        self.members
            .iter()
            .map(|(m, _)| state.watched.get(&m.top).and_then(|w| w.branches.clone()))
            .collect()
    }

    /// Counts the changes `events` tell of, in the order they came. Those
    /// that count whatever git ignores are counted first; git is asked once
    /// for all the paths only it can tell, and not at all where the
    /// checkout's change is counted already: one count covers every change
    /// seen before it.
    fn take(&mut self, events: &[notify::Result<notify::Event>]) {
        let broadcasts: Vec<_> = events
            .iter()
            .map(|e| e.as_ref().ok().and_then(|e| common_change(e, &self.common)))
            .collect();
        let has_branch_event = broadcasts
            .iter()
            .any(|b| matches!(b, Some(CommonEvent::Branch(_))))
            || events.iter().zip(&broadcasts).any(|(e, b)| {
                b.is_none()
                    && e.as_ref().is_ok_and(|ev| {
                        ev.paths.iter().any(|p| {
                            p.strip_prefix(&self.common)
                                .ok()
                                .and_then(branch_ref)
                                .is_some()
                        })
                    })
            });
        let scopes = has_branch_event.then(|| self.member_scopes());
        let theirs = self.sort(events, &broadcasts, scopes.as_deref());
        let mut unsure = Vec::new();
        for (at, (member, ignored)) in self.members.iter_mut().enumerate() {
            let scope = scopes.as_ref().and_then(|s| s[at].as_ref());
            let mut counted = Change::None;
            let mut asking = Vec::new();
            for &n in &theirs[at] {
                let change = match (&events[n], &broadcasts[n]) {
                    (_, Some(CommonEvent::All(change))) => *change,
                    (_, Some(CommonEvent::Branch(_))) => Change::Heads,
                    (Err(_), None) => Change::Shared,
                    (Ok(event), None) => {
                        let mut change = Change::None;
                        for path in &event.paths {
                            if let Some(scope) = scope
                                && let Ok(rel) = path.strip_prefix(&self.common)
                                && let Some(branch) = branch_ref(rel)
                                && !scope.contains(&branch)
                            {
                                continue;
                            }
                            let of = classify(path, &member.top, member.linked.as_ref());
                            change = change.max(match of {
                                Change::Local => match ignored.known(path) {
                                    Known::Ignored => Change::None,
                                    Known::Counts => Change::Local,
                                    Known::Ask(parts) => {
                                        asking.push(parts);
                                        Change::None
                                    }
                                },
                                of => of,
                            });
                        }
                        change
                    }
                };
                if change >= Change::Index {
                    ignored.known.clear();
                }
                counted = counted.max(change);
            }
            if counted != Change::None {
                Self::record(&self.state, &self.moved, member, counted);
            } else if !asking.is_empty() {
                unsure.push((at, asking));
            }
        }
        for (at, asking) in unsure {
            let (member, ignored) = &mut self.members[at];
            if ignored.any_counts(&asking) {
                Self::record(&self.state, &self.moved, member, Change::Local);
            }
        }
    }

    fn record(state: &Mutex<State>, moved: &Condvar, member: &Arc<Member>, change: Change) {
        let mut state = state.lock().unwrap();
        if state
            .watched
            .get(&member.top)
            .and_then(|w| w.member.as_ref())
            .is_some_and(|m| Arc::ptr_eq(m, member))
        {
            state.record(&member.top, change, moved);
        }
    }
}

/// Which paths of a worktree git ignores, asked of git once a path and
/// kept until an ignore file changes. A directory git ignores holds no
/// file it doesn't (one holding a tracked file isn't ignored).
struct Ignored {
    tools: Tools,
    top: PathBuf,
    known: HashMap<PathBuf, bool>,
    /// The git processes started.
    #[cfg(test)]
    asks: usize,
}

/// What is known of a changed path without asking git.
enum Known {
    Ignored,
    Counts,
    /// Git ignores it if it ignores any of these: the path and the
    /// directories it is in, the outermost first.
    Ask(Vec<PathBuf>),
}

impl Ignored {
    fn new(tools: &Tools, top: &Path) -> Self {
        Self {
            tools: tools.clone(),
            top: top.to_owned(),
            known: HashMap::new(),
            #[cfg(test)]
            asks: 0,
        }
    }

    /// What is known of `path`, a file under the worktree or in its git
    /// directories (which aren't ignored).
    fn known(&mut self, path: &Path) -> Known {
        let ignores = path.file_name().is_some_and(|n| n == ".gitignore");
        if ignores || path.ends_with("info/exclude") {
            // What git ignores may have changed.
            self.known.clear();
        }
        let Ok(mut rel) = path.strip_prefix(&self.top) else {
            return Known::Counts;
        };
        if ignores {
            // It counts though it ignores itself, as one of `*` does: the
            // files beside it are ignored from now on. In a directory git
            // ignores it changes nothing.
            rel = rel.parent().unwrap_or(rel);
        }
        if rel.starts_with(".git") || rel.as_os_str().is_empty() {
            return Known::Counts;
        }
        let mut unknown = Vec::new();
        for part in rel.ancestors().filter(|a| !a.as_os_str().is_empty()) {
            match self.known.get(part) {
                Some(true) => return Known::Ignored,
                Some(false) => {}
                None => unknown.push(part.to_owned()),
            }
        }
        if unknown.is_empty() {
            return Known::Counts;
        }
        unknown.reverse();
        Known::Ask(unknown)
    }

    /// Whether git ignores not all of the paths `asking` is of. One git
    /// can't tell of counts.
    fn any_counts(&mut self, asking: &[Vec<PathBuf>]) -> bool {
        let mut parts: Vec<&Path> = Vec::new();
        let mut seen = HashSet::new();
        for part in asking.iter().flatten() {
            if seen.insert(part.as_path()) {
                parts.push(part);
            }
        }
        while !parts.is_empty() {
            let told = self.ask(&parts);
            for (part, ignored) in parts.iter().zip(&told) {
                self.known.insert(part.to_path_buf(), *ignored);
            }
            // Git gives up at a path it can't tell of, such as one in a
            // submodule, and can't tell of what is under it either.
            let Some(unknown) = parts.get(told.len()).copied() else {
                break;
            };
            parts.drain(..=told.len());
            parts.retain(|part| !part.starts_with(unknown));
        }
        asking
            .iter()
            .any(|parts| !parts.iter().any(|p| self.known.get(p) == Some(&true)))
    }

    /// Whether git ignores each of `paths`, in order, up to the first it
    /// can't tell of.
    fn ask(&mut self, paths: &[&Path]) -> Vec<bool> {
        #[cfg(test)]
        {
            self.asks += 1;
        }
        let mut cmd = self.tools.command(&self.tools.git);
        #[cfg(windows)]
        cmd.current_dir(&self.top);
        #[cfg(unix)]
        cmd.arg("-C").arg(&self.top);
        // Told of every path, with the pattern that decides it.
        cmd.args(["check-ignore", "-z", "--stdin", "--verbose"])
            .arg("--non-matching")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let Ok(mut child) = chasm_core::spawn::spawn(&mut cmd) else {
            return Vec::new();
        };
        let mut stdin = child.stdin.take().expect("piped");
        let out = std::thread::scope(|scope| {
            // Git answers as it reads, so it stops reading once its answers
            // fill their pipe.
            scope.spawn(move || {
                for path in paths {
                    let path = path.as_os_str().as_encoded_bytes();
                    if stdin.write_all(path).is_err() || stdin.write_all(b"\0").is_err() {
                        break;
                    }
                }
            });
            child.wait_with_output()
        });
        let Ok(out) = out else {
            return Vec::new();
        };
        let mut fields: Vec<&[u8]> = out.stdout.split(|b| *b == 0).collect();
        // After the last field's end.
        fields.pop();
        // The file and line of the pattern, the pattern, the path. No
        // pattern, or one that says not to ignore, leaves it counted.
        fields
            .as_chunks()
            .0
            .iter()
            .take(paths.len())
            .map(|[_, _, pattern, _]| !pattern.is_empty() && !pattern.starts_with(b"!"))
            .collect()
    }
}

/// A linked worktree's git directories.
struct Linked {
    /// Its own, with its index and HEAD.
    own: PathBuf,
    /// The repository's, with the branches, and holding `own`.
    common: PathBuf,
}

fn linked_git_dir(top: &Path) -> std::io::Result<Option<Linked>> {
    let dot_git = top.join(".git");
    if dot_git.is_dir() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(dot_git)?;
    let dir = text
        .strip_prefix("gitdir:")
        .ok_or_else(|| std::io::Error::other("invalid gitfile"))?;
    let own = chasm_core::os::canonicalize(top.join(dir.trim()))?;
    let common = match std::fs::read_to_string(own.join("commondir")) {
        Ok(path) => chasm_core::os::canonicalize(own.join(path.trim()))?,
        // A separate git directory or a submodule has no commondir.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && own.join("objects").is_dir() => {
            own.clone()
        }
        Err(e) => return Err(e),
    };
    Ok(Some(Linked { own, common }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Change {
    None,
    Local,
    Index,
    Shared,
    Heads,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CommonEvent {
    All(Change),
    Branch(String),
}

/// If `rel` (under the common git dir) is a local branch ref under
/// `refs/heads/`, returns its branch name with any `.lock` suffix stripped.
fn branch_ref(rel: &Path) -> Option<String> {
    let rest = rel.strip_prefix("refs/heads").ok()?;
    if rest.as_os_str().is_empty() {
        return None;
    }
    let name = rest.to_string_lossy();
    #[cfg(windows)]
    let name = name.replace('\\', "/");
    let name = name.strip_suffix(".lock").unwrap_or(&name);
    (!name.is_empty()).then(|| name.to_owned())
}

/// Classify common metadata once, especially the volume of object writes.
/// Indexes and linked metadata need the owning checkout. A rename can
/// cross roots, so classify both ends for each member.
fn common_change(event: &notify::Event, common: &Path) -> Option<CommonEvent> {
    if event.need_rescan() {
        return Some(CommonEvent::All(Change::Shared));
    }
    if matches!(event.kind, EventKind::Access(_)) {
        return Some(CommonEvent::All(Change::None));
    }
    #[cfg(windows)]
    if matches!(
        event.kind,
        EventKind::Modify(notify::event::ModifyKind::Any)
    ) && !event.paths.is_empty()
        && event.paths.iter().all(|p| p.is_dir())
    {
        return Some(CommonEvent::All(Change::None));
    }
    match event.paths.as_slice() {
        [] => Some(CommonEvent::All(Change::Shared)),
        [path] => {
            let rel = path.strip_prefix(common).ok()?;
            if rel == Path::new("index") || rel.starts_with("worktrees") || operation(rel) {
                return None;
            }
            if let Some(branch) = branch_ref(rel) {
                return Some(CommonEvent::Branch(branch));
            }
            Some(CommonEvent::All(git(rel, false)))
        }
        [a, b] => {
            let ra = a.strip_prefix(common).ok()?;
            let rb = b.strip_prefix(common).ok()?;
            let ba = branch_ref(ra)?;
            let bb = branch_ref(rb)?;
            (ba == bb).then_some(CommonEvent::Branch(ba))
        }
        _ => None,
    }
}

/// What a stopped rebase, merge or cherry-pick keeps in a checkout's own
/// git directory.
fn operation(rel: &Path) -> bool {
    [
        "rebase-merge",
        "rebase-apply",
        "REBASE_HEAD",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
    ]
    .iter()
    .any(|name| rel.starts_with(name))
}

fn git(rel: &Path, own: bool) -> Change {
    if own && rel == Path::new("index") {
        Change::Index
    } else if own && operation(rel) {
        Change::Local
    } else if rel == Path::new("HEAD")
        || rel == Path::new("packed-refs")
        || rel.starts_with("refs/heads")
        || rel.starts_with("reftable")
    {
        Change::Heads
    } else if [
        "config",
        "config.worktree",
        "info/exclude",
        "info/attributes",
        "shallow",
    ]
    .iter()
    .any(|name| rel == Path::new(name))
        || rel.starts_with("refs")
    {
        Change::Shared
    } else {
        Change::None
    }
}

fn classify(path: &Path, top: &Path, linked: Option<&Linked>) -> Change {
    if let Some(linked) = linked {
        if let Ok(rel) = path.strip_prefix(&linked.own) {
            return git(rel, true);
        }
        if let Ok(rel) = path.strip_prefix(&linked.common) {
            return git(rel, false);
        }
    }
    let Ok(rel) = path.strip_prefix(top) else {
        return Change::None;
    };
    let mut parts = rel.components();
    match parts.next() {
        Some(Component::Normal(first)) if first == ".git" => git(parts.as_path(), true),
        _ if rel
            .file_name()
            .is_some_and(|name| name == chasm_worktree::config::PROJECT_FILE) =>
        {
            Change::Shared
        }
        _ => Change::Local,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use super::{Change, Linked, Tools, Watches, classify};

    #[test]
    fn a_change_counts_unless_it_is_in_git_s_directories_but_an_index_head_or_branch() {
        let linked = Linked {
            own: "/repo/.git/worktrees/w".into(),
            common: "/repo/.git".into(),
        };
        for (path, expected) in [
            ("/w/src/a.rs", Change::Local),
            ("/w/src/lib.rs", Change::Local),
            ("/w", Change::Local),
            ("/w/.github/x", Change::Local),
            ("/w/.chasm.yaml", Change::Shared),
            ("/w/.git/index", Change::Index),
            ("/w/.git/HEAD", Change::Heads),
            ("/w/.git/refs/heads/main", Change::Heads),
            ("/w/.git/packed-refs", Change::Heads),
            ("/w/.git/objects/ab/cd", Change::None),
            ("/w/.git/index.lock", Change::None),
            ("/w/.git", Change::None),
            ("/repo/.git/worktrees/w/index", Change::Index),
            ("/repo/.git/index", Change::None),
            ("/repo/.git/worktrees/w/rebase-merge", Change::Local),
            (
                "/repo/.git/worktrees/w/rebase-merge/stopped-sha",
                Change::Local,
            ),
            ("/repo/.git/worktrees/w/rebase-apply/next", Change::Local),
            ("/repo/.git/worktrees/w/REBASE_HEAD", Change::Local),
            ("/repo/.git/rebase-merge/done", Change::None),
            ("/repo/.git/refs/remotes/origin/w", Change::Shared),
            ("/repo/.git/refs/remotes/origin/HEAD", Change::Shared),
            ("/repo/.git/config", Change::Shared),
            ("/repo/.git/worktrees/w/config.worktree", Change::Shared),
            ("/repo/.git/shallow", Change::Shared),
            ("/repo/.git/worktrees/w/logs/HEAD", Change::None),
            ("/repo/.git/worktrees/w/HEAD", Change::Heads),
            ("/repo/.git/HEAD", Change::Heads),
            ("/repo/.git/packed-refs", Change::Heads),
            ("/repo/.git/refs/heads/main", Change::Heads),
            ("/repo/.git/refs/heads/feature/x", Change::Heads),
            ("/repo/.git/refs/tags/v1", Change::Shared),
            ("/repo/.git/info/exclude", Change::Shared),
            ("/repo/.git/objects/ab/cd", Change::None),
            ("/elsewhere/a", Change::None),
        ] {
            assert_eq!(
                classify(Path::new(path), Path::new("/w"), Some(&linked)),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn failed_registration_backs_off_per_directory() {
        let (_tmp, top) = repo();
        let path = top.join("checkout");
        fs::create_dir(&path).unwrap();
        let watches = Arc::new(Watches::default());
        let tools = Tools::inherit();
        fs::write(path.join(".git"), "invalid").unwrap();
        let error = watches.diff_stamp(&tools, &path).unwrap_err();
        fs::write(path.join(".git"), "gitdir: ../.git\n").unwrap();
        for _ in 0..120 {
            assert_eq!(watches.diff_stamp(&tools, &path).unwrap_err(), error);
            watches.diff_stamp(&tools, &top).unwrap();
        }
        watches
            .state
            .lock()
            .unwrap()
            .failed
            .get_mut(&path)
            .unwrap()
            .retry_at -= super::RETRY;
        let first = watches.diff_stamp(&tools, &path).unwrap();
        fs::rename(&path, top.join("old")).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join(".git"), "invalid").unwrap();
        assert!(watches.diff_stamp(&tools, &path).is_err());
        fs::rename(&path, top.join("another")).unwrap();
        fs::create_dir_all(path.join(".git")).unwrap();
        assert!(watches.diff_stamp(&tools, &path).unwrap().shared > first.shared);
    }

    #[test]
    fn watches_a_recreated_checkout() {
        let (_tmp, top) = repo();
        let path = top.join("checkout");
        fs::create_dir_all(path.join(".git")).unwrap();
        let watches = Arc::new(Watches::default());
        let tools = Tools::inherit();
        let first = watches.stamp(&tools, &path).unwrap();
        fs::rename(&path, top.join("old")).unwrap();
        assert!(watches.stamp(&tools, &path).is_err());
        fs::create_dir_all(path.join(".git")).unwrap();
        let seen = watches.stamp(&tools, &path).unwrap();
        assert!(watches.diff_stamp(&tools, &path).unwrap().shared > first);
        fs::write(path.join("new"), "edit").unwrap();
        let moved = wait_in_thread(&watches, &path, seen, Duration::from_secs(2), (1, 1))
            .join()
            .unwrap()
            .unwrap();
        assert_ne!(seen, moved);
    }

    #[test]
    fn rescan_overrides_object_filtering() {
        let common = Path::new("/repo/.git");
        let object = notify::Event::new(notify::EventKind::Any).add_path(common.join("objects/ab"));
        assert_eq!(
            super::common_change(&object, common),
            Some(super::CommonEvent::All(Change::None))
        );
        let rescan = object.set_flag(notify::event::Flag::Rescan);
        assert_eq!(
            super::common_change(&rescan, common),
            Some(super::CommonEvent::All(Change::Shared))
        );
    }

    #[test]
    fn linked_checkouts_share_one_stream_and_route_real_changes() {
        let (_tmp, top) = repo();
        let siblings = tempfile::tempdir().unwrap();
        let linked = chasm_core::os::canonicalize(siblings.path())
            .unwrap()
            .join("linked");
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .current_dir(&top)
                    .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["commit", "-qm", "base", "--allow-empty"]);
        git(&[
            "worktree",
            "add",
            "-q",
            "--detach",
            siblings.path().join("linked").to_str().unwrap(),
        ]);
        let own = super::linked_git_dir(&linked).unwrap().unwrap().own;
        let watches = Arc::new(Watches::default());
        let tools = Tools::inherit();
        let sample = || {
            let stamps = watches.diff_stamps(
                &tools,
                [Some(top.as_path()), None, Some(linked.as_path())].into_iter(),
            );
            assert_eq!(stamps[1], None);
            [stamps[0].unwrap(), stamps[2].unwrap()]
        };
        let mut before = sample();
        assert_eq!(before[0], before[1]);
        assert_eq!(watches.registry.lock().unwrap().watchers.len(), 1);
        let wait = |path: &Path, seen| {
            let moved = wait_in_thread(&watches, path, seen, Duration::from_secs(5), (1, 1))
                .join()
                .unwrap()
                .unwrap();
            assert_ne!(seen, moved);
        };
        for (i, path) in [
            (1, linked.join("file")),
            (0, top.join(".git/index")),
            (1, own.join("index")),
        ] {
            if path.ends_with("index") {
                fs::write(&path, fs::read(&path).unwrap()).unwrap();
            } else {
                fs::write(&path, "edit").unwrap();
            }
            wait([&top, &linked][i], before[i].moved);
            let after = sample();
            assert_eq!(before[1 - i], after[1 - i]);
            assert_eq!(before[i].shared, after[i].shared);
            before = after;
        }
        fs::write(
            top.join(".git/refs/heads/another"),
            fs::read(own.join("HEAD")).unwrap(),
        )
        .unwrap();
        wait(&top, before[0].moved);
        let after = sample();
        for i in 0..2 {
            assert!(after[i].shared > before[i].shared);
            assert!(after[i].heads > before[i].heads);
        }

        // Expiring the main checkout leaves the common directory covered.
        let expire = |path: &Path| {
            let mut state = watches.state.lock().unwrap();
            state.next_sweep = std::time::Instant::now();
            state.watched.get_mut(path).unwrap().idle_since -= super::LINGER;
            drop(state);
            assert_eq!(watches.sweep(), 1);
        };
        expire(&top);
        let seen = watches.diff_stamp(&tools, &linked).unwrap();
        assert!(seen.shared > after[1].shared);
        fs::remove_file(top.join(".git/refs/heads/another")).unwrap();
        wait(&linked, seen.moved);
        let refreshed = sample();
        assert_eq!(watches.registry.lock().unwrap().watchers.len(), 1);
        fs::write(top.join("new"), "edit").unwrap();
        wait(&top, refreshed[0].moved);
        expire(&linked);
        expire(&top);
        assert!(watches.registry.lock().unwrap().watchers.is_empty());
    }

    #[test]
    fn watches_a_separate_git_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let top = chasm_core::os::canonicalize(tmp.path())
            .unwrap()
            .join("checkout");
        let external = top.with_file_name("git");
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q", "--separate-git-dir"])
                .current_dir(tmp.path())
                .args(["git", "checkout"])
                .status()
                .unwrap()
                .success()
        );
        let watches = Arc::new(Watches::default());
        let tools = Tools::inherit();
        let first = watches.diff_stamp(&tools, &top).unwrap();
        fs::write(external.join("config"), "[core]\n").unwrap();
        watches.ask((1, 1));
        watches
            .wait(
                &tools,
                &top,
                first.moved,
                Duration::from_secs(2),
                (1, 1),
                || false,
            )
            .unwrap();
        assert_ne!(
            first.shared,
            watches.diff_stamp(&tools, &top).unwrap().shared
        );
    }

    #[test]
    fn branch_ref_changes_are_scoped_to_interested_worktrees() {
        let (_tmp, top) = repo();
        let siblings = tempfile::tempdir().unwrap();
        let sib = chasm_core::os::canonicalize(siblings.path()).unwrap();
        let feat_a = sib.join("feat-a");
        let feat_b = sib.join("feat-b");
        let git = |dir: &Path, args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .current_dir(dir)
                    .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "{args:?}"
            );
        };
        git(&top, &["branch", "-M", "main"]);
        git(&top, &["commit", "-qm", "base", "--allow-empty"]);
        git(
            &top,
            &[
                "worktree",
                "add",
                "-qb",
                "feature-a",
                feat_a.to_str().unwrap(),
            ],
        );
        git(
            &top,
            &[
                "worktree",
                "add",
                "-qb",
                "feature-b",
                feat_b.to_str().unwrap(),
            ],
        );
        let watches = Arc::new(Watches::default());
        let tools = Tools::inherit();
        let stamps = watches.diff_stamps(
            &tools,
            [
                Some(top.as_path()),
                Some(feat_a.as_path()),
                Some(feat_b.as_path()),
            ]
            .into_iter(),
        );
        let before = [stamps[0].unwrap(), stamps[1].unwrap(), stamps[2].unwrap()];
        watches.set_branches(&top, Some(HashSet::from(["main".into()])));
        watches.set_branches(
            &feat_a,
            Some(HashSet::from(["feature-a".into(), "main".into()])),
        );
        watches.set_branches(
            &feat_b,
            Some(HashSet::from(["feature-b".into(), "main".into()])),
        );

        // Commit on feature-a: only feature-a advances; main and feature-b stay untouched.
        git(&feat_a, &["commit", "-qm", "a1", "--allow-empty"]);
        let moved = wait_in_thread(
            &watches,
            &feat_a,
            before[1].moved,
            Duration::from_secs(5),
            (1, 1),
        )
        .join()
        .unwrap()
        .unwrap();
        assert_ne!(moved, before[1].moved);
        let after_a = watches.peek_stamps(
            [
                Some(top.as_path()),
                Some(feat_a.as_path()),
                Some(feat_b.as_path()),
            ]
            .into_iter(),
        );
        let [s_main, s_a, s_b] = [after_a[0], after_a[1], after_a[2]].map(|p| match p {
            Some(super::Peek::Watched(s)) => s,
            other => panic!("expected Watched, got {other:?}"),
        });
        assert!(s_a.shared > before[1].shared && s_a.heads > before[1].heads);
        assert_eq!(
            s_main, before[0],
            "main should not be invalidated by feature-a commit"
        );
        assert_eq!(
            s_b, before[2],
            "feature-b should not be invalidated by feature-a commit"
        );

        // Commit on main (target of both feature-a and feature-b): all three advance.
        git(&top, &["commit", "-qm", "m1", "--allow-empty"]);
        let moved = wait_in_thread(&watches, &feat_b, s_b.moved, Duration::from_secs(5), (1, 2))
            .join()
            .unwrap()
            .unwrap();
        assert_ne!(moved, s_b.moved);
        let after_main = watches.peek_stamps(
            [
                Some(top.as_path()),
                Some(feat_a.as_path()),
                Some(feat_b.as_path()),
            ]
            .into_iter(),
        );
        let [m_main, m_a, m_b] = [after_main[0], after_main[1], after_main[2]].map(|p| match p {
            Some(super::Peek::Watched(s)) => s,
            other => panic!("expected Watched, got {other:?}"),
        });
        assert!(m_main.heads > s_main.heads);
        assert!(m_a.heads > s_a.heads);
        assert!(m_b.heads > s_b.heads);

        // packed-refs still broadcasts to all members.
        fs::write(top.join(".git/packed-refs"), "# pack-refs with: peeled\n").unwrap();
        let moved = wait_in_thread(&watches, &feat_b, m_b.moved, Duration::from_secs(5), (1, 3))
            .join()
            .unwrap()
            .unwrap();
        assert_ne!(moved, m_b.moved);
        let after_packed = watches.peek_stamps(
            [
                Some(top.as_path()),
                Some(feat_a.as_path()),
                Some(feat_b.as_path()),
            ]
            .into_iter(),
        );
        let [p_main, p_a, p_b] =
            [after_packed[0], after_packed[1], after_packed[2]].map(|p| match p {
                Some(super::Peek::Watched(s)) => s,
                other => panic!("expected Watched, got {other:?}"),
            });
        assert!(p_main.heads > m_main.heads);
        assert!(p_a.heads > m_a.heads);
        assert!(p_b.heads > m_b.heads);
    }

    #[test]
    fn passive_peek_does_not_reset_linger() {
        let (_tmp, top) = repo();
        let watches = Arc::new(Watches::default());
        let tools = Tools::inherit();
        watches.diff_stamp(&tools, &top).unwrap();
        let idle_before = watches.state.lock().unwrap().watched[&top].idle_since;
        std::thread::sleep(Duration::from_millis(20));
        // Its count may move: macOS can tell a new watch of what was written
        // just before it.
        let peeked = watches.peek_stamps([Some(top.as_path())].into_iter());
        assert!(matches!(peeked[..], [Some(super::Peek::Watched(_))]));
        assert_eq!(
            watches.state.lock().unwrap().watched[&top].idle_since,
            idle_before,
            "passive peek must not reset idle_since"
        );
        {
            let mut state = watches.state.lock().unwrap();
            state.next_sweep = std::time::Instant::now();
            state.watched.get_mut(&top).unwrap().idle_since -= super::LINGER;
        }
        assert_eq!(watches.sweep(), 1);
        assert!(watches.registry.lock().unwrap().watchers.is_empty());
        assert_eq!(
            watches.peek_stamps([Some(top.as_path())].into_iter()),
            vec![Some(super::Peek::Dormant)]
        );
    }

    #[test]
    fn an_idle_checkout_lingers_past_waiters() {
        let tmp = tempfile::tempdir().unwrap();
        let tools = Tools::inherit();
        let watches = Arc::new(Watches::default());
        let paths = ["0", "1"].map(|name| {
            let path = tmp.path().join(name);
            fs::create_dir_all(path.join(".git")).unwrap();
            watches.stamp(&tools, &path).unwrap();
            path
        });
        let first = watches.diff_stamp(&tools, &paths[0]).unwrap();
        {
            let mut state = watches.state.lock().unwrap();
            state.next_sweep = std::time::Instant::now();
            for path in &paths {
                state.watched.get_mut(path).unwrap().idle_since -= super::LINGER;
            }
            state.watched.get_mut(&paths[1]).unwrap().waiters = 1;
        }
        assert_eq!(watches.sweep(), 1);
        assert!(
            watches
                .state
                .lock()
                .unwrap()
                .watched
                .contains_key(&paths[1])
        );
        assert!(watches.diff_stamp(&tools, &paths[0]).unwrap().shared > first.shared);
    }

    /// A repository at a new temporary directory ignoring `target/` and
    /// `*.log` itself, whatever the user's global ignores.
    fn repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let top = chasm_core::os::canonicalize(tmp.path()).unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&top)
            .status()
            .unwrap();
        assert!(init.success());
        fs::write(top.join(".gitignore"), "target/\n*.log\n").unwrap();
        fs::create_dir_all(top.join("target/debug")).unwrap();
        (tmp, top)
    }

    /// The routes of a watcher of the checkout at `top` alone, and what
    /// takes a batch of changes to the files at `paths` under it, telling
    /// whether it was counted.
    fn routes(top: &Path) -> impl FnMut(&[&str]) -> (bool, usize) + use<> {
        let watches = Arc::new(Watches::default());
        let tools = Tools::inherit();
        let member =
            Arc::new(super::Member::new(&tools, top, super::identity(top).unwrap()).unwrap());
        watches.stamp(&tools, top).unwrap();
        // Only what the test tells of is counted.
        watches.registry.lock().unwrap().watchers.clear();
        let mut state = watches.state.lock().unwrap();
        state.watched.get_mut(top).unwrap().member = Some(member.clone());
        drop(state);
        let mut routes = super::Routes::new(
            &top.join(".git"),
            &[member],
            watches.state.clone(),
            watches.moved.clone(),
        );
        let top = top.to_owned();
        move |paths| {
            let moved = |routes: &super::Routes| routes.state.lock().unwrap().watched[&top].moved;
            let (before, asks) = (moved(&routes), routes.members[0].1.asks);
            let events: Vec<_> = paths
                .iter()
                .map(|p| Ok(notify::Event::new(notify::EventKind::Any).add_path(top.join(p))))
                .collect();
            routes.take(&events);
            (moved(&routes) != before, routes.members[0].1.asks - asks)
        }
    }

    /// A change is told apart from the other worktrees', but for one below
    /// another's top, which is both's, and git's shared directory, which
    /// is all's.
    #[test]
    fn a_change_goes_to_the_worktrees_it_can_be_of() {
        let member = |top: &str, own: Option<&str>| {
            Arc::new(super::Member {
                top: top.into(),
                directory: super::Directory {
                    top: (0, 0),
                    git: None,
                },
                linked: own.map(|own| Linked {
                    own: own.into(),
                    common: "/r/.git".into(),
                }),
                tools: Tools::inherit(),
            })
        };
        let members = [
            member("/r", None),
            member("/w", Some("/r/.git/worktrees/w")),
            member("/r/in/v", Some("/r/.git/worktrees/v")),
        ];
        let watches = Watches::default();
        let routes = super::Routes::new(
            Path::new("/r/.git"),
            &members,
            watches.state.clone(),
            watches.moved.clone(),
        );
        let event = |paths: &[&str]| {
            (paths.iter()).fold(notify::Event::new(notify::EventKind::Any), |e, p| {
                e.add_path(p.into())
            })
        };
        let events = [
            Ok(event(&["/r/a"])),
            Ok(event(&["/w/a"])),
            Ok(event(&["/r/in/v/a"])),
            Ok(event(&["/w2/a"])),
            Ok(event(&["/w/a", "/r/b"])),
            Ok(event(&["/r/.git/worktrees/w/index"])),
            Ok(event(&["/r/.git/HEAD"])),
            Err(notify::Error::generic("x")),
        ];
        let broadcasts: Vec<_> = (events.iter())
            .map(|e| (e.as_ref().ok()).and_then(|e| super::common_change(e, &routes.common)))
            .collect();
        let sorted = routes.sort(&events, &broadcasts, None);
        assert_eq!(sorted[0], [0, 2, 4, 5, 6, 7]);
        assert_eq!(sorted[1], [1, 4, 5, 6, 7]);
        assert_eq!(sorted[2], [2, 5, 6, 7]);
        // Where it leaves an event out, the event is no change.
        for (member, sorted) in members.iter().zip(&sorted) {
            for (n, event) in events
                .iter()
                .enumerate()
                .filter(|(n, _)| !sorted.contains(n))
            {
                for path in &event.as_ref().unwrap().paths {
                    let of = classify(path, &member.top, member.linked.as_ref());
                    assert_eq!(of, super::Change::None, "event {n}");
                }
            }
        }
    }

    /// However many new files there are, git is asked once, and more
    /// answers than a pipe holds don't stop it.
    #[test]
    fn git_is_asked_once_for_all_the_files_waiting() {
        let (_tmp, top) = repo();
        let mut take = routes(&top);
        let many = |dir: &str, end: &str| -> Vec<String> {
            (0..3000)
                .map(|n| format!("{dir}/a-directory-with-a-long-name-{n}/file{end}"))
                .collect()
        };
        let logs = many("logs", ".log");
        let logs: Vec<&str> = logs.iter().map(String::as_str).collect();
        assert_eq!(take(&logs), (false, 1), "all of them are ignored");
        assert_eq!(take(&logs), (false, 0), "and known to be");
        let with_one: Vec<&str> = logs.iter().copied().chain(["logs/kept"]).collect();
        assert_eq!(take(&with_one), (true, 1), "one that isn't counts");
        let new = many("src", ".rs");
        let new: Vec<&str> = new.iter().map(String::as_str).collect();
        assert_eq!(take(&new), (true, 1));
        // A change that counts anyway covers the rest.
        assert_eq!(take(&["other.rs", ".git/index"]), (true, 0));
    }

    /// What an ignore file says holds from where its change came among the
    /// others, and an index change is one after which git is asked again.
    #[test]
    fn an_ignore_file_applies_in_order() {
        let (_tmp, top) = repo();
        let mut take = routes(&top);
        assert_eq!(take(&["a.log", "target/x"]), (false, 1));
        fs::write(top.join(".gitignore"), "target/\n").unwrap();
        assert_eq!(take(&["a.log"]), (false, 0), "its change hasn't come");
        // Known to be ignored before the change, not after it.
        assert!(take(&["a.log", ".gitignore"]).0);
        assert_eq!(take(&["a.log"]), (true, 1));
        assert_eq!(take(&["target/x"]), (false, 1));

        fs::write(top.join(".gitignore"), "target/\n*.log\n").unwrap();
        assert!(take(&[".gitignore", "a.log"]).0);
        assert_eq!(take(&["a.log"]), (false, 1), "it wasn't asked for before");
        assert_eq!(take(&["a.log"]), (false, 0));

        assert_eq!(take(&["a.log", ".git/index"]), (true, 0));
        assert_eq!(take(&["a.log"]), (false, 1));

        // An ignored file that is force-added counts from then on.
        fs::write(top.join("a.log"), "tracked").unwrap();
        assert!(
            std::process::Command::new("git")
                .current_dir(&top)
                .args(["add", "-f", "a.log"])
                .status()
                .unwrap()
                .success()
        );
        take(&[".git/index"]);
        assert_eq!(take(&["a.log"]), (true, 1));
    }

    /// An ignore file that ignores itself still hides the files beside it,
    /// but one in an ignored directory tells of nothing.
    #[test]
    fn an_ignore_file_that_ignores_itself_counts() {
        let (_tmp, top) = repo();
        let mut take = routes(&top);
        fs::create_dir_all(top.join("env/lib")).unwrap();
        assert!(take(&["env/lib/a.py"]).0);
        fs::write(top.join("env/.gitignore"), "*\n").unwrap();
        assert!(take(&["env/.gitignore"]).0);
        assert!(!take(&["env/lib/a.py"]).0);
        assert!(take(&["env/lib/a.py", "env/.gitignore"]).0);
        assert!(!take(&["target/env/.gitignore"]).0);
        fs::write(top.join(".gitignore"), "*\n").unwrap();
        assert!(take(&[".gitignore"]).0);
        assert!(!take(&["env/lib/a.py"]).0);
    }

    /// Git gives up at a path beyond a symbolic link or in a submodule: it
    /// counts, and the paths asked with it are still told apart.
    #[cfg(unix)]
    #[test]
    fn a_path_git_cannot_tell_of_counts_alone() {
        let (_tmp, top) = repo();
        fs::create_dir(top.join("dir")).unwrap();
        std::os::unix::fs::symlink("dir", top.join("link")).unwrap();
        let mut take = routes(&top);
        assert_eq!(take(&["a.log", "link/a", "link/b", "b.log"]), (true, 3));
        assert_eq!(take(&["a.log", "b.log"]), (false, 0));
        assert!(take(&["link/a"]).0);
    }

    fn wait_in_thread(
        watches: &Arc<Watches>,
        top: &Path,
        seen: u64,
        limit: Duration,
        asked: super::Asked,
    ) -> std::thread::JoinHandle<Result<u64, String>> {
        let (watches, top) = (watches.clone(), top.to_owned());
        watches.ask(asked);
        std::thread::spawn(move || {
            watches.wait(&Tools::inherit(), &top, seen, limit, asked, || false)
        })
    }

    /// npm's workspaces link each of the project's packages from an ignored
    /// directory: a package's files still count, whichever is listed first.
    #[cfg(unix)]
    #[test]
    fn a_directory_linked_from_an_ignored_one_counts() {
        let (_tmp, top) = repo();
        fs::create_dir(top.join("a")).unwrap();
        fs::create_dir(top.join("links.log")).unwrap();
        fs::create_dir(top.join("b")).unwrap();
        for package in ["a", "b"] {
            let link = top.join("links.log").join(package);
            std::os::unix::fs::symlink(Path::new("..").join(package), link).unwrap();
        }
        let watches = Arc::new(Watches::default());
        let mut seen = watches.stamp(&Tools::inherit(), &top).unwrap();
        for (n, package) in ["a", "b"].into_iter().enumerate() {
            let asked = (1, n as u32);
            let waiting = wait_in_thread(&watches, &top, seen, Duration::from_secs(5), asked);
            std::thread::sleep(Duration::from_millis(50));
            fs::write(top.join(package).join("file"), "x").unwrap();
            let moved = waiting.join().unwrap().unwrap();
            assert_ne!(moved, seen, "a change in {package} went unseen");
            seen = moved;
        }
    }

    /// A change after a while is told of soon, to all who wait, and the ones
    /// that follow it only once they pause for longer.
    #[test]
    fn only_a_change_after_a_while_is_told_of_soon() {
        let (_tmp, top) = repo();
        let watches = Arc::new(Watches::default());
        let long = Duration::from_secs(20);
        let first = wait_in_thread(&watches, &top, 0, long, (1, 1));
        let first = first.join().unwrap().unwrap();
        // As if the waiter had been told a while ago.
        let mut state = watches.state.lock().unwrap();
        *state.watched.get_mut(&top).unwrap().told.as_mut().unwrap() -= super::SETTLE;
        drop(state);

        let waiting = [(1, 2), (2, 2)].map(|by| wait_in_thread(&watches, &top, first, long, by));
        std::thread::sleep(Duration::from_millis(50));
        let changed = std::time::Instant::now();
        watches.changed(&top);
        let told = waiting.map(|w| w.join().unwrap().unwrap());
        let took = changed.elapsed();
        assert!(super::LONE_QUIET <= took && took < super::QUIET, "{took:?}");
        assert_eq!(told[0], told[1]);

        let waiting = wait_in_thread(&watches, &top, told[0], long, (1, 3));
        let changed = std::time::Instant::now();
        watches.changed(&top);
        assert_ne!(waiting.join().unwrap().unwrap(), told[0]);
        assert!(changed.elapsed() >= super::QUIET);
    }

    /// Ending a wait answers it at once, as it was; one ended before it
    /// started doesn't wait at all.
    #[test]
    fn an_ended_wait_answers_at_once() {
        let (_tmp, top) = repo();
        let watches = Arc::new(Watches::default());
        let long = Duration::from_secs(20);
        let first = wait_in_thread(&watches, &top, 0, long, (1, 1))
            .join()
            .unwrap()
            .unwrap();

        let started = std::time::Instant::now();
        let waiting = wait_in_thread(&watches, &top, first, long, (1, 2));
        // Another client's wait isn't ended with it.
        let other = wait_in_thread(&watches, &top, first, Duration::from_millis(400), (2, 2));
        std::thread::sleep(Duration::from_millis(100));
        watches.end((1, 2));
        assert_eq!(waiting.join().unwrap().unwrap(), first);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(other.join().unwrap().unwrap(), first);
        assert!(
            started.elapsed() >= Duration::from_millis(400),
            "the other wait ended early"
        );

        watches.ask((1, 3));
        watches.end((1, 3));
        let started = std::time::Instant::now();
        let answered = watches.wait(&Tools::inherit(), &top, first, long, (1, 3), || false);
        assert_eq!(answered.unwrap(), first);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
