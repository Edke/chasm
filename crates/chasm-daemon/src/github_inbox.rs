//! What is new among a project's GitHub issues and pull requests.
//!
//! Nothing is stored as unread: "new" is computed from the last answer read
//! by [`crate::publish::inbox`], the project's starting point
//! (`github_inbox`) and what the user has seen (`github_seen`).

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use chasm_catalog::Tools;
use chasm_catalog::github::{PrState, Repo};
use chasm_catalog::inbox::{Inbox, Involves, Item, Kind, Match};
use chasm_config::Config;
use chasm_core::clock::system_ms;
use chasm_model::config::GithubLevel;
use chasm_protocol::{
    FetchBody, FetchError, GithubItem, GithubReference, ProjectGithub, ProjectId,
};
use chasm_worktree::snapshot::IssueRef;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::publish::inbox::GithubState;
use crate::publish::pr;

/// Whether `item` is new to `viewer`. `seen` is `None` for an item never
/// seen, else whether it involved the user then.
fn is_new(item: &Item, viewer: &str, since: Option<i64>, seen: Option<bool>) -> bool {
    if item.author.eq_ignore_ascii_case(viewer) {
        return false;
    }
    let opened = seen.is_none() && since.is_some_and(|s| item.created_ms > s);
    let involved = item.involves.is_some() && seen != Some(true);
    opened || involved
}

/// The level in force: the project's own, else the config's, else by whose
/// repository it is.
pub(crate) fn level(
    choice: Option<GithubLevel>,
    config: Option<GithubLevel>,
    owner: &str,
    viewer: &str,
) -> GithubLevel {
    choice
        .or(config)
        .unwrap_or(if owner.eq_ignore_ascii_case(viewer) {
            GithubLevel::Everything
        } else {
            GithubLevel::ForMe
        })
}

/// The project's own level.
pub(crate) fn choice(
    db: &Connection,
    project: &ProjectId,
) -> rusqlite::Result<Option<GithubLevel>> {
    let text: Option<Option<String>> = db
        .query_row(
            "SELECT github_level FROM projects WHERE project_id = ?1",
            [&project.0],
            |r| r.get(0),
        )
        .optional()?;
    Ok(text.flatten().as_deref().and_then(GithubLevel::parse))
}

pub(crate) fn is_project(db: &Connection, project: &ProjectId) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE project_id = ?1)",
        [&project.0],
        |r| r.get(0),
    )
}

/// Sets the project's own level; whether there is such a project. Off
/// forgets the starting point, so that turning it on again starts silently.
pub(crate) fn set_level(
    db: &Connection,
    project: &ProjectId,
    level: Option<GithubLevel>,
) -> rusqlite::Result<bool> {
    let found = db.execute(
        "UPDATE projects SET github_level = ?2 WHERE project_id = ?1",
        params![project.0, level.map(GithubLevel::as_str)],
    )? > 0;
    if level == Some(GithubLevel::Off) {
        forget(db, project)?;
    }
    Ok(found)
}

/// Drops the project's starting point: the next answer is a first one.
pub(crate) fn forget(db: &Connection, project: &ProjectId) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM github_inbox WHERE project_id = ?1",
        [&project.0],
    )?;
    Ok(())
}

/// Records a fresh answer. A first one, or one of another repository or
/// account, makes everything in it seen. `found.items` must be newest first.
pub(crate) fn record(
    db: &mut Connection,
    project: &ProjectId,
    repo: &str,
    found: &Inbox,
    level: GithubLevel,
) -> rusqlite::Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let since: Option<Option<i64>> = tx
        .query_row(
            "SELECT since_ms FROM github_inbox \
             WHERE project_id = ?1 AND repo = ?2 AND viewer = ?3",
            params![project.0, repo, found.viewer],
            |r| r.get(0),
        )
        .optional()?;
    if since.is_none() {
        tx.execute(
            "DELETE FROM github_seen WHERE project_id = ?1",
            [&project.0],
        )?;
        for item in found.items.iter().filter(|i| i.involves.is_some()) {
            see(&tx, project, item.number, true)?;
        }
    }
    let since = match level {
        GithubLevel::Everything => since.flatten().or_else(|| {
            Some(
                found
                    .items
                    .first()
                    .map_or_else(crate::now_ms, |i| i.created_ms),
            )
        }),
        _ => None,
    };
    tx.execute(
        "INSERT INTO github_inbox (project_id, repo, viewer, since_ms) \
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT (project_id) DO UPDATE SET \
         repo = excluded.repo, viewer = excluded.viewer, since_ms = excluded.since_ms",
        params![project.0, repo, found.viewer, since],
    )?;
    tx.commit()
}

