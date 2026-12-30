use super::*;
use crate::removal::Settled;

/// How an operation's run ended.
pub(super) enum Outcome {
    Created {
        path: PathBuf,
        /// The session made in it once it existed.
        session: Option<SessionId>,
        /// The worktree was there before.
        existing: bool,
    },
    Removed(Box<remove::Removed>),
    /// A create was undone before its worktree had its files, for the
    /// failure if one ended it.
    Undone(Option<WorktreeFailure>),
    /// A removal found the worktree changed: nothing was deleted.
    Changed {
        changes: Vec<String>,
        inspection: Option<Box<WorktreeInspection>>,
        snapshot: Option<String>,
    },
    Failed {
        step: usize,
        failure: WorktreeFailure,
    },
}

/// Runs `op`'s steps from `op.from`, then concludes it. `namer` is naming
/// its branch, if it has that step still to run.
pub(super) fn run(
    shared: &Arc<Shared>,
    op: &Op,
    stop: &Stop,
    progress: &Arc<Progress>,
    namer: Option<Namer>,
) {
    let outcome =
        match crate::profile::of_project(shared, &op.project).and_then(|p| tools_for(shared, &p)) {
            Ok(mut tools) => {
                tools.env.retain(|(key, _)| key != RUN_TOKEN_ENV);
                tools
                    .env
                    .push((RUN_TOKEN_ENV.into(), hook_token(op.action).into()));
                steps(shared, op, &tools, stop, progress, namer)
            }
            Err(e) => Outcome::Failed {
                step: op.from,
                failure: failure(WorktreeStage::Plan, e, None),
            },
        };
    // Whatever happened, the worktrees changed or may have.
    refresh(shared, op.root());
    let concluded = conclude(shared, op, outcome, progress);
    progress.finish();
    if let (Plan::Remove(plan), Ok(concluded)) = (&op.plan, &concluded)
        && matches!(concluded.result, ActResult::Done { .. })
    {
        board::gone(shared, &plan.path);
        shared.devices.worktree_gone(&plan.path);
    }
    let Concluded {
        result,
        released: session,
        row,
        terminals,
    } = match concluded {
        Ok(concluded) => concluded,
        Err(e) => {
            // The row stays running, so a restart concludes it.
            eprintln!("chasmd: cannot store worktree operation {}: {e}", op.id);
            Concluded {
                result: internal(e),
                released: None,
                row: Some(progress.row()),
                terminals: Vec::new(),
            }
        }
    };
    // What a retry of this operation's action must find ordered before its
    // Ack is queued with the map locked: a retry that finds no entry reads
    // the receipt and queues its Ack after these, so the row, the terminals
    // and the workspace are published, and the waiters acknowledged, first.
    // What only starts work, spawning shims and waking the scheduler, runs
    // after the lock is released, as nothing a retry reads depends on it.
    let mut running = shared.worktree_ops.runs.lock().unwrap();
    let waiters = running.remove(&op.id);
    let held = row.as_ref().and_then(|row| row.session);
    publish(shared, op.id, row);
    if matches!(op.plan, Plan::Create(_)) {
        shared.publish(GlobalMsg::IssueLinks(op.project.clone()));
    }
    if session.is_some() {
        shared.publish(GlobalMsg::Workspace);
    }
    for conn in waiters.map(|w| w.conns).unwrap_or_default() {
        let conn = match conn {
            Reply::Conn(conn) => conn,
            Reply::Internal(tx) => {
                let _ = tx.send(result.clone());
                continue;
            }
        };
        let (done, _) = mpsc::channel();
        shared.publish(GlobalMsg::Ack(Ack {
            conn,
            msg: ServerMsg::Ack {
                action_id: op.action,
                result: result.clone(),
            },
            done,
            disposition: None,
        }));
    }
    drop(running);
    held_changed(shared, held);
    if op.request.moving.is_some() {
        held_changed(shared, session);
    }
    for effect in terminals {
        crate::terminal::apply(shared, effect);
    }
    if let Some(session) = session {
        // Its prompts, held during setup, may go now.
        shared.poke(&session.to_string());
    }
    if matches!(op.plan, Plan::Remove(_)) {
        // Its fence is down: what waited on it in the worktree, if the
        // removal left it, may go now.
        shared.engine().poke_all();
    }
}

pub(super) fn failure(
    stage: WorktreeStage,
    message: impl Into<String>,
    exit_code: Option<i32>,
) -> WorktreeFailure {
    WorktreeFailure {
        stage,
        message: message.into(),
        exit_code,
        output: String::new(),
        truncated: false,
    }
}

