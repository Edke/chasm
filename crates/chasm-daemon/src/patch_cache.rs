//! The patches of a scope's files, read from one diff of the whole scope
//! and kept while the worktree's files stay as they were.
//!
//! The first patch asked of a scope reads every file's changes with one
//! `git diff`; the rest are cut out of it, so picking file after file in a
//! review costs the first pick. What was read is kept under the count of
//! [`crate::fs_watch::Watches::stamp`] taken before git ran: a change to the
//! files, the index or the branches moves the count, and a patch asked
//! after it reads the scope again. A change made while git ran moves it
//! too, so what was read is never kept as current past it. The branch's
//! changes are kept under the main branch the config names as well, which
//! can change with the count as it was.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chasm_catalog::changes::ScopeDiff;
use chasm_protocol::{ChangeScope, FilePatch, WorktreeRef};

/// Scopes kept at once.
const SCOPES: usize = 16;
/// Bytes of diffs and cut patches kept across scopes; the least recently
/// asked go first.
const BYTES: usize = 64 << 20;
/// Idle slots older than this are dropped on the next eviction pass.
const IDLE_TTL: Duration = Duration::from_secs(10 * 60);

/// Approximate heap bytes owned by one `FilePatch`.
fn file_patch_bytes(patch: &FilePatch) -> usize {
    let mut n = std::mem::size_of::<FilePatch>();
    if let FilePatch::Hunks {
        hunks,
        within,
        ends,
        ids,
        ..
    } = patch
    {
        n += hunks.capacity() * std::mem::size_of::<chasm_model::Hunk>();
        for h in hunks {
            n += h.lines.capacity() * std::mem::size_of::<String>();
            for line in &h.lines {
                n += line.capacity();
            }
        }
        n += within.capacity() * std::mem::size_of::<String>();
        for w in within {
            n += w.capacity();
        }
        if let Some(ends) = ends {
            n += ends.old.capacity() + ends.new.capacity();
        }
        if let Some(old) = &ids.old {
            n += old.capacity();
        }
        if let Some(new) = &ids.new {
            n += new.capacity();
        }
    }
    n
}

fn cut_entry_bytes(file: &File, patch: &FilePatch) -> usize {
    std::mem::size_of::<File>()
        + file.0.capacity()
        + file.1.as_ref().map_or(0, String::capacity)
        + file_patch_bytes(patch)
}

fn cut_bytes(cut: &HashMap<File, FilePatch>) -> usize {
    cut.iter().map(|(f, p)| cut_entry_bytes(f, p)).sum()
}

/// What a scope's patches are kept under.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub worktree: WorktreeRef,
    pub scope: ChangeScope,
    pub ignore_whitespace: bool,
}

/// A file's patch as asked: its path and the path it had before a rename
/// or copy.
pub(crate) type File = (String, Option<String>);

/// A scope as read at one count of its worktree's changes.
pub(crate) struct Read {
    /// The worktree's change count when it was read.
    pub stamp: u64,
    /// The main branch the worktree's config named before it was read, for
    /// the branch's changes, whose base can come from it.
    pub main: Option<String>,
    /// The scope ends at a checkpoint or a commit, not at the files now:
    /// what it holds can't change, whatever the count.
    pub ended: bool,
    /// `None` when the scope's diff was too large to keep: its files are
    /// read one at a time.
    pub diff: Option<ScopeDiff>,
    /// Patches cut out of `diff` already, as answered.
    pub cut: HashMap<File, FilePatch>,
}

/// The scope's place in the cache. Whoever finds it empty or out of date
/// reads it under the lock, so patches asked together read it once.
#[derive(Default)]
pub(crate) struct Slot {
    pub read: Mutex<Option<Read>>,
    bytes: AtomicUsize,
}

impl Slot {
    /// Keeps `read`, counting its diff and cut patches against the cache's
    /// budget.
    pub(crate) fn keep(&self, guard: &mut Option<Read>, read: Read) {
        let bytes = read.diff.as_ref().map_or(0, ScopeDiff::len) + cut_bytes(&read.cut);
        self.bytes.store(bytes, Ordering::Relaxed);
        *guard = Some(read);
    }