/// Marks item `number` seen, `involved` if it involved the user then.
pub(crate) fn see(
    db: &Connection,
    project: &ProjectId,
    number: u64,
    involved: bool,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO github_seen (project_id, number, involved) VALUES (?1, ?2, ?3) \
         ON CONFLICT (project_id, number) DO UPDATE SET involved = excluded.involved \
         WHERE excluded.involved > involved",
        params![project.0, number as i64, involved],
    )?;
    Ok(())
}

/// `project` on GitHub as the user sees it: its summary, and its items at
/// the level in force, new ones first. `None` for a project with no
/// repository on GitHub, and for one `gh` can't answer for unless it is Off,
/// which only its row's menu can undo. Counts and list come from here alone, so they
/// can't disagree.
pub(crate) fn view(
    db: &Connection,
    state: &GithubState,
    config: &Config,
    project: &ProjectId,
) -> rusqlite::Result<Option<(ProjectGithub, Vec<GithubItem>)>> {
    let Some((repo, found, unavailable)) = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(project)
        .map(|known| (known.repo.clone(), known.found.clone(), known.unavailable))
    else {
        return Ok(None);
    };
    let choice = choice(db, project)?;
    let in_force = choice.or(config.github.show_new).or_else(|| {
        found
            .as_ref()
            .map(|f| level(None, None, &repo.owner, &f.viewer))
    });
    if unavailable && in_force != Some(GithubLevel::Off) {
        return Ok(None);
    }
    let mut github = ProjectGithub {
        url: repo.url(),
        choice,
        level: in_force,
        new_issues: 0,
        new_prs: 0,
        open_issues: 0,
        open_prs: 0,
    };
    let (Some(found), Some(in_force)) = (found, in_force) else {
        return Ok(Some((github, Vec::new())));
    };
    if in_force == GithubLevel::Off {
        return Ok(Some((github, Vec::new())));
    }
    github.open_issues = count(found.open_issues);
    github.open_prs = count(found.open_pulls);
    // Without a starting point for this repository and account nothing is
    // new: the next answer read is a first one.
    let since: Option<Option<i64>> = db
        .query_row(
            "SELECT since_ms FROM github_inbox \
             WHERE project_id = ?1 AND repo = ?2 AND viewer = ?3",
            params![project.0, repo.url(), found.viewer],
            |r| r.get(0),
        )
        .optional()?;
    let seen: HashMap<i64, bool> = db
        .prepare("SELECT number, involved FROM github_seen WHERE project_id = ?1")?
        .query_map([&project.0], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut items: Vec<GithubItem> = found
        .items
        .iter()
        .filter(|i| in_force == GithubLevel::Everything || i.involves.is_some())
        .map(|i| {
            // Under For me the starting point's time doesn't count, also
            // before the next answer records that.
            let new = since.is_some_and(|since| {
                let since = since.filter(|_| in_force == GithubLevel::Everything);
                is_new(
                    i,
                    &found.viewer,
                    since,
                    seen.get(&(i.number as i64)).copied(),
                )
            });
            item(&repo, i, new)
        })
        .collect();
    for i in items.iter().filter(|i| i.new) {
        if i.pr {
            github.new_prs += 1;
        } else {
            github.new_issues += 1;
        }
    }
    items.sort_by_key(|i| !i.new);
    Ok(Some((github, items)))
}

/// Answers [`chasm_protocol::FetchReq::GithubInbox`] from what was last
/// read: it never runs `gh`.
pub(crate) fn fetch(shared: &crate::Shared, project: &ProjectId) -> Result<FetchBody, FetchError> {
    let internal = |message: String| FetchError::Internal { message };
    let db = crate::db::open_reader(&shared.paths.data_dir.join(crate::db::DB_FILE))
        .map_err(|e| internal(e.to_string()))?;
    let config = shared.settings.config();
    let view = view(&db, &shared.publisher.github, &config, project)
        .map_err(|e| internal(e.to_string()))?;
    let items = view.map_or_else(Vec::new, |(_, items)| items);
    Ok(FetchBody::GithubInbox { items })
}

/// The longest a search for an item to refer to takes: a list is open and
/// waits for it.
const FIND_TIMEOUT: Duration = Duration::from_secs(5);

/// Answers [`chasm_protocol::FetchReq::GithubReferences`]: `find` runs
/// `gh`, on the caller's thread.
pub(crate) fn references(
    shared: &crate::Shared,
    project: &ProjectId,
    find: Option<&str>,
) -> Result<FetchBody, FetchError> {
    let internal = |message: String| FetchError::Internal { message };
    let none = Ok(FetchBody::GithubReferences { items: Vec::new() });
    let known = (shared.publisher.github.lock())
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(project)
        .map(|known| (known.repo.clone(), known.found.clone()));
    let Some((repo, inbox)) = known else {
        return none;
    };
    let db = crate::db::open_reader(&shared.paths.data_dir.join(crate::db::DB_FILE))
        .map_err(|e| internal(e.to_string()))?;
    let config = shared.settings.config();
    let set = choice(&db, project).map_err(|e| internal(e.to_string()))?;
    if set.or(config.github.show_new) == Some(GithubLevel::Off) {
        return none;
    }
    let found = match find {
        None => (inbox.into_iter().flat_map(|inbox| inbox.items))
            .map(|i| Match {
                kind: i.kind,
                number: i.number,
                title: i.title,
                state: if i.draft {
                    PrState::Draft
                } else {
                    PrState::Open
                },
                checks: i.checks,
            })
            .collect(),
        Some(find) => {
            let (_, tools) =
                pr::tools_of(&db, &config, &Tools::inherit(), project).map_err(internal)?;
            chasm_catalog::inbox::find(&tools, &pr::gh_bin(), &repo, find, FIND_TIMEOUT)
                .map_err(|e| internal(e.to_string()))?
        }
    };
    let items = (found.into_iter())
        .map(|m| GithubReference {
            pr: m.kind == Kind::Pull,
            number: m.number,
            url: item_url(&repo, m.kind, m.number),
            title: m.title,
            state: pr::state(m.state),
            checks: m.checks.map(pr::checks),
        })
        .collect();
    Ok(FetchBody::GithubReferences { items })
}

fn item_url(repo: &Repo, kind: Kind, number: u64) -> String {
    let kind = match kind {
        Kind::Pull => "pull",
        Kind::Issue => "issues",
    };
    format!("{}/{kind}/{number}", repo.url())
}

fn count(n: u64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn item(repo: &Repo, item: &Item, new: bool) -> GithubItem {
    GithubItem {
        pr: item.kind == Kind::Pull,
        number: item.number,
        url: item_url(repo, item.kind, item.number),
        title: item.title.clone(),
        author: item.author.clone(),
        created_ms: item.created_ms,
        draft: item.draft,
        checks: item.checks.map(pr::checks),
        involves: item.involves.map(|i| match i {
            Involves::Review => chasm_protocol::Involves::Review,
            Involves::Assigned => chasm_protocol::Involves::Assigned,
            Involves::Mentioned => chasm_protocol::Involves::Mentioned,
        }),
        new,
    }
}

/// Records that the worktree at `path` was made for `issue`, or for none, in
/// place of whatever was recorded of an earlier one there.
pub(crate) fn link_issue(
    db: &Connection,
    project: &ProjectId,
    path: &str,
    issue: Option<&IssueRef>,
) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM github_issue_worktrees WHERE project_id = ?1 AND path = ?2",
        params![project.0, path],
    )?;
    if let Some(issue) = issue {
        db.execute(
            "INSERT INTO github_issue_worktrees (project_id, path, number, repo, linked_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                project.0,
                path,
                issue.number as i64,
                issue.repo,
                system_ms()
            ],
        )?;
    }
    Ok(())
}