/// The failure of a step at `stage`, unless it timed out or was stopped.
pub(super) fn step_failure(stage: WorktreeStage, e: StepError) -> WorktreeFailure {
    let stage = match e.kind {
        FailKind::Failed | FailKind::Missing => stage,
        FailKind::TimedOut => WorktreeStage::Timeout,
        FailKind::Stopped => WorktreeStage::Stopped,
    };
    failure(stage, e.message, e.exit_code)
}

pub(super) fn steps(
    shared: &Arc<Shared>,
    op: &Op,
    tools: &Tools,
    stop: &Stop,
    progress: &Arc<Progress>,
    mut namer: Option<Namer>,
) -> Outcome {
    let id = op.id.to_string();
    let on_step = |index: usize| {
        crate::kill_point(&format!("worktree-{}-{index}", kind_name(op.kind)));
        progress.update(shared, |row| {
            row.step = index as u32;
            row.stage = op.stage(index);
            row.hook = op.remove_hook(index);
            row.progress = None;
            row.step_started_ms = now_ms();
        });
        let row = progress.row();
        let log = serde_json::to_string(&row.log).expect("lines encode");
        let saved = shared.with_db(|db| {
            db.execute(
                "UPDATE worktree_ops SET step = ?2, log = ?3, log_truncated = ?4, updated_at = ?5 \
                 WHERE op_id = ?1",
                params![id, index as i64, log, row.log_truncated, now_ms()],
            )
        });
        if let Err(e) = saved {
            eprintln!("chasmd: cannot record worktree operation {id}'s step: {e}");
        }
    };
    let mut on_line = |line: &str| progress.line(line);
    let mut on_progress = |p: chasm_worktree::hooks::Progress| {
        progress.moved(StepProgress {
            done: p.done,
            total: p.total,
            bytes: p.bytes,
        });
    };
    let mut on_spawn = |pid: Option<u32>| {
        let started = pid.and_then(|p| chasm_worktree::procs::start_us(p as i32));
        let saved = shared.with_db(|db| {
            db.execute(
                "UPDATE worktree_ops SET hook_pid = ?2, hook_start_us = ?3 WHERE op_id = ?1",
                params![id, pid, started.map(|s| s as i64)],
            )
        });
        if let Err(e) = saved {
            eprintln!("chasmd: cannot record worktree operation {id}'s hook: {e}");
        }
    };
    let mut ctx = StepCtx {
        tools,
        timeout: shared.settings.config().worktree.hook_timeout,
        stop: stop.flag(),
        on_line: &mut on_line,
        on_progress: &mut on_progress,
        on_spawn: &mut on_spawn,
    };
    match &op.plan {
        Plan::Create(plan) => {
            let mut session = op.session;
            let mut placed = op.placed;
            let mut moved = op.moved;
            // What ends it before the worktree has its files.
            let undone =
                |step: usize, session: Option<SessionId>, failure, ctx: &mut StepCtx<'_>| {
                    progress.update(shared, |row| {
                        row.state = WorktreeOpState::Stopping {};
                        row.progress = None;
                    });
                    // A session still to move is of another worktree.
                    let made = session.filter(|_| op.request.moving.is_none());
                    match undo(shared, op, plan, made, ctx) {
                        Ok(()) => {
                            progress.update(shared, |row| row.session = None);
                            Outcome::Undone(failure)
                        }
                        Err(e) => Outcome::Failed {
                            step,
                            failure: self::failure(
                                WorktreeStage::Create,
                                format!("cannot remove {}: {e}", plan.path.display()),
                                None,
                            ),
                        },
                    }
                };
            if op.undo {
                return undone(op.from, session, None, &mut ctx);
            }
            if moved && let Err(e) = bring::settle_cut_short(shared, op) {
                progress.line(&format!(
                    "cannot clear the old worktree of the changes: {e}"
                ));
            }
            let fills = (plan.steps.iter()).position(|s| *s == chasm_worktree::Step::Worktree);
            if !placed && fills.is_some_and(|at| op.from <= at) {
                match plan.place(tools) {
                    Ok(there) => placed = there,
                    // The step that needs it says why.
                    Err(e) => progress.line(&e),
                }
                if placed {
                    set_placed(shared, op, true);
                    progress.update(shared, |row| row.placed = true);
                }
            }
            if placed && op.unmoved().is_some() {
                refresh(shared, &plan.main_root);
            }
            if placed && session.is_none() {
                if op.request.agent {
                    match attach(shared, op, plan, progress) {
                        Ok(made) => session = Some(made),
                        // Tried again once the worktree has its files.
                        Err(e) => {
                            eprintln!("chasmd: no session in {} yet: {e}", plan.path.display());
                            progress.update(shared, |row| row.lead = None);
                        }
                    }
                } else {
                    refresh(shared, &plan.main_root);
                }
            }
            for index in op.from..plan.steps.len() {
                on_step(index);
                let step = &plan.steps[index];
                // One asked for as the last step ended is over.
                stop.skipped();
                let ran = match step {
                    // A stop between steps ends setup there.
                    _ if stop.is_stopped() => Err(StepError {
                        kind: FailKind::Stopped,
                        message: format!("stopped before {}", step.label()),
                        exit_code: None,
                    }),
                    chasm_worktree::Step::Name => {
                        name_branch(shared, op, plan, tools, namer.take(), stop, progress)
                            .map(|()| None)
                    }
                    _ => plan.run(index, &mut ctx),
                };
                let warning = match ran {
                    Ok(warning) => warning,
                    Err(e) if e.kind == FailKind::Stopped && stop.skipped() => {
                        progress.line(&format!("skipped {}", step.label()));
                        None
                    }
                    Err(e) => {
                        let stage = match step {
                            chasm_worktree::Step::Fetch { .. }
                            | chasm_worktree::Step::FetchBranch { .. } => WorktreeStage::Fetch,
                            chasm_worktree::Step::Worktree
                            | chasm_worktree::Step::Restore
                            | chasm_worktree::Step::Name => WorktreeStage::Create,
                            chasm_worktree::Step::Files => WorktreeStage::Files,
                            chasm_worktree::Step::Hook { .. } => WorktreeStage::Hook,
                        };
                        // A move cancelled before it happened leaves
                        // nothing; one that failed can be tried again.
                        let gone = match op.unmoved().filter(|_| !moved) {
                            Some(_) => e.kind == FailKind::Stopped,
                            None => {
                                placed && matches!(e.kind, FailKind::Stopped | FailKind::Missing)
                            }
                        };
                        let failure = step_failure(stage, e);
                        // One nobody is there to try again leaves nothing.
                        // What it hasn't placed or filled isn't its own.
                        if op.request.run.is_some() {
                            return match placed || fills.is_some_and(|at| index > at) {
                                true => undone(index, session, Some(failure), &mut ctx),
                                false => Outcome::Undone(Some(failure)),
                            };
                        }
                        if gone {
                            return undone(index, session, Some(failure), &mut ctx);
                        }
                        return Outcome::Failed {
                            step: index,
                            failure,
                        };
                    }
                };
                if let Some(warning) = warning {
                    progress.update(shared, |row| {
                        row.warning = Some(match row.warning.take() {
                            Some(before) if before != warning => format!("{before}; {warning}"),
                            _ => warning,
                        });
                    });
                }
                if *step == chasm_worktree::Step::Worktree
                    && !moved
                    && let Some(moving) = op.unmoved()
                {
                    let to = moving::To {
                        root: &plan.path,
                        dir: plan.working_dir(),
                        name: &plan.branch,
                    };
                    match moving::land(shared, op, moving, to, stop, progress) {
                        Ok(()) => moved = true,
                        Err(e) => {
                            let stopped = e.kind == FailKind::Stopped;
                            let failure = step_failure(WorktreeStage::Move, e);
                            if stopped {
                                return undone(index, session, Some(failure), &mut ctx);
                            }
                            // Giving it up takes the worktree away.
                            set_placed(shared, op, true);
                            return Outcome::Failed {
                                step: index,
                                failure,
                            };
                        }
                    }
                }
                if *step == chasm_worktree::Step::Worktree {
                    placed = false;
                    filled(shared, op, plan, session, progress);
                    // The Index lists the worktree on its branch while hooks
                    // run, so a shell can open in it.
                    if session.is_some() || !op.request.agent {
                        refresh(shared, &plan.main_root);
                    }
                }
                if *step == chasm_worktree::Step::Worktree && op.request.agent && session.is_none()
                {
                    match attach(shared, op, plan, progress) {
                        Ok(made) => {
                            session = Some(made);
                            filled(shared, op, plan, session, progress);
                        }
                        Err(message) => {
                            return Outcome::Failed {
                                step: index,
                                failure: failure(
                                    WorktreeStage::Session,
                                    format!(
                                        "created {} but cannot start a session in it: {message}",
                                        plan.path.display()
                                    ),
                                    None,
                                ),
                            };
                        }
                    }
                }
            }
            // The session's prompts wait for this operation to end, so no
            // agent runs git here yet.
            plan.refresh_index(tools);
            // One for a run's reply is taken in by who asked for it.
            if op.kind == chasm_protocol::WorktreeOpKind::Restore && op.request.run.is_none() {
                crate::automation::tree::restored(shared, &plan.path);
            }
            on_step(plan.steps.len());
            Outcome::Created {
                path: plan.path.clone(),
                session,
                existing: false,
            }
        }
        Plan::Move(plan) => {
            on_step(0);
            let moving = op.request.moving.as_ref().expect("a move has its session");
            let to = moving::To {
                root: &plan.path,
                dir: &plan.path,
                name: &plan.name(),
            };
            let landed = match op.moved {
                true => Ok(()),
                false => moving::land(shared, op, moving, to, stop, progress),
            };
            match landed {
                Ok(()) => {
                    on_step(1);
                    Outcome::Created {
                        path: plan.path.clone(),
                        session: op.session,
                        existing: true,
                    }
                }
                Err(e) => {
                    let stopped = e.kind == FailKind::Stopped;
                    let failure = step_failure(WorktreeStage::Move, e);
                    match stopped {
                        true => Outcome::Undone(Some(failure)),
                        false => Outcome::Failed { step: 0, failure },
                    }
                }
            }
        }
        Plan::Remove(plan) => {
            let token = op.request.token.as_ref().expect("a removal has its token");
            let project = Project {
                git_dir: plan.git_dir.clone(),
                root: plan.main_root.clone(),
            };
            // Before stopping anything: what runs there is what was shown.
            on_step(0);
            let now = inspect::inspect(tools, &project, &plan.path).and_then(|found| {
                let now = crate::removal::inspection(
                    shared,
                    &op.project,
                    found.clone(),
                    Some(op.id),
                    token.caller,
                )?;
                Ok((found, now))
            });
            let (found, now) = match now {
                Ok(now) => now,
                Err(e) => {
                    return Outcome::Failed {
                        step: 0,
                        failure: failure(WorktreeStage::Check, e, None),
                    };
                }
            };
            let policy = op.request.policy.unwrap_or(Policy::Manual {});
            // Decided by what this attempt accepted, not stored with the op.
            let mut plan = plan.clone();
            plan.why = chasm_worktree::snapshot::Provenance {
                reason: Some(policy.reason().into()),
                pr: now
                    .merge
                    .as_ref()
                    .and_then(|m| m.pr.as_ref())
                    .map(|pr| pr.url.clone()),
                issue: shared
                    .with_db(|db| crate::github_inbox::issue_links(db, &op.project))
                    // Without it, a restore of the snapshot has none.
                    .inspect_err(|e| eprintln!("chasmd: cannot read the worktree's issue: {e}"))
                    .ok()
                    .and_then(|mut links| links.remove(plan.path.to_string_lossy().as_ref())),
            };
            plan.protected = protected(shared, tools, &op.project, &plan.main_root);
            if let Policy::OnMerge { intent } = policy {
                match crate::merge_removal::admit(shared, intent, op.action, &plan.path, &now) {
                    // Recorded as the pull request that merged, whatever its
                    // branch's lookup answers now.
                    Ok(pr) => plan.why.pr = Some(pr),
                    Err(refused) => {
                        return Outcome::Changed {
                            changes: refused,
                            inspection: Some(Box::new(now)),
                            snapshot: None,
                        };
                    }
                }
            }
            if policy == (Policy::Run {})
                && let Err(why) = crate::automation::tree::in_use(shared, &plan.path, &now)
            {
                return Outcome::Changed {
                    changes: vec![why],
                    inspection: Some(Box::new(now)),
                    snapshot: None,
                };
            }
            match crate::removal::changes_before_stop(token, &now, policy) {
                Ok(changes) if changes.is_empty() => {}
                Ok(changes) => {
                    return Outcome::Changed {
                        changes,
                        inspection: Some(Box::new(now)),
                        snapshot: None,
                    };
                }
                Err(e) => {
                    return Outcome::Failed {
                        step: 0,
                        failure: failure(WorktreeStage::Check, e, None),
                    };
                }
            }
            let found = match crate::removal::archive_and_close(
                shared,
                op.id,
                &plan.path,
                policy == (Policy::Run {}),
                stop.flag(),
                ctx.on_line,
            ) {
                // Until it was stopped, what ran there may have written.
                Ok(Settled { ran: true }) => None,
                Ok(Settled { ran: false }) => Some(found),
                Err(e) => {
                    return Outcome::Failed {
                        step: 0,
                        // Their not stopping in time is this stage's failure.
                        failure: match e.kind {
                            FailKind::Stopped => step_failure(WorktreeStage::Settle, e),
                            _ => failure(WorktreeStage::Settle, e.message, e.exit_code),
                        },
                    };
                }
            };
            let mut on_step = |index: usize| on_step(index + 1);
            let mut stop_leftovers = || crate::removal::stop_leftovers(shared, &plan.path);
            match plan.run(
                &token.git,
                found,
                now_ms(),
                &mut ctx,
                &mut on_step,
                &mut stop_leftovers,
            ) {
                Ok(removed) => {
                    if let Err(e) = shared.db().execute(
                        "INSERT INTO checkout_history(project_id,path,branch,removed) VALUES (?1,?2,?3,1)
                         ON CONFLICT(project_id,path) DO UPDATE SET branch=excluded.branch, removed=1",
                        params![op.project.0, plan.path.to_string_lossy(),token.git.branch],
                    ) {
                        eprintln!("chasmd: recording worktree removal: {e}");
                    }
                    on_step(plan.steps.len());
                    crate::automation::tree::removed(shared, &plan.path, &token.git);
                    let turn = chasm_worktree::turn::take(&plan.git_dir);
                    crate::checkpoints::forget_worktree(shared, &plan.main_root, &plan.path);
                    if let Err(e) = expire(shared, tools, &plan.main_root) {
                        (ctx.on_line)(&format!("expiring old snapshots failed: {e}"));
                    }
                    drop(turn);
                    Outcome::Removed(Box::new(removed))
                }
                Err(RemoveError::Changed {
                    changes,
                    inspection,
                    snapshot,
                }) => Outcome::Changed {
                    changes,
                    inspection: crate::removal::inspection(
                        shared,
                        &op.project,
                        *inspection,
                        Some(op.id),
                        token.caller,
                    )
                    .inspect_err(|e| {
                        eprintln!("chasmd: cannot inspect {}: {e}", plan.path.display())
                    })
                    .ok()
                    .map(Box::new),
                    snapshot: snapshot.map(|s| s.reference),
                },
                Err(RemoveError::Failed { step, error, .. }) => {
                    let step_index = step + 1;
                    let stage = match plan.steps[step] {
                        RemoveStep::Check | RemoveStep::Recheck => WorktreeStage::Check,
                        RemoveStep::Snapshot => WorktreeStage::Snapshot,
                        RemoveStep::Hook { .. } | RemoveStep::SkippedHook { .. } => {
                            WorktreeStage::Hook
                        }
                        RemoveStep::Checkout | RemoveStep::Branch => WorktreeStage::Remove,
                    };
                    Outcome::Failed {
                        step: step_index,
                        failure: step_failure(stage, error),
                    }
                }
            }
        }
    }
}

