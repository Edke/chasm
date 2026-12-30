//! `Changes`, `ChangedFile` and `UnchangedLines`: a worktree's changes for review, file by
//! file ([`chasm_catalog::changes`]).
//!
//! A turn's changes run from the checkpoint taken before its prompt
//! ([`crate::checkpoints`]) to the one taken before the next prompt that
//! went to the agent to start a turn, or to the files now for the
//! session's latest turn. The turns listed are the prompts of the
//! session's timeline that a checkpoint was taken for, or tried: a steer
//! starts no turn, and a rewind's discarded prompts aren't in the
//! timeline. A turn still ends where the next prompt went, even one a
//! rewind discarded since, so its changes stay its own. A turn whose end
//! has no checkpoint can't be shown rather than run on into the next.
//!
//! A range of commits is named by full hashes, so its changes are kept for
//! good, as an ended turn's are.
//!
//! Fetches run on a [`crate::pool::Pool`] of at most [`WORKERS`] threads shared by
//! every client, the rest waiting their turn; git runs after the database
//! is read. One deadline, started when the request arrives, covers the
//! whole of it: its wait, the catalog load that finds the worktree, the
//! checkpoints and the diff.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chasm_catalog::changes::{self, Blobs, End, Patch};
use chasm_catalog::{Catalog, Target, Tools};
use chasm_core::text::is_hex_oid;
use chasm_model::{Hunk, ItemBody, ScopeId, SessionId};
use chasm_protocol::{
    ChangeScope, ChangedFile, Changes, FetchBody, FetchError, FetchReq, FilePatch,
    MAX_CHANGED_FILES, PatchEnds, PatchIds, ThreadOn, ThreadSpot, TurnSummary, WorktreeRef,
};
use chasm_worktree::history;

use crate::Shared;
use crate::checkpoints::Recorded;
use crate::patch_cache::{Key, Read};
use crate::refs_memo::{self, BaseKey, TargetKey};

/// How long a fetch may take.
const DEADLINE: Duration = Duration::from_secs(20);

/// The most bytes of paths one list holds: escaped for the wire, they
/// stay well under a frame.
const LIST_PATH_BYTES: usize = 2 << 20;

/// Fetches run at once, across all clients.
pub(crate) const WORKERS: usize = 4;

/// Queue slots kept free for foreground changes fetches ahead of speculative
/// neighbour warming.
const WARM_RESERVE: usize = 32;

/// The deadline of a request arriving now.
pub(crate) fn deadline() -> Instant {
    Instant::now() + DEADLINE
}

