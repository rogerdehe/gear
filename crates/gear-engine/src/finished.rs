//! T-571: a finished voyage sends nothing.
//!
//! A voyage is finished when none of its tasks is open (the user, 2026-11-05:
//! Lawrence's voyage M1 finished on 2026-11-04 — every task done or cancelled,
//! every lane retired — yet its new captain was rung again and again for two
//! branch warnings from 2026-11-03, each doorbell carrying M1's goal,
//! interrupting the work the user had given it).
//!
//! The items a voyage left open are resolved here, once, on the tick that finds
//! it finished: the branch sweep, the station of the voyage, the merge
//! failures and waits, the overrun asks, the stalled-voyage item, and the open
//! items of its tasks. The doorbell half is [`crate::doorbell::goal_line`] (no
//! goal of a finished voyage) and the captain filter in `tick` (no engine item
//! of a project with no open voyage).

use crate::merge;
use gear_app::config::{ProjectConfig, Repo};
use gear_app::origin::Origin;
use gear_herdr::{HerdrAct, Outcome};
use gear_model::{GearResult, MsgKind, MsgState, TaskState, Ts};
use gear_store::{Store, Tx};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Why an item closes with its voyage: `voyage M1 is finished`.
pub fn reason(voyage: &str) -> String {
    format!("voyage {voyage} is finished")
}

/// The project-level threads a finished voyage leaves behind (T-571): the
/// branch sweep (named after the tick), the merge failures and waits (named
/// after the task), the overrun asks and the stalled-voyage item. They belong
/// to no single task, so they close only when no voyage of the project is open
/// any more.
const PROJECT_THREADS: [&str; 6] = [
    "branches:",
    "merge-failed:",
    "merge-lost:",
    "merge-wait:",
    "overrun",
    "stalled",
];

/// A finished voyage and the tasks of it.
struct FinishedRow {
    milestone: String,
    tasks: BTreeSet<String>,
    /// The voyage's landing order: it is answered by `station <id>: land`,
    /// never closed by the sweep (Prometheus M4: M-11240 opened and closed on
    /// the same tick, and the captain had no item to land with).
    land: Option<String>,
}

/// The voyages of this project that are finished: departed, with tasks, and
/// open by neither of [`open_voyages`]'s rules.
fn finished_voyages(
    tx: &Tx<'_>,
    project: &str,
    open: &BTreeSet<String>,
) -> GearResult<Vec<FinishedRow>> {
    let mut finished = Vec::new();
    for voyage in tx.voyages_of_project(project)? {
        if voyage.departure.is_none() || open.contains(&voyage.milestone) {
            continue;
        }
        let tasks: BTreeSet<String> = tx
            .tasks_of_voyage(project, &voyage.milestone)?
            .into_iter()
            .map(|task| task.id)
            .collect();
        if tasks.is_empty() {
            continue;
        }
        let land = tx.get_meta(&format!("station:{project}:{}:land", voyage.milestone))?;
        finished.push(FinishedRow {
            milestone: voyage.milestone,
            tasks,
            land,
        });
    }
    Ok(finished)
}

/// The voyages of the project that are open: one with a task that is not
/// terminal (T-529), and one whose Done tasks hold accepted work that is not on
/// the integration branch (T-595). The second rule is the landing's own
/// (`gear_app::station::unmerged_tasks`): GEAR M6.2 had every task Done, T-584's
/// merge failed its gate, and the sweep closed the merge-failed and merge-lost
/// items as "voyage M6.2 is finished" — nothing would ever merge it.
fn open_voyages(tx: &Tx<'_>, project: &str) -> GearResult<BTreeSet<String>> {
    let mut open: BTreeSet<String> = tx
        .tasks_live_of_project(project)?
        .into_iter()
        .filter_map(|task| task.milestone)
        .collect();
    for voyage in tx.voyages_of_project(project)? {
        if open.contains(&voyage.milestone) {
            continue;
        }
        if !gear_app::station::unmerged_tasks(tx, project, &voyage.milestone)?.is_empty() {
            open.insert(voyage.milestone);
        }
    }
    Ok(open)
}

/// The finished voyages of a project, read once (T-571): the sweep that closes
/// their items and the doorbell that names none of them use the same reading.
pub struct Sweep {
    rows: Vec<FinishedRow>,
    /// A voyage of the project still has open work: its project-level threads
    /// (a branch sweep, a merge wait) may be about that one, so they stay.
    any_open: bool,
}

impl Sweep {
    pub fn read(tx: &Tx<'_>, project: &str) -> GearResult<Sweep> {
        let open = open_voyages(tx, project)?;
        let rows = finished_voyages(tx, project, &open)?;
        Ok(Sweep {
            rows,
            any_open: !open.is_empty(),
        })
    }

    pub fn empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Why this item belongs to a finished voyage, if it does.
    pub fn why(&self, message: &gear_store::MessageRow) -> Option<String> {
        why(message, &self.rows, self.any_open)
    }
}

/// Resolve the open engine items a finished voyage left behind, and return
/// their ids. Runs every tick; a finished voyage whose items are already
/// resolved writes nothing.
pub fn close(store: &mut Store, project: &str, now: Ts) -> GearResult<Vec<String>> {
    let sweep = store.read(|tx| Sweep::read(tx, project))?;
    if sweep.empty() {
        return Ok(Vec::new());
    }
    store.write(|tx| {
        let mut closed = Vec::new();
        for message in tx.open_messages_of_project(project)? {
            let Some(reason) = sweep.why(&message) else {
                continue;
            };
            tx.update_message_state(
                project,
                &message.id,
                MsgState::Resolved,
                Some(&reason),
                None,
                None,
                now,
            )?;
            closed.push(message.id);
        }
        Ok(closed)
    })
}

/// Why this item belongs to a finished voyage, if it does.
fn why(
    message: &gear_store::MessageRow,
    finished: &[FinishedRow],
    any_open: bool,
) -> Option<String> {
    // The item of a task of a finished voyage: its attempt's threads, its merge
    // failures and waits, its overrun ask.
    if let Some(task) = &message.task {
        if let Some(row) = finished.iter().find(|row| row.tasks.contains(task)) {
            return Some(reason(&row.milestone));
        }
    }
    // The station of the voyage itself, except its landing order.
    if let Some(voyage) = message.thread.strip_prefix("station:") {
        if finished
            .iter()
            .any(|row| row.milestone == voyage && row.land.as_deref() != Some(message.id.as_str()))
        {
            return Some(reason(voyage));
        }
    }
    if any_open {
        return None;
    }
    // A project-level thread, with no voyage of the project open any more: the
    // newest finished voyage is the one it belonged to.
    if PROJECT_THREADS
        .iter()
        .any(|prefix| message.thread.starts_with(prefix))
    {
        return finished.last().map(|row| reason(&row.milestone));
    }
    None
}

/// The thread of the landing's records item (T-585): `records:<milestone>`.
fn records_thread(milestone: &str) -> String {
    format!("records:{milestone}")
}

/// The meta key that says a landing's records step is done (T-585): one
/// landing merges the captain's branch once.
fn records_key(project: &str, milestone: &str) -> String {
    format!("records_merged:{project}:{milestone}")
}

/// The thread of the reclaim item: worktrees a landed voyage left behind.
pub const RECLAIM_THREAD: &str = "reclaim";
const RECLAIM_EVERY_S: i64 = 300;
/// How long after its landing a voyage's leftovers are named.
const RECLAIM_WITHIN_S: i64 = 24 * 3600;
/// How long after its landing a workspace may still hold a leaving agent
/// before it is named to the captain.
const AGENTS_LEAVE_S: i64 = 15 * 60;