/// What concluding a run stored, for publishing.
pub(super) struct Concluded {
    pub(super) result: ActResult,
    /// The session whose setup ended, whose prompts may go now.
    pub(super) released: Option<SessionId>,
    /// The row to publish; `None` once it is deleted.
    pub(super) row: Option<WorktreeOpRow>,
    /// What starts the terminals that waited for it.
    pub(super) terminals: Vec<crate::terminal::Effect>,
}

/// Stores the run's result: the receipt, and the row deleted or failed.
pub(super) fn conclude(
    shared: &Shared,
    op: &Op,
    outcome: Outcome,
    progress: &Progress,
) -> Result<Concluded, String> {
    let (output, truncated) = progress.log_text();
    let log = progress.row().log;
    let fail = |step: usize, mut failure: WorktreeFailure| {
        failure.output = output.clone();
        failure.truncated = truncated;
        (step, failure)
    };
    let (result, session) = match outcome {
        Outcome::Created {
            path,
            session,
            existing,
        } => {
            let result = ActResult::Done {
                created: Some(Created::Worktree {
                    path: path.to_string_lossy().into_owned(),
                    session,
                    existing,
                }),
                draft_rev: None,
            };
            (result, session)
        }
        Outcome::Undone(failure) => {
            let result = match failure {
                Some(failure) => rejected(Rejection::WorktreeFailed(fail(0, failure).1)),
                None => ActResult::Done {
                    created: None,
                    draft_rev: None,
                },
            };
            (result, None)
        }
        Outcome::Removed(removed) => {
            shared.patches.invalidate_worktree_path(op.path());
            let branch = match removed.branch {
                BranchOutcome::Kept => RemovedBranch::Kept {},
                BranchOutcome::Deleted { name } => RemovedBranch::Deleted { name },
                BranchOutcome::NotDeleted { name, reason } => {
                    RemovedBranch::NotDeleted { name, reason }
                }
            };
            let result = ActResult::Done {
                created: Some(Created::Removed {
                    snapshot: removed.snapshot.reference,
                    branch,
                    config_error: removed.config_error,
                }),
                draft_rev: None,
            };
            (result, None)
        }
        Outcome::Changed {
            changes,
            inspection,
            snapshot,
        } => (
            rejected(Rejection::WorktreeChanged {
                changes,
                inspection,
                snapshot,
            }),
            None,
        ),
        Outcome::Failed { step, failure } => {
            return store(shared, op, &log, Err(fail(step, failure)), None);
        }
    };
    store(shared, op, &log, Ok(result), session)
}