/// Answers `Changes`, `ChangedFile` and `UnchangedLines` by `deadline`. Reads git, so on a
/// thread of the [`crate::pool::Pool`]'s.
pub(crate) fn fetch(
    shared: &Shared,
    what: &FetchReq,
    deadline: Instant,
) -> Result<FetchBody, FetchError> {
    let internal = |message: String| FetchError::Internal { message };
    if Instant::now() >= deadline {
        return Err(internal(
            "chasmd was too busy to read the changes in time".into(),
        ));
    }
    let tools = crate::worktree::tools(shared).map_err(internal)?;
    match what {
        FetchReq::Changes {
            worktree,
            scope,
            turns_of,
            ignore_whitespace,
        } => {
            if let ChangeScope::Turn { session, prompt } = scope {
                shared
                    .checkpoints
                    .wait_end(&session.to_string(), &prompt.to_string(), deadline);
            }
            let dir = chasm_core::os::canonicalize(Path::new(&worktree.path))
                .map_err(|_| FetchError::NotFound {})?;
            let in_turn = |of: &SessionId| matches!(scope, ChangeScope::Turn { session, .. } if session == of);
            let listed = match turns_of {
                // The branch's changes don't need the turns to be shown.
                Some(session) => match turns(shared, *session) {
                    Ok(turns) => Some((*session, turns)),
                    Err(e) if in_turn(session) => return Err(e),
                    Err(_) => None,
                },
                None => None,
            };
            if Instant::now() >= deadline {
                return Err(internal("reading the turns took too long".into()));
            }
            let gone = match (scope, &listed) {
                (ChangeScope::Turn { prompt, .. }, Some((of, turns))) if in_turn(of) => {
                    !turns.iter().any(|t| t.summary.prompt == *prompt)
                }
                _ => false,
            };
            let key = Key {
                worktree: worktree.clone(),
                scope: scope.clone(),
                ignore_whitespace: *ignore_whitespace,
            };
            let turn = matches!(scope, ChangeScope::Turn { .. });
            let fixed = turn || matches!(scope, ChangeScope::Commits { .. });
            let read = || {
                let (catalog, at) = checkout(shared, worktree, deadline)?;
                let steps = shared.steps.count(&dir);
                let find = || ends(shared, &tools, (&catalog, at), scope, deadline, steps);
                settled(find, |found| {
                    let Ends {
                        from,
                        to,
                        shared: turn_shared,
                        end_snapshot,
                        authored_paths,
                        ..
                    } = match found {
                        Err(unavailable) => {
                            return Ok(Changes {
                                unavailable: Some(unavailable),
                                ..Changes::default()
                            });
                        }
                        Ok(found) => found,
                    };
                    let mut list = changes::files(
                        &tools,
                        &dir,
                        &from,
                        &to,
                        whitespace(*ignore_whitespace),
                        deadline,
                    )
                    .map_err(internal)?;
                    if let Some(authored) = &authored_paths {
                        list.files.retain(|f| {
                            authored.contains(&f.path)
                                || f.old_path
                                    .as_ref()
                                    .is_some_and(|old| authored.contains(old))
                        });
                    }
                    let mut bytes = 0;
                    let files: Vec<ChangedFile> = (list.files.iter())
                        .take(MAX_CHANGED_FILES)
                        .take_while(|f| {
                            bytes += f.path.len() + f.old_path.as_ref().map_or(0, String::len);
                            bytes <= LIST_PATH_BYTES
                        })
                        .map(|f| ChangedFile {
                            path: f.path.clone(),
                            old_path: f.old_path.clone(),
                            status: f.status,
                            lines: f.lines,
                            whitespace_only: f.whitespace_only,
                        })
                        .collect();
                    Ok(Changes {
                        omitted: (list.omitted + list.files.len() - files.len()) as u32,
                        files,
                        live: to == End::Live,
                        to: match &to {
                            End::Tree(tree) => Some(tree.clone()),
                            End::Live => None,
                        },
                        from: Some(from),
                        shared: turn_shared,
                        end_snapshot,
                        ..Changes::default()
                    })
                })
            };
            let gone_now = Changes {
                turn_gone: true,
                ..Changes::default()
            };
            // A turn another began after ends at a checkpoint, and commits
            // at the last of them, so their files are what they were when
            // first listed.
            let kept = if fixed && !gone {
                shared.patches.listed(&key)
            } else {
                None
            };
            let mut changes = match (gone, kept) {
                (true, _) => gone_now,
                (false, Some((files, omitted, turn_shared, end_snapshot))) => Changes {
                    files,
                    omitted,
                    shared: turn_shared,
                    end_snapshot,
                    ..Changes::default()
                },
                (false, None) => match read() {
                    Err(FetchError::NotFound {}) if turn => gone_now,
                    read => {
                        let read = read?;
                        if fixed && !read.live && read.unavailable.is_none() && !read.turn_gone {
                            shared.patches.keep_listed(
                                key,
                                (
                                    read.files.clone(),
                                    read.omitted,
                                    read.shared,
                                    read.end_snapshot,
                                ),
                            );
                        }
                        read
                    }
                },
            };
            if let Some((_, turns)) = listed {
                changes.turns = (turns.into_iter().rev())
                    .filter(|t| t.top.as_deref().is_some_and(|top| same(top, &dir)))
                    .map(|t| t.summary)
                    .collect();
            }
            Ok(FetchBody::Changes { changes })
        }
        FetchReq::ChangedFile {
            worktree,
            scope,
            path,
            old_path,
            ignore_whitespace,
        } => {
            if let ChangeScope::Turn { session, prompt } = scope {
                shared
                    .checkpoints
                    .wait_end(&session.to_string(), &prompt.to_string(), deadline);
            }
            if [Some(path), old_path.as_ref()]
                .into_iter()
                .flatten()
                .any(|p| !plain(p))
            {
                return Err(FetchError::NotFound {});
            }
            if let Some(patch) = cached_patch(
                shared,
                &tools,
                (worktree, scope, *ignore_whitespace),
                Some((path, old_path.as_deref())),
                deadline,
            )? {
                return Ok(FetchBody::ChangedFile { patch });
            }
            let (catalog, at) = checkout(shared, worktree, deadline)?;
            let dir = catalog.worktrees[at].path.clone();
            let steps = shared.steps.count(&dir);
            let find = || ends(shared, &tools, (&catalog, at), scope, deadline, steps);
            let patch = settled(find, |found| {
                let Ends { from, to, .. } = found.map_err(internal)?;
                changes::patch(
                    &tools,
                    &dir,
                    &from,
                    &to,
                    path,
                    old_path.as_deref(),
                    whitespace(*ignore_whitespace),
                    deadline,
                )
                .map_err(internal)
            })?;
            Ok(FetchBody::ChangedFile {
                patch: file_patch(&tools, &dir, patch, deadline),
            })
        }
        FetchReq::UnchangedLines {
            worktree,
            scope,
            path,
            old_path,
            ignore_whitespace,
            ends: shown,
            start,
            count,
        } => {
            let named = [Some(path), old_path.as_ref()];
            if !named.into_iter().flatten().all(|p| plain(p))
                || !is_hex_oid(&shown.old)
                || !is_hex_oid(&shown.new)
            {
                return Err(FetchError::NotFound {});
            }
            let (catalog, at) = checkout(shared, worktree, deadline)?;
            let dir = catalog.worktrees[at].path.clone();
            // What is unchanged is in the version before, which git keeps:
            // it can be read whatever became of the file since.
            if !ignore_whitespace {
                let lines = changes::old_lines(&tools, &dir, &shown.old, *start, *count, deadline)
                    .map_err(internal)?;
                return Ok(FetchBody::UnchangedLines { lines });
            }
            let steps = shared.steps.count(&dir);
            let find = || ends(shared, &tools, (&catalog, at), scope, deadline, steps);
            let blobs = Blobs {
                old: shown.old.clone(),
                new: shown.new.clone(),
            };
            let lines = settled(find, |found| {
                let Ends { from, to, .. } = found.map_err(internal)?;
                changes::kept_lines(
                    &tools,
                    &dir,
                    (&from, &to),
                    (path, old_path.as_deref()),
                    &blobs,
                    *start,
                    *count,
                    deadline,
                )
                .map_err(internal)
            })?;
            let lines = lines.ok_or(FetchError::NotFound {})?;
            Ok(FetchBody::UnchangedLines { lines })
        }
        FetchReq::PlaceThreads {
            worktree,
            pull,
            head,
            base,
            threads,
        } => {
            let named = |t: &ThreadSpot| match &t.on {
                ThreadOn::Lines(lines) => lines.commit.as_deref().is_none_or(is_hex_oid),
                ThreadOn::File {} => true,
            };
            let sound = |t: &ThreadSpot| plain(&t.path) && named(t);
            if !is_hex_oid(head) || !is_hex_oid(base) || !threads.iter().all(sound) {
                return Err(FetchError::NotFound {});
            }
            let (catalog, at) = checkout(shared, worktree, deadline)?;
            let dir = catalog.worktrees[at].path.clone();
            let place = (&worktree.project, &*dir);
            let steps = shared.steps.count(&dir);
            let scope = ChangeScope::Branch {};
            let find = || ends(shared, &tools, (&catalog, at), &scope, deadline, steps);
            let threads = settled(find, |found| {
                let Ends { from, .. } = found.map_err(internal)?;
                let versions = chasm_catalog::placing::Versions {
                    head,
                    base,
                    from: &from,
                };
                crate::review::place(shared, &tools, place, pull, versions, threads, deadline)
                    .map_err(internal)
            })?;
            Ok(FetchBody::ThreadsPlaced { threads })
        }
        _ => unreachable!("only change fetches come here"),
    }
}

