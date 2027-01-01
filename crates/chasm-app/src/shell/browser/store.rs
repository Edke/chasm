//! Where a project's pages keep their cookies and site data.
//!
//! `browser/<project>/` in the channel's data directory names the store. On
//! Linux it holds all of it; on macOS WebKit keeps the store in its own
//! directory, under an identifier made up here, and this one has only the
//! cookies that last for the session. The identifier is random, so no other
//! channel or demo has the same.
//!
//! A repository is known by its path, so another one put there, as after
//! the first moved away, is the same project to chasmd. The folder's
//! identity is kept with the store to tell: a folder that isn't the one the
//! store was filled from doesn't get what it holds.
use std::io;
use std::path::{Path, PathBuf};

use chasm_protocol::ProjectId;
use serde::{Deserialize, Serialize};

use super::host;
use crate::shell::*;

const DIR: &str = "browser";
const RECORD: &str = "store.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Store {
    /// A UUID.
    pub id: String,
    pub dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Record {
    id: String,
    /// The project's folder when the store was made or last cleared, while
    /// that could be read.
    folder: Option<Folder>,
}

/// Tells a folder from another put in its place: a number only it has
/// while it exists, and when it was made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Folder {
    file: u64,
    born_ns: Option<u64>,
}

impl Folder {
    #[cfg(unix)]
    fn at(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = path.metadata().ok()?;
        let born = meta.created().ok();
        Some(Self {
            file: meta.ino(),
            born_ns: born
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|since| since.as_nanos().try_into().ok()),
        })
    }

    #[cfg(not(unix))]
    fn at(_: &Path) -> Option<Self> {
        None
    }
}

impl Store {
    /// The store of `project`, whose folder on this machine is `root`, and whether it is to
    /// be cleared before use, as it holds another folder's data.
    pub fn open(
        data_dir: &Path,
        project: &ProjectId,
        root: Option<&Path>,
    ) -> io::Result<(Self, bool)> {
        if project.0.is_empty() || !project.0.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(io::Error::other(format!("bad project ID {:?}", project.0)));
        }
        let dir = data_dir.join(DIR).join(&project.0);
        let folder = root.and_then(Folder::at);
        let kept: Option<Record> = match std::fs::read(dir.join(RECORD)) {
            Ok(bytes) => serde_json::from_slice(&bytes).ok(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if let Some(Record { id, folder: from }) = kept {
            let other = matches!((&from, &folder), (Some(a), Some(b)) if a != b);
            let store = Self { id, dir };
            if from.is_none() && folder.is_some() {
                store.record(root)?;
            }
            return Ok((store, other));
        }
        // What a store without its record holds, no one can tell.
        let stale = dir.exists();
        chasm_core::os::private_dir().recursive(true).create(&dir)?;
        let id = format!("{:032x}", ulid::Ulid::generate().0);
        let store = Self {
            id: [&id[..8], &id[8..12], &id[12..16], &id[16..20], &id[20..]].join("-"),
            dir,
        };
        store.record(root)?;
        Ok((store, stale))
    }

    /// Records that what the store holds is of the folder at `root`.
    fn record(&self, root: Option<&Path>) -> io::Result<()> {
        let record = Record {
            id: self.id.clone(),
            folder: root.and_then(Folder::at),
        };
        let bytes = serde_json::to_vec(&record).map_err(io::Error::other)?;
        chasm_run::session_dir::write_atomic(&self.dir, RECORD, &bytes)
    }
}

impl Shell {
    /// The folder on this machine of the project at `root`, whose data a
    /// store has: none for a server's project.
    fn folder_here(&self, root: &str) -> Option<PathBuf> {
        self.host.id().is_local().then(|| PathBuf::from(root))
    }

    /// Gives `browser` the store of its chat's project, once that is known
    /// or changes, as when the agent moves to another project's worktree. A
    /// chat outside every project keeps its page's data in memory. One whose
    /// worktree was removed stays with its project.
    pub(super) fn settle_browser_store(
        &mut self,
        browser: &Entity<super::Browser>,
        cx: &mut Context<Self>,
    ) {
        if !super::available() {
            return;
        }
        let b = browser.read(cx);
        let row = self.all.agent(b.owner);
        let Some(project) = row.and_then(|r| r.worktree.as_ref()).map(|w| &w.project) else {
            return;
        };
        if b.project.as_ref() == Some(project) {
            return;
        }
        let project = project.clone();
        let entry = self.all.projects.iter().find(|p| p.id == project);
        let project_name = entry.map(|p| p.name.clone());
        let root = entry.map(|p| self.folder_here(&p.root));
        let store = root.and_then(|root| {
            let opened = Store::open(&self.paths.data_dir, &project, root.as_deref());
            let (store, stale) = opened
                .inspect_err(|e| eprintln!("chasm-app: browser data of {}: {e}", project.0))
                .ok()?;
            if stale {
                self.clear_store(&project, store.clone(), root, cx).detach();
            }
            Some(store)
        });
        browser.update(cx, |b, cx| {
            let page = b.close_page(cx);
            b.project = Some(project);
            b.project_name = project_name;
            b.host.keep_in(store);
            b.reopen_page(page, cx)
        });
    }