/// How long one `gh` request may take.
pub(super) const GH_TIMEOUT: Duration = Duration::from_secs(30);

/// The pull request `selector` names, in the project's GitHub repository
/// or, for a URL, the repository of one of its remotes.
pub(super) fn pull_request(
    tools: &Tools,
    hosts: &chasm_catalog::github::Hosts,
    project: &Project,
    selector: &str,
) -> Result<chasm_catalog::pulls::PullHead, String> {
    // A URL on an Enterprise host gh is signed in to counts.
    hosts.learn_tools(tools);
    let selector = chasm_catalog::pulls::Selector::parse(hosts, selector)?;
    let repo = chasm_worktree::pr::repo(tools, hosts, project, selector.repo.as_ref())?;
    let gh = crate::publish::pr::gh_bin();
    chasm_catalog::pulls::head(tools, &gh, &repo, selector.number, GH_TIMEOUT)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{repo} has no pull request #{}", selector.number))
}

/// [`reopen`], with `running` locked: an agent can't start in a worktree
/// another run holds, or whose setup hasn't ended.
pub(super) fn reopen_admitted(
    shared: &Shared,
    running: &HashMap<ActionId, Waiters>,
    action_id: ActionId,
    hash: &[u8],
    agent: Reopened<'_>,
) -> ActResult {
    let path = agent.path;
    if agent.prompt.is_some() {
        let held = match held(&shared.db(), path) {
            Ok(held) => held,
            Err(e) => return internal(e),
        };
        if held || busy(shared, running, path) {
            return store_rejection(
                shared,
                action_id,
                hash,
                rejected(Rejection::WorktreeBusy {}),
            );
        }
    }
    reopen(shared, action_id, hash, agent)
}