/// Reads the patches of the changes `what` lists while they are listed: the
/// first files' are asked for as soon as the list is told, and all of them
/// come from one diff of the scope ([`cached_patch`]). Only for the
/// worktree's changes until now, whose patches show with their list.
pub(crate) fn warm_patches(shared: &std::sync::Arc<Shared>, what: &FetchReq) {
    let FetchReq::Changes {
        worktree,
        scope:
            scope @ (ChangeScope::Branch {} | ChangeScope::Uncommitted {} | ChangeScope::From { .. }),
        ignore_whitespace,
        ..
    } = what
    else {
        return;
    };
    let (worktree, scope, ignore_whitespace) =
        (worktree.clone(), scope.clone(), *ignore_whitespace);
    let pool = shared.pools.changes.clone();
    let shared = shared.clone();
    let _ = pool.try_submit_reserved(
        WARM_RESERVE,
        Box::new(move || {
            if let Ok(tools) = crate::worktree::tools(&shared) {
                let key = (&worktree, &scope, ignore_whitespace);
                let _ = cached_patch(&shared, &tools, key, None, deadline());
            }
        }),
    );
}

/// Reads the turns next to the one just listed, the previous and the next,
/// in the background, so stepping to them finds their files and patches
/// kept. Only turns another began after are read: the latest changes while
/// its agent works, and is read when asked.
pub(crate) fn warm_neighbours(
    shared: &std::sync::Arc<Shared>,
    what: &FetchReq,
    body: &Result<FetchBody, FetchError>,
) {
    let (
        FetchReq::Changes {
            worktree,
            scope: ChangeScope::Turn { session, prompt },
            ignore_whitespace,
            ..
        },
        Ok(FetchBody::Changes { changes }),
    ) = (what, body)
    else {
        return;
    };
    // The latest first.
    let Some(at) = changes.turns.iter().position(|t| t.prompt == *prompt) else {
        return;
    };
    for next in [at.checked_sub(1), at.checked_add(1)].into_iter().flatten() {
        let Some(turn) = changes.turns.get(next).filter(|_| next > 0) else {
            continue;
        };
        let scope = ChangeScope::Turn {
            session: *session,
            prompt: turn.prompt,
        };
        let (shared, worktree) = (shared.clone(), worktree.clone());
        let ignore_whitespace = *ignore_whitespace;
        let pool = shared.pools.changes.clone();
        let _ = pool.try_submit_reserved(
            WARM_RESERVE,
            Box::new(move || {
                let deadline = deadline();
                let Ok(tools) = crate::worktree::tools(&shared) else {
                    return;
                };
                let list = FetchReq::Changes {
                    worktree: worktree.clone(),
                    scope: scope.clone(),
                    turns_of: None,
                    ignore_whitespace,
                };
                if fetch(&shared, &list, deadline).is_ok() {
                    let _ = cached_patch(
                        &shared,
                        &tools,
                        (&worktree, &scope, ignore_whitespace),
                        None,
                        deadline,
                    );
                }
            }),
        );
    }
}

