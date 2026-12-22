//! Watches the directories the history's transcripts are listed from
//! ([`chasm_history::index::Index::watched`]), so the indexer reads a
//! transcript when it changes rather than listing every one to find it.

use chasm_core::os::MetadataExt;
use chasm_history::Watched;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use notify::event::ModifyKind;
use notify::{EventKind, RecursiveMode, Watcher};

pub(crate) struct Dirs {
    /// `None` if the platform's watcher can't start.
    watcher: Option<notify::RecommendedWatcher>,
    watched: HashMap<PathBuf, Held>,
    /// Directories there that can't be watched, each logged once.
    failed: HashSet<PathBuf>,
}

/// A directory watched.
struct Held {
    /// Its device and inode when watched: one made again in its place is
    /// watched again.
    id: (u64, u64),
    /// Its path with symlinks resolved, as events name what is below it.
    real: PathBuf,
    /// Whether what lies below it is watched too.
    recursive: bool,
}

/// The device and inode of directory `dir`, if it is one.
fn dir_id(dir: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(dir).ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

impl Dirs {
    /// Watches nothing until [`Dirs::update`]; `event` is called with each
    /// change below what is watched to what files hold or which there are.
    pub(crate) fn new(event: impl Fn(notify::Result<notify::Event>) + Send + 'static) -> Self {
        let watcher = notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
            // Reading a transcript, as the indexer does, or a change to
            // its times or attributes, changes neither.
            let ignored = |kind| {
                matches!(
                    kind,
                    EventKind::Access(_) | EventKind::Modify(ModifyKind::Metadata(_))
                )
            };
            // ReadDirectoryChangesW also reports a parent directory's
            // timestamp when a child changes. The child has its own event.
            #[cfg(windows)]
            if matches!(&e, Ok(e) if matches!(e.kind, EventKind::Modify(ModifyKind::Any))
                && !e.paths.is_empty() && e.paths.iter().all(|p| p.is_dir()))
            {
                return;
            }
            if !matches!(&e, Ok(e) if ignored(e.kind)) {
                event(e);
            }
        });
        let watcher = watcher
            .inspect_err(|e| eprintln!("chasmd: cannot watch the history's transcripts: {e}"))
            .ok();
        Self {
            watcher,
            watched: HashMap::new(),
            failed: HashSet::new(),
        }
    }

    /// Watches each of `dirs` that is there, and stops watching the rest
    /// and those made again since. Whether what is watched changed: what
    /// changed in a directory before it was watched is found only by
    /// listing it.
    pub(crate) fn update(&mut self, dirs: &[Watched]) -> bool {
        let Some(watcher) = &mut self.watcher else {
            return false;
        };
        // The same directory twice is watched with what either asks for.
        let mut wanted: HashMap<&Path, bool> = HashMap::new();
        for dir in dirs {
            wanted
                .entry(dir.path.as_path())
                .and_modify(|recursive| *recursive |= dir.recursive)
                .or_insert(dir.recursive);
        }
        let mut moved = false;
        self.watched.retain(|dir, held| {
            let keep =
                wanted.get(dir.as_path()) == Some(&held.recursive) && dir_id(dir) == Some(held.id);
            if !keep {
                let _ = watcher.unwatch(dir);
                moved = true;
            }
            keep
        });
        self.failed.retain(|dir| wanted.contains_key(dir.as_path()));
        for (&dir, &recursive) in &wanted {
            if self.watched.contains_key(dir) {
                continue;
            }
            let Some(id) = dir_id(dir) else {
                // Watched once it is made.
                self.failed.remove(dir);
                continue;
            };
            let mode = if recursive {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            match watcher.watch(dir, mode) {
                Ok(()) => {
                    let real = chasm_core::os::canonicalize(dir).unwrap_or_else(|_| dir.to_owned());
                    self.watched.insert(
                        dir.to_owned(),
                        Held {
                            id,
                            real,
                            recursive,
                        },
                    );
                    self.failed.remove(dir);
                    moved = true;
                }
                Err(e) => {
                    if self.failed.insert(dir.to_owned()) {
                        eprintln!(
                            "chasmd: cannot watch {} for new history: {e}",
                            dir.display()
                        );
                    }
                }
            }
        }
        moved
    }

    /// Stops watching everything, so the next [`Dirs::update`] watches it
    /// all again.
    pub(crate) fn reset(&mut self) {
        if let Some(watcher) = &mut self.watcher {
            for dir in self.watched.keys() {
                let _ = watcher.unwatch(dir);
            }
        }
        self.watched.clear();
    }

    /// Whether a directory there goes unwatched, so only listing every
    /// transcript finds what changed in it.
    pub(crate) fn blind(&self) -> bool {
        self.watcher.is_none() || !self.failed.is_empty()
    }

    /// `path`, from an event, as named below the directory watched.
    pub(crate) fn named(&self, path: &Path) -> PathBuf {
        (self.watched.iter())
            .find_map(|(dir, w)| Some(dir.join(path.strip_prefix(&w.real).ok()?)))
            .unwrap_or_else(|| path.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watched_directory_notices_its_recursion_changing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_path_buf();
        let mut dirs = Dirs::new(|_| {});
        let wanted = |recursive| {
            vec![Watched {
                path: path.clone(),
                recursive,
            }]
        };
        assert!(dirs.update(&wanted(true)));
        assert!(!dirs.update(&wanted(true)));
        assert!(dirs.update(&wanted(false)));
        assert!(!dirs.update(&wanted(false)));
        assert!(dirs.update(&wanted(true)));
    }
}