/// A landed voyage keeps no worktree (the user, 2026-11-05: Prometheus M4
/// landed with fourteen worktrees and six Herdr workspaces left). Once the
/// project has no open voyage and its newest finished voyage was landed by
/// `station <id>: land`: the captain's records branch is merged into the
/// integration branch (T-585), then every worktree of the project's
/// repositories (its path named `<project>-…` or its branch `<project>/…`) is
/// named to the captain in one item, until none is left. Read every
/// `RECLAIM_EVERY_S`. A cancelled task's branch is deleted after its tip is
/// recorded on thread `landing:<milestone>` as
/// `T-<n> cancelled: <branch> at <sha>`, so its work stays recoverable.
pub fn reclaim(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    now: Ts,
) -> GearResult<Option<&'static str>> {
    let landed = landed_voyage(store, project, now)?;
    let open = store.read(|tx| {
        Ok(tx
            .thread_messages(project, RECLAIM_THREAD)?
            .into_iter()
            .find(|message| message.state == MsgState::Open))
    })?;
    let Some((milestone, landed_at)) = landed else {
        // No landing to sweep now: the next voyage departed (its integration
        // branch is that voyage's again) or the landing is past its day. An
        // item still open names leftovers of a landing that is over, and
        // would ring for good (Lawrence M-2179: lawrence/dev was named after
        // M3.1 departed).
        let Some(item) = open else {
            return Ok(None);
        };
        store.write(|tx| {
            tx.update_message_state(
                project,
                &item.id,
                MsgState::Resolved,
                Some(
                    "the landing is over: a later voyage departed, or the landing is past its day",
                ),
                None,
                None,
                now,
            )
        })?;
        return Ok(Some("closed"));
    };
    let key = format!("engine.reclaim_scan.{project}");
    let last = store
        .read(|tx| tx.get_meta(&key))?
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(i64::MIN / 2);
    if now - last < RECLAIM_EVERY_S {
        return Ok(None);
    }
    store.write(|tx| tx.set_meta(&key, &now.to_string()))?;
    let Some(row) = store.read(|tx| tx.get_project(project))? else {
        return Ok(None);
    };
    let Ok(config) = gear_app::config::parse_row(&row) else {
        return Ok(None);
    };
    // T-585: the landing merges the captain's records before it names what is
    // left, so a captain only commits and pushes its branch before landing.
    let records = merge_records(store, herdr, project, &config, &milestone, now)?;
    // Local mode: nothing was pushed, so the landing ends with the one step
    // only a person takes.
    if config.conventions.remote.is_local() {
        tell_local_landing(store, project, &config, &milestone, now)?;
    }
    // The landing retired its lanes and released its reviewers in the same
    // apply; their agents need a few ticks to get out. Until then a workspace
    // still holding one is not a leftover (Lawrence M-2942 named four, all
    // closed by GEAR minutes later, and its captain closed them by hand).
    let agents_leaving = now - landed_at < AGENTS_LEAVE_S;
    let mut left = Vec::new();
    let mut seen = BTreeSet::new();
    // The captain's seat branch of a voyage that has not departed (Lawrence
    // M-2176: the M3.1 design sat on lawrence/captain/M3.1 between M3's
    // landing and M3.1's departure) is the next voyage's, not a leftover: its
    // branch, its worktree and that worktree's workspace stay.
    let departed: BTreeSet<String> = store.read(|tx| {
        Ok(tx
            .voyages_of_project(project)?
            .into_iter()
            .filter(|voyage| voyage.departure.is_some())
            .map(|voyage| voyage.milestone)
            .collect())
    })?;
    let upcoming = |branch: &str| {
        upcoming_voyage(&config.conventions.seat_branch, project, branch)
            .is_some_and(|voyage| !departed.contains(&voyage))
    };
    let mut kept_labels: BTreeSet<String> = BTreeSet::new();
    for repo in config.repos() {
        if !seen.insert(repo.path.clone()) {
            continue;
        }
        // T-618: remove each worktree of the project that is clean and whose
        // branch has nothing the remote does not have; name the others with
        // the reason.
        for worktree in project_worktrees(&repo.path, project) {
            if worktree.branch.as_deref().is_some_and(upcoming) {
                if let Some(name) = Path::new(&worktree.path).file_name() {
                    kept_labels.insert(name.to_string_lossy().to_string());
                }
                continue;
            }
            match remove_worktree(&repo.path, project, &config, &milestone, &worktree) {
                Ok(()) => {}
                Err(reason) => {
                    // A worktree left for its reason (uncommitted changes,
                    // unpushed commits) keeps its workspace too: closing that
                    // workspace removes the worktree with Herdr, changes and
                    // all (Lawrence M-2692: the next voyage's captain worktree
                    // was removed with its config and plan).
                    if let Some(name) = Path::new(&worktree.path).file_name() {
                        kept_labels.insert(name.to_string_lossy().to_string());
                    }
                    left.push(format!("worktree {} ({reason})", worktree.path))
                }
            }
        }
        // T-655: a cancelled task's branch is deleted after its tip is
        // recorded on thread `landing:<milestone>` as
        // `T-<n> cancelled: <branch> at <sha>`, so its work stays recoverable.
        // A branch a live task shares (a feature branch) keeps today's rule.
        let mut handled: BTreeSet<String> = BTreeSet::new();
        let cancelled: Vec<(String, String)> = store.read(|tx| {
            let mut live = BTreeSet::new();
            let mut cancelled = Vec::new();
            for task in tx.tasks_of_project(project)? {
                let Some(lane) = task.lane.as_deref() else {
                    continue;
                };
                let branch = gear_app::base::task_branch_of(
                    tx,
                    &config.conventions,
                    project,
                    lane,
                    &task.id,
                )?;
                if task.state == TaskState::Cancelled {
                    if task.milestone.as_deref() != Some(milestone.as_str()) {
                        continue;
                    }
                    if task.repo.as_deref().unwrap_or("") != repo.name {
                        continue;
                    }
                    cancelled.push((task.id.clone(), branch));
                } else {
                    live.insert(branch);
                }
            }
            Ok(cancelled
                .into_iter()
                .filter(|(_, branch)| !live.contains(branch))
                .collect::<Vec<_>>())
        })?;
        for (task, branch) in cancelled {
            if branch == repo.integration
                || branch == repo.release
                || branch == config.conventions.staging
            {
                continue;
            }
            let Some(sha) = remote_branch_tip(&repo.path, &config.conventions.remote, &branch)
            else {
                continue; // already gone
            };
            let line = format!("{task} cancelled: {branch} at {sha}");
            let thread = format!("landing:{milestone}");
            let recorded = store.write(|tx| {
                if tx
                    .thread_messages(project, &thread)?
                    .iter()
                    .any(|message| message.body == line)
                {
                    return Ok(true);
                }
                let Some(captain) = tx.captain_of(project)? else {
                    return Ok(false);
                };
                tx.insert_message(&gear_store::NewMessage {
                    meta: None,
                    project: project.to_string(),
                    thread: thread.clone(),
                    task: Some(task.clone()),
                    attempt: None,
                    sender: "engine".into(),
                    sender_gen: 0,
                    recipient: captain.id,
                    kind: gear_model::MsgKind::System,
                    urgent: false,
                    body: line.clone(),
                    reply_to: None,
                    needs_ack: false,
                    state: MsgState::Resolved,
                    created: now,
                })?;
                Ok(true)
            })?;
            if !recorded {
                left.push(format!(
                    "branch {branch} (cancelled {task}, not recorded: no captain)"
                ));
                continue;
            }
            if let Err(reason) = delete_remote_branch(&repo.path, &config, project, &branch) {
                left.push(format!("branch {branch} ({reason})"));
            }
            handled.insert(branch);
        }
        // The release and staging branches outlive every voyage.
        let keep = [repo.release.as_str(), config.conventions.staging.as_str()];
        for branch in project_branches(&repo.path, &config.conventions.remote) {
            // The integration branch is never deleted (see below).
            if branch.name == repo.integration {
                continue;
            }
            if keep.contains(&branch.name.as_str()) {
                continue;
            }
            // T-655: a cancelled task's branch was handled above.
            if handled.contains(&branch.name) || upcoming(&branch.name) {
                continue;
            }
            // A branch GEAR did not make from its own templates is people's
            // work (an integration branch, a release line, a docs branch): it
            // is neither deleted nor named for deletion (MissHerAI
            // 2026-11-17: `selina/dev` was deleted with its open PRs).
            if !gear_app::base::gear_made_branch(&config, project, &branch.name) {
                continue;
            }
            if branch_on_integration(&repo.path, &config, &repo.integration, &branch.tip) {
                if let Err(reason) =
                    delete_remote_branch(&repo.path, &config, project, &branch.name)
                {
                    left.push(format!("branch {} ({reason})", branch.name));
                }
            } else {
                left.push(format!("branch {} (extra commits)", branch.name));
            }
        }
        // The integration branch is never deleted, whatever its name: it holds
        // the project's open pull requests and people's work, and a departure
        // reuses it (MissHerAI 2026-11-17, SelyraAI 2026-11-12).
    }
    // T-618: close each Herdr workspace of the project whose panes hold no
    // agent; name the others.
    for workspace in project_workspaces(project) {
        if kept_labels.contains(&workspace.label) {
            continue;
        }
        if workspace.holds_agent {
            // A seat the landing is taking down still has its agent: its
            // workspace closes on a later scan, once the agent is gone.
            if !agents_leaving {
                left.push(format!(
                    "workspace {} ({}) (holding an agent)",
                    workspace.id, workspace.label
                ));
            }
            continue;
        }
        match herdr.worktree_remove(&workspace.id) {
            Outcome::Ok(()) => {}
            Outcome::Refused { .. } | Outcome::Uncertain { .. } => {
                // T-639: the worktree is already gone (the merge removed it, or
                // the folder was deleted); the workspace itself still has to
                // close, or it stays on the session for good (M-8482: w1KM
                // gear-merge stayed).
                match herdr.workspace_close(&workspace.id) {
                    Outcome::Ok(()) => {}
                    Outcome::Refused { .. } | Outcome::Uncertain { .. } => left.push(format!(
                        "workspace {} ({}) (could not close)",
                        workspace.id, workspace.label
                    )),
                }
            }
        }
    }
    let changed = store.write(|tx| {
        if left.is_empty() {
            if let Some(item) = &open {
                tx.update_message_state(
                    project,
                    &item.id,
                    MsgState::Resolved,
                    Some("every worktree of the landed voyage is removed"),
                    None,
                    None,
                    now,
                )?;
                return Ok(Some("closed"));
            }
            return Ok(None);
        }
        let body = format!(
            "The voyage landed. GEAR removed what it could; {} worktree(s), branch(es) or Herdr workspace(s) of {project} are left: {}. A landed voyage keeps none: merge what is not on the integration branch, then remove each worktree with `git worktree remove`, delete each branch{}, and close each workspace with `herdr workspace close <id>`.",
            left.len(),
            left.join(", "),
            if config.conventions.remote.is_local() { "" } else { " on the remote" }
        );
        match &open {
            Some(item) if item.body == body => Ok(None),
            Some(item) => {
                tx.update_message_body(project, &item.id, &body)?;
                Ok(Some("updated"))
            }
            None => {
                let Some(captain) = tx.captain_of(project)? else {
                    return Ok(None);
                };
                tx.insert_message(&gear_store::NewMessage {
                    meta: None,
                    project: project.to_string(),
                    thread: RECLAIM_THREAD.to_string(),
                    task: None,
                    attempt: None,
                    sender: "engine".into(),
                    sender_gen: 0,
                    recipient: captain.id,
                    kind: gear_model::MsgKind::System,
                    urgent: true,
                    body,
                    reply_to: None,
                    needs_ack: false,
                    state: MsgState::Open,
                    created: now,
                })?;
                Ok(Some("opened"))
            }
        }
    })?;
    Ok(changed.or(records))
}

/// The thread of a local-mode landing's last step: `local-landing:<milestone>`.
fn local_landing_thread(milestone: &str) -> String {
    format!("local-landing:{milestone}")
}

/// Local mode: the landing pushed nothing, so it ends with one captain item
/// naming the integration branch, its commit and the command a person runs to
/// publish it (the remote a person may push to, when the repository has one).
/// Said once per landing, after the records are merged (an open records item
/// says what holds them first).
fn tell_local_landing(
    store: &mut Store,
    project: &str,
    config: &ProjectConfig,
    milestone: &str,
    now: Ts,
) -> GearResult<()> {
    let thread = local_landing_thread(milestone);
    let (told, records_open) = store.read(|tx| {
        let told = !tx.thread_messages(project, &thread)?.is_empty();
        let records_open = tx
            .thread_messages(project, &records_thread(milestone))?
            .iter()
            .any(|message| message.state == MsgState::Open);
        Ok((told, records_open))
    })?;
    if told || records_open {
        return Ok(());
    }
    let repo = config.root_repo();
    let dir = Path::new(&repo.path);
    let Some(sha) = Origin::Local.tip(dir, &repo.integration) else {
        return Ok(());
    };
    let short = &sha[..sha.len().min(10)];
    let remotes = merge::git(dir, &["remote"]).unwrap_or_default();
    let next = match remotes.lines().map(str::trim).find(|name| !name.is_empty()) {
        Some(remote) => format!(
            "A person publishes it: `git -C {} push {remote} {}`. Local mode never fetches either: before the next voyage, a person brings in what others merged there (`git -C {} fetch {remote}`, then merges it into {}).",
            repo.path, repo.integration, repo.path, repo.integration
        ),
        None => "The repository has no remote, so this machine holds the only copy.".to_string(),
    };
    let body = format!(
        "The voyage {milestone} landed in local mode: its work is on the local branch {} at {short} in {}, and nothing was pushed (`[conventions] remote = \"\"`). {next}",
        repo.integration, repo.path
    );
    store.write(|tx| {
        let Some(captain) = tx.captain_of(project)? else {
            return Ok(());
        };
        tx.insert_message(&gear_store::NewMessage {
            meta: None,
            project: project.to_string(),
            thread: thread.clone(),
            task: None,
            attempt: None,
            sender: "engine".into(),
            sender_gen: 0,
            recipient: captain.id,
            kind: MsgKind::System,
            urgent: false,
            body,
            reply_to: None,
            needs_ack: false,
            state: MsgState::Open,
            created: now,
        })?;
        Ok(())
    })
}

/// The voyage this project last landed, if it was landed within the check's
/// window: the newest finished voyage whose landing order
/// `station <id>: land` was answered.
fn landed_voyage(store: &mut Store, project: &str, now: Ts) -> GearResult<Option<(String, Ts)>> {
    store.read(|tx| {
        let sweep = Sweep::read(tx, project)?;
        // Only work in progress holds a reclaim: a voyage with a task that is
        // not finished. Accepted work of an old voyage that never got a merge
        // time (GEAR M1-M3: 34 tasks from before merges were timed) does not:
        // it kept M6.3's landing from being reclaimed at all. The landing
        // itself already refused while its own voyage had unmerged work, and
        // the reclaim deletes only branches that are on the integration
        // branch and worktrees that are clean and pushed.
        let in_progress = tx
            .tasks_live_of_project(project)?
            .iter()
            .any(|task| !task.state.is_terminal());
        if in_progress {
            return Ok(None);
        }
        let Some((land, milestone)) = sweep
            .rows
            .iter()
            .rev()
            .find_map(|row| row.land.clone().map(|land| (land, row.milestone.clone())))
        else {
            return Ok(None);
        };
        // The landing must be the project's current voyage: a voyage that
        // departed after it, its tasks all done but not landed, is not swept
        // by the earlier voyage's landing (GEAR M7, 2026-11-06: M6.3's landing
        // of that morning reclaimed during M7 while its last merge ran).
        if gear_app::plan::current_voyage(tx, project)? != milestone {
            return Ok(None);
        }
        // Only a landing of the last day is checked: an older voyage was
        // landed before this check existed, and its captain is not rung about
        // it (Lawrence M1, landed days before: the user wants it left alone).
        let Some(message) = tx.get_message(project, &land)? else {
            return Ok(None);
        };
        let landed = message.state == MsgState::Resolved
            && message
                .resolved
                .is_some_and(|at| now - at < RECLAIM_WITHIN_S)
            && message.result.as_deref().is_some_and(|result| {
                // Only a landing: `station M-n: land …`, never a
                // `keep course` (M6.2 was taken for landed).
                result.split_once(':').is_some_and(|(_, action)| {
                    let action = action.trim();
                    action == "land" || action.starts_with("land ")
                })
            });
        Ok(landed.then(|| (milestone, message.resolved.unwrap_or(now))))
    })
}

/// What became of a landing's captain branch (T-585).
#[derive(Debug)]
enum Recorded {
    /// The branch's commits are on the integration branch under
    /// `records: <project> <milestone>`, and the branch is gone.
    Merged,
    /// The branch held nothing the integration branch does not have: it is
    /// gone, nothing was merged.
    Empty,
    /// No branch of that name is on the remote: nothing to merge, nothing to
    /// delete.
    Missing,
    /// Another merge holds the integration worktree: the next scan tries
    /// again, and nothing was written or deleted.
    Busy,
    /// The merge or its push failed: the branch is left as it was.
    Failed(String),
}