/// The wire form of `patch`, of a file in the worktree at `dir`.
fn file_patch(tools: &Tools, dir: &Path, patch: Patch, deadline: Instant) -> FilePatch {
    let after = changes::lines_after(tools, dir, &patch, deadline);
    match patch {
        Patch::Hunks {
            hunks,
            within,
            truncated,
            ids,
        } => FilePatch::Hunks {
            hunks: (hunks.into_iter())
                .map(|h| Hunk {
                    old_start: h.old_start,
                    new_start: h.new_start,
                    lines: h.lines,
                })
                .collect(),
            within: match within.iter().all(String::is_empty) {
                true => Vec::new(),
                false => within,
            },
            truncated,
            ends: (ids.both()).map(|Blobs { old, new }| PatchEnds { old, new, after }),
            ids: PatchIds {
                old: ids.old,
                new: ids.new,
            },
        },
        Patch::Binary => FilePatch::Binary {},
        Patch::TooLarge => FilePatch::TooLarge {},
        Patch::Unchanged => FilePatch::Unchanged {},
    }
}

/// The patch of the file at `path` as [`crate::patch_cache`] has it,
/// reading the whole scope's diff first if it has none read since the
/// worktree's files last changed, or its config named another main branch
/// then. `None` when the file is to be read
/// alone: the scope is too large to keep, its path is one git quotes, or
/// the worktree can't be watched.
fn cached_patch(
    shared: &Shared,
    tools: &Tools,
    (worktree, scope, ignore_whitespace): (&WorktreeRef, &ChangeScope, bool),
    file: Option<(&str, Option<&str>)>,
    deadline: Instant,
) -> Result<Option<FilePatch>, FetchError> {
    let internal = |message: String| FetchError::Internal { message };
    let top = chasm_core::os::canonicalize(Path::new(&worktree.path))
        .map_err(|_| FetchError::NotFound {})?;
    // Taken before anything is read: a change from here on moves it.
    let Ok(stamp) = shared.watches.stamp(tools, &top) else {
        return Ok(None);
    };
    let slot = shared.patches.slot(&Key {
        worktree: worktree.clone(),
        scope: scope.clone(),
        ignore_whitespace,
    });
    let mut updated = false;
    let patch = {
        let mut read = slot.read.lock().unwrap();
        // Read each time, as in [`target`]: the watch may tell of a change to
        // the project's config late, and tells of none to chasm's settings.
        // A config that can't be read names no base to keep a diff under.
        let main = match scope {
            ChangeScope::Branch {} => chasm_worktree::config::landing(tools, &top)
                .ok()
                .map(|config| config.main_branch),
            _ => Some(None),
        };
        let current = |r: &Read| r.ended || (r.stamp == stamp && main.as_ref() == Some(&r.main));
        if !read.as_ref().is_some_and(current) {
            let (catalog, at) = checkout(shared, worktree, deadline)?;
            let dir = catalog.worktrees[at].path.clone();
            let steps = shared.steps.count(&dir);
            let find = || ends(shared, tools, (&catalog, at), scope, deadline, steps);
            let (diff, ended, fallback) = settled(find, |found| {
                let Ends {
                    from, to, fallback, ..
                } = found.map_err(internal)?;
                let ended = matches!(to, End::Tree(_));
                changes::scope_diff(
                    tools,
                    &dir,
                    &from,
                    &to,
                    whitespace(ignore_whitespace),
                    deadline,
                )
                .map(|diff| (diff, ended, fallback))
                .map_err(internal)
            })?;
            // A temporary target lookup failure can clear without a watch
            // event. Serve this patch but never reuse the fallback diff.
            let (Some(main), false) = (main, fallback) else {
                return Ok(file
                    .and_then(|(path, old)| diff.as_ref()?.patch(path, old))
                    .map(|patch| file_patch(tools, &top, patch, deadline)));
            };
            slot.keep(
                &mut read,
                Read {
                    stamp,
                    main,
                    ended,
                    diff,
                    cut: HashMap::new(),
                },
            );
            updated = true;
        }
        let read = read.as_mut().expect("read above");
        // Only the scope was to be read.
        if let Some((path, old_path)) = file {
            let file = (path.to_owned(), old_path.map(str::to_owned));
            if let Some(patch) = read.cut.get(&file) {
                Some(patch.clone())
            } else if let Some(patch) = (read.diff.as_ref()).and_then(|d| d.patch(path, old_path)) {
                let patch = file_patch(tools, &top, patch, deadline);
                slot.insert_cut(read, file, patch.clone());
                updated = true;
                Some(patch)
            } else {
                None
            }
        } else {
            None
        }
    };
    if updated {
        shared.patches.evict();
    }
    Ok(patch)
}