/// The agent a create that found its pull request's worktree starts in it:
/// of `harness` in `working_dir`, with `prompt` and the agent that sent
/// it, if a prompt was given.
pub(super) struct Reopened<'a> {
    pub(super) path: &'a Path,
    pub(super) working_dir: &'a Path,
    /// The project's, and the profile the create was planned in.
    pub(super) planned: &'a Owner,
    pub(super) prompt: Option<(&'a str, &'a [Attachment], Option<SessionId>)>,
    pub(super) harness: Harness,
    /// The model and effort the session's first turn takes.
    pub(super) model: Option<&'a str>,
    pub(super) effort: Option<&'a str>,
    /// The mode it starts in, if not the configured one.
    pub(super) mode: Option<chasm_model::AgentMode>,
}

/// The result of a create that found its pull request's worktree at
/// `path`: an agent of `harness` in `working_dir` with `prompt`, if one
/// was given, and the agent that sent it, stored with the receipt.
pub(super) fn reopen(
    shared: &Shared,
    action_id: ActionId,
    hash: &[u8],
    agent: Reopened<'_>,
) -> ActResult {
    let Reopened {
        path,
        working_dir,
        planned,
        prompt,
        harness,
        model,
        effort,
        mode,
    } = agent;
    let path_text = path.to_string_lossy().into_owned();
    let made = match prompt {
        Some(_) => match allocate(shared, &working_dir.to_string_lossy(), &planned.profile) {
            Ok(made) => Some(made),
            Err(reason) => return store_rejection(shared, action_id, hash, rejected(reason)),
        },
        None => None,
    };
    let owner = made.as_ref().and_then(|(_, cwd, _)| {
        crate::layout::owner_of_dir(shared, Path::new(cwd)).unwrap_or_else(|e| {
            eprintln!("chasmd: no tab for the session in {cwd}: {e}");
            None
        })
    });
    let mode = mode.or_else(|| command::default_mode(shared, harness));
    let stored = (|| -> Result<ActResult, ActResult> {
        let mut db = shared.db();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(internal)?;
        decided(&tx, shared, action_id, hash)?;
        if made.is_some()
            && !still_in(&tx, &planned.project, &planned.profile.id).map_err(internal)?
        {
            let result = plan_failure("the project moved to another profile; try again");
            command::store_receipt(&tx, action_id, hash, &result).map_err(internal)?;
            tx.commit().map_err(internal)?;
            return Err(result);
        }
        let now = now_ms();
        if let (Some(allocated), Some((text, attachments, from))) = (&made, prompt) {
            let (session, cwd, _) = allocated;
            command::create_chat(
                &tx,
                now,
                command::NewChat {
                    allocated,
                    role: chasm_protocol::SessionRole::Ordinary {},
                    harness,
                    ask_approvals: false,
                    mode,
                    model,
                    effort,
                    prompt: command::FirstPrompt {
                        action_id,
                        text,
                        attachments,
                        from: from.map(|session| chasm_model::PromptSource::Agent {
                            session,
                            no_report: false,
                        }),
                    },
                },
            )
            .map_err(internal)?;
            command::set_parent(&tx, *session, from).map_err(internal)?;
            if let Some(parent) = from
                && crate::remote::recorded(&tx, parent).map_err(internal)?
            {
                crate::remote::record_activity(
                    &tx,
                    crate::remote::Activity::Started {
                        session: *session,
                        parent,
                        worktree: Some(cwd),
                        project: owner.as_ref().map(|o| &o.project),
                        at_ms: now,
                    },
                )
                .map_err(internal)?;
            }
            if let Some(owner) = &owner {
                crate::layout::place_new_session(&tx, owner, *session).map_err(internal)?;
                // Its first prompt, as a send's would.
                command::remember_harness(&tx, &owner.project, harness).map_err(internal)?;
            }
        }
        let result = ActResult::Done {
            created: Some(Created::Worktree {
                path: path_text.clone(),
                session: made.as_ref().map(|(s, ..)| *s),
                existing: true,
            }),
            draft_rev: None,
        };
        command::store_receipt(&tx, action_id, hash, &result).map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(result)
    })();
    match stored {
        Ok(result) => {
            if let Some((session, ..)) = made {
                shared.publish(GlobalMsg::Session(session));
                shared.publish(GlobalMsg::Workspace);
                shared.publish(GlobalMsg::Projects);
                shared.poke(&session.to_string());
            }
            result
        }
        Err(result) => result,
    }
}