/// A landing merges the captain's records (T-585). The captain's seat branch
/// is fetched; when it holds commits the integration branch does not have, it
/// is merged into it in the merge worktree — a merge commit
/// `records: <project> <milestone>`, no gate, no conflict resolved — and the
/// branch is deleted on the remote and locally. A branch with nothing new is
/// only deleted. Done once per landing (`records_merged:<project>:<milestone>`);
/// a conflict or a push failure opens one captain item on thread
/// `records:<milestone>` and deletes nothing.
fn merge_records(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    config: &ProjectConfig,
    milestone: &str,
    now: Ts,
) -> GearResult<Option<&'static str>> {
    let key = records_key(project, milestone);
    let repo = config.root_repo();
    let branch = gear_model::branch::expand_seat(
        &config.conventions.seat_branch,
        project,
        "captain",
        milestone,
    );
    // A branch git would read as an option is never asked of it: a project
    // that names its seat branches that way has no records step.
    if branch == repo.integration || branch.starts_with('-') {
        return Ok(None);
    }
    let dir = PathBuf::from(&repo.path);
    // The fetch names every branch of the remote, as a merge's fetch does.
    // A remote that cannot be read is not a failure of the records: nothing
    // is written or deleted, and the next scan tries again.
    // Local mode fetches nothing: the captain's branch is a local branch.
    if config.conventions.remote.fetch_all(&dir).is_err() {
        return Ok(None);
    }
    // T-619: the branch may appear again after the landing (a records apply
    // rewrote the plan). The meta remembers the tip it merged, so a new tip
    // is merged again and the same tip is left alone.
    let tip = merge::git(
        &dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &config.conventions.remote.branch_ref(&branch),
        ],
    )
    .ok()
    .map(|tip| tip.trim().to_string());
    let merged = store.read(|tx| tx.get_meta(&key))?;
    match (&tip, &merged) {
        (Some(tip), Some(merged)) if tip == merged => return Ok(None),
        // The landing's records are merged and GEAR deleted the branch: its
        // absence now is that deletion, not a missing push (Selina M2.1: a
        // scan after the merge named selina/captain/M2.2 and asked for a push).
        (None, Some(_)) => return Ok(None),
        _ => {}
    }
    let step = records_step(
        store, herdr, project, config, &repo, milestone, &branch, now,
    )?;
    match step {
        Recorded::Merged => {
            let tip = tip.expect("a merged branch has a tip");
            store.write(|tx| tx.set_meta(&key, &tip))?;
            let reason = format!("the captain's records are merged into {}", repo.integration);
            let _ = resolve_records(store, project, milestone, &reason, now)?;
            Ok(Some("merged"))
        }
        Recorded::Empty => {
            let tip = tip.expect("a branch with nothing new has a tip");
            store.write(|tx| tx.set_meta(&key, &tip))?;
            let reason = format!(
                "the captain's branch {branch} held nothing the integration branch does not have"
            );
            resolve_records(store, project, milestone, &reason, now)
        }
        Recorded::Missing => {
            // T-710: a seat branch the remote does not have is often a pinned
            // voyage (Lawrence M2: the captain pushed `lawrence/captain/M1`
            // while the landing asked for `lawrence/captain/M2`). Name the
            // captain branches the remote does have, so the captain can push
            // the records where the landing looks.
            let remote = &config.conventions.remote;
            let branches = remote_captain_branches(&dir, remote, project);
            if branches.is_empty() {
                let reason = match remote.name() {
                    Some(_) => format!("there is no branch {branch} on the remote"),
                    None => format!("there is no branch {branch}"),
                };
                resolve_records(store, project, milestone, &reason, now)
            } else {
                let error = match remote.name() {
                    Some(name) => format!(
                        "no branch {branch} on {name}; the remote has {}: push this voyage's records to {branch}",
                        branches.join(", ")
                    ),
                    None => format!(
                        "no branch {branch}; the repository has {}: commit this voyage's records on {branch}",
                        branches.join(", ")
                    ),
                };
                tell_records_failed(
                    store,
                    project,
                    milestone,
                    &branch,
                    &repo.integration,
                    &error,
                    now,
                )
            }
        }
        Recorded::Busy => Ok(None),
        Recorded::Failed(error) => tell_records_failed(
            store,
            project,
            milestone,
            &branch,
            &repo.integration,
            &error,
            now,
        ),
    }
}

/// The remote's `<project>/captain/*` branches, the `<remote>/` prefix cut
/// (T-710).
fn remote_captain_branches(dir: &Path, remote: &Origin, project: &str) -> Vec<String> {
    let prefix = remote.ref_prefix();
    let Ok(out) = merge::git(
        dir,
        &[
            "for-each-ref",
            "--format=%(refname)",
            &format!("{prefix}{project}/captain/"),
        ],
    ) else {
        return Vec::new();
    };
    out.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| line.strip_prefix(&prefix).unwrap_or(line).to_string())
        .collect()
}

/// The git half of [`merge_records`]: fetch (done by the caller), compare,
/// merge, push and delete. Nothing is deleted unless the branch is on the
/// integration branch (or already held nothing new).
#[allow(clippy::too_many_arguments)]
fn records_step(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    config: &ProjectConfig,
    repo: &Repo,
    milestone: &str,
    branch: &str,
    now: Ts,
) -> GearResult<Recorded> {
    let dir = PathBuf::from(&repo.path);
    let origin = config.conventions.remote.clone();
    let remote = origin.label().to_string();
    let theirs = origin.short(branch);
    if merge::git(
        &dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &origin.branch_ref(branch),
        ],
    )
    .is_err()
    {
        return Ok(Recorded::Missing);
    }
    // The integration branch the config names must be on the remote: a local
    // branch of that name may be stale, and the records never go into it
    // (Lawrence M4.1, 2026-11-16: `lawrence/dev` was not on the remote).
    if merge::git(
        &dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &origin.branch_ref(&repo.integration),
        ],
    )
    .is_err()
    {
        return Ok(Recorded::Failed(format!(
            "the integration branch {} that [conventions].integration names is not on {remote}: \
             the records are not merged into a local copy of it. Push that branch, or apply a \
             config whose integration branch is the one the voyage worked on",
            repo.integration
        )));
    }
    let ahead = match merge::git(
        &dir,
        &[
            "rev-list",
            "--count",
            &format!("{}..{theirs}", origin.short(&repo.integration)),
        ],
    ) {
        Ok(count) => count.trim().parse::<u64>().unwrap_or(0),
        Err(error) => return Ok(Recorded::Failed(error)),
    };
    if ahead == 0 {
        // Nothing new: only the branch goes.
        delete_records_branch(&dir, config, project, branch);
        return Ok(Recorded::Empty);
    }
    // T-699: the records branch carries the voyage's records and nothing else.
    // A file outside the voyage folder is the captain's work, which belongs to
    // a task: refuse before anything is merged or deleted.
    let voyage = gear_model::layout::voyage_dir(&repo.voyage_dir, project, milestone);
    let changed = match merge::git(
        &dir,
        &[
            "diff",
            "--name-only",
            &format!("{}...{theirs}", origin.short(&repo.integration)),
        ],
    ) {
        Ok(paths) => paths,
        Err(error) => return Ok(Recorded::Failed(error)),
    };
    let outside: Vec<&str> = changed
        .lines()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .filter(|path| !path.starts_with(&format!("{voyage}/")))
        .collect();
    if !outside.is_empty() {
        let named: Vec<&str> = outside.iter().take(10).copied().collect();
        return Ok(Recorded::Failed(format!(
            "the captain's branch changes files outside {voyage}: {}; move them to a task",
            named.join(", ")
        )));
    }
    let worktree = match merge::open_integration_worktree(store, herdr, repo, project, config, now)
    {
        Ok(worktree) => worktree,
        Err(reason) => return Ok(Recorded::Failed(reason)),
    };
    // T-619: the reclaim may have removed the merge worktree (T-618). Herdr
    // still names it, so drop it and open it again the same way.
    let worktree = if Path::new(&worktree.path).exists() {
        worktree
    } else {
        let _ = herdr.worktree_remove(&worktree.workspace_id);
        let label = merge::merge_label(project, repo);
        match herdr.worktree_create(&repo.path, &worktree.branch, &repo.integration, &label) {
            Outcome::Ok(worktree) => worktree,
            other => {
                return Ok(Recorded::Failed(merge::step_failure(
                    "worktree_create",
                    &other,
                )))
            }
        }
    };
    let work = Path::new(&worktree.path);
    // The merge queue shares this worktree: its lock keeps the two apart. A
    // worktree another merge holds is not a failure, just a later attempt.
    let lock = match merge::merge_lock(work) {
        Ok(Some(lock)) => lock,
        Ok(None) => return Ok(Recorded::Busy),
        Err(error) => return Ok(Recorded::Failed(error)),
    };
    let git = |args: &[&str]| merge::git_with_lock(work, args, Some(&lock));
    let base = origin.short(&repo.integration);
    if let Err(error) = git(&["reset", "--hard", &base]) {
        return Ok(Recorded::Failed(error));
    }
    let message = format!("records: {project} {milestone}");
    // No gate: the records are the captain's files, and a conflict is not
    // resolved here — the branch goes back to the captain.
    if let Err(error) = git(&["merge", "--no-ff", "-m", &message, &theirs]) {
        let _ = git(&["merge", "--abort"]);
        let _ = git(&["reset", "--hard", &base]);
        return Ok(Recorded::Failed(error));
    }
    // T-699: in squash mode the records land as one commit on the integration
    // tip, never a merge commit: the merge above staged the branch's content,
    // the soft reset moves the tip back under it, and the commit lands it.
    if repo.merge_method == gear_app::config::MergeMethod::Squash {
        if let Err(error) = git(&["reset", "--soft", &base]) {
            let _ = git(&["reset", "--hard", &base]);
            return Ok(Recorded::Failed(error));
        }
        if let Err(error) = git(&["commit", "-m", &message]) {
            let _ = git(&["reset", "--hard", &base]);
            return Ok(Recorded::Failed(error));
        }
    }
    // Local mode moves the local integration branch, guarded: never one a
    // person has checked out, never past a merge that landed meanwhile.
    let pushed = match origin.name() {
        Some(name) => git(&[
            "push",
            name,
            &format!("HEAD:refs/heads/{}", repo.integration),
        ])
        .map(|_| ()),
        None => gear_app::origin::move_branch(work, &repo.integration, "HEAD"),
    };
    if let Err(error) = pushed {
        // Nothing landed: the worktree goes back to the remote tip, and the
        // branch is kept.
        let _ = git(&["reset", "--hard", &base]);
        return Ok(Recorded::Failed(error));
    }
    delete_records_branch(&dir, config, project, branch);
    Ok(Recorded::Merged)
}

/// Delete a branch on the remote and locally: a landed voyage keeps no captain
/// branch. A ref git refuses (the captain's own worktree still holds it) stays
/// and the reclaim item names it.
fn delete_records_branch(dir: &Path, config: &ProjectConfig, project: &str, branch: &str) {
    if !gear_app::base::gear_made_branch(config, project, branch) {
        return;
    }
    // Local mode: the local branch only, and never while it is checked out.
    let Some(remote) = config.conventions.remote.name() else {
        let _ = gear_app::origin::delete_branch(dir, branch);
        return;
    };
    let _ = merge::git(dir, &["push", remote, "--delete", branch]);
    let _ = merge::git(dir, &["branch", "-D", branch]);
    let _ = merge::git(
        dir,
        &[
            "update-ref",
            "-d",
            &format!("refs/remotes/{remote}/{branch}"),
        ],
    );
}

/// One captain item on thread `records:<milestone>` (T-585): the landing could
/// not merge the captain's branch. The same failure again changes nothing.
fn tell_records_failed(
    store: &mut Store,
    project: &str,
    milestone: &str,
    branch: &str,
    integration: &str,
    error: &str,
    now: Ts,
) -> GearResult<Option<&'static str>> {
    let thread = records_thread(milestone);
    let open = store.read(|tx| {
        Ok(tx
            .thread_messages(project, &thread)?
            .into_iter()
            .find(|message| message.state == MsgState::Open))
    })?;
    // Local mode: a person's checkout holds the integration branch. The
    // reason names the worktree and the command; the branch itself is fine.
    let body = if error.contains(gear_app::origin::CHECKED_OUT) {
        format!(
            "The voyage {milestone} landed, but the captain's records branch {branch} could not be merged into {integration}: {error}. Nothing was deleted: once {integration} is not checked out there, the next scan merges it."
        )
    } else {
        format!(
            "The voyage {milestone} landed, but the captain's records branch {branch} could not be merged into {integration}: {error}. Nothing was deleted: merge {integration} into {branch}, resolve it there and push it, and the next scan merges it."
        )
    };
    store.write(|tx| match &open {
        Some(item) if item.body == body => Ok(None),
        Some(item) => {
            tx.update_message_body(project, &item.id, &body)?;
            Ok(Some("updated"))
        }
        None => {
            let Some(captain) = tx.captain_of(project)? else {
                return Ok(None);
            };
            tx.insert_message(&gear_store::NewMessage {
                meta: None,
                project: project.to_string(),
                thread,
                task: None,
                attempt: None,
                sender: "engine".into(),
                sender_gen: 0,
                recipient: captain.id,
                kind: MsgKind::System,
                urgent: true,
                body,
                reply_to: None,
                needs_ack: false,
                state: MsgState::Open,
                created: now,
            })?;
            Ok(Some("opened"))
        }
    })
}

/// Close the `records:<milestone>` item a landing left open, once its branch is
/// on the integration branch or gone.
fn resolve_records(
    store: &mut Store,
    project: &str,
    milestone: &str,
    reason: &str,
    now: Ts,
) -> GearResult<Option<&'static str>> {
    let thread = records_thread(milestone);
    let open = store.read(|tx| {
        Ok(tx
            .thread_messages(project, &thread)?
            .into_iter()
            .find(|message| message.state == MsgState::Open))
    })?;
    let Some(item) = open else {
        return Ok(None);
    };
    store.write(|tx| {
        tx.update_message_state(
            project,
            &item.id,
            MsgState::Resolved,
            Some(reason),
            None,
            None,
            now,
        )
    })?;
    Ok(Some("closed"))
}

/// A worktree of the project: its path and its branch (None when detached).
struct ProjectWorktree {
    path: String,
    branch: Option<String>,
}

/// A remote branch of the project: its name and its tip.
struct ProjectBranch {
    name: String,
    tip: String,
}

/// A Herdr workspace of the project: its id, its label and whether its panes
/// hold an agent.
struct ProjectWorkspace {
    id: String,
    label: String,
    holds_agent: bool,
}