/// The issue each of `project`'s worktrees was made for, by path.
pub(crate) fn issue_links(
    db: &Connection,
    project: &ProjectId,
) -> rusqlite::Result<HashMap<String, IssueRef>> {
    db.prepare_cached(
        "SELECT path, repo, number FROM github_issue_worktrees WHERE project_id = ?1",
    )?
    .query_map([&project.0], |r| {
        let issue = IssueRef {
            repo: r.get(1)?,
            number: r.get::<_, i64>(2)? as u64,
        };
        Ok((r.get(0)?, issue))
    })?
    .collect()
}

/// Forgets the issues of the worktrees of `project` that git no longer
/// registers, `registered` being those it did at `listed_ms`: one added
/// later at the same path is another worktree. A link made since then may be
/// of a worktree the list is too old to have, so it stays.
pub(crate) fn prune_issue_links(
    db: &Connection,
    project: &ProjectId,
    registered: &[&Path],
    listed_ms: i64,
) -> rusqlite::Result<()> {
    for path in issue_links(db, project)?.into_keys() {
        if !registered.contains(&Path::new(&path)) {
            db.execute(
                "DELETE FROM github_issue_worktrees \
                 WHERE project_id = ?1 AND path = ?2 AND linked_ms < ?3",
                params![project.0, path, listed_ms],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