    /// Inserts a cut patch into `read` and updates this slot's byte count.
    pub(crate) fn insert_cut(&self, read: &mut Read, file: File, patch: FilePatch) {
        let added = cut_entry_bytes(&file, &patch);
        let removed = read
            .cut
            .insert(file.clone(), patch)
            .map_or(0, |old| cut_entry_bytes(&file, &old));
        let prev = self.bytes.load(Ordering::Relaxed);
        self.bytes
            .store(prev.saturating_sub(removed) + added, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }
}

/// The files of an ended scope, as listed, with whether another agent
/// overlapped in the same checkout and whether the comparison came from
/// a verified end-of-turn snapshot.
pub(crate) type Listed = (Vec<chasm_protocol::ChangedFile>, u32, bool, bool);

/// Lists kept.
const LISTS: usize = 64;

struct SlotEntry {
    key: Key,
    slot: Arc<Slot>,
    last_used: Instant,
}

#[derive(Default)]
pub(crate) struct PatchCache {
    /// Least recently asked first.
    slots: Mutex<Vec<SlotEntry>>,
    /// The files of the scopes that end at a checkpoint or a commit: a
    /// turn that another began after keeps its files for good, and so
    /// does a range of commits.
    lists: Mutex<Vec<(Key, Listed)>>,
}

impl PatchCache {
    /// The files of the ended scope `key`, as kept.
    pub(crate) fn listed(&self, key: &Key) -> Option<Listed> {
        let mut lists = self.lists.lock().unwrap();
        let at = lists.iter().position(|(k, _)| k == key)?;
        let kept = lists.remove(at);
        let found = kept.1.clone();
        lists.push(kept);
        Some(found)
    }

    /// Keeps the files of the ended scope `key`.
    pub(crate) fn keep_listed(&self, key: Key, listed: Listed) {
        let mut lists = self.lists.lock().unwrap();
        lists.retain(|(k, _)| *k != key);
        lists.push((key, listed));
        while lists.len() > LISTS {
            lists.remove(0);
        }
    }

    /// Drops cached lists and patches for a turn (e.g. when an end-of-turn
    /// snapshot completes or updates).
    pub(crate) fn invalidate_turn(&self, session: &str, prompt: &str) {
        let matches = |scope: &ChangeScope| {
            matches!(
                scope,
                ChangeScope::Turn {
                    session: s,
                    prompt: p,
                } if s.to_string() == session && p.to_string() == prompt
            )
        };
        self.lists
            .lock()
            .unwrap()
            .retain(|(k, _)| !matches(&k.scope));
        self.slots
            .lock()
            .unwrap()
            .retain(|e| !matches(&e.key.scope));
    }

    /// Drops cached lists and patches for a removed worktree path.
    pub(crate) fn invalidate_worktree_path(&self, path: &std::path::Path) {
        self.lists
            .lock()
            .unwrap()
            .retain(|(k, _)| std::path::Path::new(&k.worktree.path) != path);
        self.slots
            .lock()
            .unwrap()
            .retain(|e| std::path::Path::new(&e.key.worktree.path) != path);
    }

    /// The slot of `key`, made if there is none, now the most recent.
    pub(crate) fn slot(&self, key: &Key) -> Arc<Slot> {
        self.slot_at(key, Instant::now())
    }

    pub(crate) fn slot_at(&self, key: &Key, now: Instant) -> Arc<Slot> {
        let mut slots = self.slots.lock().unwrap();
        let entry = match slots.iter().position(|e| &e.key == key) {
            Some(at) => {
                let mut e = slots.remove(at);
                e.last_used = now;
                e
            }
            None => SlotEntry {
                key: key.clone(),
                slot: Arc::default(),
                last_used: now,
            },
        };
        let found = entry.slot.clone();
        slots.push(entry);
        Self::evict_locked(&mut slots, now);
        found
    }