/// The worktrees of `repo` that belong to `project`: a path whose last part
/// starts with `<project>-`, or a branch under `<project>/`. The main
/// checkout is never one.
fn project_worktrees(repo: &str, project: &str) -> Vec<ProjectWorktree> {
    let Ok(out) = std::process::Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(repo)
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut found = Vec::new();
    for (index, block) in text.split("\n\n").enumerate() {
        if index == 0 {
            continue; // the main checkout
        }
        let mut path = None;
        let mut branch = None;
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("worktree ") {
                path = Some(rest.to_string());
            } else if let Some(rest) = line.strip_prefix("branch refs/heads/") {
                branch = Some(rest.to_string());
            }
        }
        let Some(path) = path else { continue };
        let name = std::path::Path::new(&path)
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let ours = name.starts_with(&format!("{project}-"))
            || branch
                .as_deref()
                .is_some_and(|branch| branch.starts_with(&format!("{project}/")));
        if ours {
            found.push(ProjectWorktree { path, branch });
        }
    }
    found
}

/// T-618: remove a worktree of the project when it is clean (`git status
/// --porcelain` empty) and its branch has nothing the remote does not have.
/// Returns the reason it was kept.
///
/// In local mode there is no remote to compare with: the worktree's commits
/// must be on another local branch, so removing the worktree and its branch
/// loses nothing.
///
/// Untracked files alone (what a gate or a check leaves in a project without a
/// `.gitignore`, toylocal M-47) do not keep the worktree of the merge or of a
/// reviewer: the gate writes in the one, and a reviewer's own work is the
/// review it committed. A lane's or the captain's worktree keeps them and says
/// so: there they may be work never added.
fn remove_worktree(
    repo: &str,
    project: &str,
    config: &ProjectConfig,
    milestone: &str,
    worktree: &ProjectWorktree,
) -> Result<(), String> {
    let origin = &config.conventions.remote;
    let dir = Path::new(&worktree.path);
    let status = merge::git(dir, &["status", "--porcelain"])?;
    let lines: Vec<&str> = status.lines().filter(|l| !l.trim().is_empty()).collect();
    let untracked_only = !lines.is_empty() && lines.iter().all(|l| l.starts_with("??"));
    // The seat a worktree belongs to: `<project>-<seat>-…` by its folder,
    // `<project>/<seat>/…` by its seat branch.
    let name = dir
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let by_name = name
        .strip_prefix(&format!("{project}-"))
        .map(str::to_string);
    let by_branch = worktree
        .branch
        .as_deref()
        .and_then(|branch| branch.strip_prefix(&format!("{project}/")))
        .map(str::to_string);
    let people = |rest: &str| {
        rest.starts_with("captain")
            || config.lanes.iter().any(|lane| {
                rest == lane.name
                    || rest.starts_with(&format!("{}-", lane.name))
                    || rest.starts_with(&format!("{}/", lane.name))
            })
    };
    let gear_only = by_name
        .as_deref()
        .or(by_branch.as_deref())
        .is_some_and(|rest| !people(rest));
    // A lane of the landed voyage (`<project>-<lane>-<voyage>`) may have left
    // a file it meant to keep: its untracked files go into a stash named for
    // the worktree, so nothing is lost and the landing needs no hand cleanup
    // (toylocal M2: a lane worktree holding only `__pycache__/` stayed). A
    // captain's worktree is never touched: the next voyage's home holds its
    // uncommitted config (Lawrence M-2692).
    let voyage = milestone.to_lowercase();
    let landed_lane = by_name.as_deref().is_some_and(|rest| {
        config
            .lanes
            .iter()
            .any(|lane| rest == format!("{}-{voyage}", lane.name))
    });
    if untracked_only && !gear_only && !landed_lane {
        let names: Vec<&str> = lines.iter().take(3).map(|l| l[2..].trim()).collect();
        return Err(format!("untracked files only: {}", names.join(", ")));
    }
    if untracked_only && landed_lane {
        let message = format!("gear: untracked files of {} at the landing", worktree.path);
        merge::git(
            dir,
            &["stash", "push", "--include-untracked", "-m", &message],
        )
        .map_err(|reason| format!("untracked files could not be stashed: {reason}"))?;
    }
    if !lines.is_empty() && !untracked_only {
        return Err("uncommitted changes".to_string());
    }
    let rev = worktree.branch.as_deref().unwrap_or("HEAD");
    if origin.is_local() {
        let own = format!("--exclude=refs/heads/{rev}");
        let count = merge::git(
            dir,
            &["rev-list", "--count", rev, "--not", &own, "--branches"],
        )?;
        if count.trim() != "0" {
            return Err("commits on no other branch".to_string());
        }
    } else {
        let count = merge::git(dir, &["rev-list", "--count", rev, "--not", "--remotes"])?;
        if count.trim() != "0" {
            return Err("unpushed commits".to_string());
        }
    }
    let mut remove = vec!["worktree", "remove"];
    if untracked_only {
        remove.push("--force");
    }
    remove.push(&worktree.path);
    merge::git(Path::new(repo), &remove)?;
    Ok(())
}

/// Whether the branch's tip is on the integration branch (M7.3): by ancestry,
/// or through the `Gear-Candidate`/`Gear-Source` trailer of a squash commit.
fn branch_on_integration(repo: &str, config: &ProjectConfig, integration: &str, tip: &str) -> bool {
    let integration = config.conventions.remote.short(integration);
    gear_app::base::landed_in(Path::new(repo), &integration, tip).unwrap_or(false)
        // By content too: a squash lands a branch's changes without its
        // commits (toylocal M-47: a direction branch whose files are on dev).
        || merge::content_on(Path::new(repo), tip, &integration)
}

/// The tip of a branch on the remote, if it is there (T-622); in local mode
/// the local branch's.
fn remote_branch_tip(repo: &str, remote: &Origin, branch: &str) -> Option<String> {
    let Some(remote) = remote.name() else {
        return Origin::Local.tip(Path::new(repo), branch);
    };
    let out = std::process::Command::new("git")
        .args([
            "ls-remote",
            "--heads",
            remote,
            &format!("refs/heads/{branch}"),
        ])
        .current_dir(repo)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
        .map(str::to_string)
}

/// Delete a branch on the remote: only one GEAR made from its own templates
/// ([`gear_app::base::gear_made_branch`]).
fn delete_remote_branch(
    repo: &str,
    config: &ProjectConfig,
    project: &str,
    branch: &str,
) -> Result<(), String> {
    if !gear_app::base::gear_made_branch(config, project, branch) {
        return Err(format!(
            "{branch} is not a branch GEAR made: GEAR never deletes it"
        ));
    }
    // Local mode: the local branch, guarded (never one checked out).
    let Some(remote) = config.conventions.remote.name() else {
        return gear_app::origin::delete_branch(Path::new(repo), branch);
    };
    merge::git(Path::new(repo), &["push", remote, "--delete", branch])?;
    Ok(())
}