fn whitespace(ignore: bool) -> changes::Whitespace {
    match ignore {
        true => changes::Whitespace::Hidden,
        false => changes::Whitespace::Shown,
    }
}

/// Where a scope starts and ends, or why it can't be compared.
pub(crate) type Found = Result<Ends, String>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ends {
    pub from: String,
    pub to: End,
    /// The branch target lookup failed, so this comparison cannot be cached.
    fallback: bool,
    /// Another agent overlapped in the same checkout during this turn.
    shared: bool,
    /// True only when a turn comparison ends at its own verified end-of-turn
    /// snapshot (not a fallback to the next prompt or live files).
    end_snapshot: bool,
    /// When HEAD moved during a turn, the paths authored in the turn.
    authored_paths: Option<BTreeSet<String>>,
}

/// What `read` makes of the ends `find` finds. Read up to the files now,
/// they are found again after, and read again if they moved: a turn that
/// was the latest may have ended meanwhile, the next one's first edits
/// already in the files read, so it is read between its checkpoints; or a
/// rewind may have started putting files back, so the files read can't be
/// shown. A turn's next checkpoint is recorded before its prompt goes to
/// the agent, and a rewind's file step before it touches a file, so ends
/// found the same after the read held for all of it.
fn settled<T>(
    mut find: impl FnMut() -> Result<Found, FetchError>,
    mut read: impl FnMut(Found) -> Result<T, FetchError>,
) -> Result<T, FetchError> {
    let found = find()?;
    let live = matches!(found, Ok(Ends { to: End::Live, .. }));
    let out = read(found.clone())?;
    if !live {
        return Ok(out);
    }
    match find()? {
        again if again == found => Ok(out),
        again => read(again),
    }
}

/// How long a [`FetchReq::FilesMoved`] waits for a change at most.
const FILES_MOVED_WAIT: Duration = Duration::from_secs(25);

/// Answers [`FetchReq::FilesMoved`]: waits for `worktree`'s files to change
/// since `seen`. Caller owns ending `asked` via [`crate::publish`]'s watch
/// registration guard.
pub(crate) fn files_moved(
    shared: &Shared,
    worktree: &WorktreeRef,
    seen: u64,
    asked: crate::fs_watch::Asked,
    gone: &dyn Fn() -> bool,
) -> Result<FetchBody, FetchError> {
    let internal = |message: String| FetchError::Internal { message };
    let tools = crate::worktree::tools(shared).map_err(internal)?;
    let (catalog, at) = checkout(shared, worktree, deadline())?;
    let top = &catalog.worktrees[at].path;
    let moved = (shared.watches)
        .wait(&tools, top, seen, FILES_MOVED_WAIT, asked, gone)
        .map_err(internal)?;
    Ok(FetchBody::FilesMoved { moved })
}

/// The worktree's project's catalog and the worktree's place in it, if it
/// is a checkout of its project.
pub(crate) fn checkout(
    shared: &Shared,
    worktree: &WorktreeRef,
    deadline: Instant,
) -> Result<(Catalog, usize), FetchError> {
    let internal = |message: String| FetchError::Internal { message };
    let catalog = crate::worktree::catalog_of(shared, &worktree.project, Some(deadline))
        .map_err(internal)?
        .ok_or(FetchError::NotFound {})?;
    let dir = chasm_core::os::canonicalize(Path::new(&worktree.path))
        .map_err(|_| FetchError::NotFound {})?;
    let at = (catalog.worktrees.iter())
        .position(|w| w.path == dir && !w.bare)
        .ok_or(FetchError::NotFound {})?;
    if !crate::publish::catalog::checks_out(&dir, &catalog.project.git_dir) {
        return Err(FetchError::NotFound {});
    }
    Ok((catalog, at))
}