/// Records whether `op`'s worktree is listed without its files.
fn set_placed(shared: &Shared, op: &Op, placed: bool) {
    let saved = shared.with_db(|db| {
        db.execute(
            "UPDATE worktree_ops SET placed = ?2 WHERE op_id = ?1",
            params![op.id.to_string(), placed],
        )
    });
    if let Err(e) = saved {
        eprintln!(
            "chasmd: cannot record worktree operation {}'s worktree: {e}",
            op.id
        );
    }
}

/// The worktree of `op` has its files now: its session moves to the
/// config's directory in it, and the shells that waited for them start.
fn filled(
    shared: &Arc<Shared>,
    op: &Op,
    plan: &CreatePlan,
    session: Option<SessionId>,
    progress: &Progress,
) {
    let id = op.id.to_string();
    let (from, to) = (
        plan.path.to_string_lossy(),
        plan.working_dir().to_string_lossy(),
    );
    let released = (|| {
        let mut db = shared.db();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("UPDATE worktree_ops SET placed = 0 WHERE op_id = ?1", [&id])?;
        if let Some(session) = session
            && from != to
        {
            tx.execute(
                "UPDATE sessions SET cwd = ?2 WHERE session_id = ?1 AND cwd = ?3",
                params![session.to_string(), to, from],
            )?;
            tx.execute(
                "UPDATE terminal_runs SET launch_cwd = ?2 WHERE launch_cwd = ?3 AND terminal_id IN \
                 (SELECT terminal_id FROM held_terminals WHERE op_id = ?1)",
                params![id, to, from],
            )?;
        }
        let released = crate::terminal::release(&tx, &id, crate::terminal::Until::Files)?;
        tx.commit()?;
        Ok::<_, rusqlite::Error>(released)
    })();
    progress.update(shared, |row| row.placed = false);
    match released {
        Ok(effects) => {
            for effect in effects {
                crate::terminal::apply(shared, effect);
            }
        }
        Err(e) => eprintln!(
            "chasmd: cannot start the shells in {}: {e}",
            plan.path.display()
        ),
    }
    if let Some(session) = session {
        shared.publish(GlobalMsg::Session(session));
    }
    // Other sessions made in it waited too.
    shared.engine().poke_all();
}