/// The Herdr workspaces of the engine's session labelled `<project>-…`: the
/// homes GEAR opened for the project's seats (`prometheus-captain` stayed open
/// on a deleted folder after M4 landed). The agent status says whether the
/// workspace holds an agent.
fn project_workspaces(project: &str) -> Vec<ProjectWorkspace> {
    let Ok(out) = std::process::Command::new("herdr")
        .args(["workspace", "list"])
        .output()
    else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return Vec::new();
    };
    let prefix = format!("{project}-");
    value["result"]["workspaces"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|workspace| {
                    let label = workspace["label"].as_str()?;
                    let id = workspace["workspace_id"].as_str()?;
                    if !label.starts_with(&prefix) {
                        return None;
                    }
                    let holds_agent = workspace["agent_status"]
                        .as_str()
                        .is_some_and(|status| status != "unknown");
                    Some(ProjectWorkspace {
                        id: id.to_string(),
                        label: label.to_string(),
                        holds_agent,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The voyage a branch is the captain's seat branch of, read back through the
/// project's seat-branch template (`{project}/{seat}/{voyage}` by default):
/// `p/captain/M3.1` → `M3.1`. None for any other branch, and for a template
/// without `{voyage}` (one branch for every voyage).
fn upcoming_voyage(template: &str, project: &str, branch: &str) -> Option<String> {
    const MARK: &str = "\u{1}";
    if !template.contains("{voyage}") {
        return None;
    }
    let pattern = gear_model::branch::expand_seat(template, project, "captain", MARK);
    let (prefix, suffix) = pattern.split_once(MARK)?;
    let voyage = branch.strip_prefix(prefix)?.strip_suffix(suffix)?;
    (!voyage.is_empty() && !voyage.contains('/')).then(|| voyage.to_string())
}

/// The branches on the remote, named with their tip: a landed voyage keeps
/// none of those GEAR made, the captain's home included. Every branch is
/// listed, not only `<project>/…`: a project's templates may name no project
/// (`{lane}/t{n}`, toylocal M2), and `gear_made_branch` decides which are
/// GEAR's.
fn project_branches(repo: &str, remote: &Origin) -> Vec<ProjectBranch> {
    // Local mode: the local branches, in the same `<sha> <ref>` lines.
    let listed = match remote.name() {
        Some(remote) => std::process::Command::new("git")
            .args(["ls-remote", "--heads", remote])
            .current_dir(repo)
            .output(),
        None => std::process::Command::new("git")
            .args([
                "for-each-ref",
                "--format=%(objectname) %(refname)",
                "refs/heads/",
            ])
            .current_dir(repo)
            .output(),
    };
    let Ok(out) = listed else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let tip = parts.next()?;
            let reference = parts.next()?;
            let name = reference.strip_prefix("refs/heads/")?;
            Some(ProjectBranch {
                name: name.to_string(),
                tip: tip.to_string(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gear_herdr::fake::Call;
    use gear_model::{AttemptState, SeatRole, TaskState};
    use gear_store::{testing, AttemptRow, AttemptStep, NewMessage, TaskRow, VoyageRow};
    use std::process::Command;

    const NOW: Ts = 1_000;

    fn sh(dir: &Path, command: &str) -> String {
        let output = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{command}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn sh_ok(dir: &Path, command: &str) -> bool {
        Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success()
    }

    /// A landed voyage of a real repository: a bare origin, its checkout, the
    /// merge worktree Herdr has open, and one project with one done task and
    /// its landing order answered. `cap` sets the captain's seat branch.
    struct Landed {
        root: tempfile::TempDir,
        work: PathBuf,
        origin: PathBuf,
        store: Store,
        herdr: gear_herdr::fake::FakeHerdr,
        /// What the stub `herdr workspace list` answers: (id, label, agent
        /// status). Empty by default.
        workspaces: Vec<(String, String, String)>,
    }

    const CAP: &str = "p/captain/M1";

    fn config_text(repo: &Path) -> String {
        format!(
            r#"
[project]
id = "p"
herdr_session = "sess"
repo = "{}"

[quota]
lanes = 1
temps = 0

[captain]
pane = "w1:p1"
kind = "codex"
profile = "codex"

[[lanes]]
name = "hull"
duty = "everything"
owns = ["src/"]
kind = "pi"
profile = "pi"

[conventions]
integration = "dev"
gate = "true"
# The fixture's task branches sit under the project (`p/hull/t9`): only a
# branch made from a template is the reclaim's to delete.
task_branch = "{{project}}/{{lane}}/t{{n}}"
# The fixture names its own voyage folder and keeps today's merge commits;
# the squash is tested on its own.
voyage_dir = "voyages/{{milestone}}"
merge_method = "merge"
"#,
            repo.display()
        )
    }

    impl Landed {
        fn new(name: &str) -> Landed {
            let root = tempfile::tempdir().unwrap();
            let origin = root.path().join("origin.git");
            let work = root.path().join("work");
            let merge = root.path().join("merge");
            sh(
                root.path(),
                &format!("git init -q --bare {}", origin.display()),
            );
            sh(
                root.path(),
                &format!("git init -q -b dev {}", work.display()),
            );
            sh(&work, "git config user.email t@t && git config user.name t");
            sh(
                &work,
                "echo dev > README.md && git add README.md && git commit -q -m base",
            );
            sh(
                &work,
                &format!("git remote add origin {}", origin.display()),
            );
            sh(&work, "git push -q origin HEAD:refs/heads/dev");
            // T-622: the release branch, at the integration branch's tip.
            sh(&work, "git push -q origin HEAD:refs/heads/main");
            // The captain's seat branch: pushed at the landing's branch point.
            sh(
                &work,
                &format!(
                    "git checkout -q -b {CAP} && git push -q origin {CAP} && git checkout -q dev"
                ),
            );
            // The merge worktree, opened the way a merge opens it.
            sh(
                root.path(),
                &format!(
                    "git -C {} worktree add -q -b p/merge/M1 {} origin/dev",
                    work.display(),
                    merge.display()
                ),
            );
            let mut store = Store::open_in_memory().unwrap();
            store
                .write(|tx| {
                    testing::seed_project(tx, "p", "sess", NOW)?;
                    let mut project = tx.get_project("p")?.unwrap();
                    project.config_toml = config_text(&work);
                    tx.update_project(&project)?;
                    testing::seed_active_seat(
                        tx,
                        "p",
                        "captain",
                        SeatRole::Captain,
                        "w1:p1",
                        "codex",
                        NOW,
                    )?;
                    tx.upsert_voyage(&VoyageRow {
                        project: "p".into(),
                        milestone: "M1".into(),
                        title: format!("voyage {name}"),
                        done: Some("no red test on dev".into()),
                        bar: Some("FASTEST".into()),
                        eta: Some("4h".into()),
                        departure: Some(NOW),
                        departure_tasks: Some(1),
                        departure_estimate_min: Some(30),
                        updated: NOW,
                    })?;
                    tx.insert_task(&TaskRow {
                        repo: None,
                        base: None,
                        gate: None,
                        rework_estimate_min: None,
                        project: "p".into(),
                        id: "T-1".into(),
                        rank: 1,
                        state: TaskState::Done,
                        priority: "must".into(),
                        lane: Some("hull".into()),
                        milestone: Some("M1".into()),
                        required: false,
                        contract_version: 1,
                        deps: vec![],
                        followup_of: None,
                        wait_on: None,
                        wait_cond: None,
                        rework_note: None,
                        estimate_min: Some(30),
                        issue: None,
                        updated: NOW,
                    })?;
                    let land = tx.insert_message(&NewMessage {
                        project: "p".into(),
                        thread: "station:M1".into(),
                        task: None,
                        attempt: None,
                        sender: "engine".into(),
                        sender_gen: 0,
                        recipient: "p:captain".into(),
                        kind: MsgKind::System,
                        urgent: true,
                        body: "Voyage M1 is ready to land".into(),
                        reply_to: None,
                        needs_ack: false,
                        state: MsgState::Open,
                        created: NOW,
                        meta: None,
                    })?;
                    tx.set_meta("station:p:M1:land", &land.id)?;
                    tx.update_message_state(
                        "p",
                        &land.id,
                        MsgState::Resolved,
                        Some(&format!("station {}: land", land.id)),
                        None,
                        None,
                        NOW + 1,
                    )?;
                    Ok(())
                })
                .unwrap();
            let mut herdr = gear_herdr::fake::FakeHerdr::new();
            herdr.add_worktree("p/merge/M1", &merge.display().to_string(), "wt-merge:p1");
            Landed {
                root,
                work,
                origin,
                store,
                herdr,
                workspaces: Vec::new(),
            }
        }

        /// One records commit on the captain's branch, pushed.
        fn records(&self, path: &str, content: &str) {
            sh(
                &self.work,
                &format!(
                    "git checkout -q {CAP} && mkdir -p $(dirname {path}) && echo '{content}' > {path} && \
                     git add {path} && git commit -q -m 'records of M1' && git push -q origin {CAP} && \
                     git checkout -q dev"
                ),
            );
        }

        /// The captain's branch changes `README.md`'s only line; a later commit
        /// on the integration branch changes it again, so the merge conflicts.
        fn conflicting_records(&self) {
            sh(
                &self.work,
                &format!(
                    "git checkout -q {CAP} && mkdir -p voyages/M1 && echo records > voyages/M1/report.md && \
                     git add -A && git commit -q -m 'records of M1' && \
                     git push -q origin {CAP} && git checkout -q dev && \
                     mkdir -p voyages/M1 && echo later > voyages/M1/report.md && \
                     git add -A && git commit -q -m 'later on dev' && git push -q origin dev"
                ),
            );
        }

        /// The project's config with `integration` set to `branch`.
        fn set_integration(&mut self, branch: &str) {
            let text = config_text(&self.work).replace(
                "integration = \"dev\"",
                &format!("integration = \"{branch}\""),
            );
            self.store
                .write(|tx| {
                    let mut project = tx.get_project("p")?.unwrap();
                    project.config_toml = text;
                    tx.update_project(&project)?;
                    Ok(())
                })
                .unwrap();
        }

        /// The project's config with `merge_method` set to `method`.
        fn use_merge_method(&mut self, method: &str) {
            let text = config_text(&self.work).replace(
                "merge_method = \"merge\"",
                &format!("merge_method = \"{method}\""),
            );
            self.store
                .write(|tx| {
                    let mut project = tx.get_project("p")?.unwrap();
                    project.config_toml = text;
                    tx.update_project(&project)?;
                    Ok(())
                })
                .unwrap();
        }

        /// An accepted attempt of the voyage's only task: handed in and judged,
        /// and merged at `merged` when its work reached the integration branch.
        fn accepted(&mut self, merged: Option<Ts>) {
            self.store
                .write(|tx| {
                    tx.insert_attempt(&AttemptRow {
                        project: "p".into(),
                        task: "T-1".into(),
                        n: 1,
                        seat: "p:hull".into(),
                        generation: 1,
                        contract_version: 1,
                        adopted_version: 1,
                        pending_update: None,
                        state: AttemptState::Accepted,
                        candidate: Some("abc1234".into()),
                        report: Some("gear/voyages/M1/reports/T-1.md".into()),
                        safe_point: None,
                        started: NOW + 2,
                        updated: NOW + 2,
                        session_ref: None,
                        session_cli: None,
                        session_action: None,
                        sent_at: None,
                    })?;
                    tx.set_attempt_time("p", "T-1", 1, AttemptStep::HandedIn, NOW + 2)?;
                    tx.set_attempt_time("p", "T-1", 1, AttemptStep::Verdict, NOW + 3)?;
                    if let Some(merged) = merged {
                        tx.set_attempt_time("p", "T-1", 1, AttemptStep::Merged, merged)?;
                    }
                    Ok(())
                })
                .unwrap();
        }

        /// The merge-failed item of the voyage's only task, open, as the merge
        /// scan opens one. Returns its id.
        fn merge_failed(&mut self) -> String {
            self.store
                .write(|tx| {
                    Ok(tx
                        .insert_message(&NewMessage {
                            project: "p".into(),
                            thread: "merge-failed:T-1".into(),
                            task: Some("T-1".into()),
                            attempt: Some(1),
                            sender: "engine".into(),
                            sender_gen: 0,
                            recipient: "p:captain".into(),
                            kind: MsgKind::System,
                            urgent: true,
                            body: "the gate is red: T-1 did not land".into(),
                            reply_to: None,
                            needs_ack: false,
                            state: MsgState::Open,
                            created: NOW + 4,
                            meta: None,
                        })?
                        .id)
                })
                .unwrap()
        }

        /// The workspaces the stub `herdr workspace list` answers with.
        fn set_workspaces(&mut self, workspaces: &[(&str, &str, &str)]) {
            self.workspaces = workspaces
                .iter()
                .map(|(id, label, status)| (id.to_string(), label.to_string(), status.to_string()))
                .collect();
        }

        /// Run the reclaim with a `herdr` on PATH that answers `workspace
        /// list` with this fixture's workspaces. The finished tests run in
        /// parallel in one process, so PATH is process-wide: the call holds a
        /// lock and restores it, and each fixture writes its own stub (T-706:
        /// a test saw another's `p-captain-m2` and named it).
        fn reclaim(&mut self, now: Ts) -> Option<&'static str> {
            static PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _guard = PATH_LOCK.lock().unwrap_or_else(|error| error.into_inner());
            let bin = self.root.path().join("bin-herdr");
            std::fs::create_dir_all(&bin).unwrap();
            let list: Vec<serde_json::Value> = self
                .workspaces
                .iter()
                .map(|(id, label, status)| {
                    serde_json::json!({
                        "workspace_id": id,
                        "label": label,
                        "agent_status": status,
                    })
                })
                .collect();
            let json = serde_json::json!({"result": {"workspaces": list}}).to_string();
            let script = bin.join("herdr");
            std::fs::write(&script, format!("#!/bin/sh\nprintf '%s' '{json}'\n")).unwrap();
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let old = std::env::var_os("PATH").unwrap_or_default();
            std::env::set_var(
                "PATH",
                format!("{}:{}", bin.display(), old.to_string_lossy()),
            );
            let out = reclaim(&mut self.store, &mut self.herdr, "p", now).unwrap();
            std::env::set_var("PATH", old);
            out
        }

        /// The records step alone, without the reclaim's worktree removal.
        fn merge_records(&mut self, now: Ts) -> Option<&'static str> {
            let config = self
                .store
                .read(|tx| {
                    let row = tx.get_project("p")?.unwrap();
                    Ok(gear_app::config::parse_row(&row).unwrap())
                })
                .unwrap();
            merge_records(&mut self.store, &mut self.herdr, "p", &config, "M1", now).unwrap()
        }

        /// The subjects on the integration branch, newest first.
        fn dev_log(&self) -> String {
            sh(
                &self.root.path(),
                &format!("git -C {} log --format=%s dev", self.origin.display()),
            )
        }

        /// The branches origin still has.
        fn origin_branches(&self) -> String {
            sh(
                &self.root.path(),
                &format!(
                    "git -C {} for-each-ref --format='%(refname:short)' refs/heads",
                    self.origin.display()
                ),
            )
        }

        fn local_branch(&self, branch: &str) -> bool {
            sh_ok(
                &self.work,
                &format!("git rev-parse --verify --quiet {branch}"),
            )
        }

        fn meta(&mut self, key: &str) -> Option<String> {
            self.store.read(|tx| tx.get_meta(key)).unwrap()
        }

        fn items(&mut self, thread: &str) -> Vec<gear_store::MessageRow> {
            self.store
                .read(|tx| tx.thread_messages("p", thread))
                .unwrap()
        }
    }

    /// T-585: a captain branch with one records commit is merged into the
    /// integration branch under `records: <project> <milestone>` and deleted
    /// on the remote and locally; the landing's records step is done once.
    #[test]
    fn a_landing_merges_the_captains_records_and_deletes_the_branch() {
        let mut landed = Landed::new("merged");
        landed.records("voyages/M1/report.md", "the voyage report");
        let tip = sh(
            &landed.root.path(),
            &format!("git -C {} rev-parse {CAP}", landed.origin.display()),
        );

        let changed = landed.reclaim(NOW + 600);

        assert!(changed.is_some(), "the records step wrote something");
        let log = landed.dev_log();
        assert_eq!(log.lines().next(), Some("records: p M1"), "{log}");
        assert!(log.contains("records of M1"), "{log}");
        assert_eq!(
            sh(
                &landed.root.path(),
                &format!(
                    "git -C {} show dev:voyages/M1/report.md",
                    landed.origin.display()
                )
            ),
            "the voyage report"
        );
        assert!(
            !landed.origin_branches().contains(CAP),
            "the branch is gone from the remote: {}",
            landed.origin_branches()
        );
        assert!(!landed.local_branch(CAP), "and locally");
        assert_eq!(
            landed.meta(&records_key("p", "M1")).as_deref(),
            Some(tip.trim()),
            "the landing's records step remembers the tip it merged"
        );
        assert!(
            landed.items(&records_thread("M1")).is_empty(),
            "nothing to tell the captain"
        );
    }

    /// Local mode (`remote = ""`): the landing merges the captain's local
    /// records branch and moves the local integration branch with the guarded
    /// update. The remote is never touched, and one item names the branch,
    /// its commit and the push only a person makes.
    #[test]
    fn a_local_mode_landing_moves_the_local_integration_branch_and_names_the_push() {
        let mut landed = Landed::new("local");
        landed
            .store
            .write(|tx| {
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = project
                    .config_toml
                    .replace("[conventions]\n", "[conventions]\nremote = \"\"\n");
                tx.update_project(&project)
            })
            .unwrap();
        // The records commit stays on the local seat branch, and the person's
        // checkout stands on nothing GEAR moves.
        sh(
            &landed.work,
            &format!(
                "git checkout -q {CAP} && mkdir -p voyages/M1 && echo report > voyages/M1/report.md && \
                 git add -A && git commit -q -m 'records of M1' && git checkout -q --detach dev"
            ),
        );

        landed.reclaim(NOW + 600);

        let log = sh(&landed.work, "git log --format=%s refs/heads/dev");
        assert_eq!(log.lines().next(), Some("records: p M1"), "{log}");
        assert_eq!(landed.dev_log(), "base", "the remote is untouched");
        assert!(!landed.local_branch(CAP), "the records branch is closed");
        let sha = sh(&landed.work, "git rev-parse refs/heads/dev");
        let items = landed.items(&local_landing_thread("M1"));
        assert_eq!(items.len(), 1, "{items:?}");
        let body = &items[0].body;
        assert!(body.contains("the local branch dev"), "{body}");
        assert!(body.contains(&sha.trim()[..10]), "{body}");
        assert!(body.contains(" push origin dev`"), "{body}");
    }

    /// T-699: the records branch carries the voyage's records only. A code
    /// file is refused before anything is merged or deleted, and the item
    /// names it.
    #[test]
    fn a_records_branch_changing_a_code_file_is_refused() {
        let mut landed = Landed::new("outside");
        landed.records("src/main.rs", "fn main() {}");

        landed.reclaim(NOW + 600);

        let items = landed.items(&records_thread("M1"));
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].state, MsgState::Open, "{items:?}");
        let body = &items[0].body;
        assert!(body.contains("src/main.rs"), "the file is named: {body}");
        assert!(
            body.contains("outside voyages/M1"),
            "the voyage folder is named: {body}"
        );
        assert!(
            body.contains("move them to a task"),
            "the captain is told what to do: {body}"
        );
        assert!(
            landed.origin_branches().contains(CAP),
            "nothing is deleted: {}",
            landed.origin_branches()
        );
        assert!(landed.local_branch(CAP), "not even locally");
        assert!(
            !landed.dev_log().contains("records: p M1"),
            "nothing landed: {}",
            landed.dev_log()
        );
        assert_eq!(landed.meta(&records_key("p", "M1")), None);
    }

    /// T-699: in squash mode the records land as one commit on the integration
    /// tip, never a merge commit.
    #[test]
    fn a_squashed_records_landing_is_one_commit() {
        let mut landed = Landed::new("squash");
        landed.records("voyages/M1/report.md", "the voyage report");
        landed.use_merge_method("squash");

        landed.reclaim(NOW + 600);

        let log = landed.dev_log();
        assert_eq!(log.lines().next(), Some("records: p M1"), "{log}");
        let parents = sh(
            &landed.root.path(),
            &format!(
                "git -C {} rev-list --parents -n 1 dev",
                landed.origin.display()
            ),
        );
        assert_eq!(
            parents.split_whitespace().count(),
            2,
            "one parent: no merge commit ({parents})"
        );
        assert_eq!(
            sh(
                &landed.root.path(),
                &format!(
                    "git -C {} show dev:voyages/M1/report.md",
                    landed.origin.display()
                )
            ),
            "the voyage report"
        );
        assert!(
            !landed.origin_branches().contains(CAP),
            "the branch is gone: {}",
            landed.origin_branches()
        );
    }

    /// Accepted work of an old voyage that never got a merge time does not
    /// hold the reclaim of a landing (GEAR M6.3: 34 tasks of M1-M3 from before
    /// merges were timed kept the reclaim from ever running).
    #[test]
    fn an_old_voyages_untimed_work_does_not_hold_the_reclaim() {
        let mut landed = Landed::new("old-untimed");
        landed
            .store
            .write(|tx| {
                let mut voyage = tx.get_voyage("p", "M1")?.unwrap();
                voyage.milestone = "M0".into();
                // An old voyage: it departed the day before M1.
                voyage.departure = Some(NOW - 86_400);
                tx.upsert_voyage(&voyage)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.id = "T-0".into();
                task.milestone = Some("M0".into());
                tx.insert_task(&task)?;
                tx.insert_attempt(&gear_store::AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-0".into(),
                    n: 1,
                    seat: "p:hull".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: gear_model::AttemptState::Accepted,
                    candidate: Some("abc1234".into()),
                    report: None,
                    safe_point: None,
                    started: NOW - 86_400,
                    updated: NOW - 86_400,
                })
            })
            .unwrap();
        assert!(
            landed
                .store
                .read(|tx| tx.unmerged_done_tasks("p"))
                .unwrap()
                .iter()
                .any(|(task, _)| task == "T-0"),
            "the old task is accepted and has no merge time"
        );
        landed.records("voyages/M1/report.md", "the voyage report");

        assert!(landed.reclaim(NOW + 600).is_some(), "the reclaim ran");
    }

    /// A later voyage that departed and is not landed holds the reclaim of an
    /// earlier landing, even with every task done (GEAR M7).
    #[test]
    fn a_later_voyage_not_landed_holds_the_earlier_landings_reclaim() {
        let mut landed = Landed::new("later");
        landed
            .store
            .write(|tx| {
                tx.upsert_voyage(&VoyageRow {
                    project: "p".into(),
                    milestone: "M2".into(),
                    title: "voyage M2".into(),
                    done: Some("more".into()),
                    bar: Some("FASTEST".into()),
                    eta: Some("4h".into()),
                    departure: Some(NOW + 100),
                    departure_tasks: Some(1),
                    departure_estimate_min: Some(30),
                    updated: NOW + 100,
                })?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.id = "T-2".into();
                task.milestone = Some("M2".into());
                tx.insert_task(&task)
            })
            .unwrap();

        assert_eq!(landed.reclaim(NOW + 600), None);
        assert!(
            landed.items(RECLAIM_THREAD).is_empty(),
            "M1's landing reclaims nothing while M2 is not landed"
        );
    }

    /// Lawrence M-2179: the reclaim item of a landing closes once the next
    /// voyage departs, since the branches it names are that voyage's again.
    #[test]
    fn the_landings_open_item_closes_when_the_next_voyage_departs() {
        let mut landed = Landed::new("departed");
        sh(
            &landed.work,
            "git checkout -q -b p/hull/t9 dev && echo extra > extra.txt && git add extra.txt && \
             git commit -q -m extra && git push -q origin p/hull/t9 && git checkout -q dev",
        );
        landed.reclaim(NOW + 600);
        let item = landed
            .items(RECLAIM_THREAD)
            .into_iter()
            .next()
            .expect("the landing names its leftover");
        assert_eq!(item.state, MsgState::Open);

        landed
            .store
            .write(|tx| {
                tx.upsert_voyage(&VoyageRow {
                    project: "p".into(),
                    milestone: "M2".into(),
                    title: "voyage M2".into(),
                    done: Some("more".into()),
                    bar: Some("FASTEST".into()),
                    eta: Some("4h".into()),
                    departure: Some(NOW + 700),
                    departure_tasks: Some(1),
                    departure_estimate_min: Some(30),
                    updated: NOW + 700,
                })?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.id = "T-2".into();
                task.milestone = Some("M2".into());
                task.state = TaskState::Ready;
                tx.insert_task(&task)
            })
            .unwrap();

        assert_eq!(landed.reclaim(NOW + 1200), Some("closed"));
        let items = landed.items(RECLAIM_THREAD);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].state, MsgState::Resolved, "{items:?}");
        assert_eq!(landed.reclaim(NOW + 1800), None, "closed once");
    }

    /// The project's release branch is never named as a leftover of a landed
    /// voyage; a voyage's own branch still is.
    #[test]
    fn the_reclaim_never_names_the_projects_release_branch() {
        let mut landed = Landed::new("long-lived");
        landed
            .store
            .write(|tx| {
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = project.config_toml.replace(
                    "integration = \"dev\"\n",
                    "integration = \"dev\"\nrelease = \"p/main\"\n",
                );
                tx.update_project(&project)
            })
            .unwrap();
        sh(
            &landed.root.path(),
            &format!("git -C {} branch p/main dev", landed.origin.display()),
        );
        // p/hull/t9 has an extra commit: not on the integration branch, so it
        // is named (T-618).
        sh(
            &landed.work,
            "git checkout -q -b p/hull/t9 dev && echo extra > extra.txt && git add extra.txt && \
             git commit -q -m extra && git push -q origin p/hull/t9 && git checkout -q dev",
        );

        landed.reclaim(NOW + 600);

        let item = landed
            .items(RECLAIM_THREAD)
            .into_iter()
            .next()
            .expect("the reclaim names what is left");
        assert!(item.body.contains("branch p/hull/t9"), "{}", item.body);
        assert!(!item.body.contains("branch p/main"), "{}", item.body);
    }

    /// Lawrence M-2176: the captain's seat branch of a voyage that has not
    /// departed holds the next voyage's design; the sweep keeps it and its
    /// worktree, and does not name them. A voyage that departed keeps no seat
    /// branch, and the read-back matches only the seat-branch template.
    #[test]
    fn the_next_voyages_seat_branch_and_worktree_outlive_the_landing() {
        let mut landed = Landed::new("upcoming");
        let next = landed.root.path().join("p-captain-m1-1");
        sh(
            &landed.work,
            &format!(
                "git checkout -q -b p/captain/M1.1 dev && echo design > design.md && git add design.md && \
                 git commit -q -m design && git push -q origin p/captain/M1.1 && git checkout -q dev && \
                 git worktree add -q {} p/captain/M1.1",
                next.display()
            ),
        );

        landed.reclaim(NOW + 600);

        assert!(
            landed.origin_branches().contains("p/captain/M1.1"),
            "the next voyage's seat branch stays: {}",
            landed.origin_branches()
        );
        assert!(next.exists(), "its worktree stays");
        let named: Vec<String> = landed
            .items(RECLAIM_THREAD)
            .into_iter()
            .map(|item| item.body)
            .collect();
        assert!(
            named
                .iter()
                .all(|body| !body.contains("M1.1") && !body.contains("p-captain-m1-1")),
            "{named:?}"
        );
        let template = "{project}/{seat}/{voyage}";
        assert_eq!(
            upcoming_voyage(template, "p", "p/captain/M1.1").as_deref(),
            Some("M1.1")
        );
        assert_eq!(upcoming_voyage(template, "p", "p/hull/t9"), None);
        assert_eq!(upcoming_voyage(template, "p", "p/captain/M1/x"), None);
        assert_eq!(
            upcoming_voyage("{project}/{seat}/M2", "p", "p/captain/M2"),
            None
        );
    }

    /// T-585: a conflicting branch opens one item on thread `records:M1`,
    /// naming the branch and the git error, and nothing is deleted.
    #[test]
    fn a_conflicting_records_branch_opens_the_captains_item_and_stays() {
        let mut landed = Landed::new("conflict");
        landed.conflicting_records();

        landed.reclaim(NOW + 600);

        let items = landed.items(&records_thread("M1"));
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].state, MsgState::Open, "{items:?}");
        assert!(items[0].urgent, "a landing that kept its records is urgent");
        let body = &items[0].body;
        assert!(body.contains(CAP), "{body}");
        assert!(
            body.contains("CONFLICT") || body.contains("conflict"),
            "the git error is named: {body}"
        );
        assert!(
            landed.origin_branches().contains(CAP),
            "nothing is deleted: {}",
            landed.origin_branches()
        );
        assert!(landed.local_branch(CAP), "not even locally");
        assert!(
            !landed.dev_log().contains("records: p M1"),
            "nothing landed"
        );
        assert_eq!(landed.meta(&records_key("p", "M1")), None);
    }

    /// T-710: a landing whose seat branch is missing names the captain
    /// branches the remote does have, and merges nothing.
    #[test]
    fn a_missing_seat_branch_names_the_captain_branches_the_remote_has() {
        let mut landed = Landed::new("missing-seat");
        sh(
            &landed.root.path(),
            &format!("git -C {} branch -D {CAP}", landed.origin.display()),
        );
        sh(
            &landed.root.path(),
            &format!("git -C {} branch p/captain/M0 dev", landed.origin.display()),
        );

        landed.reclaim(NOW + 600);

        let items = landed.items(&records_thread("M1"));
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].state, MsgState::Open, "{items:?}");
        assert!(items[0].urgent, "{items:?}");
        let body = &items[0].body;
        assert!(body.contains("no branch p/captain/M1 on origin"), "{body}");
        assert!(body.contains("p/captain/M0"), "the branch is named: {body}");
        assert!(
            body.contains("push this voyage's records to p/captain/M1"),
            "{body}"
        );
        assert!(
            !landed.dev_log().contains("records: p M1"),
            "nothing is merged: {}",
            landed.dev_log()
        );
    }

    /// T-710: with no captain branch at all the landing resolves as before.
    #[test]
    fn a_landing_with_no_captain_branch_at_all_resolves_as_before() {
        let mut landed = Landed::new("no-captain");
        sh(
            &landed.root.path(),
            &format!("git -C {} branch -D {CAP}", landed.origin.display()),
        );

        landed.reclaim(NOW + 600);

        assert!(
            landed.items(&records_thread("M1")).is_empty(),
            "{:?}",
            landed.items(&records_thread("M1"))
        );
        assert!(!landed.dev_log().contains("records: p M1"));
    }

    /// T-585: a branch the integration branch already holds is only deleted.
    #[test]
    fn a_records_branch_already_on_the_integration_branch_is_only_deleted() {
        let mut landed = Landed::new("empty");
        landed.records("voyages/M1/report.md", "the voyage report");
        let tip = sh(
            &landed.root.path(),
            &format!("git -C {} rev-parse {CAP}", landed.origin.display()),
        );
        // The captain's commit reaches dev some other way (a fast-forward).
        sh(
            &landed.work,
            &format!("git merge -q --ff-only {CAP} && git push -q origin dev"),
        );

        landed.reclaim(NOW + 600);

        assert!(
            !landed.origin_branches().contains(CAP),
            "the branch is deleted on the remote: {}",
            landed.origin_branches()
        );
        assert!(!landed.local_branch(CAP), "and locally");
        assert!(
            !landed.dev_log().contains("records: p M1"),
            "nothing was merged: {}",
            landed.dev_log()
        );
        assert_eq!(
            landed.meta(&records_key("p", "M1")).as_deref(),
            Some(tip.trim())
        );
    }

    /// T-585: a push the remote refuses opens the item and deletes nothing.
    #[test]
    fn a_records_push_the_remote_refuses_opens_the_item_and_deletes_nothing() {
        let mut landed = Landed::new("push-fails");
        landed.records("voyages/M1/report.md", "the voyage report");
        sh(
            &landed.root.path(),
            &format!(
                "printf '#!/bin/sh\\nexit 1\\n' > {}/hooks/pre-receive && chmod +x {}/hooks/pre-receive",
                landed.origin.display(),
                landed.origin.display()
            ),
        );

        landed.reclaim(NOW + 600);

        let items = landed.items(&records_thread("M1"));
        assert_eq!(items.len(), 1, "{items:?}");
        let body = &items[0].body;
        assert!(body.contains(CAP), "{body}");
        assert!(body.contains("push"), "the git error is named: {body}");
        assert!(
            landed.origin_branches().contains(CAP),
            "nothing is deleted: {}",
            landed.origin_branches()
        );
        assert!(landed.local_branch(CAP));
        assert!(
            !landed.dev_log().contains("records: p M1"),
            "nothing landed"
        );
        assert_eq!(landed.meta(&records_key("p", "M1")), None);
    }

    /// Lawrence M4.1, 2026-11-16: the integration branch the config names is
    /// not on the remote. The records go into no local copy of it: one item
    /// names the branch and the config key, and nothing is deleted.
    #[test]
    fn records_are_not_merged_into_an_integration_branch_missing_on_the_remote() {
        let mut landed = Landed::new("noint");
        landed.records("voyages/M1/report.md", "the voyage report");
        sh(
            &landed.root.path(),
            &format!(
                "git -C {} update-ref -d refs/heads/dev",
                landed.origin.display()
            ),
        );

        landed.merge_records(NOW + 600);

        let items = landed.items(&records_thread("M1"));
        assert_eq!(items.len(), 1, "{items:?}");
        let body = &items[0].body;
        assert!(body.contains("[conventions].integration"), "{body}");
        assert!(body.contains("not on origin"), "{body}");
        assert!(
            landed.origin_branches().contains(CAP),
            "nothing is deleted: {}",
            landed.origin_branches()
        );
        assert_eq!(landed.meta(&records_key("p", "M1")), None);
    }

    /// T-585: the records step is done once per landing — a second scan writes
    /// nothing.
    #[test]
    fn a_second_scan_does_not_merge_the_records_again() {
        let mut landed = Landed::new("twice");
        landed.records("voyages/M1/report.md", "the voyage report");

        assert!(landed.reclaim(NOW + 600).is_some());
        let after = landed.dev_log();
        let branches = landed.origin_branches();

        assert_eq!(landed.reclaim(NOW + 2 * RECLAIM_EVERY_S), None);
        assert_eq!(landed.dev_log(), after, "no second merge commit");
        assert_eq!(landed.origin_branches(), branches);
    }

    /// Selina M2.1: after the records merged and GEAR deleted the branch, the
    /// next voyage's captain branch appeared on the remote. A later scan reads
    /// the deleted branch as merged, not as a push the captain owes.
    #[test]
    fn merged_records_are_not_asked_for_again_once_the_branch_is_gone() {
        let mut landed = Landed::new("gone");
        landed.records("voyages/M1/report.md", "the voyage report");
        assert!(landed.merge_records(NOW + 600).is_some());
        assert!(!landed.origin_branches().contains(CAP));
        sh(
            &landed.root.path(),
            &format!("git -C {} branch p/captain/M2 dev", landed.origin.display()),
        );

        assert_eq!(landed.merge_records(NOW + 900), None);

        let open: Vec<_> = landed
            .items(&records_thread("M1"))
            .into_iter()
            .filter(|item| item.state == MsgState::Open)
            .collect();
        assert!(open.is_empty(), "{open:?}");
    }

    /// T-619: a records commit pushed after the landing is merged on a later
    /// scan and the branch deleted; no new commit, nothing happens. The merge
    /// worktree is left in place (the records step alone, not the reclaim).
    #[test]
    fn a_new_records_commit_after_the_landing_is_merged_on_a_later_scan() {
        let mut landed = Landed::new("again");
        landed.records("voyages/M1/report.md", "the voyage report");
        let first_tip = sh(
            &landed.root.path(),
            &format!("git -C {} rev-parse {CAP}", landed.origin.display()),
        );
        assert!(landed.merge_records(NOW + 600).is_some());
        assert_eq!(
            landed.meta(&records_key("p", "M1")).as_deref(),
            Some(first_tip.trim())
        );
        // A records apply after the landing rewrites the plan on the captain's
        // branch: a new commit appears on the remote.
        sh(
            &landed.work,
            &format!(
                "git checkout -q -b {CAP} origin/dev && echo more > voyages/M1/plan.md && \
                 git add voyages/M1/plan.md && git commit -q -m 'more records' && \
                 git push -q origin {CAP} && git checkout -q dev"
            ),
        );
        let second_tip = sh(
            &landed.root.path(),
            &format!("git -C {} rev-parse {CAP}", landed.origin.display()),
        );
        assert!(landed.merge_records(NOW + 900).is_some());
        assert!(
            landed.dev_log().contains("more records"),
            "{}",
            landed.dev_log()
        );
        assert_eq!(
            landed.meta(&records_key("p", "M1")).as_deref(),
            Some(second_tip.trim())
        );
        assert!(!landed.origin_branches().contains(CAP));
        // No new commit: nothing happens.
        let after = landed.dev_log();
        assert_eq!(landed.merge_records(NOW + 1200), None);
        assert_eq!(landed.dev_log(), after, "no third merge commit");
    }

    /// T-619: a merge worktree the reclaim removed (T-618) is dropped from
    /// Herdr and opened again the same way before the records merge.
    #[test]
    fn a_removed_merge_worktree_is_reopened_before_the_records_merge() {
        let mut landed = Landed::new("reopen");
        landed.records("voyages/M1/report.md", "the voyage report");
        // The reclaim removed the merge worktree: its directory is gone.
        std::fs::remove_dir_all(landed.root.path().join("merge")).unwrap();
        landed.merge_records(NOW + 600);
        let calls = landed.herdr.calls.clone();
        let removed = calls.iter().position(
            |call| matches!(call, Call::WorktreeRemove { workspace } if workspace == "wt-p-merge-M1"),
        );
        let created = calls.iter().position(
            |call| matches!(call, Call::WorktreeCreate { branch, .. } if branch == "p/merge/M1"),
        );
        assert!(removed.is_some(), "{calls:?}");
        assert!(created.is_some(), "{calls:?}");
        assert!(removed < created, "remove before create: {calls:?}");
    }

    /// T-595: a voyage whose every task is Done but whose accepted work has not
    /// merged is not finished: its merge-failed item stays open for the captain
    /// (GEAR M6.2: T-584's merge failed its gate, and the sweep closed both
    /// items as "voyage M6.2 is finished" — nothing would ever merge it).
    #[test]
    fn a_voyage_with_accepted_work_not_merged_is_not_finished() {
        let mut landed = Landed::new("unmerged");
        landed.accepted(None);
        let item = landed.merge_failed();

        let closed = close(&mut landed.store, "p", NOW + 600).unwrap();

        assert!(closed.is_empty(), "nothing closes: {closed:?}");
        let items = landed.items("merge-failed:T-1");
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].id, item);
        assert_eq!(items[0].state, MsgState::Open, "the merge is still work");
    }

    /// T-595: once that attempt has a merge time the voyage is finished, and the
    /// sweep closes the item as it did before.
    #[test]
    fn a_voyage_whose_accepted_work_merged_is_finished_and_its_item_closes() {
        let mut landed = Landed::new("merged-work");
        landed.accepted(Some(NOW + 5));
        let item = landed.merge_failed();

        let closed = close(&mut landed.store, "p", NOW + 600).unwrap();

        assert_eq!(closed, vec![item.clone()]);
        let items = landed.items("merge-failed:T-1");
        assert_eq!(items[0].state, MsgState::Resolved, "{items:?}");
        assert_eq!(
            items[0].result.as_deref(),
            Some(reason("M1").as_str()),
            "{items:?}"
        );
    }

    /// T-618: a clean worktree whose branch is on the remote is removed by
    /// GEAR and not named.
    #[test]
    fn a_clean_pushed_worktree_is_removed_and_not_named() {
        let mut landed = Landed::new("clean");
        let merge = landed.root.path().join("merge");
        assert!(merge.exists(), "the merge worktree is there");
        landed.reclaim(NOW + 600);
        assert!(!merge.exists(), "the clean pushed worktree is removed");
        let items = landed.items(RECLAIM_THREAD);
        assert!(
            items.iter().all(|item| !item.body.contains("worktree")),
            "the removed worktree is not named: {items:?}"
        );
    }

    /// T-618: a dirty worktree is named with "uncommitted changes" and kept.
    #[test]
    fn a_dirty_worktree_is_named_with_uncommitted_changes_and_kept() {
        let mut landed = Landed::new("dirty");
        let merge = landed.root.path().join("merge");
        std::fs::write(merge.join("dirty.txt"), "x").unwrap();
        // Staged: a change git tracks (untracked files alone do not keep the
        // merge worktree).
        sh(&merge, "git add dirty.txt");
        landed.reclaim(NOW + 600);
        assert!(merge.exists(), "the dirty worktree is kept");
        let item = landed
            .items(RECLAIM_THREAD)
            .into_iter()
            .next()
            .expect("the reclaim names the dirty worktree");
        assert!(item.body.contains("worktree"), "{}", item.body);
        assert!(item.body.contains("uncommitted changes"), "{}", item.body);
    }

    /// toylocal M-47: what a gate leaves untracked does not keep the merge
    /// worktree, which only the engine's gate writes in.
    #[test]
    fn untracked_files_alone_do_not_keep_the_merge_worktree() {
        let mut landed = Landed::new("untracked");
        let merge = landed.root.path().join("merge");
        let branch = sh(&merge, "git rev-parse --abbrev-ref HEAD");
        assert!(branch.trim().starts_with("p/merge/"), "{branch}");
        std::fs::create_dir_all(merge.join("__pycache__")).unwrap();
        std::fs::write(merge.join("__pycache__/calc.pyc"), "x").unwrap();
        landed.reclaim(NOW + 600);
        assert!(!merge.exists(), "the merge worktree is removed");
        let items = landed.items(RECLAIM_THREAD);
        assert!(
            items.iter().all(|item| !item.body.contains("worktree")),
            "{items:?}"
        );
    }

    /// toylocal M2: a lane worktree holding only untracked files is removed
    /// at the landing; its files are kept in a stash named for it.
    #[test]
    fn a_lane_worktree_with_untracked_files_only_is_stashed_and_removed() {
        let mut landed = Landed::new("lane-untracked");
        let lane = landed.root.path().join("p-hull-m1");
        sh(
            &landed.work,
            &format!(
                "git worktree add -q -b lane-t9 {} origin/dev",
                lane.display()
            ),
        );
        std::fs::create_dir_all(lane.join("__pycache__")).unwrap();
        std::fs::write(lane.join("__pycache__/calc.pyc"), "x").unwrap();
        landed.reclaim(NOW + 600);
        assert!(!lane.exists(), "the lane worktree is removed");
        let stashes = sh(&landed.work, "git stash list");
        assert!(
            stashes.contains("gear: untracked files of") && stashes.contains("p-hull-m1"),
            "{stashes}"
        );
    }

    /// toylocal M2: a task branch from a template that names no project
    /// (`{lane}/t{n}`), all on the integration branch, is deleted too.
    #[test]
    fn a_task_branch_without_the_project_in_its_name_is_deleted() {
        let mut landed = Landed::new("no-project-prefix");
        landed
            .store
            .write(|tx| {
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = project.config_toml.replace(
                    "task_branch = \"{project}/{lane}/t{n}\"",
                    "task_branch = \"{lane}/t{n}\"",
                );
                tx.update_project(&project)
            })
            .unwrap();
        sh(&landed.work, "git push -q origin dev:refs/heads/hull/t9");
        landed.reclaim(NOW + 600);
        assert!(
            !landed.origin_branches().lines().any(|b| b == "hull/t9"),
            "{}",
            landed.origin_branches()
        );
    }

    /// T-622: the integration branch is deleted when its tip is on the release
    /// branch (everything it holds is released), and kept when it holds
    /// unreleased work.
    #[test]
    fn the_reclaim_never_deletes_or_names_an_integration_branch() {
        // A shared integration branch (`dev`, other projects' too) is never
        // deleted, even when everything on it is on main.
        let mut landed = Landed::new("shared-integration");
        sh(&landed.work, "git push -q origin dev:refs/heads/main");
        landed.reclaim(NOW + 600);
        let branches = landed.origin_branches();
        assert!(
            branches.lines().any(|branch| branch == "dev"),
            "a shared integration branch is kept: {branches}"
        );

        // The project's own `p/dev`, everything on main: it stays too — an
        // integration branch carries open pull requests and people's work
        // (MissHerAI 2026-11-17: `selina/dev` was deleted with its PRs).
        let mut landed = Landed::new("integration-on-release");
        sh(
            &landed.work,
            "git push -q origin dev:refs/heads/main dev:refs/heads/p/dev",
        );
        landed
            .store
            .write(|tx| {
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = project
                    .config_toml
                    .replace("integration = \"dev\"", "integration = \"p/dev\"");
                tx.update_project(&project)
            })
            .unwrap();
        landed.reclaim(NOW + 600);
        let branches = landed.origin_branches();
        assert!(
            branches.lines().any(|branch| branch == "p/dev"),
            "the project's own integration branch is kept: {branches}"
        );

        // A commit on dev that main does not have: the branch holds
        // unreleased work and stays, unnamed.
        let mut landed = Landed::new("integration-extra");
        sh(&landed.work, "git push -q origin dev:refs/heads/main");
        sh(
            &landed.work,
            "echo extra > extra.txt && git add extra.txt && \
             git commit -q -m extra && git push -q origin dev",
        );
        landed.reclaim(NOW + 600);
        let branches = landed.origin_branches();
        assert!(
            branches.lines().any(|branch| branch == "dev"),
            "the integration branch with unreleased work is kept: {branches}"
        );
        // The release is the user's: the kept branch is never named, so no
        // item asks the captain to merge it into main or delete it.
        assert!(
            landed
                .items(RECLAIM_THREAD)
                .iter()
                .all(|item| !item.body.contains("branch dev")),
            "the integration branch is never named"
        );
    }

    /// MissHerAI 2026-11-17: the registered config named `dev` while the
    /// project worked on `selina/dev`, and the reclaim deleted `selina/dev`
    /// with its open pull requests. A branch under the project that no GEAR
    /// template made is people's: neither deleted nor named.
    #[test]
    fn a_project_branch_gear_did_not_make_is_kept_and_not_named() {
        let mut landed = Landed::new("people-branch");
        sh(
            &landed.work,
            "git push -q origin dev:refs/heads/p/dev dev:refs/heads/p/docs/flow",
        );

        landed.reclaim(NOW + 600);

        let branches = landed.origin_branches();
        for kept in ["p/dev", "p/docs/flow"] {
            assert!(
                branches.lines().any(|branch| branch == kept),
                "{kept}: {branches}"
            );
            assert!(
                landed
                    .items(RECLAIM_THREAD)
                    .iter()
                    .all(|item| !item.body.contains(&format!("branch {kept}"))),
                "{kept} is not named"
            );
        }
    }

    /// M7.3: a leftover task branch whose work was squashed onto the
    /// integration branch counts as on it — the squash commit names it by
    /// `Gear-Candidate` — and is deleted.
    #[test]
    fn a_task_branch_squashed_onto_the_integration_branch_is_deleted() {
        let mut landed = Landed::new("squashed-branch");
        sh(
            &landed.work,
            "git checkout -q -b p/hull/t9 dev && echo work > work.txt && git add work.txt && \
             git commit -q -m 'the work' && git push -q origin p/hull/t9 && git checkout -q dev",
        );
        let sha = sh(
            &landed.root.path(),
            &format!("git -C {} rev-parse p/hull/t9", landed.origin.display()),
        );
        sh(
            &landed.work,
            &format!(
                "git commit -q --allow-empty -m 'T-9: the goal\n\nGear-Candidate: {sha}' && \
                 git push -q origin dev"
            ),
        );

        landed.reclaim(NOW + 600);

        let branches = landed.origin_branches();
        assert!(
            !branches.lines().any(|branch| branch == "p/hull/t9"),
            "the squashed branch is deleted: {branches}"
        );
    }

    /// An integration branch squashed onto the release branch by a pull
    /// request is kept: the reclaim never deletes an integration branch.
    #[test]
    fn an_integration_branch_squashed_onto_release_is_kept() {
        let mut landed = Landed::new("squashed-integration");
        sh(
            &landed.work,
            "git checkout -q -b p/dev dev && echo work > work.txt && git add work.txt && \
             git commit -q -m 'the work' && git push -q origin p/dev",
        );
        // The same content reaches main by a squash (a pull request).
        sh(
            &landed.work,
            "git checkout -q main && git merge -q --squash p/dev && git commit -q -m 'the work' && \
             git push -q origin main",
        );
        landed.set_integration("p/dev");

        landed.reclaim(NOW + 600);

        let branches = landed.origin_branches();
        assert!(
            branches.lines().any(|branch| branch == "p/dev"),
            "the integration branch is kept: {branches}"
        );
    }

    /// M7.3: an integration branch with a code change of its own is kept and
    /// not named — the reclaim names no unreleased integration branch since
    /// T-622 (M-8935).
    #[test]
    fn an_integration_branch_with_a_code_change_is_kept_and_not_named() {
        let mut landed = Landed::new("integration-code");
        sh(
            &landed.work,
            "git checkout -q -b p/dev dev && echo work > work.txt && git add work.txt && \
             git commit -q -m 'the work' && git push -q origin p/dev",
        );
        landed.set_integration("p/dev");

        landed.reclaim(NOW + 600);

        assert!(
            landed
                .origin_branches()
                .lines()
                .any(|branch| branch == "p/dev"),
            "the branch with unreleased work is kept"
        );
        assert!(
            landed
                .items(RECLAIM_THREAD)
                .iter()
                .all(|item| !item.body.contains("branch p/dev")),
            "the integration branch is not named"
        );
    }

    /// M7.3 F1: a `[[repos]]` entry's own integration branch is checked against
    /// itself, never the project default: the child's branch holds unreleased
    /// work and stays, though the project's `dev` is on main.
    #[test]
    fn a_child_repos_own_integration_branch_is_checked_against_itself() {
        let mut landed = Landed::new("child-repo");
        let child_origin = landed.root.path().join("child-origin.git");
        let child = landed.work.join("child");
        sh(
            landed.root.path(),
            &format!("git init -q --bare {}", child_origin.display()),
        );
        sh(
            landed.root.path(),
            &format!(
                "git clone -q {} {}",
                child_origin.display(),
                child.display()
            ),
        );
        sh(
            &child,
            "git -c user.name=t -c user.email=t@t commit -q --allow-empty -m base && \
             git push -q origin HEAD:refs/heads/main HEAD:refs/heads/dev && \
             git checkout -q -b p/feature && echo work > work.txt && git add work.txt && \
             git -c user.name=t -c user.email=t@t commit -q -m work && \
             git push -q origin p/feature",
        );
        landed
            .store
            .write(|tx| {
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = format!(
                    "{}\n\n[[repos]]\nname = \"api\"\npath = \"child\"\nintegration = \"p/feature\"\nrelease = \"main\"\ngate = \"true\"\n",
                    config_text(&landed.work)
                );
                tx.update_project(&project)
            })
            .unwrap();

        landed.reclaim(NOW + 600);

        let branches = sh(
            &landed.root.path(),
            &format!(
                "git -C {} for-each-ref --format='%(refname:short)' refs/heads",
                child_origin.display()
            ),
        );
        assert!(
            branches.lines().any(|branch| branch == "p/feature"),
            "the child's own integration branch with unreleased work is kept: {branches}"
        );
    }

    /// T-618: a branch whose tip is on the integration branch is deleted on
    /// the remote; one with extra commits is named.
    #[test]
    fn a_branch_on_the_integration_branch_is_deleted_and_one_with_extra_commits_is_named() {
        let mut landed = Landed::new("branches");
        sh(
            &landed.root.path(),
            &format!("git -C {} branch p/hull/t9 dev", landed.origin.display()),
        );
        sh(
            &landed.work,
            "git checkout -q -b p/hull/t10 dev && echo extra > extra.txt && git add extra.txt && \
             git commit -q -m extra && git push -q origin p/hull/t10 && git checkout -q dev",
        );
        landed.reclaim(NOW + 600);
        let branches = landed.origin_branches();
        assert!(
            !branches.contains("p/hull/t9"),
            "the branch on dev is deleted: {branches}"
        );
        assert!(
            branches.contains("p/hull/t10"),
            "the branch with extra commits is kept: {branches}"
        );
        let item = landed
            .items(RECLAIM_THREAD)
            .into_iter()
            .next()
            .expect("the reclaim names the extra branch");
        assert!(item.body.contains("branch p/hull/t10"), "{}", item.body);
        assert!(item.body.contains("extra commits"), "{}", item.body);
        assert!(!item.body.contains("branch p/hull/t9"), "{}", item.body);
    }

    /// T-655: a cancelled task's branch is recorded on the landing's thread
    /// with its tip, then deleted; a second reclaim records nothing again.
    #[test]
    fn a_cancelled_tasks_branch_is_recorded_then_deleted() {
        let mut landed = Landed::new("cancelled");
        sh(
            &landed.work,
            "git checkout -q -b p/hull/t10 dev && echo extra > extra.txt && git add extra.txt && \
             git commit -q -m extra && git push -q origin p/hull/t10 && git checkout -q dev",
        );
        let sha = sh(&landed.work, "git rev-parse p/hull/t10")
            .trim()
            .to_string();
        landed
            .store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.id = "T-10".into();
                task.rank = 10;
                task.state = TaskState::Cancelled;
                task.lane = Some("hull".into());
                task.milestone = Some("M1".into());
                tx.insert_task(&task)
            })
            .unwrap();

        landed.reclaim(NOW + 600);

        let branches = landed.origin_branches();
        assert!(
            !branches.contains("p/hull/t10"),
            "the cancelled task's branch is deleted: {branches}"
        );
        let items = landed.items("landing:M1");
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].state, MsgState::Resolved);
        assert_eq!(
            items[0].body,
            format!("T-10 cancelled: p/hull/t10 at {sha}")
        );
        assert!(
            landed
                .items(RECLAIM_THREAD)
                .iter()
                .all(|item| !item.body.contains("hull/t10")),
            "the reclaim names nothing about it"
        );

        landed.reclaim(NOW + 1200);
        assert_eq!(landed.items("landing:M1").len(), 1, "no second record");
    }

    /// T-655: a done task's branch keeps today's rule: extra commits keep it
    /// on the remote, and nothing is recorded on the landing's thread.
    #[test]
    fn a_done_tasks_branch_with_extra_commits_is_still_named() {
        let mut landed = Landed::new("done-branch");
        sh(
            &landed.work,
            "git checkout -q -b hull/t10 dev && echo extra > extra.txt && git add extra.txt && \
             git commit -q -m extra && git push -q origin hull/t10 && git checkout -q dev",
        );
        landed
            .store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.id = "T-10".into();
                task.rank = 10;
                task.state = TaskState::Done;
                task.lane = Some("hull".into());
                task.milestone = Some("M1".into());
                tx.insert_task(&task)
            })
            .unwrap();

        landed.reclaim(NOW + 600);

        assert!(
            landed.origin_branches().contains("hull/t10"),
            "the done task's branch with extra commits stays: {}",
            landed.origin_branches()
        );
        assert!(
            landed.items("landing:M1").is_empty(),
            "nothing is recorded for a done task"
        );
    }

    /// A worktree the reclaim leaves (uncommitted changes) keeps its
    /// workspace: closing that workspace would remove the worktree with Herdr
    /// (Lawrence M-2692).
    #[test]
    fn a_dirty_worktrees_workspace_is_not_removed() {
        let mut landed = Landed::new("dirty-workspace");
        // The next voyage's captain worktree, as Herdr names it, holding an
        // uncommitted config.
        let home = landed.root.path().join("p-captain-m2");
        sh(
            &landed.work,
            &format!(
                "git worktree add -q -b home-m2 {} origin/dev",
                home.display()
            ),
        );
        std::fs::write(home.join("gear.toml"), "x").unwrap();
        landed.set_workspaces(&[("w1KM", "p-captain-m2", "unknown")]);
        landed.reclaim(NOW + 600);

        assert!(home.exists(), "the dirty worktree is kept");
        assert!(
            !landed.herdr.calls.iter().any(|call| matches!(
                call,
                Call::WorktreeRemove { .. } | Call::WorkspaceClose { .. }
            )),
            "its workspace is left alone: {:?}",
            landed.herdr.calls
        );
    }

    /// The landing retires its lanes and releases its reviewers; their agents
    /// need a few ticks to get out. A workspace still holding one is named
    /// only once that grace is over (Lawrence M-2942).
    #[test]
    fn a_leaving_agents_workspace_is_named_only_after_its_grace() {
        let mut landed = Landed::new("agents-leaving");
        landed.set_workspaces(&[("w1KM", "p-heat", "idle")]);
        let named = |landed: &mut Landed| {
            landed
                .items(RECLAIM_THREAD)
                .iter()
                .any(|item| item.body.contains("w1KM (p-heat) (holding an agent)"))
        };
        landed.reclaim(NOW + 60);
        let early = named(&mut landed);
        landed.reclaim(NOW + AGENTS_LEAVE_S + 60);
        let late = named(&mut landed);

        assert!(!early, "an agent on its way out is not a leftover yet");
        assert!(late, "one still there after the grace is named");
    }

    /// T-639: a workspace whose worktree is already gone is closed with
    /// `workspace_close`; the reclaim names nothing left (M-8482: w1KM
    /// gear-merge stayed on the session).
    #[test]
    fn a_workspace_whose_worktree_is_gone_is_closed() {
        let mut landed = Landed::new("workspace-gone");
        // The fake knows no worktree of w1KM, so `worktree_remove` is refused;
        // the pane under the workspace lets `workspace_close` succeed.
        landed.herdr.add_shell("w1KM:p1");
        landed.set_workspaces(&[("w1KM", "p-merge", "unknown")]);
        let changed = landed.reclaim(NOW + 600);

        assert_eq!(changed, None, "nothing is left to name");
        assert!(
            landed.herdr.calls.iter().any(|call| matches!(
                call,
                Call::WorkspaceClose { workspace } if workspace == "w1KM"
            )),
            "the workspace is closed: {:?}",
            landed.herdr.calls
        );
        assert!(
            landed.items(RECLAIM_THREAD).is_empty(),
            "the reclaim item names nothing left"
        );
    }
}