    /// Evicts idle and over-budget slots after a slot's byte count grows.
    pub(crate) fn evict(&self) {
        self.evict_at(Instant::now());
    }

    pub(crate) fn evict_at(&self, now: Instant) {
        let mut slots = self.slots.lock().unwrap();
        Self::evict_locked(&mut slots, now);
    }

    fn evict_locked(slots: &mut Vec<SlotEntry>, now: Instant) {
        slots.retain(|e| now.saturating_duration_since(e.last_used) < IDLE_TTL);
        // The most recently used slot stays, whatever its size.
        while slots.len() > SCOPES || (slots.len() > 1 && Self::held(slots) > BYTES) {
            slots.remove(0);
        }
    }

    fn held(slots: &[SlotEntry]) -> usize {
        slots
            .iter()
            .map(|e| e.slot.bytes.load(Ordering::Relaxed))
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chasm_model::Hunk;
    use chasm_protocol::ProjectId;

    fn key(path: &str) -> Key {
        Key {
            worktree: WorktreeRef {
                project: ProjectId("p".into()),
                path: path.into(),
            },
            scope: ChangeScope::Branch {},
            ignore_whitespace: false,
        }
    }

    fn big_patch(bytes: usize) -> FilePatch {
        let line = "x".repeat(1024);
        let lines = vec![line; bytes / 1024];
        FilePatch::Hunks {
            hunks: vec![Hunk {
                old_start: 1,
                new_start: 1,
                lines,
            }],
            within: Vec::new(),
            truncated: false,
            ends: None,
            ids: Default::default(),
        }
    }

    fn empty_read() -> Read {
        Read {
            stamp: 1,
            main: None,
            ended: false,
            diff: None,
            cut: HashMap::new(),
        }
    }

    #[test]
    fn cut_bytes_accounted_and_post_insert_eviction_bounds_cache() {
        let cache = PatchCache::default();
        let now = Instant::now();
        let k1 = key("/wt/1");
        let k2 = key("/wt/2");
        let s1 = cache.slot_at(&k1, now);
        {
            let mut g = s1.read.lock().unwrap();
            s1.keep(&mut g, empty_read());
            s1.insert_cut(
                g.as_mut().unwrap(),
                ("a.rs".into(), None),
                big_patch(40 << 20),
            );
        }
        assert!(s1.bytes() >= (40 << 20));
        cache.evict_at(now);

        // Populating a second 40 MiB slot pushes total > 64 MiB; post-insert
        // eviction must drop the older slot immediately.
        let s2 = cache.slot_at(&k2, now + Duration::from_secs(1));
        {
            let mut g = s2.read.lock().unwrap();
            s2.keep(&mut g, empty_read());
            s2.insert_cut(
                g.as_mut().unwrap(),
                ("b.rs".into(), None),
                big_patch(40 << 20),
            );
        }
        cache.evict_at(now + Duration::from_secs(1));

        let slots = cache.slots.lock().unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].key.worktree.path, "/wt/2");
    }

    #[test]
    fn idle_ttl_and_worktree_invalidation_drop_slots() {
        let cache = PatchCache::default();
        let t0 = Instant::now();
        let k1 = key("/wt/old");
        let k2 = key("/wt/fresh");
        let _ = cache.slot_at(&k1, t0);
        let _ = cache.slot_at(&k2, t0 + Duration::from_secs(60));

        // Past IDLE_TTL for k1, still fresh for k2.
        cache.evict_at(t0 + IDLE_TTL + Duration::from_secs(1));
        {
            let slots = cache.slots.lock().unwrap();
            assert_eq!(slots.len(), 1);
            assert_eq!(slots[0].key.worktree.path, "/wt/fresh");
        }

        cache.invalidate_worktree_path(std::path::Path::new("/wt/fresh"));
        assert!(cache.slots.lock().unwrap().is_empty());
    }
}