/// Undoes `op` before its worktree has its files: what was queued for its
/// session is stashed, its session archived, or gone if nothing was typed
/// into it, its terminals closed and the worktree removed.
fn undo(
    shared: &Arc<Shared>,
    op: &Op,
    plan: &CreatePlan,
    session: Option<SessionId>,
    ctx: &mut StepCtx<'_>,
) -> Result<(), String> {
    if let Some(session) = session {
        let id = session.to_string();
        let mut db = shared.db();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        (|| {
            command::stash_queued(&tx, &id, now_ms())?;
            crate::discard::mark(&tx, session)?;
            tx.execute(
                "UPDATE worktree_ops SET session_id = NULL WHERE op_id = ?1",
                [op.id.to_string()],
            )
        })()
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
    }
    // A stop asked for is this undoing.
    let never = AtomicBool::new(false);
    // The run a worktree is brought back for keeps the reply that waits.
    let replies = op.request.run.is_some();
    crate::removal::archive_and_close(shared, op.id, &plan.path, replies, &never, ctx.on_line)
        .map_err(|e| e.message)?;
    plan.unplace(ctx.tools)?;
    bring::given_up(op, ctx.tools);
    shared.devices.worktree_gone(&plan.path);
    if let Err(e) = shared.with_db(|db| {
        db.execute(
            "UPDATE checkout_history SET removed = 1 WHERE project_id = ?1 AND path = ?2",
            params![op.project.0, plan.path.to_string_lossy()],
        )
    }) {
        eprintln!("chasmd: recording the undone worktree: {e}");
    }
    Ok(())
}