    /// Deletes what `store` holds. The project's open pages load again
    /// without it.
    fn clear_store(
        &mut self,
        project: &ProjectId,
        store: Store,
        root: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        let open: Vec<_> = (self.browsers.values())
            .filter(|b| b.read(cx).project.as_ref() == Some(project))
            .cloned()
            .collect();
        let pages: Vec<_> = (open.into_iter())
            .map(|b| {
                let page = b.update(cx, |b, cx| b.close_page(cx));
                (b, page)
            })
            .collect();
        let cleared = host::clear(&store);
        // They wait until it is cleared.
        for (browser, page) in pages {
            browser.update(cx, |b, cx| b.reopen_page(page, cx));
        }
        cx.background_spawn(async move {
            let result = match cleared.await {
                Ok(()) => (store.record(root.as_deref())).map_err(|e| e.to_string()),
                failed => failed,
            };
            result.inspect_err(|e| eprintln!("chasm-app: clear browser data: {e}"))
        })
    }

    /// Why `clear-browser-data` can't run now.
    pub(in crate::shell) fn clear_browser_data_blocked(&self) -> Option<&'static str> {
        if !super::available() {
            Some("Chasm's browser isn't available here.")
        } else if self.selected_project().is_none() {
            Some("No project is selected to clear.")
        } else {
            None
        }
    }

    /// Deletes the cookies and site data of the selected project's pages.
    pub(in crate::shell) fn clear_browser_data(&mut self, cx: &mut Context<Self>) {
        let Some(project) = self.selected_project() else {
            return;
        };
        self.clear_browser_data_for(project.id.clone(), cx);
    }

    /// Deletes the cookies and site data of `id`'s pages.
    pub(super) fn clear_browser_data_for(&mut self, id: ProjectId, cx: &mut Context<Self>) {
        let Some(project) = self.all.projects.iter().find(|p| p.id == id) else {
            return;
        };
        let (id, name, root) = (
            project.id.clone(),
            project.name.clone(),
            self.folder_here(&project.root),
        );
        let cleared = match Store::open(&self.paths.data_dir, &id, root.as_deref()) {
            Ok((store, _)) => self.clear_store(&id, store, root, cx),
            Err(e) => Task::ready(Err(e.to_string())),
        };
        cx.spawn(async move |shell, cx| {
            let result = cleared.await;
            let _ = shell.update(cx, |shell, cx| {
                match result {
                    Ok(()) => shell.toast(format!("Browser data of {name} cleared"), None, cx),
                    Err(e) => {
                        let text = format!("Can't clear the browser data of {name}: {e}");
                        shell.notice = Some(Notice::Failed(text));
                    }
                }
                cx.notify()
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(data: &Path, project: &str, root: &Path) -> (Store, bool) {
        Store::open(data, &ProjectId(project.into()), Some(root)).unwrap()
    }

    #[test]
    fn each_project_and_channel_has_a_store_of_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let (one, two) = (tmp.path().join("stable"), tmp.path().join("dev"));
        let outer = tmp.path().join("outer");
        let inner = outer.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        let (a, stale) = open(&one, "a", &outer);
        assert!(!stale);
        assert_eq!(open(&one, "a", &outer), (a.clone(), false));
        let (b, _) = open(&one, "b", &inner);
        let (other, _) = open(&two, "a", &outer);
        assert!(a.id != b.id && a.id != other.id && b.id != other.id);
        assert!(a.dir != b.dir && a.dir != other.dir);
        let lengths: Vec<_> = a.id.split('-').map(str::len).collect();
        assert_eq!(lengths, [8, 4, 4, 4, 12]);
        assert!(Store::open(&one, &ProjectId("../b".into()), Some(&outer)).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn a_folder_in_a_moved_projects_place_does_not_get_its_data() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("app");
        std::fs::create_dir(&root).unwrap();
        let (store, _) = open(tmp.path(), "a", &root);
        // Work in the folder leaves it the same one.
        std::fs::create_dir(root.join(".git")).unwrap();
        assert!(!open(tmp.path(), "a", &root).1);
        // As when its disk isn't connected.
        std::fs::rename(&root, tmp.path().join("moved")).unwrap();
        assert!(!open(tmp.path(), "a", &root).1);
        std::fs::create_dir(&root).unwrap();
        assert_eq!(open(tmp.path(), "a", &root), (store.clone(), true));
        store.record(Some(&root)).unwrap();
        assert!(!open(tmp.path(), "a", &root).1);
    }

    #[test]
    fn a_servers_project_keeps_its_data_whatever_is_here() {
        let tmp = tempfile::tempdir().unwrap();
        let open = || Store::open(tmp.path(), &ProjectId("a".into()), None).unwrap();
        let (store, stale) = open();
        assert!(!stale);
        assert_eq!(open(), (store, false));
    }

    #[test]
    fn a_store_without_its_record_is_cleared() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _) = open(tmp.path(), "a", tmp.path());
        std::fs::write(store.dir.join(RECORD), "{").unwrap();
        let (fresh, stale) = open(tmp.path(), "a", tmp.path());
        assert!(stale && fresh.id != store.id);
    }
}