/// Whether `path` names one file under the checkout: relative, with no
/// empty, `.` or `..` part.
fn plain(path: &str) -> bool {
    !path.starts_with('/')
        && !path.contains('\0')
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Where `scope` starts and ends in the worktree at `at` of `catalog`, or
/// why it can't be compared. `steps` is [`crate::rewind::Steps::count`] as the
/// read began.
pub(crate) fn ends(
    shared: &Shared,
    tools: &Tools,
    (catalog, at): (&Catalog, usize),
    scope: &ChangeScope,
    deadline: Instant,
    steps: u64,
) -> Result<Found, FetchError> {
    let internal = |message: String| FetchError::Internal { message };
    let dir = &catalog.worktrees[at].path;
    let found = ends_in(shared, tools, (catalog, at), scope, deadline)?;
    // The files now, while a rewind or undo puts some back, are neither
    // before nor after it; nor, read as one began or ended, are they known
    // to be either.
    if matches!(found, Ok(Ends { to: End::Live, .. }))
        && (shared.steps.count(dir) != steps
            || crate::rewind::stepping_in(&shared.db(), dir)
                .map_err(|e| internal(e.to_string()))?)
    {
        return Ok(Err(
            "a rewind is putting this worktree's files back".to_owned()
        ));
    }
    Ok(found)
}

/// [`ends`], whatever the worktree's files are doing.
fn ends_in(
    shared: &Shared,
    tools: &Tools,
    (catalog, at): (&Catalog, usize),
    scope: &ChangeScope,
    deadline: Instant,
) -> Result<Found, FetchError> {
    let internal = |message: String| FetchError::Internal { message };
    let dir = &catalog.worktrees[at].path;
    match scope {
        ChangeScope::Branch {} | ChangeScope::Uncommitted {} => {
            let uncommitted = matches!(scope, ChangeScope::Uncommitted {});
            let target = if uncommitted {
                Ok(None)
            } else {
                target(shared, tools, catalog, at, None, deadline)
            };
            let fallback = target.is_err();
            let target = target.ok().flatten();
            let from = match uncommitted {
                true => changes::base_in(tools, catalog, at, true, None, deadline),
                false => branch_base(shared, tools, catalog, at, target.as_ref(), deadline),
            }
            .map_err(internal)?;
            Ok(Ok(Ends {
                from,
                to: End::Live,
                fallback,
                shared: false,
                end_snapshot: false,
                authored_paths: None,
            }))
        }
        ChangeScope::Commits { first, last } => {
            let from = match before(tools, catalog, at, first, deadline)? {
                Ok(from) => from,
                Err(why) => return Ok(Err(why)),
            };
            let to = is_hex_oid(last)
                .then(|| history::commit(tools, dir, last, Some(deadline)))
                .transpose()
                .map_err(|e| internal(e.into()))?
                .flatten();
            Ok(match to {
                Some(to) => Ok(Ends {
                    from,
                    to: End::Tree(to),
                    fallback: false,
                    shared: false,
                    end_snapshot: false,
                    authored_paths: None,
                }),
                None => Err(GONE.to_owned()),
            })
        }
        ChangeScope::Since { first } => {
            let from = match before(tools, catalog, at, first, deadline)? {
                Ok(from) => from,
                Err(why) => return Ok(Err(why)),
            };
            // Rewritten or reset away, it would show the base's changes too.
            if !history::has(tools, dir, "HEAD", first, Some(deadline))
                .map_err(|e| internal(e.into()))?
            {
                return Ok(Err("the commit is no longer on this branch".to_owned()));
            }
            Ok(Ok(Ends {
                from,
                to: End::Live,
                fallback: false,
                shared: false,
                end_snapshot: false,
                authored_paths: None,
            }))
        }
        ChangeScope::From { commit } => {
            let from = is_hex_oid(commit)
                .then(|| history::commit(tools, dir, commit, Some(deadline)))
                .transpose()
                .map_err(|e| internal(e.into()))?
                .flatten();
            Ok(match from {
                Some(from) => Ok(Ends {
                    from,
                    to: End::Live,
                    fallback: false,
                    shared: false,
                    end_snapshot: false,
                    authored_paths: None,
                }),
                None => Err(GONE.to_owned()),
            })
        }
        ChangeScope::Stopped {} => {
            let Some(rebase) =
                history::rebase(tools, dir, Some(deadline)).map_err(|e| internal(e.into()))?
            else {
                return Ok(Err("no rebase is under way".to_owned()));
            };
            let head = history::commit(tools, dir, "HEAD", Some(deadline))
                .map_err(|e| internal(e.into()))?
                .ok_or(FetchError::NotFound {})?;
            // Stopped to be edited, the commit is HEAD already.
            let from = match rebase.applied {
                true => before(tools, catalog, at, &head, deadline)?,
                false => Ok(head),
            };
            Ok(from.map(|from| Ends {
                from,
                to: End::Live,
                fallback: false,
                shared: false,
                end_snapshot: false,
                authored_paths: None,
            }))
        }
        ChangeScope::Turn { session, prompt } => {
            let session = session.to_string();
            let starts = crate::checkpoints::turn_starts(&shared.db(), &session)
                .map_err(|e| internal(e.to_string()))?;
            let prompt = prompt.to_string();
            let at = (starts.iter())
                .position(|start| start.action == prompt)
                .ok_or(FetchError::NotFound {})?;
            let tree = |reference: String,
                        recorded: &Recorded,
                        which: &str|
             -> Result<Result<String, String>, FetchError> {
                let reason = |why: String| Ok(Err(format!("{which}: {why}")));
                let top = match recorded {
                    Recorded::Ready { top } => top,
                    Recorded::Missing { status, detail } => {
                        return reason(match status.as_str() {
                            "slow" => "taking it took too long".to_owned(),
                            "not_git" => "the session's directory isn't in git".to_owned(),
                            _ => detail.clone(),
                        });
                    }
                };
                if !same(top, dir) {
                    return reason("it was taken in another worktree".to_owned());
                }
                let loaded =
                    chasm_worktree::checkpoint::load_by(tools, top, &reference, Some(deadline));
                match loaded.map_err(|e| internal(e.into()))? {
                    Some(checkpoint) => Ok(Ok(checkpoint.work_tree)),
                    None => reason("it was deleted".to_owned()),
                }
            };
            let current = &starts[at];
            let from = match tree(
                crate::checkpoints::reference(&session, &current.action),
                &current.before,
                "there is no checkpoint before this turn",
            )? {
                Ok(from) => from,
                Err(why) => return Ok(Err(why)),
            };
            let end_tree = match &current.end {
                Some(end @ Recorded::Ready { .. }) => tree(
                    crate::checkpoints::end_reference(&session, &current.action),
                    end,
                    "there is no checkpoint after this turn",
                )?
                .ok(),
                _ => None,
            };
            let end_snapshot = end_tree.is_some() && !current.shared;
            let to = match (end_tree, starts.get(at + 1)) {
                (Some(to), _) => End::Tree(to),
                (None, None) => End::Live,
                (None, Some(next)) => match tree(
                    crate::checkpoints::reference(&session, &next.action),
                    &next.before,
                    "there is no checkpoint after this turn",
                )? {
                    Ok(to) => End::Tree(to),
                    Err(why) => return Ok(Err(why)),
                },
            };
            Ok(Ok(Ends {
                from,
                to,
                fallback: false,
                shared: current.shared,
                end_snapshot,
                authored_paths: current.authored_paths.clone(),
            }))
        }
    }
}

const GONE: &str = "the commit is no longer in the repository";

/// What the changes of commit `oid` start from: its first parent, or the
/// empty tree for a root commit; or why they can't be shown.
fn before(
    tools: &Tools,
    catalog: &Catalog,
    at: usize,
    oid: &str,
    deadline: Instant,
) -> Result<Result<String, String>, FetchError> {
    let internal = |message: String| FetchError::Internal { message };
    let dir = &catalog.worktrees[at].path;
    let commit = |rev: &str| {
        history::commit(tools, dir, rev, Some(deadline)).map_err(|e| internal(e.into()))
    };
    if !is_hex_oid(oid) || commit(oid)?.is_none() {
        return Ok(Err(GONE.to_owned()));
    }
    if let Some(parent) = commit(&format!("{oid}^1"))? {
        return Ok(Ok(parent));
    }
    if history::shallow(&catalog.project).contains(oid) {
        return Ok(Err(
            "the commit before it isn't in this shallow clone".to_owned()
        ));
    }
    changes::empty_tree(tools, dir, deadline)
        .map(Ok)
        .map_err(internal)
}

/// What the worktree at `at` of `catalog` is compared with, as
/// [`chasm_worktree::land::target_by`] finds it. A rebase leaves HEAD
/// detached; `rebasing`, or else what git says is being rebased, is its
/// branch then.
pub(crate) fn target(
    shared: &Shared,
    tools: &Tools,
    catalog: &Catalog,
    at: usize,
    rebasing: Option<&str>,
    deadline: Instant,
) -> Result<Option<Target>, String> {
    let mut worktree = catalog.worktrees[at].clone();
    if worktree.branch.is_none() {
        let rebasing = match rebasing {
            Some(branch) => Some(branch.to_owned()),
            None => history::rebase(tools, &worktree.path, Some(deadline))?.and_then(|r| r.branch),
        };
        worktree.branch = rebasing.map(|b| format!("refs/heads/{b}"));
    }
    let read = || {
        chasm_worktree::land::target_by(tools, &catalog.project, &worktree, None, Some(deadline))
    };
    // Read each time: no watch covers every file it can come from.
    let config = chasm_worktree::config::landing(tools, &worktree.path);
    let (Some(branch), Ok(config)) = (worktree.branch_name(), config) else {
        return read();
    };
    let key = TargetKey {
        dir: worktree.path.clone(),
        branch: branch.to_owned(),
        main: config.main_branch,
    };
    let stamp = refs_memo::stamp(shared, tools, &worktree.path);
    shared.refs.targets.get(stamp, key, read)
}

/// The commit the changes of the branch at `at` of `catalog`, compared with
/// `target`, start from.
pub(crate) fn branch_base(
    shared: &Shared,
    tools: &Tools,
    catalog: &Catalog,
    at: usize,
    target: Option<&Target>,
    deadline: Instant,
) -> Result<String, String> {
    let (worktree, main) = (&catalog.worktrees[at], &catalog.worktrees[0]);
    let key = BaseKey {
        dir: worktree.path.clone(),
        head: worktree.head.clone(),
        main_head: main.head.clone(),
        main_branch: main.branch.clone(),
        target: target.cloned(),
    };
    let stamp = refs_memo::stamp(shared, tools, &worktree.path);
    (shared.refs.bases).get(stamp, key, || {
        changes::base_in(tools, catalog, at, false, target, deadline)
    })
}

/// A prompt of a session's timeline that started a turn.
struct Turn {
    summary: TurnSummary,
    /// The worktree its checkpoint was taken in.
    top: Option<PathBuf>,
}

/// `session`'s turns, oldest first.
fn turns(shared: &Shared, session: SessionId) -> Result<Vec<Turn>, FetchError> {
    let id = session.to_string();
    let items =
        (shared.engine().user_messages(&id)).map_err(|message| FetchError::Internal { message })?;
    let starts: HashMap<String, Recorded> = crate::checkpoints::turn_starts(&shared.db(), &id)
        .map_err(|e| FetchError::Internal {
            message: e.to_string(),
        })?
        .into_iter()
        .map(|s| (s.action, s.before))
        .collect();
    Ok((items.iter())
        .filter(|item| item.scope == ScopeId::Main {})
        .filter_map(|item| match &item.body {
            ItemBody::UserMessage {
                action: Some(action),
                text,
                attachments,
                ..
            } => {
                let recorded = starts.get(&action.to_string())?;
                // Retention deleted its checkpoint: it can't be shown.
                if matches!(recorded, Recorded::Missing { status, .. } if status == "evicted") {
                    return None;
                }
                Some(Turn {
                    top: match recorded {
                        Recorded::Ready { top } => Some(top.clone()),
                        Recorded::Missing { .. } => None,
                    },
                    summary: TurnSummary {
                        prompt: *action,
                        title: chasm_model::prompt_title_with(text, attachments)
                            .unwrap_or_default(),
                        at_ms: item.at_ms,
                    },
                })
            }
            _ => None,
        })
        .collect())
}

/// Whether `a` and `b` name the same directory.
pub(crate) fn same(a: &Path, b: &Path) -> bool {
    a == b
        || chasm_core::os::canonicalize(a)
            .is_ok_and(|a| chasm_core::os::canonicalize(b).is_ok_and(|b| a == b))
}

#[cfg(test)]
mod tests {
    use chasm_catalog::changes::End;

    use super::{Ends, plain, settled};

    /// A turn read up to the files now while the next one started is read
    /// again between its checkpoints; one still the latest is read once.
    /// Files read as a rewind started putting some back aren't shown.
    #[test]
    fn a_turn_that_ended_while_read_is_read_again_between_its_checkpoints() {
        let live = Ok(Ends {
            from: "before".to_owned(),
            to: End::Live,
            fallback: false,
            shared: false,
            end_snapshot: false,
            authored_paths: None,
        });
        let ended = Ok(Ends {
            from: "before".to_owned(),
            to: End::Tree("next".to_owned()),
            fallback: false,
            shared: false,
            end_snapshot: false,
            authored_paths: None,
        });
        let mut found = vec![ended.clone(), live.clone()];
        let mut reads = Vec::new();
        let out = settled(
            || Ok(found.pop().unwrap()),
            |f| {
                reads.push(f.clone());
                Ok(f)
            },
        );
        assert_eq!(out, Ok(ended.clone()));
        assert_eq!(reads, [live.clone(), ended.clone()]);

        let mut found = vec![live.clone(), live.clone()];
        let mut reads = 0;
        let out = settled(
            || Ok(found.pop().unwrap()),
            |f| {
                reads += 1;
                Ok(f)
            },
        );
        assert_eq!((out, reads), (Ok(live.clone()), 1));

        // Between two checkpoints already, nothing can change.
        let mut finds = 0;
        let out = settled(
            || {
                finds += 1;
                Ok(ended.clone())
            },
            Ok,
        );
        assert_eq!((out, finds), (Ok(ended), 1));
        // Files read while a rewind started putting some back aren't shown.
        let fenced: super::Found = Err("a rewind".to_owned());
        let mut found = vec![fenced.clone(), live.clone()];
        let out = settled(|| Ok(found.pop().unwrap()), Ok);
        assert_eq!(out, Ok(fenced));
    }

    #[test]
    fn only_a_relative_path_to_one_file_is_plain() {
        for path in ["a", "src/a.rs", "a b/.c", "..a"] {
            assert!(plain(path), "{path}");
        }
        for path in ["", ".", "..", "/a", "a/", "a//b", "a/./b", "a/../b", "a\0b"] {
            assert!(!plain(path), "{path:?}");
        }
    }
}