/// Makes `op`'s session in its worktree: in one transaction, its row, its
/// tab with the panes of the config, its first prompt and the operation's
/// `session_id`, which holds its prompts until setup ends.
pub(super) fn attach(
    shared: &Shared,
    op: &Op,
    plan: &CreatePlan,
    progress: &Progress,
) -> Result<SessionId, String> {
    // The Index lists the new worktree, so the session gets a tab in it.
    let panes = plan.panes.as_ref().filter(|p| !p.is_agent_alone());
    refresh(shared, &plan.main_root);
    let owned = crate::profile::of_project(shared, &op.project)?;
    let (session, cwd, profile) = allocate(shared, &plan.working_dir().to_string_lossy(), &owned)
        .map_err(|reason| match reason {
        Rejection::Internal { message } => message,
        other => format!("{other:?}"),
    })?;
    let owner = crate::layout::owner_of_dir(shared, Path::new(&cwd)).unwrap_or_else(|e| {
        eprintln!("chasmd: no tab for the session in {cwd}: {e}");
        None
    });
    let harness = op.request.harness.unwrap_or(Harness::Claude);
    let mode = (op.request.mode).or_else(|| command::default_mode(shared, harness));
    let start = match op.request.last_picked {
        true => crate::last_pick::starting(shared, harness, Path::new(&cwd), &owned),
        false => Default::default(),
    };
    let mut made = Vec::new();
    let stored = (|| {
        let mut db = shared.db();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        command::insert_session(&tx, session, &profile, &cwd, harness, false, now)?;
        command::set_parent(&tx, session, op.request.from)?;
        if let Some(parent) = op.request.from
            && crate::remote::recorded(&tx, parent)?
        {
            crate::remote::record_activity(
                &tx,
                crate::remote::Activity::Started {
                    session,
                    parent,
                    worktree: Some(&cwd),
                    project: owner.as_ref().map(|o| &o.project),
                    at_ms: now,
                },
            )?;
        }
        command::start_mode(&tx, session, harness, false, mode)?;
        command::start_choices(
            &tx,
            session,
            op.request.model.as_deref(),
            op.request.effort.as_deref(),
            op.id,
        )?;
        crate::last_pick::carry(&tx, session, &start)?;
        if let Some(owner) = &owner {
            crate::layout::place_new_session(&tx, owner, session)?;
            if let Some(panes) = panes {
                let id = op.id.to_string();
                made = crate::layout::lay_out_panes(&tx, owner, session, panes, &cwd, &id, now)?;
            }
        }
        if let Some((text, attachments)) = op.request.first() {
            // Its first prompt, as a send's would.
            if let Some(owner) = &owner {
                command::remember_harness(&tx, &owner.project, harness)?;
            }
            command::queue(
                &tx,
                now,
                command::Prompt {
                    action_id: op.id,
                    session: &session.to_string(),
                    text,
                    attachments,
                    mode: SendMode::Queue,
                    from: op
                        .request
                        .from
                        .map(|session| chasm_model::PromptSource::Agent {
                            session,
                            no_report: false,
                        }),
                },
            )?;
        }
        tx.execute(
            "UPDATE worktree_ops SET session_id = ?2, updated_at = ?3 WHERE op_id = ?1",
            params![op.id.to_string(), session.to_string(), now],
        )?;
        tx.commit()
    })();
    stored.map_err(|e: rusqlite::Error| e.to_string())?;
    shared.publish(GlobalMsg::Session(session));
    for terminal in made {
        shared.publish(GlobalMsg::Terminal(terminal));
    }
    shared.publish(GlobalMsg::Workspace);
    shared.publish(GlobalMsg::Projects);
    progress.update(shared, |row| {
        row.session = Some(session);
        row.lead = None;
    });
    Ok(session)
}
