//! `gear plan apply` (design/05 "Apply flow"), first cut: the `# Queue`
//! section. One transaction via `run_request`; an invalid draft writes
//! nothing. `# Verdicts` (T-50) and `# Staff` park/hold/retire (T-55) are applied here; `temp` staff lines and `# Review` come in later tasks and are
//! rejected here when non-empty (`BadFormat`, naming the section).

use crate::draft::{Draft, Priority, QueueItem, StaffItem};
use crate::identity::{require_seat, Fingerprint};
use crate::Env;
use gear_model::state::require_transition;
use gear_model::{
    AttemptState, ErrorCode, GearError, GearResult, MsgKind, MsgState, SeatRole, SeatState,
    TaskState, Ts,
};
use gear_store::{
    BindingStatus, ContractRow, NewMessage, PlanRow, RequestOutcome, Store, TaskRow, Tx,
};
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ApplyResult {
    /// The new plan version (base + 1).
    pub version: i64,
    /// Ids assigned to `## NEW` blocks, in draft order.
    pub created: Vec<String>,
    /// The `NEW:<label>` labels of this draft and the ids they got, in draft
    /// order (M7.3): the file rewrite turns each label into its id.
    #[serde(default)]
    pub labels: Vec<(String, String)>,
    /// Existing tasks whose contract got a new version: (id, new version).
    pub contract_changed: Vec<(String, i64)>,
    /// Of those, the tasks whose attempt was handed in: (id, attempt). Its
    /// lane was told; the attempt comes back as a rework on the new version.
    #[serde(default)]
    pub changed_under_review: Vec<(String, i64)>,
    /// Non-terminal tasks the draft did not mention (kept, ranked after the listed ones).
    pub not_mentioned: Vec<String>,
    /// Verdicts settled by this apply, `<task> attempt <n> pass|fail`, in draft order (T-50).
    #[serde(default)]
    pub settled: Vec<String>,
    /// Staff targets applied (T-55): `park heat`, `hold wire`, `retire prompts`, in draft order.
    #[serde(default)]
    pub staffed: Vec<String>,
    /// Tasks cancelled by this apply (T-112): a finished task whose accepted
    /// work was never merged.
    #[serde(default)]
    pub cancelled: Vec<String>,
    /// Items closed with a cancellation (T-112): the merge and push items of a
    /// cancelled done task, resolved "cancelled by the captain".
    #[serde(default)]
    pub resolved: Vec<String>,
    /// The `# Milestone` blocks this apply wrote back into the plan file from
    /// the store (T-333), in the order their milestones are first named.
    #[serde(default)]
    pub milestone_blocks: Vec<String>,
    /// Deps this apply pointed at a feature's integration task (T-587), one
    /// line per rewrite: `T-<x>: dep T-<m> -> T-<carrier> (feature F-<n>)`.
    #[serde(default)]
    pub rewritten: Vec<String>,
    /// What the captain should know about this apply (design §7.2: a decision
    /// line that is not structured is logged as a note).
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Apply `draft` (parsed from `text`, which is stored verbatim as the plan row).
///
/// 1. identity: captain seat (`require_seat` with role Captain, states Active);
/// 2. `draft.project` = the caller's project, else `BadFormat`;
/// 3. `draft.base` ≠ current `plan_version` → `StaleVersion`;
/// 4. non-empty Review → `BadFormat` (not in this cut). `# Staff` (T-55): `park`,
///    `hold`, `retire` change the named **Lane** seat of this project directly in
///    the transaction (design/05 step 5) via `SeatState::can_transition`
///    (Parked / Held / Retiring); `state_reason` records `until=<value>`,
///    `until-task=<T-n>`, `hold: <reason>` or `retire`; a target already in that
///    state is skipped (Staff is a target, not a command); an unknown seat, a
///    non-lane seat or a forbidden transition → `BadFormat`; `temp` lines →
///    `BadFormat` "not in this cut"; applied lines are listed in `staffed`.
///    `release` (T-133, T-140): a named **lane** in Held goes back to Active or
///    Queued (the session's agents say whether its agent is still there); a
///    named **reviewer** seat in Standby goes to Releasing (the engine closes
///    its pane); a reviewer that is reviewing is refused with the task it is
///    reviewing.
///    `# Verdicts` (T-50):
///    after the queue writes, each line → `tasks::settle` (by_seat = the caller's
///    seat) in draft order, in the same transaction — any error aborts the whole
///    apply; settled lines are listed in `settled`;
/// 5. validation, nothing written on failure (`BadFormat`, detail names the task/line):
///    - an existing id must exist; a `NEW` block needs `lane`, `goal`, `accept`
///      and `estimate` (the planned time in minutes, T-38);
///    - every dep names an existing task or a task of this draft; no cycle;
///    - no task that is still to be worked on (not `Done`, `Failed` or
///      `Cancelled`) keeps a deps entry naming a task that is or becomes
///      `Cancelled` in this apply (T-428): a cancelled dep never becomes Done
///      and merged, so such a task would never be delivered — one line per
///      pair, `<id> depends on cancelled <dep>: drop or replace that
///      dependency`, and nothing is applied;
///    - `state=` only on existing tasks: `cancelled` from any non-terminal state,
///      and from Done when the task's accepted candidate is **not** on its
///      integration branch (T-112: its merge was given up; a done task whose
///      work is merged stays uncancellable); `ready` only from Draft (a Done
///      task reopens by a `# Verdicts` fail, T-90, not by a queue line);
///    - a `NEW` block, or an existing task's block that changes its milestone,
///      whose `milestone=` names a milestone that has neither a
///      `# Milestone <id>` block in this plan file nor a stored voyage with a
///      non-empty done sentence (T-442) → `<task>: milestone <id> is not
///      described: add a `# Milestone <id>` block with its done, bar and eta,
///      or use a milestone the plan describes`. A task already in such a
///      milestone that the plan does not move is history and stays, and
///      cancelling a task keeps its milestone (a cancelled block that moves
///      one is checked like any other);
/// 6. writes: `NEW` → `T-<n>` via `next_id`, state Ready, contract v1; an existing
///    task whose goal/accept/evidence differs from its current contract → new
///    contract version; rank = position in the draft (1, 2, …), unmentioned
///    non-terminal tasks keep their relative order after them; lane, milestone,
///    required, priority, deps and the planned time (`estimate:`, T-38) as
///    written; `insert_plan(version = base + 1)`;
///    an existing task's block: absent `goal`/`accept` keep the current text
///    (they cannot be empty), absent `evidence-files`/`evidence-due` mean none —
///    an exported draft always writes every field (R-33 decision);
/// 7. replay: same `request_id` + same text → the stored result.
pub fn apply(
    store: &mut Store,
    env: &Env,
    fp: Option<&Fingerprint>,
    agents: Option<&[gear_herdr::AgentInfo]>,
    draft: &Draft,
    text: &str,
    request_id: &str,
    now: Ts,
) -> GearResult<ApplyResult> {
    // A landing retires every lane and releases every reviewer in the same
    // apply: the user's "land" is the reclaim, never a later question
    // (Prometheus M4 landed with three lanes still up).
    let landing = with_landing_staff(store, draft)?;
    let draft = landing.as_ref().unwrap_or(draft);
    // T-112: a Done task may be cancelled only when its accepted work is not on
    // the integration branch. That is a git question, so it is answered here,
    // before the write transaction (the store is never held while a subprocess
    // runs) and only for the done tasks this draft cancels.
    let cancellable = cancellable_done_tasks(store, draft)?;
    // T-92 F1: a remerge of a candidate that is already on the integration
    // branch has nothing to queue. Also a git question, asked here for the
    // same reason: the store is never held while a subprocess runs.
    let already_merged = remerges_already_merged(store, draft)?;
    // The verdicts that name the merge that landed their work are checked
    // before anything is written (git runs outside the store transaction).
    require_integrated_by(store, draft)?;
    require_own_commits(store, draft)?;

    store.write(|tx| {
        // 1. identity: only the captain applies a plan.
        let (ctx, seat) = require_seat(
            tx,
            env,
            fp,
            Some(&[SeatRole::Captain]),
            Some(&[SeatState::Active]),
        )?;

        // 2. the draft must be for the caller's project.
        if draft.project != ctx.project {
            return Err(bad(
                1,
                format!(
                    "the draft is for project {:?}, the caller is in {:?}",
                    draft.project, ctx.project
                ),
            ));
        }

        let args_key = format!(
            "{}|{}:{}|plan-apply|base={}|text={:?}",
            ctx.project, ctx.seat, ctx.generation, draft.base, text
        );
        let outcome = tx.run_request(request_id, &args_key, now, |tx| {
            // Steps 3 to 6 run inside the closure, so a replay returns the
            // stored result instead of meeting a moved plan version.
            // T-461: the departure and the move this draft would make, read
            // before the queue writes so the guard can tell a new milestone
            // from one that already carried tasks.
            let guard = planned_guard(tx, &ctx.project, draft)?;
            // A voyage never stands still on the captain's word alone: read
            // whether the fleet had work before this apply.
            let stopped_before = fleet_withheld(tx, &ctx.project, now)?.is_some();
            let mut result = apply_queue(
                tx,
                &ctx.project,
                &seat.id,
                ctx.generation,
                draft,
                text,
                &cancellable,
                &already_merged,
                agents,
                now,
            )?;
            // The milestone blocks of the draft become voyages (T-22), after the
            // queue so the task count at departure is the plan's.
            record_tail_decisions(tx, &ctx.project, draft)?;
            // T-410: which voyages had departed before this apply, read before
            // fix_departures moves a departure.
            let departed = departed_voyages(tx, &ctx.project)?;
            fix_departures(tx, &ctx.project, now)?;
            record_voyages(tx, &ctx.project, draft, &departed, now)?;
            // M7.3: the measured speed of the lanes' models against the
            // voyage's eta, on the apply that departs it (or a confirmed one
            // on a voyage that already departed).
            if let Some(line) = speed_eta_line(tx, &ctx.project, draft, &guard.0, now)? {
                result.warnings.push(line);
            }
            // T-473: a `- drop <milestone>` removes a milestone with no task
            // and no history. It runs after the voyages so a task moved out in
            // this same apply no longer holds it, and after the queue so the
            // tasks' states are final.
            for item in &draft.staff {
                if let StaffItem::Drop { milestone, .. } = item {
                    drop_milestone(tx, &ctx.project, draft, milestone, staff_line(item))?;
                    result.staffed.push(format!("drop {milestone}"));
                    let version = tx.plan_version(&ctx.project)?;
                    // F2: the voyage row is gone; a decision against its id
                    // would be inherited by a later milestone of the same id.
                    // Keep the staff line in the append-only log, unattached.
                    record_gear_decision(
                        tx,
                        &ctx.project,
                        "",
                        version,
                        "staff",
                        &staff_text(item),
                        None,
                        &staff_text(item),
                        now,
                    )?;
                }
            }
            record_task_stations(tx, &ctx.project, draft, &result.created)?;
            // T-461: after every validation of the file has spoken, a new
            // milestone's departure and a move between milestones need the
            // user's word: --confirmed and its `confirmed:` line.
            // A voyage cut into many loose tasks queues a review and a gate
            // for every one: the departure says so before it happens.
            standalone_guard(tx, &ctx.project, draft, &guard.0)?;
            require_confirmed_changes(draft, &guard.0, &guard.1)?;
            // An apply that leaves no lane any work while the departed voyage
            // still has work held back is a stop of the voyage: the user's,
            // like a change of its goal.
            if !stopped_before {
                if let Some(withheld) = fleet_withheld(tx, &ctx.project, now)? {
                    if !draft.confirmed || confirmed_decisions(draft).is_empty() {
                        return Err(GearError::new(
                            ErrorCode::BadFormat,
                            format!(
                                "this apply leaves no lane any work while voyage {withheld}: a voyage never stands still on the captain's word. Stopping it is the user's: ask them in your dialog; if they confirm, apply again with --confirmed and a `confirmed:` line in # Decisions. A merge backlog is the merge queue's, never a reason to stop the lanes"
                            ),
                        ));
                    }
                }
            }
            // T-461: the captain's goal check of the voyage's done clauses,
            // written before a landing of this same apply reads it.
            let checked = voyage_of(tx, &ctx.project, draft)?;
            crate::goal::record_goal_check(tx, &ctx.project, &checked, draft)?;
            crate::station::apply_decisions(tx, &ctx.project, draft, now)?;
            serde_json::to_value(&result).map_err(|e| {
                GearError::new(
                    ErrorCode::BadFormat,
                    format!("cannot serialize the apply result: {e}"),
                )
            })
        })?;

        let value = match outcome {
            RequestOutcome::Executed(value) | RequestOutcome::Replayed(value) => value,
        };
        serde_json::from_value(value).map_err(|e| {
            GearError::new(
                ErrorCode::BadFormat,
                format!("the stored apply result is broken: {e}"),
            )
        })
    })
}

/// Steps 3 to 6 of the apply flow, inside the request closure (so a replay
/// returns the stored result without meeting a moved plan version).
fn apply_queue(
    tx: &Tx<'_>,
    project: &str,
    by_seat: &str,
    by_gen: i64,
    draft: &Draft,
    text: &str,
    cancellable: &BTreeSet<String>,
    already_merged: &BTreeSet<String>,
    agents: Option<&[gear_herdr::AgentInfo]>,
    now: Ts,
) -> GearResult<ApplyResult> {
    // 3. the draft must be based on the current plan version.
    let current = tx.plan_version(project)?;
    if draft.base != current {
        return Err(GearError::new(
            ErrorCode::StaleVersion,
            format!(
                "the draft is based on plan version {} but the project is at {current}",
                draft.base
            ),
        ));
    }

    // 4. sections that belong to later cuts (after the base check, as the doc
    // comment orders the steps).
    reject_sections(draft)?;

    // The captain's decision lines (design §7): every line of `# Decisions` is
    // read, structured or a note (§7.2), and recorded (§7.3).
    let decisions: Vec<crate::decision::Decision> = draft
        .decisions
        .iter()
        .map(|line| crate::decision::parse(line))
        .collect();
    let voyage = voyage_of(tx, project, draft)?;
    let applied_version = current + 1;
    let mut warnings: Vec<String> = Vec::new();
    for (index, line) in draft.decisions.iter().enumerate() {
        // T-461: a goal-check line is a check of the voyage's done clauses,
        // written to the board's meta below; it is no decision of the log.
        if crate::goal::is_done_line(line) {
            continue;
        }
        let decision = &decisions[index];
        if decision.note {
            warnings.push(format!(
                "warning: decision line {} is not structured; logged as a note",
                index + 1
            ));
        }
        record_decision(tx, project, &voyage, applied_version, line, decision, now)?;
    }

    // Apply rebinds before taking the existing-task and config snapshots:
    // an idle lane's NEW tasks belong to its destination repo. A deferred
    // rebind keeps the old config until the lane's attempts finish.
    let mut staffed: Vec<String> = Vec::new();
    for item in &draft.staff {
        if let StaffItem::Rebind {
            lane,
            repo,
            owns,
            line,
        } = item
        {
            // The old values come from the stored config, before the request:
            // an idle lane's rebind is applied in this call (T-305).
            let (old_repo, old_owns) = lane_binding(tx, project, lane, *line)?;
            let waiting = request_rebind(tx, project, lane, repo, owns, *line)?;
            let preview = rebind_preview(&old_repo, repo, &old_owns, owns);
            let message = if waiting.is_empty() {
                let mut text = format!("rebind {lane}: {preview}: applied");
                // The undo is the rebind line back to the old binding; a lane
                // in the project root names it `repo=.` (T-674).
                let old = if old_repo.is_empty() {
                    ".".to_string()
                } else {
                    old_repo.clone()
                };
                text.push_str(&format!(
                    " (to undo: - rebind {lane} repo={old} owns=[{}])",
                    old_owns.join(", ")
                ));
                text
            } else {
                format!(
                    "rebind {lane}: {preview}: waits for {}; nothing changes until then (to withdraw: - rebind {lane} cancel)",
                    waiting.join(", ")
                )
            };
            warnings.push(message.clone());
            staffed.push(message);
            record_gear_decision(
                tx,
                project,
                &voyage,
                applied_version,
                "staff",
                &staff_text(item),
                None,
                &staff_text(item),
                now,
            )?;
            continue;
        }
        if let StaffItem::RebindCancel { lane, line } = item {
            let message = cancel_rebind(tx, project, lane, *line)?;
            warnings.push(message.clone());
            staffed.push(message);
            record_gear_decision(
                tx,
                project,
                &voyage,
                applied_version,
                "staff",
                &staff_text(item),
                None,
                &staff_text(item),
                now,
            )?;
            continue;
        }
    }

    let existing: BTreeMap<String, TaskRow> = tx
        .tasks_of_project(project)?
        .into_iter()
        .map(|task| (task.id.clone(), task))
        .collect();

    // Ids for the `## NEW` blocks, in draft order (rolled back with a failure).
    let mut new_ids: BTreeMap<usize, String> = BTreeMap::new();
    for (index, item) in draft.queue.iter().enumerate() {
        if item.id.is_none() {
            new_ids.insert(index, tx.next_id(project, 'T')?);
        }
    }
    let known: BTreeSet<String> = existing
        .keys()
        .cloned()
        .chain(new_ids.values().cloned())
        .collect();
    // M7.3: the labels of the draft's NEW blocks, so a block may depend on
    // another by name instead of guessing its id.
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    for (index, item) in draft.queue.iter().enumerate() {
        if let (Some(label), Some(id)) = (&item.label, new_ids.get(&index)) {
            labels.insert(label.clone(), id.clone());
        }
    }

    // What the cancellations of this apply did (T-112).
    let mut cancelled: Vec<String> = Vec::new();
    let mut resolved: Vec<String> = Vec::new();

    // 5. validation, nothing written on failure. The project's cap on a
    // task's planned time (T-279) is read once for the whole apply:
    // `[conventions].max_task_min` from the stored config, the default when
    // none parses. A rework estimate (`estimate=` on a fail verdict) is not
    // capped: it is the price of finishing a task that is already open.
    let stored_config = tx
        .get_project(project)?
        .and_then(|row| crate::config::parse(&row.config_toml).ok());
    let max_task_min = stored_config
        .as_ref()
        .map(|config| config.conventions.max_task_min)
        .unwrap_or(crate::config::MAX_TASK_MIN);
    // The features the queue blocks name (M6.2): a member's work goes on the
    // feature's branch with the feature's check, and each feature gets one
    // integration task that brings it to the integration branch. A project
    // that names no `feature:` line is untouched by all of it.
    let features = feature_work(
        tx,
        project,
        draft,
        &existing,
        &new_ids,
        stored_config.as_ref(),
    )?;
    // T-624: strip the spread the previous apply recorded from the members'
    // stored deps, so the graph reads the members' own deps. The spread is
    // computed again below from those and stored again.
    let mut previous: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for feature in features.marks.values() {
        let held = feature_wait(tx, project, feature)?;
        if !held.is_empty() {
            previous.insert(feature.clone(), held);
        }
    }
    let stripped = |id: &str, deps: &[String]| -> Vec<String> {
        let Some(feature) = features.mark(id) else {
            return deps.to_vec();
        };
        let Some(held) = previous.get(feature) else {
            return deps.to_vec();
        };
        deps.iter()
            .filter(|dep| !held.contains_key(*dep))
            .cloned()
            .collect()
    };
    let mut graph: BTreeMap<String, Vec<String>> = existing
        .iter()
        .map(|(id, task)| (id.clone(), stripped(id, &task.deps)))
        .collect();
    for (index, item) in draft.queue.iter().enumerate() {
        match &item.id {
            Some(id) => {
                let task = existing
                    .get(id)
                    .ok_or_else(|| bad(item.line, format!("task {id} does not exist")))?;
                match item.state.as_deref() {
                    None => {}
                    Some("cancelled") => {
                        // Cancelling a cancelled task is a no-op, not an error
                        // (T-93: a plan keeps saying so after the cancel, and
                        // re-applying it failed three times in M3). A finished
                        // task is not cancelled after the fact — except a Done
                        // task whose accepted work never reached the
                        // integration branch (T-112): its merge was given up,
                        // and cancelling is how the captain drops it.
                        let done_and_unmerged =
                            task.state == TaskState::Done && cancellable.contains(id);
                        if !done_and_unmerged
                            && matches!(task.state, TaskState::Done | TaskState::Failed)
                        {
                            return Err(bad(
                                item.line,
                                format!(
                                    "task {id} is {}, it cannot be cancelled",
                                    task.state.as_str()
                                ),
                            ));
                        }
                    }
                    Some("ready") => {
                        // A task that is ready already is a no-op (a plan
                        // written before v0.7.43 keeps the line after the
                        // apply that carried it out).
                        if !matches!(task.state, TaskState::Draft | TaskState::Ready) {
                            return Err(bad(
                                item.line,
                                format!(
                                    "task {id} is {}, only a draft task becomes ready here",
                                    task.state.as_str()
                                ),
                            ));
                        }
                    }
                    Some("hold") => {
                        // T-473: a draft or ready task is kept out of
                        // delivery. A running or waiting one is set aside for
                        // more urgent work: its attempt closes, its branch
                        // stays. A handed-in task waits for its review.
                        if !matches!(
                            task.state,
                            TaskState::Draft
                                | TaskState::Ready
                                | TaskState::Running
                                | TaskState::Waiting
                        ) {
                            return Err(bad(
                                item.line,
                                format!(
                                    "task {id} is {}, only a draft, ready, running or waiting task is held here",
                                    task.state.as_str()
                                ),
                            ));
                        }
                    }
                    Some(other) => {
                        return Err(bad(item.line, format!("unknown state {other:?}")));
                    }
                }
            }
            None => {
                // A project with no lanes is its captain's alone: a task with
                // no lane is the captain's own work.
                if item.lane.is_none()
                    && !project_config(tx, project)?.is_some_and(|c| c.captain_alone())
                {
                    return Err(bad(item.line, "a NEW block needs `lane=`"));
                }
                if item.goal.is_none() {
                    return Err(bad(item.line, "a NEW block needs `goal:`"));
                }
                if item.accept.is_none() {
                    return Err(bad(item.line, "a NEW block needs `accept:`"));
                }
                // The time of a new task is planned, not guessed later (T-38):
                // a NEW block without an estimate is refused. An existing task
                // may keep the estimate it has.
                if item.estimate.is_none() {
                    return Err(bad(
                        item.line,
                        "a NEW block needs `estimate:` (the planned time in minutes)",
                    ));
                }
                // T-473: a NEW block may be held out of delivery at once;
                // `ready` is its default and `cancelled` is allowed too. The
                // parser has already refused any other value.
            }
        }
        // A task sails on a voyage the plan describes (T-442): a milestone no
        // `# Milestone` block in this file and no departure with a done
        // sentence in the store describes is a typo or a made-up id, and a
        // voyage row for it carried no words at all. A task already in such a
        // milestone that the plan does not move is history and stays as it is;
        // a block that moves a task into one, or a `NEW` block, is refused.
        // Cancelling keeps a task's milestone, so a cancelled block is checked
        // like any other that moves one.
        if let Some(milestone) = item.milestone.as_deref() {
            let moves = match &item.id {
                Some(id) => existing
                    .get(id)
                    .is_none_or(|task| task.milestone.as_deref() != Some(milestone)),
                None => true,
            };
            if moves && !milestone_described(tx, project, draft, milestone)? {
                let task = item.id.clone().unwrap_or_else(|| "NEW".to_string());
                return Err(bad(
                    item.line,
                    format!(
                        "{task}: milestone {milestone} is not described: add a `# Milestone {milestone}` block with its done, bar and eta, or use a milestone the plan describes"
                    ),
                ));
            }
        }
        // T-461: a cancel line changes the state only. Every other field it
        // carries must be the task's current one; a cancel that also moves
        // the task, its lane or its words is refused, so the cut and the
        // change stay apart in the log. Checked after the milestone is known
        // to be described, so a move into an undescribed milestone still
        // names that milestone.
        if item.state.as_deref() == Some("cancelled") {
            if let Some(task) = item.id.as_ref().and_then(|id| existing.get(id)) {
                cancel_changes_only_state(tx, project, item, task)?;
            }
        }
        // A task that would take longer than the project's cap is cut into
        // tasks each with its own test cycle (T-279): a lane works
        // unattended and is reviewed only at its hand-in, so a long task is a
        // long stretch nobody checks.
        if let Some(estimate) = item.estimate {
            if estimate > max_task_min {
                let task = item.id.clone().unwrap_or_else(|| "NEW".to_string());
                return Err(bad(
                    item.line,
                    format!(
                        "{task}: estimate {estimate} min is over the project's cap of {max_task_min} min: cut it into tasks of at most {max_task_min} min, each with its own test cycle ([conventions] max_task_min)"
                    ),
                ));
            }
        }
        let task_id = item
            .id
            .clone()
            .or_else(|| new_ids.get(&index).cloned())
            .unwrap_or_else(|| "NEW".to_string());
        // (1) A task that has started finishes on the integration branch
        // (T-587): joining a feature moves it to the feature's branch with the
        // feature's check, so the lane would land its work somewhere the
        // feature's integration task has not reached. Only a task with no
        // attempt joins a feature; its base and gate never change.
        if let Some(feature) = item
            .feature
            .as_deref()
            .filter(|feature| !feature.is_empty())
        {
            if existing.contains_key(&task_id)
                && tx.task_feature(project, &task_id)?.as_deref() != Some(feature)
                && !tx.attempts_of_task(project, &task_id)?.is_empty()
            {
                return Err(bad(
                    item.line,
                    format!(
                        "{task_id} has started: it finishes on the integration branch; only a task with no attempt joins a feature"
                    ),
                ));
            }
        }
        // M7.3: `deps: NEW:<label>` names a block of this draft; it becomes
        // that block's id before the dep is checked.
        let mut deps: Vec<String> = Vec::new();
        for dep in &item.deps {
            match dep.strip_prefix("NEW:") {
                Some(label) => match labels.get(label) {
                    Some(id) => deps.push(id.clone()),
                    None => {
                        return Err(bad(
                            item.line,
                            format!("dep NEW:{label} names no block of this draft"),
                        ));
                    }
                },
                None => deps.push(dep.clone()),
            }
        }
        for dep in &deps {
            if !known.contains(dep) {
                return Err(bad(
                    item.line,
                    format!("dep {dep} does not exist and is not created by this draft"),
                ));
            }
        }
        // The follow-up names a task that exists (design §3.3): the field is
        // live, and a task that does not exist cannot be the one whose
        // session the lane continues.
        if let Some(followup) = &item.followup_of {
            if !existing.contains_key(followup) {
                return Err(bad(
                    item.line,
                    format!("followup-of {followup} does not exist"),
                ));
            }
        }
        let id = match &item.id {
            Some(id) => id.clone(),
            None => new_ids
                .get(&index)
                .cloned()
                .ok_or_else(|| bad(item.line, "cannot assign an id to this NEW block"))?,
        };
        // The `audit:` mark of a task (T-505): a voyage audit runs on
        // reviewers against the integration branch and is never assigned to
        // its lane, so the review model choice and the writer seat need the
        // lane the block names.
        if item.audit == Some(true) {
            let lane_name = item
                .lane
                .clone()
                .or_else(|| existing.get(&id).and_then(|task| task.lane.clone()))
                .unwrap_or_default();
            if lane_name.trim().is_empty() {
                return Err(bad(
                    item.line,
                    "an audit task keeps its `lane=`: the review model choice and the writer seat need it",
                ));
            }
        }
        // `carried-by:` names another task of the project, whose merge lands
        // this task's work.
        if let Some(by) = item.carried_by.as_deref().filter(|by| !by.is_empty()) {
            if by == id {
                return Err(bad(
                    item.line,
                    format!("{id}: `carried-by` names the task itself"),
                ));
            }
            let named = match by.split_once(':') {
                Some((other, task)) => tx.get_task(other, task)?.is_some(),
                None => known.contains(by),
            };
            if !named {
                return Err(bad(
                    item.line,
                    format!("{id}: `carried-by` {by} does not exist"),
                ));
            }
            // A carrier that is done and merged lands nothing more: the mark
            // would keep this task's work off the integration branch for good
            // (Prometheus T-779). Refused even when the task already has the
            // mark: the captain must drop the line (T-614).
            let (carrier_project, carrier) = gear_store::Tx::carrier_of(project, by);
            let landed = tx
                .get_task(carrier_project, carrier)?
                .is_some_and(|task| task.state == TaskState::Done)
                && crate::tasks::merged_at(tx, carrier_project, carrier)?.is_some();
            if landed {
                return Err(bad(
                    item.line,
                    format!("{by} has merged: its merge cannot carry {id}'s work; drop the line"),
                ));
            }
        }
        // The `review-model:` of a task (T-500): it names an entry of
        // `[models] review` and differs from the task's lane model, so the
        // captain can send one task to a light reviewer and another to a
        // strong one.
        if let Some(model) = &item.review_model {
            let lane_name = item
                .lane
                .clone()
                .or_else(|| existing.get(&id).and_then(|task| task.lane.clone()))
                .unwrap_or_default();
            let Some(config) = stored_config.as_ref() else {
                return Err(bad(
                    item.line,
                    "the project config cannot be read, so `review-model` cannot be checked",
                ));
            };
            let review: Vec<&str> = config
                .models
                .review
                .iter()
                .map(|entry| entry.model())
                .filter(|model| !model.is_empty())
                .collect();
            if !review.contains(&model.as_str()) {
                return Err(bad(
                    item.line,
                    format!(
                        "review-model {model:?} is not an entry of [models] review ({}); name one of them",
                        review.join(", ")
                    ),
                ));
            }
            let lane_model = config
                .lanes
                .iter()
                .find(|lane| lane.name == lane_name)
                .and_then(|lane| lane.models.first())
                .or_else(|| config.models.lanes.first())
                .map(|entry| entry.model().to_string())
                .filter(|model| !model.is_empty());
            if lane_model.as_deref() == Some(model.as_str()) {
                return Err(bad(
                    item.line,
                    format!(
                        "review-model {model:?} is the model of lane {lane_name}; it must differ from it"
                    ),
                ));
            }
        }
        graph.insert(id, deps.clone());
    }
    // (2) A task outside a feature never waits for one of its members (T-587):
    // a member's work reaches the integration branch only when the feature's
    // integration task merges, so the wait is rewritten to that task. The
    // rewrite lands in the store, and the apply prints one line per rewrite.
    let mut rewritten: Vec<String> = Vec::new();
    let mut carriers: BTreeSet<String> = features
        .works
        .iter()
        .map(|work| work.carrier.clone())
        .filter(|carrier| !carrier.is_empty())
        .collect();
    // A feature that landed keeps its carrier on record (T-578 F2): its deps
    // are its members too, and rewriting them would point an old carrier at the
    // new one.
    let mut features_on_record: BTreeSet<&str> =
        features.marks.values().map(String::as_str).collect();
    features_on_record.extend(features.works.iter().map(|work| work.feature.as_str()));
    for feature in features_on_record {
        if let Some(carrier) = tx.feature_carrier(project, feature)? {
            if !carrier.is_empty() {
                carriers.insert(carrier);
            }
        }
    }
    for (id, deps) in graph.iter_mut() {
        // A carrier's own deps are its members (T-578): rewriting them would
        // make it wait for itself.
        if carriers.contains(id) {
            continue;
        }
        let mut out: Vec<String> = Vec::with_capacity(deps.len());
        for dep in deps.drain(..) {
            let target = features
                .mark(&dep)
                .filter(|feature| features.mark(id) != Some(*feature))
                .and_then(|feature| {
                    features
                        .work(feature)
                        .map(|work| (feature.to_string(), work.carrier.clone()))
                })
                .filter(|(_, carrier)| !carrier.is_empty() && carrier.as_str() != id.as_str());
            match target {
                Some((feature, carrier)) => {
                    rewritten.push(format!("{id}: dep {dep} -> {carrier} (feature {feature})"));
                    if !out.contains(&carrier) {
                        out.push(carrier);
                    }
                }
                None => {
                    if !out.contains(&dep) {
                        out.push(dep);
                    }
                }
            }
        }
        *deps = out;
    }
    // (3) A member that waits on work outside its feature which has not merged
    // yet (T-587): no member of the feature is delivered until that work has
    // merged, so the feature branch is cut from an integration branch that
    // holds it. The wait becomes a dep of every member; a merged one is
    // ignored, its work is already there.
    let merged: BTreeSet<String> = tx.merged_done_tasks(project)?.into_iter().collect();
    // T-624: the spread per feature, with the member that declares each
    // outside dep, so the next apply can strip it and read the members' own
    // deps again.
    let mut outside: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for work in &features.works {
        for member in &work.members {
            for dep in graph.get(member).map(Vec::as_slice).unwrap_or_default() {
                if features.mark(dep) == Some(work.feature.as_str()) || merged.contains(dep) {
                    continue;
                }
                let held = outside.entry(work.feature.clone()).or_default();
                held.entry(dep.clone()).or_insert_with(|| member.clone());
            }
        }
    }
    for work in &features.works {
        let held = outside.get(&work.feature).cloned().unwrap_or_default();
        let value = serde_json::to_string(&held).map_err(|e| bad(0, e))?;
        tx.set_meta(&feature_wait_key(project, &work.feature), &value)?;
        // One line per member that waits on work it did not name.
        for member in &work.members {
            let own = graph.get(member).map(Vec::as_slice).unwrap_or_default();
            for (dep, declaring) in &held {
                if declaring == member || own.contains(dep) {
                    continue;
                }
                warnings.push(format!(
                    "{member} waits on {dep} ({}: {declaring} needs it)",
                    work.feature
                ));
            }
        }
    }
    for (feature, held) in &outside {
        let Some(work) = features.work(feature) else {
            continue;
        };
        for member in &work.members {
            let deps = graph.entry(member.clone()).or_default();
            for dep in held.keys() {
                if !deps.contains(dep) {
                    deps.push(dep.clone());
                }
            }
        }
    }
    // The carriers are nodes of the dependency graph too (T-587): a task
    // outside a feature waits for the carrier and the carrier waits for its
    // members, so a member waiting on that outside task is a cycle no delivery
    // ever breaks.
    let mut cycles = graph.clone();
    for work in &features.works {
        if work.carrier.is_empty() {
            continue;
        }
        let deps = if work.new_carrier {
            work.deps.clone()
        } else {
            tx.get_task(project, &work.carrier)?
                .map(|task| task.deps)
                .unwrap_or_default()
        };
        cycles.insert(work.carrier.clone(), deps);
    }
    if let Some(cycle) = find_cycle(&cycles) {
        return Err(GearError::new(
            ErrorCode::BadFormat,
            format!("the dependencies form a cycle through {cycle}"),
        ));
    }
    // A plan never leaves a task waiting for a cancelled one (T-428): a
    // cancelled dep never becomes Done and merged, so the engine never
    // delivers the task and nothing says why (T-358 and T-368 kept a
    // cancelled T-332 in their deps; the other project's T-140 and T-178 wait
    // on its cancelled T-186). Every task of the project counts, with the
    // cancellations and dep changes of this draft applied; one line per pair.
    let mut states: BTreeMap<String, TaskState> = existing
        .iter()
        .map(|(id, task)| (id.clone(), task.state))
        .collect();
    for (index, item) in draft.queue.iter().enumerate() {
        let id = match &item.id {
            Some(id) => Some(id.clone()),
            None => new_ids.get(&index).cloned(),
        };
        let Some(id) = id else { continue };
        let state = match item.state.as_deref() {
            Some("cancelled") => TaskState::Cancelled,
            Some("ready") => TaskState::Ready,
            Some("hold") => TaskState::Draft,
            _ => states.get(&id).copied().unwrap_or(TaskState::Ready),
        };
        states.insert(id, state);
    }
    let waiting: Vec<String> = graph
        .iter()
        .filter(|(id, _)| {
            !matches!(
                states.get(id.as_str()),
                Some(TaskState::Cancelled | TaskState::Done | TaskState::Failed)
            )
        })
        .flat_map(|(id, deps)| {
            deps.iter()
                .filter(|dep| {
                    states
                        .get(dep.as_str())
                        .is_some_and(|state| *state == TaskState::Cancelled)
                })
                .map(move |dep| {
                    format!("{id} depends on cancelled {dep}: drop or replace that dependency")
                })
        })
        .collect();
    if !waiting.is_empty() {
        return Err(GearError::new(ErrorCode::BadFormat, waiting.join("\n")));
    }

    // The `# Milestone` blocks the draft owes the file (T-333): a task sails on
    // a voyage the file describes, so a milestone the plan names and does not
    // describe gets its block back from the store — or the apply is refused.
    let milestone_blocks = crate::goal::missing_blocks(tx, project, draft)?;
    for block in &milestone_blocks {
        let header = block.lines().next().unwrap_or_default();
        let id = header
            .trim_start_matches("# Milestone ")
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .trim_end_matches(':');
        warnings.push(format!(
            "the # Milestone {id} block was written back into the plan file from the store"
        ));
    }

    // 6. writes.
    let mut created: Vec<String> = Vec::new();
    let mut contract_changed: Vec<(String, i64)> = Vec::new();
    let mut changed_under_review: Vec<(String, i64)> = Vec::new();
    // M7.3: the tasks whose estimate this apply sets or changes, with it.
    let mut estimate_changes: Vec<(String, u32)> = Vec::new();
    let mut mentioned: BTreeSet<String> = BTreeSet::new();
    // The lane's repo, the base and the gate (design §1.1): a task keeps the
    // ones it was created with. The config is read once for the whole apply.
    let config = project_config(tx, project)?;
    for (position, item) in draft.queue.iter().enumerate() {
        let rank = position as i64 + 1;
        match &item.id {
            None => {
                let id = new_ids
                    .get(&position)
                    .cloned()
                    .ok_or_else(|| bad(item.line, "cannot assign an id to this NEW block"))?;
                // The repo, the base and the gate of the task (design §1.1):
                // copied from the lane's config, so a lane that is rebound to
                // another repo later leaves its old tasks where they were.
                let (repo, base, gate) = match &config {
                    Some(config) => {
                        let repo = config.repo_of_lane(item.lane.as_deref().unwrap_or_default());
                        (Some(repo.path), Some(repo.integration), Some(repo.gate))
                    }
                    None => (None, None, None),
                };
                // (1) A member of a feature works on the feature's branch and
                // its merge runs the feature's check, never the project's gate
                // (M6.2): the full gate runs once, on the feature's integration
                // task.
                let member = item
                    .feature
                    .as_deref()
                    .filter(|feature| !feature.is_empty())
                    .and_then(|feature| features.work(feature));
                let (base, gate) = match member {
                    Some(work) => (Some(work.branch.clone()), Some(work.check.clone())),
                    None => (base, gate),
                };
                let task = TaskRow {
                    repo,
                    base,
                    gate,
                    rework_estimate_min: None,
                    project: project.to_string(),
                    id: id.clone(),
                    rank,
                    // T-473: a NEW block with `state: hold` is created out of
                    // delivery; a later `state: ready` sends it.
                    state: match item.state.as_deref() {
                        Some("hold") => TaskState::Draft,
                        Some("cancelled") => TaskState::Cancelled,
                        _ => TaskState::Ready,
                    },
                    priority: priority_str(item.priority).to_string(),
                    lane: item.lane.clone(),
                    milestone: item.milestone.clone(),
                    required: item.required,
                    contract_version: 1,
                    // The deps as this apply leaves them: a dep outside the
                    // feature may have been rewritten to its carrier (T-587).
                    deps: graph.get(&id).cloned().unwrap_or_default(),
                    followup_of: item.followup_of.clone(),
                    wait_on: None,
                    wait_cond: None,
                    rework_note: None,
                    // The planned time of the task (T-38); a NEW block must
                    // carry it (checked above).
                    estimate_min: item.estimate.map(i64::from),
                    // The GitHub issue the task came from (T-79); the
                    // parser keeps it inside the store's range. A member of a
                    // feature keeps none: the issue moves to the feature's
                    // integration task (M6.2).
                    issue: if member.is_some() {
                        None
                    } else {
                        item.issue.and_then(|number| i64::try_from(number).ok())
                    },
                    updated: now,
                };
                tx.insert_task(&task)?;
                if let Some(estimate) = item.estimate {
                    estimate_changes.push((id.clone(), estimate));
                }
                if let Some(work) = member {
                    tx.set_task_feature(project, &id, &work.feature)?;
                }
                // The `fresh:` mark (T-481): the task is unrelated to what the
                // lane did before, so its first round starts a new
                // conversation.
                if let Some(why) = &item.fresh {
                    tx.set_task_fresh(project, &id, why)?;
                }
                // The `review-model:` of a task (T-500): every review of it
                // runs on the entry the captain named.
                if let Some(model) = &item.review_model {
                    tx.set_task_review_model(project, &id, model)?;
                }
                if let Some(by) = &item.carried_by {
                    tx.set_task_carried_by(project, &id, by)?;
                }
                // The `feature:` of a task (M6.2): its work merges into the
                // feature's branch, not the integration branch.
                if let Some(feature) = &item.feature {
                    tx.set_task_feature(project, &id, feature)?;
                }
                // The `audit:` mark of a task (T-505): a voyage audit is run
                // by reviewers and never assigned to its lane.
                if let Some(audit) = item.audit {
                    tx.set_task_audit(project, &id, audit)?;
                }
                crate::tasks::set_hold_until(tx, project, &id, item)?;
                let contract = ContractRow {
                    project: project.to_string(),
                    task: id.clone(),
                    version: 1,
                    goal: item.goal.clone().unwrap_or_default(),
                    accept: item.accept.clone().unwrap_or_default(),
                    evidence_files: item.evidence_files.clone(),
                    evidence_due_min: item.evidence_due.map(i64::from),
                    body: contract_body(item),
                    created: now,
                    mechanical: item.mechanical.clone(),
                };
                tx.insert_contract(&contract)?;
                // A voyage whose landing order was answered without a landing
                // (`keep course`) gets a new one when its new work is done:
                // the mark of the old order is cleared (GEAR's own M6.2 could
                // never land again).
                if let Some(milestone) = &item.milestone {
                    let key = format!("station:{project}:{milestone}:land");
                    if let Some(order) = tx.get_meta(&key)? {
                        let landed = tx.get_message(project, &order)?.is_some_and(|message| {
                            message.result.as_deref().is_some_and(|result| {
                                result.split_once(':').is_some_and(|(_, action)| {
                                    let action = action.trim();
                                    action == "land" || action.starts_with("land ")
                                })
                            })
                        });
                        if !landed {
                            tx.delete_meta(&key)?;
                        }
                    }
                }
                created.push(id);
            }
            Some(id) => {
                mentioned.insert(id.clone());
                let mut task = existing
                    .get(id)
                    .cloned()
                    .ok_or_else(|| bad(item.line, format!("task {id} does not exist")))?;
                task.rank = rank;
                task.priority = priority_str(item.priority).to_string();
                let old_lane = task.lane.clone();
                task.lane = item.lane.clone();
                // A task moved to another voyage is recorded in the voyage it
                // leaves, so that voyage's board can name it (T-351).
                if let (Some(old), Some(new)) = (&task.milestone, &item.milestone) {
                    if old != new {
                        record_gear_decision(
                            tx,
                            project,
                            old,
                            applied_version,
                            "move",
                            &format!("{id} moved to {new}"),
                            None,
                            &format!("move|{id}|{old}|{new}"),
                            now,
                        )?;
                    }
                }
                task.milestone = item.milestone.clone();
                task.required = item.required;
                task.deps = graph.get(id).cloned().unwrap_or_default();
                // The follow-up (design §3.3): the captain sets it on an
                // existing task too — the field is live. A block without the
                // field keeps the follow-up the task has.
                if let Some(followup) = &item.followup_of {
                    task.followup_of = Some(followup.clone());
                }
                // The `fresh:` mark (T-481): a draft that names one sets it; a
                // block without `fresh:` keeps the mark the task has.
                if let Some(why) = &item.fresh {
                    tx.set_task_fresh(project, id, why)?;
                }
                // The `review-model:` of a task (T-500): a block that names
                // one sets it; a block without it keeps the model the task
                // has.
                if let Some(model) = &item.review_model {
                    tx.set_task_review_model(project, id, model)?;
                }
                // The `carried-by:` mark (T-614): a block that names one sets
                // it; a block that no longer has the line clears it (as
                // `carried-by: -` does), so a dropped mark cannot keep the
                // task's work off the integration branch.
                let had = tx.task_carried_by(project, id)?;
                let want = item.carried_by.as_deref().unwrap_or("");
                if had.as_deref().unwrap_or("") != want {
                    tx.set_task_carried_by(project, id, want)?;
                    if want.is_empty() && had.is_some() {
                        warnings.push(format!(
                            "{id}: `carried-by` cleared (the block no longer names it)"
                        ));
                    }
                }
                // The `audit:` mark of a task (T-505): a block that names the
                // field sets it; a block without it keeps the mark.
                if let Some(audit) = item.audit {
                    tx.set_task_audit(project, id, audit)?;
                }
                // The planned time (T-38): the draft may change it; a draft
                // that says nothing keeps the estimate the task has.
                if let Some(estimate) = item.estimate {
                    if task.estimate_min != Some(i64::from(estimate)) {
                        estimate_changes.push((id.clone(), estimate));
                    }
                    task.estimate_min = Some(i64::from(estimate));
                }
                // The GitHub issue (T-79): a draft that names one sets it; a
                // block without `issue:` keeps the issue the task came from.
                if let Some(issue) = item.issue.and_then(|number| i64::try_from(number).ok()) {
                    task.issue = Some(issue);
                }
                // (1) The `feature:` of a task (M6.2): a block that names one
                // sets it, and a task whose feature changes moves to that
                // feature's branch and check (or, cleared, back to its lane's
                // integration branch and gate). A block without the field keeps
                // the feature the task has. The stored mark is read before the
                // write: read after it, "the feature changed" can never be seen
                // and the branch and gate never move (T-578 F1).
                if let Some(feature) = &item.feature {
                    let before = tx.task_feature(project, id)?;
                    tx.set_task_feature(project, id, feature)?;
                    if feature.is_empty() {
                        if before.is_some() {
                            if let Some(config) = &config {
                                let repo =
                                    config.repo_of_lane(item.lane.as_deref().unwrap_or_default());
                                task.base = Some(repo.integration);
                                task.gate = Some(repo.gate);
                            }
                        }
                    } else if before.as_deref() != Some(feature.as_str()) {
                        if let Some(work) = features.work(feature) {
                            task.base = Some(work.branch.clone());
                            task.gate = Some(work.check.clone());
                        }
                    }
                }
                // (5) A member of a feature keeps no issue: it moves to the
                // feature's integration task.
                if features.mark(id).is_some_and(|feature| !feature.is_empty()) {
                    task.issue = None;
                }
                match item.state.as_deref() {
                    Some("cancelled") => {
                        // T-93: cancelling a task finishes it. Its open attempt
                        // is abandoned — the seat is free for the next task —
                        // and the lane is told in one line. A cancelled task
                        // that kept a started attempt left the lane looking
                        // busy with a full queue behind it (M3: T-80).
                        let was = task.state;
                        if task.state != TaskState::Cancelled {
                            cancel_task(tx, project, &task, by_seat, by_gen, now)?;
                        }
                        task.state = TaskState::Cancelled;
                        if was != TaskState::Cancelled {
                            cancelled.push(id.clone());
                            // The decision log (design §7.4): a cancelled task
                            // is a cut, and the why is the one the captain
                            // wrote about it.
                            let cut_voyage = task.milestone.as_deref().unwrap_or(&voyage);
                            record_gear_decision(
                                tx,
                                project,
                                cut_voyage,
                                applied_version,
                                "cut",
                                &format!("{id} cancelled"),
                                why_naming(&decisions, id)
                                    .or_else(|| Some("(no why written)".to_string())),
                                id,
                                now,
                            )?;
                        }
                        // T-112: a done task's open merge items close with it —
                        // the failed merge and the push refusal are history,
                        // and the captain's own decision is the answer. The
                        // failed op itself stays as history; no op is created.
                        resolved.extend(resolve_merge_items(
                            tx,
                            project,
                            id,
                            "cancelled by the captain",
                            now,
                        )?);
                    }
                    Some("ready") => task.state = TaskState::Ready,
                    Some("hold") => {
                        // A ready task may already have an attempt delivered
                        // and not yet confirmed: it is set aside too, or the
                        // confirmation would start a held task (Prometheus
                        // T-759, 2026-11-05: every tick failed for 25 min).
                        if matches!(
                            task.state,
                            TaskState::Running | TaskState::Waiting | TaskState::Ready
                        ) {
                            set_aside_task(tx, project, &task, by_seat, by_gen, now)?;
                        }
                        task.state = TaskState::Draft;
                    }
                    _ => {}
                }
                crate::tasks::set_hold_until(tx, project, id, item)?;
                // A task moved to another lane takes its work with it (T-311):
                // the old lane's attempts close, so its seat is free and it
                // stops working on a task that is not its own any more. The
                // rule is keyed on the attempts, not on the state — a rework
                // attempt is opened while the task is Ready. A task with no
                // attempt in progress only changes its lane.
                if let (Some(new_lane), Some(old_lane)) =
                    (item.lane.as_deref(), old_lane.as_deref())
                {
                    let moving =
                        new_lane != old_lane && !matches!(item.state.as_deref(), Some("cancelled"));
                    if moving {
                        let attempts = tx.attempts_of_task(project, id)?;
                        // A handed-in attempt is under review: its verdict
                        // belongs to the lane that did the work, so the move
                        // waits for it.
                        if let Some(handed_in) = attempts
                            .iter()
                            .find(|attempt| attempt.state == AttemptState::Submitted)
                        {
                            return Err(bad(
                                item.line,
                                format!(
                                    "{id} is handed in (attempt {}) and under review: change its lane after the verdict",
                                    handed_in.n
                                ),
                            ));
                        }
                        // The seats to clear the wait pause of, read before
                        // the attempts are closed.
                        let seats: Vec<String> = attempts
                            .iter()
                            .filter(|attempt| attempt.state.occupies_seat())
                            .map(|attempt| attempt.seat.clone())
                            .collect();
                        let closed = abandon_open_attempts(tx, project, id, now)?;
                        if closed {
                            clear_wait(tx, project, &mut task, &seats, now)?;
                            task.state = TaskState::Ready;
                            let old_seat = format!("{project}:{old_lane}");
                            if tx.get_seat(&old_seat)?.is_some() {
                                tx.insert_message(&NewMessage {
                                    meta: None,
                                    project: project.to_string(),
                                    thread: format!("{id}:moved"),
                                    task: Some(id.clone()),
                                    attempt: None,
                                    sender: by_seat.to_string(),
                                    sender_gen: by_gen,
                                    recipient: old_seat,
                                    kind: MsgKind::Instruction,
                                    urgent: true,
                                    body: format!(
                                        "{id} moved to lane {new_lane}; stop work on it, nothing to hand in"
                                    ),
                                    reply_to: None,
                                    needs_ack: false,
                                    state: MsgState::Open,
                                    created: now,
                                })?;
                            }
                        }
                        let moved = format!("{id} moved {old_lane} → {new_lane}");
                        record_gear_decision(
                            tx,
                            project,
                            &voyage,
                            applied_version,
                            "staff",
                            &moved,
                            None,
                            &moved,
                            now,
                        )?;
                    }
                }
                task.updated = now;

                // A change to any contract field (goal, accept, evidence-files
                // or evidence-due) opens a new version — including clearing a
                // value: the queue item is the contract as the captain wants it.
                let current_contract = tx.get_contract(project, id, task.contract_version)?;
                if let Some(contract) = current_contract {
                    let goal_changed = item
                        .goal
                        .as_ref()
                        .map(|goal| *goal != contract.goal)
                        .unwrap_or(false);
                    let accept_changed = item
                        .accept
                        .as_ref()
                        .map(|accept| *accept != contract.accept)
                        .unwrap_or(false);
                    let files_changed = item.evidence_files != contract.evidence_files;
                    let due_changed = item.evidence_due.map(i64::from) != contract.evidence_due_min;
                    let mechanical_changed = item.mechanical != contract.mechanical;
                    if goal_changed
                        || accept_changed
                        || files_changed
                        || due_changed
                        || mechanical_changed
                    {
                        let version = task.contract_version + 1;
                        let next = ContractRow {
                            project: project.to_string(),
                            task: id.clone(),
                            version,
                            goal: item.goal.clone().unwrap_or(contract.goal),
                            accept: item.accept.clone().unwrap_or(contract.accept),
                            evidence_files: item.evidence_files.clone(),
                            evidence_due_min: item.evidence_due.map(i64::from),
                            body: contract_body(item),
                            created: now,
                            mechanical: item.mechanical.clone(),
                        };
                        tx.insert_contract(&next)?;
                        task.contract_version = version;
                        if task.wait_on.is_some() {
                            let seats: Vec<String> = tx
                                .attempts_of_task(project, id)?
                                .into_iter()
                                .filter(|a| {
                                    matches!(a.state, AttemptState::Started | AttemptState::Stopped)
                                })
                                .map(|a| a.seat)
                                .collect();
                            clear_wait(tx, project, &mut task, &seats, now)?;
                        }
                        contract_changed.push((id.clone(), version));

                        // An attempt that is working on the task hears about the
                        // update at its next idle point (T-8): the marker holds
                        // the newest version, so two bumps before the lane looks
                        // still give one delivery. A handed-in attempt gets
                        // none — its review and verdict follow the version rule.
                        if let Some(mut attempt) = tx
                            .attempts_of_task(project, id)?
                            .into_iter()
                            .rev()
                            .find(|attempt| attempt.state.occupies_seat())
                        {
                            attempt.pending_update = Some(version);
                            attempt.updated = now;
                            tx.update_attempt(&attempt)?;
                        } else if let Some(handed_in) = tx
                            .attempts_of_task(project, id)?
                            .into_iter()
                            .rev()
                            .find(|attempt| attempt.state == AttemptState::Submitted)
                        {
                            // A change to a handed-in task is told to its lane
                            // at once: a pass on the old version cannot
                            // complete the new one, so the attempt comes back
                            // as a rework, and the lane learns now what it
                            // will rework to, not after a review it cannot
                            // pass.
                            tx.insert_message(&NewMessage {
                                meta: None,
                                project: project.to_string(),
                                thread: format!("{id}:contract"),
                                task: Some(id.clone()),
                                attempt: Some(handed_in.n),
                                sender: by_seat.to_string(),
                                sender_gen: by_gen,
                                recipient: handed_in.seat.clone(),
                                kind: MsgKind::Instruction,
                                urgent: false,
                                body: format!(
                                    "{id} contract changed to v{version} while attempt {} is under review on v{}: that attempt comes back to you as a rework on v{version}. Read `gear --show {id}` now; keep working on your current task.",
                                    handed_in.n, handed_in.adopted_version
                                ),
                                reply_to: None,
                                needs_ack: false,
                                state: MsgState::Open,
                                created: now,
                            })?;
                            changed_under_review.push((id.clone(), handed_in.n));
                        }
                    }
                }
                tx.update_task(&task)?;
            }
        }
    }

    // Unmentioned non-terminal tasks keep their relative order after the listed
    // ones; the terminal ones keep their rank.
    let mut rest: Vec<TaskRow> = existing
        .values()
        .filter(|task| !mentioned.contains(&task.id) && !task.state.is_terminal())
        .cloned()
        .collect();
    rest.sort_by(|a, b| (a.rank, &a.id).cmp(&(b.rank, &b.id)));
    let mut not_mentioned: Vec<String> = Vec::new();
    let mut rank = draft.queue.len() as i64;
    for mut task in rest {
        rank += 1;
        task.rank = rank;
        task.updated = now;
        // T-624: an unmentioned member keeps the spread the apply computed,
        // not the one the previous apply left in its stored deps.
        task.deps = graph.get(&task.id).cloned().unwrap_or_default();
        tx.update_task(&task)?;
        not_mentioned.push(task.id);
    }

    // (4) The features' integration tasks (M6.2): one per feature, created in
    // the apply that first names a member, and kept equal to the members that
    // are not cancelled. Its branch is the feature's, so its merge is the one
    // that brings the whole feature to the integration branch, where the full
    // gate runs once.
    for work in &features.works {
        // A landed feature is left alone (T-578 F2): no new carrier is minted
        // and its deps are not wiped to the open members it has none of.
        if work.touch_carrier {
            if work.new_carrier {
                rank += 1;
                let task = TaskRow {
                    repo: work.repo.clone(),
                    base: work.base.clone(),
                    gate: work.gate.clone(),
                    rework_estimate_min: None,
                    project: project.to_string(),
                    id: work.carrier.clone(),
                    rank,
                    state: TaskState::Ready,
                    priority: work.priority.clone(),
                    lane: Some(work.lane.clone()),
                    milestone: work.milestone.clone(),
                    required: false,
                    contract_version: 1,
                    deps: work.deps.clone(),
                    followup_of: None,
                    wait_on: None,
                    wait_cond: None,
                    rework_note: None,
                    estimate_min: Some(10),
                    issue: work.issue,
                    updated: now,
                };
                tx.insert_task(&task)?;
                let goal = work.carrier_goal();
                let accept = work.carrier_accept();
                tx.insert_contract(&ContractRow {
                    project: project.to_string(),
                    task: work.carrier.clone(),
                    version: 1,
                    goal: goal.clone(),
                    accept: accept.clone(),
                    evidence_files: Vec::new(),
                    evidence_due_min: None,
                    body: format!("goal: {goal}\naccept: {accept}\n"),
                    created: now,
                    mechanical: None,
                })?;
                tx.set_task_branch_override(project, &work.carrier, &work.branch)?;
                tx.set_feature_carrier(project, &work.feature, &work.carrier)?;
                created.push(work.carrier.clone());
            } else {
                let mut task = tx.get_task(project, &work.carrier)?.ok_or_else(|| {
                    bad(
                        work.line,
                        format!(
                            "feature {}: its integration task {} is gone",
                            work.feature, work.carrier
                        ),
                    )
                })?;
                task.deps = work.deps.clone();
                if let Some(issue) = work.issue {
                    task.issue = Some(issue);
                }
                task.updated = now;
                tx.update_task(&task)?;
                tx.set_task_branch_override(project, &work.carrier, &work.branch)?;
            }
        }
        // The members keep no issue: it is the carrier's. They also wait for
        // the feature's outside deps (T-587), the members this draft does not
        // name included.
        for member in &work.members {
            let Some(mut task) = tx.get_task(project, member)? else {
                continue;
            };
            let mut changed = false;
            if task.issue.is_some() {
                task.issue = None;
                changed = true;
            }
            if let Some(deps) = graph.get(member) {
                if task.deps != *deps {
                    task.deps = deps.clone();
                    changed = true;
                }
            }
            if changed {
                task.updated = now;
                tx.update_task(&task)?;
            }
        }
    }

    // (2) The rewrites land in the store (T-587), for the tasks this draft does
    // not name too: a task outside a feature waits for the feature's
    // integration task, never for a member whose work is not on the
    // integration branch yet.
    for (id, deps) in &graph {
        let Some(before) = existing.get(id) else {
            continue;
        };
        if before.deps == *deps {
            continue;
        }
        let Some(mut task) = tx.get_task(project, id)? else {
            continue;
        };
        if task.deps == *deps {
            continue;
        }
        task.deps = deps.clone();
        task.updated = now;
        tx.update_task(&task)?;
    }

    // Staff (T-55): park/hold/retire/release move a lane seat of this project
    // in this transaction; a target already reached is skipped. `remerge` (T-92)
    // is not a seat: it queues a new merge op for a task whose merge failed.
    for item in &draft.staff {
        if matches!(
            item,
            StaffItem::Rebind { .. } | StaffItem::RebindCancel { .. } | StaffItem::Drop { .. }
        ) {
            continue;
        }
        if let StaffItem::Remerge { task, .. } = item {
            // T-92 F1: a candidate that is already on the integration branch
            // needs no new merge op; the remerge only settles its failed-merge
            // item and says so.
            if let Some(note) = remerge(
                tx,
                project,
                task,
                staff_line(item),
                now,
                already_merged.contains(task),
            )? {
                warnings.push(note);
            }
            // The decision log (design §7.4): a staff line is a decision.
            record_gear_decision(
                tx,
                project,
                &voyage,
                applied_version,
                "staff",
                &staff_text(item),
                None,
                &staff_text(item),
                now,
            )?;
            continue;
        }
        if let StaffItem::MergeFirst { task, .. } = item {
            mark_merge_first(tx, project, task, staff_line(item))?;
            staffed.push(format!("merge-first {task}"));
            record_gear_decision(
                tx,
                project,
                &voyage,
                applied_version,
                "staff",
                &staff_text(item),
                None,
                &staff_text(item),
                now,
            )?;
            continue;
        }
        if let StaffItem::Retry { lane, .. } = item {
            retry_lane(tx, project, lane, staff_line(item), now)?;
            staffed.push(format!("retry {lane}"));
            record_gear_decision(
                tx,
                project,
                &voyage,
                applied_version,
                "staff",
                &staff_text(item),
                None,
                &staff_text(item),
                now,
            )?;
            continue;
        }
        if let StaffItem::Release { name, .. } = item {
            release_seat(tx, project, name, staff_line(item), agents, now)?;
            staffed.push(format!("release {name}"));
            record_gear_decision(
                tx,
                project,
                &voyage,
                applied_version,
                "staff",
                &staff_text(item),
                None,
                &staff_text(item),
                now,
            )?;
            continue;
        }
        if let StaffItem::Restart { name, .. } = item {
            restart_seat(tx, project, name, staff_line(item), now)?;
            staffed.push(format!("restart {name}"));
            record_gear_decision(
                tx,
                project,
                &voyage,
                applied_version,
                "staff",
                &staff_text(item),
                None,
                &staff_text(item),
                now,
            )?;
            continue;
        }
        if let StaffItem::Raise {
            role,
            to,
            until,
            reason,
            line,
        } = item
        {
            // T-467: the user-confirmed raise of a count for a backlog. It
            // lives in the store, not in the config, and the engine returns
            // the count by itself when the end condition holds.
            let row = tx.get_project(project)?.ok_or_else(|| {
                GearError::new(ErrorCode::NoTarget, format!("no project {project}"))
            })?;
            let config = crate::config::parse(&row.config_toml).map_err(|e| {
                bad(
                    *line,
                    format!("the project config cannot be read: {}", e.detail),
                )
            })?;
            let from = config.quota.temps;
            if *to <= from {
                return Err(bad(
                    *line,
                    format!("`raise {role}` must be above the configured count {from} (got {to})"),
                ));
            }
            let key = format!("engine.review_raise.{project}");
            let value = serde_json::json!({
                "from": from,
                "to": to,
                "until": until,
                "reason": reason,
                "at": now,
                "plan_version": applied_version,
            });
            tx.set_meta(&key, &value.to_string())?;
            let message = format!("raise {role} {from}->{to} until={until}: {reason}");
            staffed.push(message);
            record_gear_decision(
                tx,
                project,
                &voyage,
                applied_version,
                "staff",
                &staff_text(item),
                Some(reason.clone()),
                &staff_text(item),
                now,
            )?;
            continue;
        }
        let (lane, verb, target, reason) = match item {
            StaffItem::Park {
                lane,
                until,
                until_task,
                ..
            } => {
                let reason = match (until, until_task) {
                    (Some(until), _) => format!("until={until}"),
                    (_, Some(task)) => format!("until-task={task}"),
                    _ => {
                        return Err(bad(
                            staff_line(item),
                            "`park` needs `until=` or `until-task=`",
                        ))
                    }
                };
                (lane, "park", SeatState::Parked, reason)
            }
            StaffItem::Hold { lane, reason, .. } => {
                (lane, "hold", SeatState::Held, format!("hold: {reason}"))
            }
            StaffItem::Retire { lane, .. } => {
                (lane, "retire", SeatState::Retiring, "retire".to_string())
            }
            StaffItem::Temp { .. } => {
                return Err(bad(
                    staff_line(item),
                    "`temp` staff lines are not in this cut",
                ))
            }
            StaffItem::Remerge { .. } => unreachable!("remerge is applied above"),
            StaffItem::MergeFirst { .. } => unreachable!("merge-first is applied above"),
            StaffItem::Retry { .. } => unreachable!("retry is applied above"),
            StaffItem::Release { .. } => unreachable!("release is applied above"),
            StaffItem::Restart { .. } => unreachable!("restart is applied above"),
            StaffItem::Rebind { .. } => unreachable!("rebind is applied above"),
            StaffItem::RebindCancel { .. } => unreachable!("rebind is applied above"),
            StaffItem::Drop { .. } => unreachable!("drop is applied after the voyages"),
            StaffItem::Raise { .. } => unreachable!("raise is applied above"),
        };
        let seat_id = format!("{project}:{lane}");
        let seat = tx.get_seat(&seat_id)?.ok_or_else(|| {
            bad(
                staff_line(item),
                format!("no seat {seat_id} in this project"),
            )
        })?;
        if seat.role != SeatRole::Lane {
            return Err(bad(
                staff_line(item),
                format!(
                    "seat {seat_id} is a {} seat, staff lines name lanes",
                    seat.role.as_str()
                ),
            ));
        }
        if seat.state == target {
            // Staff is a target, not a command: already there, nothing to do.
            // The captain still made a decision (design §7.4), so it is
            // logged — once. The result says so too (T-303): a line that
            // does nothing must not be silent.
            warnings.push(format!(
                "- {verb} {lane}: the lane is already {}, nothing to do",
                seat.state.as_str()
            ));
            record_gear_decision(
                tx,
                project,
                &voyage,
                applied_version,
                "staff",
                &staff_text(item),
                None,
                &staff_text(item),
                now,
            )?;
            continue;
        }
        require_transition(
            SeatState::can_transition(SeatRole::Lane, seat.state, target),
            "seat",
            seat.state.as_str(),
            target.as_str(),
        )
        .map_err(|_| {
            bad(
                staff_line(item),
                format!(
                    "seat {seat_id} cannot go from {} to {}",
                    seat.state.as_str(),
                    target.as_str()
                ),
            )
        })?;
        tx.set_seat_state(&seat_id, target, Some(&reason), now)?;
        staffed.push(format!("{verb} {lane}"));
        // The decision log (design §7.4): a staff line is a decision.
        record_gear_decision(
            tx,
            project,
            &voyage,
            applied_version,
            "staff",
            &staff_text(item),
            None,
            &staff_text(item),
            now,
        )?;
    }

    let version = current + 1;
    // Settle the verdicts, after the queue writes and before the plan row:
    // an error aborts the whole apply, so nothing of it is kept.
    let mut settled: Vec<String> = Vec::new();
    for line in &draft.verdicts {
        if line.own {
            crate::tasks::record_own(
                tx,
                project,
                &line.task,
                &line.candidate,
                line.evidence.as_deref().unwrap_or_default(),
                by_seat,
                now,
            )
            .map_err(|e| bad(line.line, e.detail))?;
            settled.push(line.task.clone());
            continue;
        }
        // A pass over a failed review says why (design §7.4): the captain
        // overrules the reviewer, and the reason is recorded.
        let failed_review = tx
            .get_review_verdict(project, &line.task, line.attempt)?
            .is_some_and(|review| !review.passed);
        if line.pass && failed_review && line.why.is_none() {
            return Err(bad(
                line.line,
                "a pass over a failed review needs why=\"…\"",
            ));
        }
        let verdict = crate::tasks::Verdict {
            project: project.to_string(),
            task: line.task.clone(),
            attempt: line.attempt,
            contract_version: line.contract,
            candidate: line.candidate.clone(),
            pass: line.pass,
            evidence: line.evidence.clone(),
            rework: line.rework.clone(),
            // The task whose merge landed this work (design §10.7, row
            // B03-01); the settle decides what it means.
            integrated_by: line.integrated_by.clone(),
            by_seat: by_seat.to_string(),
        };
        crate::tasks::settle(tx, &verdict, now)?;
        // The review item of that attempt is settled with the verdict (T-187):
        // the captain does not have to resolve it by hand.
        crate::tasks::resolve_review_items(
            tx,
            project,
            &line.task,
            line.attempt,
            &format!("settled in plan {applied_version}"),
            now,
        )?;
        // The decision log (design §7.4): a pass over a failed review is an
        // override, a fail is a rework.
        if line.pass {
            if failed_review {
                record_gear_decision(
                    tx,
                    project,
                    &voyage,
                    applied_version,
                    "override",
                    &format!(
                        "{} attempt {} passed over a failed review",
                        line.task, line.attempt
                    ),
                    line.why.clone(),
                    &format!("{}|{}", line.task, line.attempt),
                    now,
                )?;
            }
        } else {
            record_gear_decision(
                tx,
                project,
                &voyage,
                applied_version,
                "rework",
                line.rework.as_deref().unwrap_or_default(),
                None,
                &format!("{}|{}", line.task, line.attempt),
                now,
            )?;
        }
        // The minutes the rework round gets (design §5.1): written after the
        // settle, which writes the task row itself.
        if let Some(minutes) = line.estimate {
            tx.set_task_rework_estimate(project, &line.task, Some(minutes))?;
        }
        settled.push(format!(
            "{} attempt {} {}",
            line.task,
            line.attempt,
            if line.pass { "pass" } else { "fail" }
        ));
    }

    // A park whose time has come ends (T-190) — after the staff lines and
    // the verdicts, so an explicit release in this apply runs against the
    // state the captain saw, and the parks that are left end here.
    end_parked_lanes(tx, project, agents, now)?;

    // A retired lane comes back when a task names it again (T-247): a config
    // re-apply alone never revives a lane, a Ready task on that lane does —
    // and only while the lane is still in the project's config and the lane
    // quota has a free slot (T-304).
    let lanes: Vec<String> = match project_config(tx, project)? {
        Some(config) => config.lanes.into_iter().map(|lane| lane.name).collect(),
        None => Vec::new(),
    };
    // The lanes this apply brings back (T-563): the warning about a task on a
    // lane nobody works must not fire for a lane it has just staffed.
    let mut revived: Vec<String> = Vec::new();
    if !lanes.is_empty() {
        let tasks = tx.tasks_of_project(project)?;
        let quota = tx
            .get_project(project)?
            .map(|row| row.quota_lanes)
            .unwrap_or_default();
        let seats = tx.seats_of_project(project)?;
        // The running lanes, counted once and advanced after every revival in
        // this apply: a second revival must see the slot the first one took
        // (T-304, review F1). `set_seat_state` writes the store, not `seats`.
        let mut running = seats
            .iter()
            .filter(|seat| seat.role == SeatRole::Lane && seat.state != SeatState::Retired)
            .count();
        for seat in &seats {
            if seat.role != SeatRole::Lane || seat.state != SeatState::Retired {
                continue;
            }
            if !lanes.contains(&seat.name) {
                continue;
            }
            if !tasks.iter().any(|task| {
                task.lane.as_deref() == Some(seat.name.as_str()) && task.state == TaskState::Ready
            }) {
                continue;
            }
            // The quota counts the lane seats that are not Retired: a lane
            // that is already retired keeps its seat and takes no slot, so a
            // full quota leaves it retired (T-304).
            if running as i64 >= quota {
                let warning = format!(
                    "lane {} stays retired: {running} lanes run and the quota allows {quota}; retire another lane or raise [quota] lanes",
                    seat.name
                );
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
                continue;
            }
            tx.set_seat_state(
                &seat.id,
                SeatState::Queued,
                Some("a task names it again"),
                now,
            )?;
            running += 1;
            staffed.push(format!("start {}", seat.name));
            revived.push(seat.name.clone());
        }
    }

    // T-563: a task on a lane nobody works will never start (prometheus,
    // 2026-11-04: four `now` tasks went to retired lanes). A warning, never a
    // refusal: the apply stands, the captain is told.
    for warning in retired_lane_warnings(tx, project, &revived)? {
        warnings.push(warning);
    }

    // T-473: two Ready tasks on different lanes that name one file are a
    // warning, not a refusal: a lane works its queue in order, but the file
    // may need both.
    for warning in shared_file_warnings(tx, project)? {
        warnings.push(warning);
    }

    // M7.3: an estimate far from the measured speed of the lane's model is
    // named, never refused.
    if let Some(config) = &config {
        if !estimate_changes.is_empty() {
            let speeds = crate::speed::measured(tx, now)?;
            for (id, estimate) in estimate_changes {
                if let Some(warning) =
                    estimate_warning(tx, config, project, &speeds, &id, estimate)?
                {
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                }
            }
        }
    }

    tx.insert_plan(&PlanRow {
        project: project.to_string(),
        version,
        draft: text.to_string(),
        applied: now,
        by_seat: Some(by_seat.to_string()),
        by_gen: Some(by_gen),
    })?;

    Ok(ApplyResult {
        version,
        warnings,
        created,
        labels: labels.into_iter().collect(),
        contract_changed,
        changed_under_review,
        not_mentioned,
        settled,
        staffed,
        cancelled,
        resolved,
        milestone_blocks,
        rewritten,
    })
}

/// One feature of a plan apply (M6.2): the tasks marked `feature: F-<n>`, the
/// integration task that brings them to the integration branch, and the branch
/// their own work is merged into.
#[derive(Debug, Clone)]
struct FeatureWork {
    /// `F-<n>`, as the block writes it.
    feature: String,
    /// The feature's branch: `[conventions].feature_branch` with `{project}`
    /// and `{feature}` filled in.
    branch: String,
    /// What a member's gate becomes: `[conventions].feature_check`, or `true`
    /// when the project names none (a member's merge runs no gate).
    check: String,
    /// The feature's integration task: the one the store names, or a new id.
    /// Empty when the feature has no member that is not terminal and names no
    /// carrier: a landed feature needs none (T-578 F2).
    carrier: String,
    /// The apply creates the carrier.
    new_carrier: bool,
    /// The apply creates or updates the carrier at all: a feature whose
    /// members are all terminal and whose carrier is on record is left alone
    /// (T-578 F2).
    touch_carrier: bool,
    /// The members that are not cancelled, by task number.
    members: Vec<String>,
    /// The members a carrier waits for: the ones that are not terminal, so a
    /// member added after the feature landed starts a carrier over itself
    /// only.
    deps: Vec<String>,
    /// The members' goals, one per line, for the carrier's goal.
    goals: Vec<String>,
    /// The lane the carrier goes to: the one holding most members.
    lane: String,
    milestone: Option<String>,
    /// The highest priority of the members.
    priority: String,
    /// The issue every member names, if any: it moves to the carrier.
    issue: Option<i64>,
    /// The integration branch the carrier's work lands on.
    integration: String,
    /// The carrier's own repo, base and gate: its lane's, as a normal task —
    /// it meets the full gate, never the feature's check.
    repo: Option<String>,
    base: Option<String>,
    gate: Option<String>,
    /// The draft line that first names the feature, for a refusal to name.
    line: usize,
}

impl FeatureWork {
    /// `Integrate feature F-<n>: <the members' goals, one per line>`.
    fn carrier_goal(&self) -> String {
        let mut goal = format!("Integrate feature {}:", self.feature);
        for line in &self.goals {
            goal.push_str(&format!("\n{line}"));
        }
        goal
    }

    /// The carrier's accept line: the full gate, on the feature merged into the
    /// integration branch.
    fn carrier_accept(&self) -> String {
        format!(
            "the full gate passes on the feature branch merged into {}",
            self.integration
        )
    }
}

/// The features of one apply: every task's feature mark after it, and one work
/// per feature that has members.
#[derive(Debug, Clone)]
struct Features {
    works: Vec<FeatureWork>,
    /// task → `F-<n>`, as this apply leaves it.
    marks: BTreeMap<String, String>,
}

impl Features {
    fn work(&self, feature: &str) -> Option<&FeatureWork> {
        self.works.iter().find(|work| work.feature == feature)
    }

    /// The feature a task belongs to after this apply, if any.
    fn mark(&self, task: &str) -> Option<&str> {
        self.marks.get(task).map(String::as_str)
    }
}

/// The features a plan's queue blocks name, and the one integration task each
/// of them gets (M6.2). Nothing is written for a project that names no
/// `feature:` line and holds no member.
///
/// A member's work goes on the feature's branch and its merge runs the
/// feature's check, never the project's gate: the feature reaches the
/// integration branch once, through its carrier, where the full gate runs. The
/// carrier is a normal task of its lane's repo (integration base, full gate)
/// whose branch is the feature's, its deps are the members that are not
/// cancelled, and every member's `issue:` moves to it.
fn feature_work(
    tx: &Tx<'_>,
    project: &str,
    draft: &Draft,
    existing: &BTreeMap<String, TaskRow>,
    new_ids: &BTreeMap<usize, String>,
    stored_config: Option<&crate::config::ProjectConfig>,
) -> GearResult<Features> {
    let conventions = stored_config
        .map(|config| config.conventions.clone())
        .unwrap_or_default();
    // The feature each task is marked with after this apply.
    let mut marks: BTreeMap<String, String> = BTreeMap::new();
    for task in existing.values() {
        if let Some(feature) = tx.task_feature(project, &task.id)? {
            marks.insert(task.id.clone(), feature);
        }
    }
    let mut cancelled: BTreeSet<String> = existing
        .values()
        .filter(|task| task.state == TaskState::Cancelled)
        .map(|task| task.id.clone())
        .collect();
    // The blocks of this draft, by the task they write, and the first line that
    // names each feature.
    let mut drafted: BTreeMap<String, (usize, &QueueItem)> = BTreeMap::new();
    let mut first_line: BTreeMap<String, usize> = BTreeMap::new();
    for (index, item) in draft.queue.iter().enumerate() {
        let Some(id) = item.id.clone().or_else(|| new_ids.get(&index).cloned()) else {
            continue;
        };
        if item.state.as_deref() == Some("cancelled") {
            cancelled.insert(id.clone());
        }
        if let Some(feature) = &item.feature {
            if feature.is_empty() {
                marks.remove(&id);
            } else {
                marks.insert(id.clone(), feature.clone());
                first_line.entry(feature.clone()).or_insert(item.line);
            }
        }
        drafted.insert(id, (index, item));
    }
    // The members of each feature: the marked tasks that are not cancelled.
    let mut members: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, feature) in &marks {
        if cancelled.contains(id) {
            continue;
        }
        members.entry(feature.clone()).or_default().push(id.clone());
    }
    let number = |id: &str| id.trim_start_matches("T-").parse::<i64>().unwrap_or(0);
    for list in members.values_mut() {
        list.sort_by_key(|id| number(id));
    }

    let mut works: Vec<FeatureWork> = Vec::new();
    for (feature, members) in &members {
        let line = first_line.get(feature).copied().unwrap_or(0);
        // (2) A feature holds a set of tasks a captain can still hold in mind
        // and review as one: more is a voyage of its own.
        let cap = conventions.feature_max_tasks;
        if members.len() as u32 > cap {
            return Err(bad(
                line,
                format!(
                    "feature {feature} holds {} tasks, over the project's cap of {cap} ([conventions] feature_max_tasks): bigger work is a voyage of its own",
                    members.len()
                ),
            ));
        }
        // The lane with the most members, ties to the first in the draft; the
        // first member's milestone; the highest priority; the goals; the one
        // issue the members name.
        let mut lanes: Vec<(String, usize)> = Vec::new();
        let mut milestone: Option<String> = None;
        let mut highest: Option<(u8, String)> = None;
        let mut named_issues: Vec<(String, i64)> = Vec::new();
        let mut goals: Vec<String> = Vec::new();
        for id in members {
            let task = existing.get(id);
            let item = drafted.get(id).map(|(_, item)| *item);
            let lane = item
                .and_then(|item| item.lane.clone())
                .or_else(|| task.and_then(|task| task.lane.clone()))
                .unwrap_or_default();
            match lanes.iter_mut().find(|(name, _)| *name == lane) {
                Some((_, count)) => *count += 1,
                None => lanes.push((lane, 1)),
            }
            if milestone.is_none() {
                milestone = item
                    .and_then(|item| item.milestone.clone())
                    .or_else(|| task.and_then(|task| task.milestone.clone()));
            }
            let (order, name) = match item {
                Some(item) => (
                    priority_order(priority_str(item.priority)),
                    priority_str(item.priority).to_string(),
                ),
                None => {
                    let name = task.map(|task| task.priority.clone()).unwrap_or_default();
                    (priority_order(&name), name)
                }
            };
            if highest.as_ref().is_none_or(|(best, _)| order < *best) {
                highest = Some((order, name));
            }
            let issue = item
                .and_then(|item| item.issue)
                .and_then(|number| i64::try_from(number).ok())
                .or_else(|| task.and_then(|task| task.issue));
            if let Some(issue) = issue {
                named_issues.push((id.clone(), issue));
            }
            let goal = match item.and_then(|item| item.goal.clone()) {
                Some(goal) => Some(goal),
                None => match task {
                    Some(task) => tx
                        .get_contract(project, id, task.contract_version)?
                        .map(|contract| contract.goal),
                    None => None,
                },
            };
            if let Some(goal) = goal.filter(|goal| !goal.trim().is_empty()) {
                goals.push(goal);
            }
        }
        let mut lane = String::new();
        let mut most = 0usize;
        for (name, count) in &lanes {
            if *count > most {
                most = *count;
                lane = name.clone();
            }
        }
        // (5) The members' issue moves to the carrier, so a feature is one
        // issue, not one per task.
        let mut distinct: Vec<i64> = named_issues.iter().map(|(_, issue)| *issue).collect();
        distinct.sort_unstable();
        distinct.dedup();
        if distinct.len() > 1 {
            let detail: Vec<String> = named_issues
                .iter()
                .map(|(id, issue)| format!("{id} names #{issue}"))
                .collect();
            return Err(bad(
                line,
                format!(
                    "feature {feature}: every member must name the same issue or none ({}); the issue moves to the feature's integration task",
                    detail.join(", ")
                ),
            ));
        }
        let branch = conventions
            .feature_branch
            .replace("{project}", project)
            .replace("{feature}", &feature.to_lowercase());
        let check = conventions
            .feature_check
            .clone()
            .filter(|check| !check.trim().is_empty())
            .unwrap_or_else(|| "true".to_string());
        // (4) The carrier: the task the store names, or a new one when the
        // feature has none.
        //
        // A feature needs a carrier only while it has a member that is not
        // terminal (T-578 F2): re-applying a landed feature mints nothing, and
        // a member added after it landed — with a terminal carrier on record —
        // starts a fresh carrier over the members that are still open.
        let stored = tx.feature_carrier(project, feature)?;
        let open: Vec<String> = members
            .iter()
            .filter(|id| {
                existing
                    .get(*id)
                    .is_none_or(|task| !task.state.is_terminal())
            })
            .cloned()
            .collect();
        let had_carrier = stored.is_some();
        // A carrier still open is kept up to date even when every member is
        // done (Lawrence M2: T-93 and T-94 had both passed review, so T-100's
        // deps were never rebuilt and kept missing T-94). A carrier that is
        // Done but never merged is kept too (T-644, Lawrence M2: T-96 passed
        // review, went red at the full gate, and a member added to fix it
        // minted a new carrier instead of touching T-96).
        let carrier_unmerged_done = match stored.as_ref() {
            Some(carrier) => {
                existing
                    .get(carrier)
                    .is_some_and(|task| task.state == TaskState::Done)
                    && crate::tasks::merged_at(tx, project, carrier)?.is_none()
            }
            None => false,
        };
        let carrier_open = carrier_unmerged_done
            || stored.as_ref().is_some_and(|carrier| {
                existing
                    .get(carrier)
                    .is_some_and(|task| !task.state.is_terminal())
            });
        let (carrier, new_carrier, touch_carrier) = match (stored, open.is_empty()) {
            (Some(carrier), _) if carrier_open => (carrier, false, true),
            (stored, true) => (stored.unwrap_or_default(), false, false),
            (_, false) => (tx.next_id(project, 'T')?, true, true),
        };
        let fresh_over_landed = new_carrier && had_carrier;
        let (repo, base, gate, integration) = match stored_config {
            Some(config) => {
                let repo = config.repo_of_lane(&lane);
                (
                    Some(repo.path),
                    Some(repo.integration.clone()),
                    Some(repo.gate),
                    repo.integration,
                )
            }
            None => (None, None, None, conventions.integration.clone()),
        };
        works.push(FeatureWork {
            feature: feature.clone(),
            branch,
            check,
            carrier,
            new_carrier,
            touch_carrier,
            members: members.clone(),
            // Every member that is not cancelled, done ones included: a done
            // member may not be merged into the feature branch yet, and the
            // hand-in waits for each one's merge (Lawrence M2: T-94 was done,
            // not merged, and an apply left it out of T-100's deps, so T-100
            // was handed in without it). A fresh carrier over a landed feature
            // takes only the open members: the others landed with the old one.
            deps: if fresh_over_landed {
                open
            } else {
                members.clone()
            },
            goals,
            lane,
            milestone,
            priority: highest
                .map(|(_, name)| name)
                .unwrap_or_else(|| "should".to_string()),
            issue: distinct.first().copied(),
            integration,
            repo,
            base,
            gate,
            line,
        });
    }
    Ok(Features { works, marks })
}

/// How urgent a priority is: 0 is `now`, 4 is `wont`.
fn priority_order(priority: &str) -> u8 {
    match priority {
        "now" => 0,
        "must" => 1,
        "should" => 2,
        "could" => 3,
        _ => 4,
    }
}

fn bad(line: usize, detail: impl std::fmt::Display) -> GearError {
    GearError::new(ErrorCode::BadFormat, format!("line {line}: {detail}"))
}

/// Whether the plan describes this milestone (T-442): a `# Milestone <id>`
/// block in this file, or a voyage the store keeps a done sentence for (the
/// words of a block an earlier apply recorded, T-333).
fn milestone_described(
    tx: &Tx<'_>,
    project: &str,
    draft: &Draft,
    milestone: &str,
) -> GearResult<bool> {
    if draft
        .milestones
        .iter()
        .any(|(header, _)| crate::draft::milestone_parts(header).0 == milestone)
    {
        return Ok(true);
    }
    Ok(tx
        .get_voyage(project, milestone)?
        .and_then(|voyage| voyage.done)
        .is_some_and(|done| !done.trim().is_empty()))
}

/// The done tasks this draft cancels whose accepted work is **not** on their
/// integration branch (T-112): the only finished tasks that may be cancelled.
///
/// Git runs before the write transaction. A fetch comes first and any doubt —
/// a fetch that fails, a candidate git cannot place — is an error: a
/// cancellation is never accepted unchecked. A done task with no accepted
/// candidate has no landed work, so it may be cancelled too.
/// The verdicts that name the task whose merge landed the work
/// (design §10.7, row B03-01): the named task must be merged, and the
/// candidate must be an ancestor of the integration branch — otherwise the
/// work is not there and the verdict is refused.
///
/// The store is asked first, so the refusal names the task that is not
/// merged. Git runs before the write transaction, like the cancellation
/// check: a fetch comes first, and any doubt — a fetch that fails, a
/// candidate git cannot place — is an error: a verdict is never accepted
/// unchecked.
fn require_integrated_by(store: &mut Store, draft: &Draft) -> GearResult<()> {
    let wanted: Vec<(&String, &String, &String)> = draft
        .verdicts
        .iter()
        .filter(|line| line.pass)
        .filter_map(|line| {
            line.integrated_by
                .as_ref()
                .map(|by| (&line.task, &line.candidate, by))
        })
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let project = draft.project.clone();
    for (task, candidate, by) in wanted {
        // The named task must be merged: its merge is the one that landed
        // this work.
        let merged = store.read(|tx| crate::tasks::require_merged_at(tx, &project, by))?;
        let _ = merged;
        let config = crate::config::latest(store, &project)?;
        let lane = store
            .read(|tx| tx.get_task(&project, task))?
            .and_then(|row| row.lane);
        let repo = match lane.as_deref() {
            Some(lane) => config.repo_of_lane(lane),
            None => config.root_repo(),
        };
        // The candidate must be an ancestor of the integration branch: the
        // work is there because the candidate is (design §10.7, row B03-01,
        // contract v3 of T-165). A commit with the same tree but no ancestry
        // is not the work that landed.
        let reference = crate::base::fetch_integration(
            &repo.path,
            &config.conventions.remote,
            &repo.integration,
        )?;
        // A candidate the repository does not hold was never pushed: nothing
        // can place it, so the captain's ruling names the merge that landed
        // the work (Prometheus T-563: attempt 6 passed review, its commit
        // exists nowhere, and T-582's merge landed the branch).
        if !object_held(&repo.path, &config.conventions.remote, candidate) {
            continue;
        }
        let dir = std::path::Path::new(&repo.path);
        let landed = crate::base::landed_in(dir, &reference, candidate).map_err(|e| bad(0, e))?;
        if !landed {
            // M7.3: an integrated-by pass whose candidate differs from the
            // integration branch only in the voyage's records is accepted —
            // the records are the captain's own files, and the work landed.
            let changed = changed_between(dir, &reference, candidate).map_err(|e| bad(0, e))?;
            // A candidate that differs in nothing is not the work that landed
            // (T-205 F4: the same tree with no ancestry is refused); one that
            // differs only in the voyage's records is.
            let only_voyage = !changed.is_empty()
                && changed
                    .iter()
                    .all(|path| under_voyage(path, &repo.voyage_dir, &project));
            // alfred M1, 2026-11-19: under `merge_method = "squash"` the
            // integrator lands a new commit, so no candidate it carried is an
            // ancestor of the integration branch. The work landed with it
            // when the candidate is inside the integrator's accepted
            // candidate, the lane's commit before the squash (T-34 inside
            // T-57's; T-17's accepted rework was not inside T-61's).
            let inside = !only_voyage && {
                let carrier = store.read(|tx| {
                    Ok(tx
                        .attempts_of_task(&project, by)?
                        .into_iter()
                        .filter(|attempt| attempt.state == gear_model::AttemptState::Accepted)
                        .filter_map(|attempt| attempt.candidate)
                        .collect::<Vec<String>>())
                })?;
                carrier.iter().any(|carrier| {
                    Command::new("git")
                        .arg("-C")
                        .arg(dir)
                        .args(["merge-base", "--is-ancestor", candidate, carrier])
                        .status()
                        .is_ok_and(|status| status.success())
                })
            };
            if !only_voyage && !inside {
                return Err(bad(
                    0,
                    format!(
                        "{task}: the candidate {candidate} is not in {} nor inside {by}'s accepted candidate: a pass may name the task whose merge landed the work only when that work is in the integration branch",
                        repo.integration
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// The paths `git diff --name-only <reference> <candidate>` lists in `dir`.
fn changed_between(
    dir: &std::path::Path,
    reference: &str,
    candidate: &str,
) -> Result<Vec<String>, String> {
    let diffed = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["diff", "--name-only", reference, candidate])
        .output()
        .map_err(|error| {
            format!(
                "cannot diff {candidate} against {reference} in {}: {error}",
                dir.display()
            )
        })?;
    if !diffed.status.success() {
        return Err(format!(
            "cannot diff {candidate} against {reference} in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&diffed.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&diffed.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// Whether `path` lies under the project's voyage folder: `voyage_dir` with
/// `{project}` filled in, `{milestone}` matching any one folder.
fn under_voyage(path: &str, voyage_dir: &str, project: &str) -> bool {
    let template = voyage_dir.replace("{project}", project);
    let Some(at) = template.find("{milestone}") else {
        return false;
    };
    let prefix = &template[..at];
    let Some(rest) = path.strip_prefix(prefix) else {
        return false;
    };
    let Some((milestone, _)) = rest.split_once('/') else {
        return false;
    };
    !milestone.is_empty()
}

/// A done line's commit must be on the integration or the release branch
/// (M7.2): done means landed, so the captain records its own work only after
/// it pushed it there. Checked before the transaction, like a pass naming
/// the merge that landed the work.
fn require_own_commits(store: &mut Store, draft: &Draft) -> GearResult<()> {
    let own: Vec<&crate::draft::VerdictLine> =
        draft.verdicts.iter().filter(|line| line.own).collect();
    if own.is_empty() {
        return Ok(());
    }
    let project = draft.project.clone();
    let config = crate::config::latest(store, &project)?;
    let repo = config.root_repo();
    let remote = &config.conventions.remote;
    for line in own {
        let commit = &line.candidate;
        let mut landed = false;
        if object_held(&repo.path, remote, commit) {
            for branch in [&repo.integration, &repo.release] {
                let Ok(reference) = crate::base::fetch_integration(&repo.path, remote, branch)
                else {
                    continue;
                };
                if crate::base::contains(std::path::Path::new(&repo.path), commit, &reference)? {
                    landed = true;
                    break;
                }
            }
        }
        if !landed {
            return Err(bad(
                line.line,
                format!(
                    "{}: commit {commit} is not on {} or {}: run the gate, {} the work to {}, then record it done",
                    line.task,
                    remote.short(&repo.integration),
                    remote.short(&repo.release),
                    if remote.is_local() { "merge" } else { "push" },
                    repo.integration
                ),
            ));
        }
    }
    Ok(())
}

/// Whether the repository holds `candidate` as a commit, after one fetch of
/// the remote's branches when the clone does not have it yet. A git that
/// cannot answer counts as held, so the ancestry check still runs.
fn object_held(repo: &str, remote: &crate::origin::Origin, candidate: &str) -> bool {
    let held = || {
        Command::new("git")
            .args(["cat-file", "-e", &format!("{candidate}^{{commit}}")])
            .current_dir(repo)
            .output()
            .map(|out| out.status.success())
            .unwrap_or(true)
    };
    if held() {
        return true;
    }
    // Local mode has nothing to fetch: what the repository lacks, nobody has.
    let Some(remote) = remote.name() else {
        return false;
    };
    let _ = Command::new("git")
        .args(["fetch", "-q", remote])
        .current_dir(repo)
        .output();
    held()
}

/// The draft with a `retire` line for every lane and a `release` line for
/// every reviewer that is still up, when it lands a voyage (an open
/// `station M-<n>: land`) and no other voyage of the project is open. None
/// when the draft lands nothing.
fn with_landing_staff(store: &mut Store, draft: &Draft) -> GearResult<Option<Draft>> {
    let project = draft.project.clone();
    let lands = store.read(|tx| {
        for decision in &draft.decisions {
            let Some((id, response)) = decision
                .strip_prefix("station ")
                .and_then(|rest| rest.split_once(':'))
            else {
                continue;
            };
            let response = response.trim();
            if response != "land" && !response.starts_with("land ") {
                continue;
            }
            if let Some(message) = tx.get_message(&project, id.trim())? {
                if message.state != gear_model::MsgState::Resolved
                    || crate::station::relands(tx, &project, &message)?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    })?;
    if !lands {
        return Ok(None);
    }
    let seats = store.read(|tx| tx.seats_of_project(&project))?;
    let named: BTreeSet<String> = draft
        .staff
        .iter()
        .filter_map(|item| match item {
            StaffItem::Retire { lane, .. } => Some(lane.clone()),
            StaffItem::Release { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    let mut landed = draft.clone();
    for seat in seats {
        let name = seat
            .id
            .strip_prefix(&format!("{project}:"))
            .unwrap_or(&seat.id)
            .to_string();
        if named.contains(&name) {
            continue;
        }
        match seat.role {
            SeatRole::Lane
                if !matches!(
                    seat.state,
                    SeatState::Retiring | SeatState::Retired | SeatState::Queued
                ) =>
            {
                landed.staff.push(StaffItem::Retire {
                    line: 0,
                    lane: name,
                });
            }
            SeatRole::Temp if seat.state == SeatState::Active => {
                landed.staff.push(StaffItem::Release { line: 0, name });
            }
            _ => {}
        }
    }
    Ok(Some(landed))
}

fn cancellable_done_tasks(store: &mut Store, draft: &Draft) -> GearResult<BTreeSet<String>> {
    let wanted: Vec<&String> = draft
        .queue
        .iter()
        .filter(|item| item.state.as_deref() == Some("cancelled"))
        .filter_map(|item| item.id.as_ref())
        .collect();
    if wanted.is_empty() {
        return Ok(BTreeSet::new());
    }
    let project = draft.project.clone();
    // Only a done task's merge is in question (the config is not read for a
    // running one, and a test project may have none).
    let rows = store.read(|tx| {
        let mut rows: Vec<(String, Option<String>, Option<String>)> = Vec::new();
        for id in &wanted {
            let Some(task) = tx.get_task(&project, id)? else {
                continue; // the validation names a missing task
            };
            if task.state != TaskState::Done {
                continue;
            }
            let candidate = tx
                .attempts_of_task(&project, id)?
                .into_iter()
                .rev()
                .find(|attempt| attempt.state == AttemptState::Accepted)
                .and_then(|attempt| attempt.candidate);
            rows.push((id.to_string(), task.lane.clone(), candidate));
        }
        Ok(rows)
    })?;
    if !rows.iter().any(|(_, _, candidate)| candidate.is_some()) {
        // No candidate to look for: nothing to answer with git (and a project
        // without a readable config is not consulted for nothing).
        return Ok(BTreeSet::new());
    }
    let config = crate::config::latest(store, &project)?;
    let mut cancellable = BTreeSet::new();
    for (id, lane, candidate) in rows {
        let Some(candidate) = candidate else {
            // A done task with no accepted work has no candidate to look for;
            // it is not the case this opens (the plan refuses it as before).
            continue;
        };
        if !on_integration(&config, lane.as_deref(), &candidate)? {
            cancellable.insert(id);
        }
    }
    Ok(cancellable)
}

/// The remerge lines of this draft whose accepted candidate is already on the
/// integration branch (T-92 F1): a candidate that landed by another way — a
/// hand merge, another task that carried it — has nothing left to merge, and
/// its open `merge-failed:<task>` item would otherwise stay open forever.
///
/// A git failure does not put a task in the set: the remerge then runs as
/// before and the engine's merge confirms the already-merged candidate itself.
fn remerges_already_merged(store: &mut Store, draft: &Draft) -> GearResult<BTreeSet<String>> {
    let wanted: Vec<&String> = draft
        .staff
        .iter()
        .filter_map(|item| match item {
            StaffItem::Remerge { task, .. } => Some(task),
            _ => None,
        })
        .collect();
    if wanted.is_empty() {
        return Ok(BTreeSet::new());
    }
    let project = draft.project.clone();
    let (rows, text) = store.read(|tx| {
        let mut rows: Vec<(String, Option<String>, Option<String>)> = Vec::new();
        for id in &wanted {
            let Some(task) = tx.get_task(&project, id)? else {
                continue; // the remerge names a missing task
            };
            let candidate = tx
                .attempts_of_task(&project, id)?
                .into_iter()
                .rev()
                .find(|attempt| attempt.state == AttemptState::Accepted)
                .and_then(|attempt| attempt.candidate);
            rows.push((id.to_string(), task.lane.clone(), candidate));
        }
        let text = tx
            .get_project(&project)?
            .map(|row| row.config_toml)
            .unwrap_or_default();
        Ok((rows, text))
    })?;
    // A store written before a config was stored has nothing to ask git with,
    // and text that does not parse is not a gate here.
    if text.trim().is_empty() {
        return Ok(BTreeSet::new());
    }
    let Ok(config) = crate::config::parse(&text) else {
        return Ok(BTreeSet::new());
    };
    let mut already = BTreeSet::new();
    for (id, lane, candidate) in rows {
        let Some(candidate) = candidate else {
            continue; // the remerge names the missing attempt
        };
        if matches!(
            on_integration(&config, lane.as_deref(), &candidate),
            Ok(true)
        ) {
            already.insert(id);
        }
    }
    Ok(already)
}

/// Whether `candidate` is on the repo's integration branch at the project's
/// remote (T-112, T-257: `[conventions].remote`). The branch is fetched first:
/// a local tracking ref may be stale, and the answer must be about the remote
/// as it is now. Anything git cannot answer is an error, never a pass.
fn on_integration(
    config: &crate::config::ProjectConfig,
    lane: Option<&str>,
    candidate: &str,
) -> GearResult<bool> {
    let repo = match lane {
        Some(lane) => config.repo_of_lane(lane),
        None => config.root_repo(),
    };
    let Some(remote) = config.conventions.remote.name() else {
        // Local mode: the integration branch is here, as it is now.
        let reference = config.conventions.remote.branch_ref(&repo.integration);
        return crate::base::landed_in(std::path::Path::new(&repo.path), &reference, candidate)
            .map_err(|error| bad(0, error));
    };
    let reference = format!("refs/remotes/{remote}/{}", repo.integration);
    let fetched = Command::new("git")
        .args([
            "fetch",
            remote,
            &format!("{}:{}", repo.integration, reference),
        ])
        .current_dir(&repo.path)
        .output()
        .map_err(|e| {
            bad(
                0,
                format!(
                    "cannot fetch {} in {} to tell whether {candidate} is merged: {e}",
                    repo.integration, repo.path
                ),
            )
        })?;
    if !fetched.status.success() {
        return Err(bad(
            0,
            format!(
                "cannot fetch {} in {} to tell whether {candidate} is merged: {}",
                repo.integration,
                repo.path,
                String::from_utf8_lossy(&fetched.stderr).trim()
            ),
        ));
    }
    let placed = crate::base::landed_in(std::path::Path::new(&repo.path), &reference, candidate)
        .map_err(|error| bad(0, error))?;
    Ok(placed)
}

/// Close the open merge items of a task (T-112: a cancelled task; T-92 F1: a
/// remerge of an already-merged candidate): its failed merge, its push refusal
/// and its lost-merge word are history (T-563 left M-7875 open). `result` is the line the captain reads — "cancelled by
/// the captain" or "the candidate <sha> is already on the integration branch".
/// Returns the message ids that were closed.
fn resolve_merge_items(
    tx: &Tx<'_>,
    project: &str,
    task: &str,
    result: &str,
    now: Ts,
) -> GearResult<Vec<String>> {
    let mut resolved = Vec::new();
    for thread in [
        format!("merge-failed:{task}"),
        format!("push:{task}"),
        format!("merge-lost:{task}"),
    ] {
        for message in tx.thread_messages(project, &thread)? {
            if !matches!(
                message.state,
                gear_model::MsgState::Open | gear_model::MsgState::Waiting
            ) {
                continue;
            }
            gear_model::state::require_transition(
                gear_model::MsgState::can_transition(message.state, gear_model::MsgState::Resolved),
                "message",
                message.state.as_str(),
                gear_model::MsgState::Resolved.as_str(),
            )?;
            tx.update_message_state(
                project,
                &message.id,
                gear_model::MsgState::Resolved,
                Some(result),
                None,
                None,
                now,
            )?;
            resolved.push(message.id);
        }
    }
    Ok(resolved)
}

/// Staff and reviews belong to later cuts; a draft that carries them
/// is rejected whole.
fn reject_sections(draft: &Draft) -> GearResult<()> {
    // Staff targets park/hold/retire are applied (T-55); temp workers are not
    // in this cut yet.
    if let Some(item) = draft
        .staff
        .iter()
        .find(|item| matches!(item, StaffItem::Temp { .. }))
    {
        return Err(bad(
            staff_line(item),
            "`temp` staff lines are not in this cut",
        ));
    }
    if let Some(item) = draft.reviews.first() {
        let line = item.line;
        return Err(bad(
            line,
            "the `# Review` section is not supported in this cut",
        ));
    }
    Ok(())
}

/// The draft line of a staff item.
pub fn staff_line(item: &StaffItem) -> usize {
    match item {
        StaffItem::Temp { line, .. }
        | StaffItem::Park { line, .. }
        | StaffItem::Hold { line, .. }
        | StaffItem::Retire { line, .. }
        | StaffItem::Retry { line, .. }
        | StaffItem::Release { line, .. }
        | StaffItem::Restart { line, .. }
        | StaffItem::Remerge { line, .. }
        | StaffItem::MergeFirst { line, .. }
        | StaffItem::Rebind { line, .. }
        | StaffItem::RebindCancel { line, .. }
        | StaffItem::Drop { line, .. }
        | StaffItem::Raise { line, .. } => *line,
    }
}

/// A durable rebind request; the engine calls `reconcile_rebinds` each tick.
#[derive(serde::Serialize, serde::Deserialize)]
struct RebindRequest {
    repo: String,
    owns: Vec<String>,
}

pub fn rebind_pending_key(seat: &str) -> String {
    format!("lane-rebind:{seat}")
}

/// The lane's binding before a rebind (T-305): the repo's name ("" for the
/// project root) and the paths it owns.
fn lane_binding(
    tx: &Tx<'_>,
    project: &str,
    lane: &str,
    line: usize,
) -> GearResult<(String, Vec<String>)> {
    let row = tx
        .get_project(project)?
        .ok_or_else(|| bad(line, "project not found"))?;
    let config = crate::config::parse(&row.config_toml)?;
    let owns = config
        .lanes
        .iter()
        .find(|l| l.name == lane)
        .map(|l| l.owns.clone())
        .unwrap_or_default();
    Ok((config.repo_of_lane(lane).name, owns))
}

/// The preview of a rebind, which is the apply line itself (T-305): what
/// changes, old and new.
fn rebind_preview(
    old_repo: &str,
    new_repo: &str,
    old_owns: &[String],
    new_owns: &[String],
) -> String {
    let old = if old_repo.is_empty() {
        "root"
    } else {
        old_repo
    };
    let new = if new_repo.is_empty() {
        "root"
    } else {
        new_repo
    };
    format!(
        "repo {old} → {new}, owns [{}] → [{}]",
        old_owns.join(", "),
        new_owns.join(", ")
    )
}

/// `- rebind <lane> cancel` (T-305): the way back from a recorded request.
fn cancel_rebind(tx: &Tx<'_>, project: &str, lane: &str, line: usize) -> GearResult<String> {
    let seat_id = format!("{project}:{lane}");
    let seat = tx
        .get_seat(&seat_id)?
        .ok_or_else(|| bad(line, format!("no seat {seat_id}")))?;
    if seat.role != SeatRole::Lane || seat.state == SeatState::Retired {
        return Err(bad(line, "rebind needs a non-retired lane"));
    }
    if tx
        .get_meta(&format!("lane-rebind-applied:{seat_id}"))?
        .is_some_and(|v| !v.is_empty())
    {
        return Err(bad(
            line,
            format!("lane {lane} is still moving to its new worktree"),
        ));
    }
    let key = rebind_pending_key(&seat_id);
    if tx.get_meta(&key)?.is_some_and(|v| !v.is_empty()) {
        tx.set_meta(&key, "")?;
        // T-673: the waiting reason belongs to the request it was recorded for.
        tx.set_meta(&format!("lane-rebind-waiting:{seat_id}"), "")?;
        Ok(format!("rebind {lane}: the pending rebind is withdrawn"))
    } else {
        Ok(format!("rebind {lane}: nothing pending to withdraw"))
    }
}

fn rebind_config(
    tx: &Tx<'_>,
    project: &str,
    lane: &str,
    request: &RebindRequest,
    line: usize,
) -> GearResult<String> {
    let row = tx
        .get_project(project)?
        .ok_or_else(|| bad(line, "project not found"))?;
    let current = crate::config::parse(&row.config_toml)?;
    // The project root is the empty repo name (T-674): it is no `[[repos]]`
    // entry, and the lane's `repo` key is absent.
    if !request.repo.is_empty() && !current.repos.iter().any(|r| r.name == request.repo) {
        return Err(bad(line, format!("unknown repo {:?}", request.repo)));
    }
    let mut value: toml::Value = row
        .config_toml
        .parse()
        .map_err(|e| bad(line, format!("invalid config: {e}")))?;
    let lanes = value
        .get_mut("lanes")
        .and_then(toml::Value::as_array_mut)
        .ok_or_else(|| bad(line, "project has no lanes"))?;
    let entry = lanes
        .iter_mut()
        .find(|l| l.get("name").and_then(toml::Value::as_str) == Some(lane))
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| bad(line, format!("lane {lane:?} is not configured")))?;
    if request.repo.is_empty() {
        entry.remove("repo");
    } else {
        entry.insert("repo".into(), toml::Value::String(request.repo.clone()));
    }
    entry.insert(
        "owns".into(),
        toml::Value::Array(
            request
                .owns
                .iter()
                .cloned()
                .map(toml::Value::String)
                .collect(),
        ),
    );
    let text =
        toml::to_string(&value).map_err(|e| bad(line, format!("cannot serialize config: {e}")))?;
    let new = crate::config::parse(&text)?;
    let old_issues = crate::config::validate(&current);
    if let Some(issue) = crate::config::validate(&new)
        .into_iter()
        .find(|issue| !old_issues.contains(issue))
    {
        return Err(bad(line, format!("{}: {}", issue.field, issue.problem)));
    }
    Ok(text)
}

fn request_rebind(
    tx: &Tx<'_>,
    project: &str,
    lane: &str,
    repo: &str,
    owns: &[String],
    line: usize,
) -> GearResult<Vec<String>> {
    let seat_id = format!("{project}:{lane}");
    let seat = tx
        .get_seat(&seat_id)?
        .ok_or_else(|| bad(line, format!("no seat {seat_id}")))?;
    if seat.role != SeatRole::Lane || seat.state == SeatState::Retired {
        return Err(bad(line, "rebind needs a non-retired lane"));
    }
    if tx
        .get_meta(&format!("lane-rebind-applied:{seat_id}"))?
        .is_some_and(|v| !v.is_empty())
    {
        return Err(bad(
            line,
            format!("lane {lane} is still moving to its new worktree"),
        ));
    }
    let request = RebindRequest {
        repo: repo.into(),
        owns: owns.to_vec(),
    };
    rebind_config(tx, project, lane, &request, line)?; // validate before recording anything
                                                       // Include other lanes' pending targets as reservations. A conflicting
                                                       // pair must be refused in this transaction, not discovered repeatedly by
                                                       // the engine after both attempts finish.
    let row = tx
        .get_project(project)?
        .ok_or_else(|| bad(line, "project not found"))?;
    let mut projected = crate::config::parse(&row.config_toml)?;
    let old_issues = crate::config::validate(&projected);
    for other in tx
        .seats_of_project(project)?
        .into_iter()
        .filter(|s| s.role == SeatRole::Lane && s.id != seat_id)
    {
        let Some(raw) = tx
            .get_meta(&rebind_pending_key(&other.id))?
            .filter(|v| !v.is_empty())
        else {
            continue;
        };
        let pending: RebindRequest = serde_json::from_str(&raw)
            .map_err(|e| bad(line, format!("invalid pending rebind: {e}")))?;
        let target = projected
            .lanes
            .iter_mut()
            .find(|l| l.name == other.name)
            .ok_or_else(|| {
                bad(
                    line,
                    format!("pending lane {:?} is not configured", other.name),
                )
            })?;
        target.repo = if pending.repo.is_empty() {
            None
        } else {
            Some(pending.repo)
        };
        target.owns = pending.owns;
    }
    let target = projected
        .lanes
        .iter_mut()
        .find(|l| l.name == lane)
        .ok_or_else(|| bad(line, format!("lane {lane:?} is not configured")))?;
    target.repo = if request.repo.is_empty() {
        None
    } else {
        Some(request.repo.clone())
    };
    target.owns = request.owns.clone();
    if let Some(issue) = crate::config::validate(&projected)
        .into_iter()
        .find(|issue| !old_issues.contains(issue))
    {
        return Err(bad(line, format!("{}: {}", issue.field, issue.problem)));
    }
    let key = rebind_pending_key(&seat_id);
    let data = serde_json::to_string(&request).map_err(|e| bad(line, e))?;
    if tx
        .get_meta(&key)?
        .is_some_and(|old| !old.is_empty() && old != data)
    {
        return Err(bad(
            line,
            format!("lane {lane} already has a pending rebind"),
        ));
    }
    tx.set_meta(&key, &data)?;
    let mut waiting = rebind_holders(tx, project, lane, &seat_id, &request)?;
    waiting.sort();
    waiting.dedup();
    if waiting.is_empty() {
        apply_rebind(tx, project, lane, &seat_id, &request)?;
    }
    Ok(waiting)
}

/// The tasks whose open attempts a rebind waits for. An attempt parked on a
/// wait (its task has `wait_on`) does not hold a rebind that keeps the lane's
/// repo: the attempt only goes on once the lane has done other work, and the
/// pending rebind would stop that work from being assigned (Lawrence M4: web's
/// T-298 waited on T-297 while an owns change waited on T-298).
fn rebind_holders(
    tx: &Tx<'_>,
    project: &str,
    lane: &str,
    seat: &str,
    request: &RebindRequest,
) -> GearResult<Vec<String>> {
    let row = tx
        .get_project(project)?
        .ok_or_else(|| bad(0, "project not found"))?;
    let same_repo = crate::config::parse(&row.config_toml)?
        .repo_of_lane(lane)
        .name
        == request.repo;
    let mut holders = Vec::new();
    for attempt in tx.open_attempts_of_seat(seat)? {
        let parked = tx
            .get_task(project, &attempt.task)?
            .is_some_and(|task| task.wait_on.is_some());
        if !(same_repo && parked) {
            holders.push(attempt.task);
        }
    }
    Ok(holders)
}

fn apply_rebind(
    tx: &Tx<'_>,
    project: &str,
    lane: &str,
    seat: &str,
    request: &RebindRequest,
) -> GearResult<()> {
    let mut row = tx
        .get_project(project)?
        .ok_or_else(|| bad(0, "project not found"))?;
    let old_config = crate::config::parse(&row.config_toml)?;
    let text = rebind_config(tx, project, lane, request, 0)?;
    // Legacy tasks created before repo snapshots keep the old target as well.
    let old = old_config.repo_of_lane(lane);
    for mut task in tx
        .tasks_of_project(project)?
        .into_iter()
        .filter(|t| t.lane.as_deref() == Some(lane) && t.repo.is_none())
    {
        task.repo = Some(old.path.clone());
        if task.base.is_none() {
            task.base = Some(old.integration.clone());
        }
        if task.gate.is_none() {
            task.gate = Some(old.gate.clone());
        }
        tx.update_task(&task)?;
    }
    row.config_toml = text;
    row.config_version += 1;
    tx.update_project(&row)?;
    // The engine-side rebind can use this durable marker to move the worktree.
    if old.name != request.repo {
        let mut marker = serde_json::to_value(request).map_err(|e| bad(0, e))?;
        marker["old_repo"] = serde_json::Value::String(old.path.clone());
        tx.set_meta(&format!("lane-rebind-applied:{seat}"), &marker.to_string())?;
    }
    tx.set_meta(&rebind_pending_key(seat), "")?;
    Ok(())
}

/// Finish recorded requests after their last non-terminal attempt settles.
///
/// Each lane's request is applied in its own transaction (T-673): one that
/// cannot apply yet — its paths overlap a lane that still owns them — records
/// why under `lane-rebind-waiting:<seat id>` and waits for a later tick, while
/// the other lanes' requests land.
pub fn reconcile_rebinds(store: &mut Store, project: &str) -> GearResult<Vec<String>> {
    let seats: Vec<gear_store::SeatRow> = store.read(|tx| {
        Ok(tx
            .seats_of_project(project)?
            .into_iter()
            .filter(|seat| seat.role == SeatRole::Lane)
            .collect())
    })?;
    let mut changed = Vec::new();
    for seat in seats {
        let applied = store.write(|tx| {
            let Some(raw) = tx
                .get_meta(&rebind_pending_key(&seat.id))?
                .filter(|v| !v.is_empty())
            else {
                return Ok(false);
            };
            let request: RebindRequest = serde_json::from_str(&raw)
                .map_err(|e| bad(0, format!("invalid pending rebind: {e}")))?;
            if !rebind_holders(tx, project, &seat.name, &seat.id, &request)?.is_empty() {
                return Ok(false);
            }
            apply_rebind(tx, project, &seat.name, &seat.id, &request)?;
            Ok(true)
        });
        match applied {
            Ok(true) => {
                changed.push(seat.name.clone());
                store.write(|tx| tx.set_meta(&format!("lane-rebind-waiting:{}", seat.id), ""))?;
            }
            Ok(false) => {}
            Err(error) => {
                // This seat's write rolled back alone: the others go on. The
                // reason is recorded once, not on every tick.
                let key = format!("lane-rebind-waiting:{}", seat.id);
                store.write(|tx| {
                    if tx.get_meta(&key)?.as_deref() != Some(error.detail.as_str()) {
                        tx.set_meta(&key, &error.detail)?;
                    }
                    Ok(())
                })?;
            }
        }
    }
    Ok(changed)
}

/// `- retry <lane>` (T-82): a lane the engine parked in NeedsCheck, or lost
/// (Unknown), goes back to Queued with the reason "retried by the captain", so
/// the engine onboards it again — the captain's way back without an edit in
/// the store (trial G02, G04). Any other state is a transition the seat cannot
/// make: `BadTransition`.
fn retry_lane(tx: &Tx<'_>, project: &str, lane: &str, line: usize, now: Ts) -> GearResult<()> {
    let seat_id = format!("{project}:{lane}");
    let seat = tx
        .get_seat(&seat_id)?
        .ok_or_else(|| bad(line, format!("no seat {seat_id} in this project")))?;
    if seat.role != SeatRole::Lane {
        return Err(bad(
            line,
            format!(
                "seat {seat_id} is a {} seat, staff lines name lanes",
                seat.role.as_str()
            ),
        ));
    }
    if seat.state == SeatState::Queued {
        return Ok(()); // already there: a target, not a command
    }
    require_transition(
        SeatState::can_transition(SeatRole::Lane, seat.state, SeatState::Queued),
        "seat",
        seat.state.as_str(),
        SeatState::Queued.as_str(),
    )
    .map_err(|_| {
        GearError::new(
            ErrorCode::BadTransition,
            format!(
                "seat {seat_id} cannot go from {} to {}: only a lane in NeedsCheck or Unknown is retried",
                seat.state.as_str(),
                SeatState::Queued.as_str()
            ),
        )
    })?;
    let rebind_key = format!("engine.rebind.{seat_id}");
    if let Some(mut phase) = tx
        .get_meta(&rebind_key)?
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
    {
        if phase["phase"] == "exiting" {
            phase["phase"] = serde_json::Value::String("retry".into());
            tx.set_meta(&rebind_key, &phase.to_string())?;
        }
    }
    tx.set_seat_state(
        &seat_id,
        SeatState::Queued,
        Some("retried by the captain"),
        now,
    )?;
    Ok(())
}

/// `- release <lane>` (T-133) and `- release <reviewer>` (T-140): the captain
/// takes a seat out of the way.
///
/// A **lane**: a held lane goes back to the state the engine continues or
/// onboards from. A held lane whose agent is still in its pane continues where
/// it was — `Active`; one whose agent is gone goes back to `Queued`, so the
/// engine onboards it again (`- retry` refuses Held, and editing the store was
/// the captain's only way out, M3.1 machine recovery).
///
/// A **reviewer** (design §3.6): a reviewer seat in Standby — its agent alive,
/// its pane open, no job — goes to `Releasing`, and the engine closes the pane
/// as for any release. A reviewer with a job is refused while its agent is
/// there: the captain does not pull a live reviewer out of the review it is
/// doing. When its agent is gone, the seat is let go (see
/// [`release_reviewer`]).
///
/// Whether a lane's agent is still there is the session's fact, not the
/// store's (review F1): the store keeps the pane GEAR started an agent in, and
/// an agent that exits leaves that binding Active. So the target is `Active`
/// only when the caller brought the session's agents in and one of the
/// binding's kind sits in the binding's pane; a binding with no such agent,
/// and no binding at all, go back to `Queued`. An unread observation is not
/// "gone": the release is refused instead of guessed.
fn release_seat(
    tx: &Tx<'_>,
    project: &str,
    name: &str,
    line: usize,
    agents: Option<&[gear_herdr::AgentInfo]>,
    now: Ts,
) -> GearResult<()> {
    let seat_id = format!("{project}:{name}");
    let seat = tx
        .get_seat(&seat_id)?
        .ok_or_else(|| bad(line, format!("no seat {seat_id} in this project")))?;
    match seat.role {
        SeatRole::Lane => release_lane(tx, &seat, name, line, agents, now),
        SeatRole::Temp => release_reviewer(tx, &seat, name, agents, now),
        role => Err(bad(
            line,
            format!("seat {seat_id} is a {role} seat, staff lines name lanes and reviewers"),
        )),
    }
}

/// `- release <lane>` (T-133): a held lane is released: any other state is
/// a transition this line cannot mean, and it is refused with the reason.
///
/// A **parked** lane is released the same way (T-190): the captain's `- park
/// <lane> until=…` has no other way out, and a park whose time has come ends
/// by itself (see [`end_parked_lanes`]).
fn release_lane(
    tx: &Tx<'_>,
    seat: &gear_store::SeatRow,
    name: &str,
    line: usize,
    agents: Option<&[gear_herdr::AgentInfo]>,
    now: Ts,
) -> GearResult<()> {
    let seat_id = seat.id.clone();
    if !matches!(seat.state, SeatState::Held | SeatState::Parked) {
        return Err(GearError::new(
            ErrorCode::BadTransition,
            format!(
                "seat {seat_id} is {}, not held: only a lane in Held is released (`- hold {name} reason=…` puts it there); a Parked lane is released the same way",
                seat.state.as_str()
            ),
        ));
    }
    // The seat's binding is GEAR's record of the pane it started an agent in;
    // the session's agents say whether one is in that pane now.
    let binding = tx
        .get_binding(&seat_id, seat.generation)?
        .filter(|binding| binding.status == BindingStatus::Active);
    let running = match &binding {
        // No live binding: the agent was ended (a restart, a release) or never
        // bound. Either way there is none to continue with.
        None => false,
        Some(binding) => {
            let Some(agents) = agents else {
                return Err(bad(
                    line,
                    format!(
                        "cannot tell whether seat {seat_id}'s agent is still running: the session's agents were not read, so the release is refused and the lane stays held"
                    ),
                ));
            };
            agents.iter().any(|agent| {
                agent.pane_id == binding.pane_id
                    && agent.agent.as_deref() == Some(binding.kind.as_str())
            })
        }
    };
    let (target, reason) = if running {
        (
            SeatState::Active,
            "released by the captain: its agent continues",
        )
    } else {
        (
            SeatState::Queued,
            "released by the captain: its agent is gone",
        )
    };
    // A parked lane whose agent is gone is let go first (Parked → Held →
    // Queued): the seat states allow no direct Parked → Queued, the same way
    // a park that ended lets the lane go (T-190).
    let from = if seat.state == SeatState::Parked && target == SeatState::Queued {
        require_transition(
            SeatState::can_transition(SeatRole::Lane, SeatState::Parked, SeatState::Held),
            "seat",
            SeatState::Parked.as_str(),
            SeatState::Held.as_str(),
        )?;
        tx.set_seat_state(&seat_id, SeatState::Held, Some(reason), now)?;
        SeatState::Held
    } else {
        seat.state
    };
    require_transition(
        SeatState::can_transition(SeatRole::Lane, from, target),
        "seat",
        from.as_str(),
        target.as_str(),
    )?;
    tx.set_seat_state(&seat_id, target, Some(reason), now)?;
    Ok(())
}

/// End the parks whose time has come (T-190).
///
/// A lane the plan parked (`- park <lane> until=…` or `until-task=T-n`) goes
/// back to work when the park ends: **Active** when its agent is still in the
/// pane, **Queued** when the agent is gone (the engine onboards it again, as
/// for a released lane).
///
/// A lane parked on **quota** is left to the quota path: the engine's
/// `resume:<seat>` meta says so, and the quota park ends when the provider's
/// window starts again.
///
/// The plan's apply, `gear plan check` and the engine's tick call it: a park
/// that has passed must not keep a lane standing still.
pub fn end_parked_lanes(
    tx: &Tx<'_>,
    project: &str,
    agents: Option<&[gear_herdr::AgentInfo]>,
    now: Ts,
) -> GearResult<Vec<String>> {
    let mut ended = Vec::new();
    for seat in tx.seats_of_project(project)? {
        if seat.role != SeatRole::Lane || seat.state != SeatState::Parked {
            continue;
        }
        // A quota park is the quota path's business: it writes the resume
        // deadline under its own key (`engine.resume.<seat>`), and a park
        // without that deadline there is no quota park.
        if tx
            .get_meta(&format!("engine.resume.{}", seat.id))?
            .is_some_and(|deadline| !deadline.is_empty())
        {
            continue;
        }
        let Some(reason) = seat.state_reason.as_deref() else {
            continue;
        };
        let over = if let Some(until) = reason.strip_prefix("until=") {
            // The park ends at the time the captain wrote.
            match parse_rfc3339(until) {
                Some(at) => at <= now,
                None => false,
            }
        } else if let Some(task) = reason.strip_prefix("until-task=") {
            // The park ends when the task it waits for is done.
            tx.get_task(project, task)?
                .is_some_and(|task| task.state == TaskState::Done)
        } else {
            false
        };
        if !over {
            continue;
        }
        // The seat's binding is GEAR's record of the pane it started an agent
        // in; the session's agents say whether one is in that pane now.
        let binding = tx
            .get_binding(&seat.id, seat.generation)?
            .filter(|binding| binding.status == BindingStatus::Active);
        let running = match &binding {
            // No live binding: the agent was ended or never bound.
            None => false,
            Some(binding) => {
                let Some(agents) = agents else {
                    // Without the session's agents nobody may say whether the
                    // agent is there: the park stays.
                    continue;
                };
                agents.iter().any(|agent| {
                    agent.pane_id == binding.pane_id
                        && agent.agent.as_deref() == Some(binding.kind.as_str())
                })
            }
        };
        if running {
            require_transition(
                SeatState::can_transition(SeatRole::Lane, seat.state, SeatState::Active),
                "seat",
                seat.state.as_str(),
                SeatState::Active.as_str(),
            )?;
            tx.set_seat_state(&seat.id, SeatState::Active, Some("park ended"), now)?;
        } else {
            // The agent is gone: the lane is let go and the engine onboards it
            // again. Parked → Held → Queued are the transitions the seat states
            // allow.
            require_transition(
                SeatState::can_transition(SeatRole::Lane, seat.state, SeatState::Held),
                "seat",
                seat.state.as_str(),
                SeatState::Held.as_str(),
            )?;
            tx.set_seat_state(&seat.id, SeatState::Held, Some("park ended"), now)?;
            require_transition(
                SeatState::can_transition(SeatRole::Lane, SeatState::Held, SeatState::Queued),
                "seat",
                SeatState::Held.as_str(),
                SeatState::Queued.as_str(),
            )?;
            tx.set_seat_state(&seat.id, SeatState::Queued, Some("park ended"), now)?;
        }
        ended.push(format!("{}: the park ended", seat.name));
    }
    Ok(ended)
}

/// `- release <reviewer>` (T-140, design §3.6): a reviewer seat in `Standby` —
/// its agent alive, its pane open, no job — is released: the seat goes to
/// `Releasing` and the engine closes the pane as for any release.
///
/// A reviewer **in a job** is refused while its agent is there: the captain
/// does not pull a live reviewer out of the review it is doing. The refusal
/// names the task it is reviewing.
///
/// A reviewer in a job whose **agent is gone** is let go (T-303): the review
/// cannot finish, and the captain's line is the way out. The seat's task is
/// cleared and the seat goes to `Releasing`; the task stays `Verifying` with
/// its attempt handed in, and the engine's normal `start_reviews` pass starts
/// the review again. Whether the agent is gone is the session's fact, as for a
/// lane (review F1): without the session's agents the release is refused, not
/// guessed.
///
/// A reviewer in any other state (queued, starting, already released) is
/// refused with the reason: only a reviewer in Standby is idle enough to let
/// go of.
fn release_reviewer(
    tx: &Tx<'_>,
    seat: &gear_store::SeatRow,
    name: &str,
    agents: Option<&[gear_herdr::AgentInfo]>,
    now: Ts,
) -> GearResult<()> {
    // A reviewer with a job binding is reviewing it (§3.6: the binding ends
    // when the seat goes to Standby).
    if let Some(task) = seat.task_id.as_deref() {
        // The seat's binding is GEAR's record of the pane it started an agent
        // in; the session's agents say whether one is in that pane now.
        let binding = tx
            .get_binding(&seat.id, seat.generation)?
            .filter(|binding| binding.status == BindingStatus::Active);
        match (binding, agents) {
            (Some(binding), Some(agents)) => {
                let there = agents.iter().any(|agent| {
                    agent.pane_id == binding.pane_id
                        && agent.agent.as_deref() == Some(binding.kind.as_str())
                });
                if there {
                    return Err(GearError::new(
                        ErrorCode::BadTransition,
                        format!("{name} is reviewing {task}"),
                    ));
                }
                // The agent is gone mid-review: the seat is let go, the task
                // stays Verifying and the engine starts the review again.
                tx.clear_seat_task(&seat.id)?;
                tx.set_seat_state(
                    &seat.id,
                    SeatState::Releasing,
                    Some("released by the captain: its agent is gone mid-review"),
                    now,
                )?;
                return Ok(());
            }
            (Some(_), None) => {
                return Err(GearError::new(
                    ErrorCode::BadTransition,
                    format!(
                        "{name} is reviewing {task} (the session's agents were not read, so GEAR cannot tell whether its agent is gone)"
                    ),
                ));
            }
            (None, _) => {
                return Err(GearError::new(
                    ErrorCode::BadTransition,
                    format!("{name} is reviewing {task}"),
                ));
            }
        }
    }
    if seat.state != SeatState::Standby {
        return Err(GearError::new(
            ErrorCode::BadTransition,
            format!(
                "seat {} is {}, not standby: only a reviewer in Standby is released",
                seat.id,
                seat.state.as_str()
            ),
        ));
    }
    // Standby → Releasing: the engine closes the pane and the seat goes to
    // Released. The model's transition table (gear-model, deck's file) knows no
    // reviewer in Standby yet (§3.6 is new), so the transition is stated here.
    tx.set_seat_state(
        &seat.id,
        SeatState::Releasing,
        Some("released by the captain: it was idle"),
        now,
    )?;
    Ok(())
}

/// `- restart <lane|reviewer>` (T-630, T-669): the seat's agent is exited
/// and started again in the same pane and worktree, its seat and generation
/// kept — the way a captain picks up a fixed account or a changed environment
/// without losing the seat.
///
/// A **lane** restarts at once: it is told to wrap up and commit, and after
/// `[timing].switch_grace_min` its agent restarts on the same model, resuming
/// its session. Only an active lane is restarted.
///
/// An **idle** reviewer (Standby, no job) restarts at once. A **working** one
/// restarts right after its verdict: the flag stays until the engine sees the
/// seat back in Standby with no job, so the review in flight is never cut off.
/// Any other state is refused with the reason.
///
/// The line only records the request; the engine's restart step carries it
/// out, across ticks, because an agent takes a moment to leave its pane.
fn restart_seat(tx: &Tx<'_>, project: &str, name: &str, line: usize, now: Ts) -> GearResult<()> {
    let seat_id = format!("{project}:{name}");
    let seat = tx
        .get_seat(&seat_id)?
        .ok_or_else(|| bad(line, format!("no seat {seat_id} in this project")))?;
    match seat.role {
        SeatRole::Captain => {
            return Err(GearError::new(
                ErrorCode::BadTransition,
                format!("seat {seat_id} is a captain seat, `restart` names a lane or a reviewer"),
            ));
        }
        SeatRole::Lane => {
            if seat.state != SeatState::Active {
                return Err(GearError::new(
                    ErrorCode::BadTransition,
                    match seat.state {
                        // The way back for a lane the engine stopped or lost.
                        SeatState::NeedsCheck | SeatState::Unknown => format!(
                            "seat {seat_id} is {}: only an active lane is restarted; bring it back with `- retry {name}`",
                            seat.state.as_str()
                        ),
                        _ => format!(
                            "seat {seat_id} is {}: only an active lane is restarted",
                            seat.state.as_str()
                        ),
                    },
                ));
            }
        }
        SeatRole::Temp => {
            let pending = tx
                .get_meta(&format!("engine.review_pending.{seat_id}"))?
                .filter(|task| !task.is_empty());
            let idle = seat.state == SeatState::Standby && pending.is_none();
            let working = seat.state == SeatState::Active && seat.task_id.is_some();
            if !idle && !working {
                return Err(GearError::new(
                    ErrorCode::BadTransition,
                    format!(
                        "seat {seat_id} is {}: only an idle reviewer (Standby, no job) or one working on a review is restarted",
                        seat.state.as_str()
                    ),
                ));
            }
        }
    }
    // The engine's restart step reads this request; it waits for a working
    // reviewer's verdict before it acts. Its own key (T-709): the plan under
    // `engine.restart.<seat>` is not overwritten by a request.
    tx.set_meta(
        &format!("engine.restart-request.{seat_id}"),
        &serde_json::json!({ "at": now }).to_string(),
    )?;
    Ok(())
}

/// The project's config, read from the store: `None` when the project has no
/// config yet (nothing to copy, and a reader that finds empty columns falls
/// back to the lane's current config).
fn project_config(tx: &Tx<'_>, project: &str) -> GearResult<Option<crate::config::ProjectConfig>> {
    let Some(row) = tx.get_project(project)? else {
        return Ok(None);
    };
    if row.config_toml.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(crate::config::parse(&row.config_toml)?))
}

/// The model a task's lane runs (M7.3): the lane's first `models` entry in the
/// config (its own override, else the role chain), else the seat's
/// `engine.model.<seat>`; a captain's task: the captain seat's model, else the
/// captain chain's first entry.
fn model_of_task(
    tx: &Tx<'_>,
    config: &crate::config::ProjectConfig,
    project: &str,
    task: &TaskRow,
) -> GearResult<Option<String>> {
    match task.lane.as_deref() {
        Some(lane) => {
            if let Some(section) = config.lanes.iter().find(|section| section.name == lane) {
                if let Some(entry) = section.models.first() {
                    return Ok(Some(entry.model().to_string()));
                }
            }
            if let Some(entry) = config.models.lanes.first() {
                return Ok(Some(entry.model().to_string()));
            }
            let seat = format!("{project}:{lane}");
            Ok(tx
                .get_meta(&format!("engine.model.{seat}"))?
                .filter(|model| !model.is_empty()))
        }
        None => {
            let seat = tx
                .captain_of(project)?
                .map(|seat| seat.id)
                .unwrap_or_else(|| format!("{project}:captain"));
            if let Some(model) = tx
                .get_meta(&format!("engine.model.{seat}"))?
                .filter(|model| !model.is_empty())
            {
                return Ok(Some(model));
            }
            Ok(config
                .models
                .captain
                .first()
                .map(|entry| entry.model().to_string()))
        }
    }
}

/// The warning for an estimate far from the measured speed of its lane's model
/// (M7.3): more than twice the calibrated minutes, or less than half of them.
fn estimate_warning(
    tx: &Tx<'_>,
    config: &crate::config::ProjectConfig,
    project: &str,
    speeds: &[crate::speed::ModelSpeed],
    task: &str,
    estimate: u32,
) -> GearResult<Option<String>> {
    let Some(row) = tx.get_task(project, task)? else {
        return Ok(None);
    };
    let Some(model) = model_of_task(tx, config, project, &row)? else {
        return Ok(None);
    };
    let Some(calibrated) = crate::speed::calibrated(speeds, &model, estimate) else {
        return Ok(None);
    };
    let Some(speed) = speeds.iter().find(|speed| speed.model == model) else {
        return Ok(None);
    };
    // Far from the measured speed: more than twice the model's median work
    // time, or less than half of it. (The calibrated value is the estimate
    // scaled to that speed, so comparing the estimate with it would be
    // tautological; the measured work is what the estimate is far from.)
    let median = speed.median_work_min;
    if estimate <= median.saturating_mul(2) && estimate.saturating_mul(2) >= median {
        return Ok(None);
    }
    Ok(Some(format!(
        "{task}: estimate {estimate} min; {model} has taken {}x its estimates over {} tasks (median {} min of work): about {calibrated} min",
        speed.median_ratio, speed.samples, speed.median_work_min
    )))
}

/// The eta line of a departing apply (M7.3): the measured speed of the lanes'
/// models against the voyage's eta, on its slowest lane. `departing` are the
/// voyages this apply departs; a confirmed apply on a voyage that already
/// departed uses the current voyage.
fn speed_eta_line(
    tx: &Tx<'_>,
    project: &str,
    draft: &Draft,
    departing: &BTreeSet<String>,
    now: Ts,
) -> GearResult<Option<String>> {
    let milestone = match departing.iter().next() {
        Some(milestone) => milestone.clone(),
        None if draft.confirmed => current_voyage(tx, project)?,
        None => return Ok(None),
    };
    if milestone.is_empty() {
        return Ok(None);
    }
    let Some(voyage) = tx.get_voyage(project, &milestone)? else {
        return Ok(None);
    };
    let Some(eta) = voyage.eta.clone().filter(|eta| !eta.is_empty()) else {
        return Ok(None);
    };
    let Some(config) = project_config(tx, project)? else {
        return Ok(None);
    };
    let speeds = crate::speed::measured(tx, now)?;
    let mut per_lane: BTreeMap<String, u32> = BTreeMap::new();
    for task in tx.tasks_of_project(project)? {
        if task.milestone.as_deref() != Some(milestone.as_str()) || task.state.is_terminal() {
            continue;
        }
        let estimate = task.estimate_min.unwrap_or(0).max(0) as u32;
        let minutes = match model_of_task(tx, &config, project, &task)? {
            Some(model) => crate::speed::calibrated(&speeds, &model, estimate).unwrap_or(estimate),
            None => estimate,
        };
        let lane = task.lane.clone().unwrap_or_else(|| "captain".to_string());
        *per_lane.entry(lane).or_default() += minutes;
    }
    let Some(slowest) = per_lane.values().max().copied() else {
        return Ok(None);
    };
    Ok(Some(format!(
        "eta {eta}; the measured speed of the lanes' models puts the open tasks at about {} on the slowest lane",
        crate::time::hours(i64::from(slowest) * 60)
    )))
}

/// The key the captain's `- merge-first T-<n>` writes (T-574): the task whose
/// queued merge goes next, on its own. The engine reads it when it orders its
/// ready merges and clears it when that merge starts.
pub fn merge_first_key(project: &str) -> String {
    format!("engine.merge_first.{project}")
}

/// `- merge-first T-<n>` (T-574): the task's queued merge runs next on its
/// branch, alone (never batched), before every other ready merge — `now`
/// ones included. The user's Prometheus, 2026-11-05: T-738 held the fix every
/// red round waited for, and its merge was last of fifteen.
///
/// Only a task with a merge already in the queue can be moved: a task with
/// none is refused with a line saying so, like every plan line. The line is
/// one-shot — the apply removes it from the file, and the engine clears the
/// mark when the merge starts.
fn mark_merge_first(tx: &Tx<'_>, project: &str, task: &str, line: usize) -> GearResult<()> {
    if tx.get_task(project, task)?.is_none() {
        return Err(bad(line, format!("no task {task} in this project")));
    }
    let mut queued = false;
    for state in [
        gear_model::OpState::Intended,
        gear_model::OpState::Executing,
        gear_model::OpState::Unknown,
    ] {
        queued = queued
            || tx
                .ops_in_state(project, state)?
                .iter()
                .any(|op| op.kind == gear_model::OpKind::Merge && op.task.as_deref() == Some(task));
    }
    if !queued {
        return Err(bad(
            line,
            format!(
                "{task} has no queued merge: `merge-first` moves a merge that is already waiting in the queue"
            ),
        ));
    }
    tx.set_meta(&merge_first_key(project), task)
}

/// `- remerge T-<n>` (T-92): the captain retries a merge that failed on
/// something that can clear (a flaky test, a broken gate run). A new merge op
/// is queued for the task's accepted attempt and candidate.
///
/// Only a task whose **last merge op failed** can be retried: a merge that is
/// still in flight is not queued twice, and a task that is merged has nothing
/// to do. Anything else is refused with the reason, like every plan line.
///
/// `already` is the answer of `remerges_already_merged` (T-92 F1): when the
/// accepted candidate is on the integration branch already, no op is queued —
/// the task's open `merge-failed:<task>` and `push:<task>` items are resolved
/// and the line the captain reads is returned, so the apply warns.
fn remerge(
    tx: &gear_store::Tx<'_>,
    project: &str,
    task_id: &str,
    line: usize,
    now: Ts,
    already: bool,
) -> GearResult<Option<String>> {
    let task = tx
        .get_task(project, task_id)?
        .ok_or_else(|| bad(line, format!("no task {task_id} in this project")))?;
    let latest = tx
        .attempts_of_task(project, task_id)?
        .into_iter()
        .last()
        .ok_or_else(|| bad(line, format!("{task_id} has no attempt to merge")))?;
    if latest.state != gear_model::AttemptState::Accepted {
        return Err(bad(
            line,
            format!(
                "{task_id} attempt {} is {}, not accepted: only an accepted attempt is merged",
                latest.n,
                latest.state.as_str()
            ),
        ));
    }
    let candidate = latest.candidate.clone().ok_or_else(|| {
        bad(
            line,
            format!("{task_id} attempt {} has no candidate", latest.n),
        )
    })?;
    // The task's merge ops, oldest first (the store has no query by task and
    // kind; the states are few).
    let mut merges: Vec<gear_store::OpRow> = Vec::new();
    for state in [
        gear_model::OpState::Intended,
        gear_model::OpState::Executing,
        gear_model::OpState::Submitted,
        gear_model::OpState::Unknown,
        gear_model::OpState::Confirmed,
        gear_model::OpState::Failed,
        gear_model::OpState::Void,
    ] {
        for op in tx.ops_in_state(project, state)? {
            if op.kind == gear_model::OpKind::Merge && op.task.as_deref() == Some(task_id) {
                merges.push(op);
            }
        }
    }
    // The order of ops: the time they were created, then their number — not
    // their id as a string, where O-999 sorts after O-1000 (T-268).
    let op_number = |id: &str| -> u64 {
        id.strip_prefix("O-")
            .and_then(|rest| rest.parse::<u64>().ok())
            .unwrap_or(0)
    };
    merges.sort_by(|a, b| (a.created, op_number(&a.id)).cmp(&(b.created, op_number(&b.id))));
    // A task accepted while it was carried by another never had a merge of
    // its own (Lawrence T-34): once its carried-by is cleared, remerge queues
    // its first one. While it is still carried, it lands with its carrier.
    let last_state = match merges.into_iter().last() {
        Some(last) => Some((last.state, last.id)),
        None => {
            if let Some(by) = tx.task_carried_by(project, task_id)? {
                return Err(bad(
                    line,
                    format!(
                        "{task_id} is carried by {by}: it lands with that merge; clear `carried-by` to merge it alone"
                    ),
                ));
            }
            None
        }
    };
    if let Some((state, last_id)) = last_state {
        match state {
            // A voided merge merged nothing: the accepted attempt above may be
            // queued again.
            gear_model::OpState::Failed | gear_model::OpState::Void => {}
            // T-576: an op left `unknown` has no worker running it — a worker's
            // op is executing or submitted — so the captain may queue the merge
            // again. It goes back to intended, and the new op below is the one
            // that carries the rework (Prometheus 2026-11-05: `- remerge T-722`
            // was refused as "already unknown, not failed" while the op sat
            // unknown and nothing would ever take it).
            // The unknown op is closed, so only the new op below is queued
            // (Prometheus T-716, 2026-11-05: both were left intended).
            gear_model::OpState::Unknown => {
                tx.set_op_state(
                    project,
                    &last_id,
                    gear_model::OpState::Failed,
                    Some("remerge: superseded by the captain's remerge"),
                    now,
                )?;
            }
            gear_model::OpState::Confirmed => {
                return Err(bad(
                    line,
                    format!("{task_id} is already merged ({last_id})"),
                ))
            }
            state => {
                return Err(bad(
                    line,
                    format!(
                    "a merge of {task_id} is already {} ({last_id}), not failed: nothing to retry",
                    state.as_str(),
                ),
                ))
            }
        }
    }
    // The same payload the engine writes when a review passes: the lane's
    // branch (a hint for closing it, named by the project's template — T-252),
    // the accepted candidate and the review branch.
    if already {
        // T-92 F1: the work landed by another way. The merge is not queued
        // again; the failed-merge item is answered with the candidate's sha.
        resolve_merge_items(
            tx,
            project,
            task_id,
            &format!("the candidate {candidate} is already on the integration branch"),
            now,
        )?;
        // The work is on the integration branch: the attempt is merged, so the
        // tasks that depend on it may start (Prometheus T-609: the item closed
        // but merged_at stayed empty, and T-616 never started).
        if tx
            .attempt_times(project, task_id, latest.n)?
            .merged
            .is_none()
        {
            tx.set_attempt_time(
                project,
                task_id,
                latest.n,
                gear_store::AttemptStep::Merged,
                now,
            )?;
        }
        return Ok(Some(format!(
            "remerge {task_id}: {candidate} is already on the integration branch: no merge queued, the attempt is recorded merged, its failed-merge item resolved"
        )));
    }
    let lane = task.lane.clone().unwrap_or_default();
    let conventions = project_config(tx, project)?
        .map(|config| config.conventions)
        .unwrap_or_default();
    // T-582: a feature's integration task merges (and keeps) the feature's own
    // branch: the remerge then takes the branch the captain refreshed.
    let feature_branch = tx.task_branch_override(project, task_id)?;
    // T-602: one place names the branch of a known task — the feature's own
    // branch when the task names one, else the lane's template. A task with
    // neither a lane nor a branch names none.
    let branch = if feature_branch.is_none() && lane.is_empty() {
        String::new()
    } else {
        crate::base::task_branch_of(tx, &conventions, project, &lane, task_id)?
    };
    // T-405: a mechanically settled attempt has no reviewer, so it has no
    // review branch. Its merge op says so, and the merge does not require
    // one.
    let mechanical = settled_mechanically(tx, project, task_id, latest.n)?;
    let mut payload = serde_json::json!({
        "branch": branch,
        "candidate": candidate,
        "review": gear_model::branch::expand(
            &conventions.review_branch,
            project,
            &lane,
            task_id
        ),
        "remerge": true,
    });
    if feature_branch.is_some() {
        payload["keep_branch"] = serde_json::json!(true);
    }
    if mechanical {
        payload["mechanical"] = serde_json::json!(true);
    }
    let op = tx.insert_op(&gear_store::NewOp {
        project: project.to_string(),
        seat: if lane.is_empty() {
            format!("{project}:captain")
        } else {
            format!("{project}:{lane}")
        },
        generation: 1,
        kind: gear_model::OpKind::Merge,
        task: Some(task_id.to_string()),
        attempt: Some(latest.n),
        ref_msg: None,
        plan_version: None,
        payload,
        created: now,
    })?;
    // The lost-merge item says nothing will merge the work; now something
    // will (Lawrence M-1549 stayed open with its remerge queued, and neither a
    // second remerge nor a reply could close it). A failed merge of the
    // retry opens its own item.
    close_lost(
        tx,
        project,
        task_id,
        &format!("remerge queued ({})", op.id),
        now,
    )?;
    Ok(None)
}

/// Resolve the task's open `merge-lost:<task>` and `merge-failed:<task>`
/// items with `result` (T-642: a queued remerge answers the failed-merge item
/// too, so it does not stay open beside its retry).
fn close_lost(tx: &Tx<'_>, project: &str, task: &str, result: &str, now: Ts) -> GearResult<()> {
    for thread in [format!("merge-lost:{task}"), format!("merge-failed:{task}")] {
        for message in tx.thread_messages(project, &thread)? {
            if matches!(
                message.state,
                gear_model::MsgState::Open | gear_model::MsgState::Waiting
            ) {
                tx.update_message_state(
                    project,
                    &message.id,
                    gear_model::MsgState::Resolved,
                    Some(result),
                    None,
                    None,
                    now,
                )?;
            }
        }
    }
    Ok(())
}

/// T-405: whether the task's accepted attempt was settled by the engine as
/// mechanical (T-273) — the pass verdict whose note starts `mechanical:`.
/// Such a task never had a reviewer, so its merge has no review branch to
/// merge and must not require one.
fn settled_mechanically(
    tx: &gear_store::Tx<'_>,
    project: &str,
    task: &str,
    attempt: i64,
) -> GearResult<bool> {
    Ok(tx
        .verdicts_of_task(project, task)?
        .into_iter()
        .any(|verdict| {
            verdict.passed
                && verdict.attempt == attempt
                && verdict.by_seat == "engine"
                && verdict
                    .evidence
                    .as_deref()
                    .is_some_and(|note| note.starts_with("mechanical:"))
        }))
}

fn priority_str(priority: Priority) -> &'static str {
    match priority {
        Priority::Now => "now",
        Priority::Must => "must",
        Priority::Should => "should",
        Priority::Could => "could",
        Priority::Wont => "wont",
    }
}

/// The stored contract body: the fields the draft wrote, one per line.
fn contract_body(item: &QueueItem) -> String {
    let mut body = String::new();
    if let Some(goal) = &item.goal {
        body.push_str(&format!("goal: {goal}\n"));
    }
    if let Some(accept) = &item.accept {
        body.push_str(&format!("accept: {accept}\n"));
    }
    if !item.evidence_files.is_empty() {
        body.push_str(&format!(
            "evidence-files: {}\n",
            item.evidence_files.join(", ")
        ));
    }
    if let Some(minutes) = item.evidence_due {
        body.push_str(&format!("evidence-due: {minutes}\n"));
    }
    if let Some(reason) = &item.mechanical {
        body.push_str(&format!("mechanical: {reason}\n"));
    }
    body
}

/// `gear plan show T-n`: one task's block as it would stand in the plan file
/// (design §8.3), so the captain edits a block without reading the whole
/// file.
///
/// The block is the one the draft parser reads back: the header
/// (`## T-<n> [priority] lane=… milestone=…`), then the fields the task
/// carries — `goal`, `accept`, `evidence-files`, `evidence-due`, `mechanical`,
/// `estimate`, `deps`, `followup-of` and `issue`. A block that parses back is
/// the same task, so the captain can copy it into the plan file as it is.
///
/// Read-only: nothing is written.
/// T-624: the meta key of a feature's spread: the outside deps its members
/// wait on, with the member that declares each.
pub fn feature_wait_key(project: &str, feature: &str) -> String {
    format!("feature_wait:{project}:{feature}")
}

/// T-624: the spread a feature's members wait on, as the last apply recorded
/// it: outside dep → the member that declares it.
pub fn feature_wait(
    tx: &Tx<'_>,
    project: &str,
    feature: &str,
) -> GearResult<BTreeMap<String, String>> {
    let Some(raw) = tx.get_meta(&feature_wait_key(project, feature))? else {
        return Ok(BTreeMap::new());
    };
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

pub fn show(tx: &Tx<'_>, project: &str, task: &str) -> GearResult<String> {
    let row = tx.get_task(project, task)?.ok_or_else(|| {
        GearError::new(
            ErrorCode::NoTarget,
            format!("no task {task} in project {project}"),
        )
    })?;
    let contract = tx.get_contract(project, task, row.contract_version)?;
    let mut text = String::new();
    // The header: the id, the priority, the lane, the milestone and the
    // `required` mark, exactly as the plan file writes them.
    text.push_str(&format!("## {} [{}]", row.id, row.priority));
    if let Some(lane) = row.lane.as_deref() {
        text.push_str(&format!(" lane={lane}"));
    }
    if let Some(milestone) = row.milestone.as_deref() {
        text.push_str(&format!(" milestone={milestone}"));
        if let Some(station) = tx.task_station(project, task)? {
            text.push_str(&format!(" station={station}"));
        }
    }
    if row.required {
        text.push_str(" required");
    }
    text.push('\n');
    // The fields the task carries: the contract's goal and acceptance, its
    // evidence, its estimate, its dependencies and what it follows up.
    if let Some(contract) = contract.as_ref() {
        text.push_str(&format!("goal: {}\n", contract.goal));
        text.push_str(&format!("accept: {}\n", contract.accept));
        if !contract.evidence_files.is_empty() {
            text.push_str(&format!(
                "evidence-files: {}\n",
                contract.evidence_files.join(", ")
            ));
        }
        if let Some(minutes) = contract.evidence_due_min {
            text.push_str(&format!("evidence-due: {minutes}\n"));
        }
        if let Some(reason) = &contract.mechanical {
            text.push_str(&format!("mechanical: {reason}\n"));
        }
    }
    if let Some(minutes) = row.estimate_min {
        text.push_str(&format!("estimate: {minutes}\n"));
    }
    // T-624: the spread a feature's members wait on is printed on its own
    // line, not in `deps:`.
    let feature = tx.task_feature(project, task)?;
    let spread = match &feature {
        Some(feature) => feature_wait(tx, project, feature)?,
        None => BTreeMap::new(),
    };
    let own_deps: Vec<&String> = row
        .deps
        .iter()
        .filter(|dep| !spread.contains_key(*dep))
        .collect();
    text.push_str(&format!(
        "deps: {}\n",
        if own_deps.is_empty() {
            "-".to_string()
        } else {
            own_deps
                .iter()
                .map(|dep| dep.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        }
    ));
    if let Some(feature) = &feature {
        if !spread.is_empty() {
            let deps: Vec<&str> = spread.keys().map(String::as_str).collect();
            text.push_str(&format!("waits (feature {feature}): {}\n", deps.join(", ")));
        }
    }
    if let Some(followup) = row.followup_of.as_deref() {
        text.push_str(&format!("followup-of: {followup}\n"));
    }
    // The `fresh:` mark (T-481): the captain's reason that the task is
    // unrelated to what the lane did before.
    if let Some(why) = tx.task_fresh(project, task)? {
        text.push_str(&format!("fresh: {why}\n"));
    }
    // The `review-model:` of a task (T-500): the review entry every review
    // of it runs on.
    if let Some(model) = tx.task_review_model(project, task)? {
        text.push_str(&format!("review-model: {model}\n"));
    }
    if let Some(by) = tx.task_carried_by(project, task)? {
        text.push_str(&format!("carried-by: {by}\n"));
    }
    // The `feature:` of a task (M6.2): the feature whose branch its work
    // merges into.
    if let Some(feature) = &feature {
        text.push_str(&format!("feature: {feature}\n"));
    }
    // The `audit:` mark of a task (T-505): a voyage audit, run by reviewers.
    if tx.task_audit(project, task)?.is_some() {
        text.push_str("audit: true\n");
    }
    if let Some(issue) = row.issue {
        text.push_str(&format!("issue: #{issue}\n"));
    }
    Ok(text.trim_end().to_string())
}

/// The first task on a dependency cycle, if there is one.
fn find_cycle(graph: &BTreeMap<String, Vec<String>>) -> Option<String> {
    let mut colour: BTreeMap<String, u8> = BTreeMap::new();
    for start in graph.keys() {
        if colour.get(start).copied().unwrap_or(0) == 0 {
            if let Some(cycle) = walk(start, graph, &mut colour) {
                return Some(cycle);
            }
        }
    }
    None
}

fn walk(
    node: &str,
    graph: &BTreeMap<String, Vec<String>>,
    colour: &mut BTreeMap<String, u8>,
) -> Option<String> {
    colour.insert(node.to_string(), 1);
    if let Some(deps) = graph.get(node) {
        for dep in deps {
            match colour.get(dep.as_str()).copied().unwrap_or(0) {
                0 => {
                    if let Some(cycle) = walk(dep, graph, colour) {
                        return Some(cycle);
                    }
                }
                1 => return Some(dep.clone()),
                _ => {}
            }
        }
    }
    colour.insert(node.to_string(), 2);
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draft::parse;
    use gear_model::GearCtx;
    use gear_store::testing;

    const NOW: i64 = 1_800_000_000;
    const CAP_PANE: &str = "w1:p1";

    fn world() -> Store {
        let mut s = Store::open_in_memory().unwrap();
        s.write(|tx| {
            testing::seed_project(tx, "p", "sess", NOW)?;
            testing::seed_active_seat(
                tx,
                "p",
                "captain",
                SeatRole::Captain,
                CAP_PANE,
                "codex",
                NOW,
            )?;
            Ok(())
        })
        .unwrap();
        s
    }

    fn cap() -> (Env, Fingerprint) {
        (
            Env {
                ctx: Some(GearCtx {
                    project: "p".into(),
                    seat: "captain".into(),
                    generation: 1,
                }),
                pane_id: Some(CAP_PANE.into()),
                admin: false,
            },
            Fingerprint {
                pane_id: CAP_PANE.into(),
                kind: Some("codex".into()),
                session_ref: None,
            },
        )
    }

    fn draft_text(base: i64, queue: &str) -> String {
        format!("<!-- gear-plan project=p base={base} -->\n# Queue\n{queue}")
    }

    fn run(s: &mut Store, text: &str, rid: &str) -> GearResult<ApplyResult> {
        let draft = parse(text).unwrap();
        let (env, fp) = cap();
        apply(s, &env, Some(&fp), None, &draft, text, rid, NOW)
    }

    // ---- M7.3: estimates against the measured speed ---------------------

    const SPEED_CONFIG: &str = r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"

[quota]
lanes = 1
temps = 0

[captain]
pane = "w1:p1"
kind = "codex"
profile = "codex"

[[lanes]]
name = "heat"
duty = "everything"
owns = ["src/"]
kind = "opencode"
profile = "opencode"
models = ["m"]

[conventions]
integration = "dev"
gate = "true"
"#;

    /// A project whose lane `heat` runs model `m`, with `attempts` measured
    /// attempts of it: 15 minutes of work against a 75 minute estimate (ratio
    /// 0.2).
    fn speed_world(attempts: usize) -> Store {
        let mut s = Store::open_in_memory().unwrap();
        s.write(|tx| {
            let mut project = testing::seed_project(tx, "p", "sess", NOW)?;
            project.config_toml = SPEED_CONFIG.to_string();
            tx.update_project(&project)?;
            testing::seed_active_seat(
                tx,
                "p",
                "captain",
                SeatRole::Captain,
                CAP_PANE,
                "codex",
                NOW,
            )?;
            testing::seed_active_seat(tx, "p", "heat", SeatRole::Lane, "w1:p2", "opencode", NOW)?;
            for i in 0..attempts {
                let id = format!("T-{}", 90 + i);
                tx.insert_task(&TaskRow {
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                    project: "p".into(),
                    id: id.clone(),
                    rank: 100 + i as i64,
                    state: TaskState::Done,
                    priority: "must".into(),
                    lane: Some("heat".into()),
                    milestone: None,
                    required: false,
                    contract_version: 1,
                    deps: vec![],
                    followup_of: None,
                    wait_on: None,
                    wait_cond: None,
                    rework_note: None,
                    estimate_min: Some(75),
                    issue: None,
                    updated: NOW,
                })?;
                tx.insert_attempt(&gear_store::AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: id.clone(),
                    n: 1,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Accepted,
                    candidate: Some("c".into()),
                    report: None,
                    safe_point: None,
                    started: NOW - 86_400,
                    updated: NOW - 86_400,
                })?;
                tx.set_attempt_time("p", &id, 1, gear_store::AttemptStep::Started, NOW - 86_400)?;
                tx.set_attempt_time(
                    "p",
                    &id,
                    1,
                    gear_store::AttemptStep::HandedIn,
                    NOW - 86_400 + 15 * 60,
                )?;
                tx.set_meta(&crate::tasks::attempt_model_key("p", &id, 1), "m")?;
            }
            Ok(())
        })
        .unwrap();
        s
    }

    fn run_confirmed(s: &mut Store, text: &str, rid: &str) -> GearResult<ApplyResult> {
        let mut draft = parse(text).unwrap();
        draft.confirmed = true;
        draft.decisions.push(
            "2026-10-27 10:05 confirmed: the voyage departs | why: the user said depart"
                .to_string(),
        );
        let (env, fp) = cap();
        apply(s, &env, Some(&fp), None, &draft, text, rid, NOW)
    }

    #[test]
    fn a_new_block_may_depend_on_another_by_label() {
        let mut s = world();
        let text = draft_text(
            0,
            "## NEW:core [must] lane=heat\ngoal: A\naccept: a\nestimate: 30\ndeps: -\n\n## NEW [must] lane=heat\ngoal: B\naccept: b\nestimate: 30\ndeps: NEW:core\n",
        );
        let r = run(&mut s, &text, "r1").unwrap();
        assert_eq!(r.created.len(), 2, "{:?}", r.created);
        assert_eq!(
            r.labels,
            vec![("core".to_string(), r.created[0].clone())],
            "{:?}",
            r.labels
        );
        let second = s
            .read(|tx| tx.get_task("p", &r.created[1]))
            .unwrap()
            .unwrap();
        assert_eq!(second.deps, vec![r.created[0].clone()]);
        let rewritten = crate::draft::rewrite_applied(
            &text,
            r.version,
            &r.created,
            &[],
            &r.labels,
            &r.milestone_blocks,
        );
        assert!(
            rewritten.contains(&format!("## {} [must] lane=heat", r.created[0])),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(&format!("## {} [must] lane=heat", r.created[1])),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(&format!("deps: {}", r.created[0])),
            "{rewritten}"
        );
        assert!(!rewritten.contains("NEW"), "{rewritten}");
    }

    #[test]
    fn a_dep_on_an_unknown_label_is_refused() {
        let mut s = world();
        let err = run(
            &mut s,
            &draft_text(
                0,
                "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 30\ndeps: NEW:core\n",
            ),
            "r1",
        )
        .unwrap_err();
        assert!(
            err.detail
                .contains("dep NEW:core names no block of this draft"),
            "{}",
            err.detail
        );
    }

    #[test]
    fn an_estimate_far_from_the_measured_speed_is_named() {
        let mut s = speed_world(5);
        let r = run(
            &mut s,
            &draft_text(
                0,
                "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 60\ndeps: -\n",
            ),
            "r1",
        )
        .unwrap();
        assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
        assert_eq!(
            r.warnings[0],
            "T-1: estimate 60 min; m has taken 0.2x its estimates over 5 tasks (median 15 min of work): about 12 min"
        );
    }

    #[test]
    fn an_estimate_within_the_measured_speed_is_not_named() {
        let mut s = speed_world(5);
        let r = run(
            &mut s,
            &draft_text(
                0,
                "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 15\ndeps: -\n",
            ),
            "r1",
        )
        .unwrap();
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    }

    #[test]
    fn under_five_samples_no_estimate_is_named() {
        let mut s = speed_world(4);
        let r = run(
            &mut s,
            &draft_text(
                0,
                "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 60\ndeps: -\n",
            ),
            "r1",
        )
        .unwrap();
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    }

    #[test]
    fn a_departing_apply_names_the_eta_against_the_measured_speed() {
        let mut s = speed_world(5);
        let text = format!(
            "<!-- gear-plan project=p base=0 -->\n# Milestone M1: the voyage\ndone: it ships\nbar: stable\neta: 8h\ndepart: now\n\n# Queue\n## NEW [must] lane=heat milestone=M1\ngoal: A\naccept: a\nestimate: 60\ndeps: -\n"
        );
        let r = run_confirmed(&mut s, &text, "r1").unwrap();
        assert!(
            r.warnings.iter().any(|warning| warning
                == "eta 8h; the measured speed of the lanes' models puts the open tasks at about 0h12m on the slowest lane"),
            "{:?}",
            r.warnings
        );
    }

    /// alfred M1, 2026-11-19: a voyage that departs with more loose tasks
    /// than `standalone_max_tasks` is refused and names the way out; the
    /// same tasks cut into features depart, and so do loose tasks the
    /// captain says are unrelated in a `standalone:` line.
    #[test]
    fn a_voyage_of_loose_tasks_departs_only_with_features_or_a_reason() {
        let block = |n: usize, feature: Option<&str>| {
            let feature = feature
                .map(|f| format!("feature: {f}\n"))
                .unwrap_or_default();
            format!("## NEW [must] lane=heat milestone=M1\ngoal: G{n}\naccept: a\nestimate: 20\ndeps: -\n{feature}")
        };
        let head = "<!-- gear-plan project=p base=0 -->\n# Milestone M1: the voyage\ndone: it ships\nbar: stable\neta: 8h\ndepart: now\n\n";
        let loose: String = (1..=9).map(|n| block(n, None)).collect();

        let mut s = speed_world(5);
        let text = format!("{head}# Queue\n{loose}");
        let refused = run_confirmed(&mut s, &text, "r1").unwrap_err();
        assert!(
            refused
                .detail
                .contains("voyage M1 holds 9 tasks outside any feature")
                && refused.detail.contains("standalone:"),
            "{}",
            refused.detail
        );
        assert!(
            s.read(|tx| tx.get_task("p", "T-1")).unwrap().is_none(),
            "nothing written"
        );

        let text = format!(
            "{head}# Decisions\n- 2026-11-19 10:00 standalone: M1 keeps 9 loose tasks | why: nine unrelated fixes\n\n# Queue\n{loose}"
        );
        run_confirmed(&mut s, &text, "r2").unwrap();

        let mut s = speed_world(5);
        let grouped: String = (1..=9)
            .map(|n| block(n, Some(if n <= 5 { "F-1" } else { "F-2" })))
            .collect();
        let text = format!("{head}# Queue\n{grouped}");
        run_confirmed(&mut s, &text, "r3").unwrap();
    }

    /// T-563: a task on a lane nobody works is named after the apply, one line
    /// per task, and the apply still stands (prometheus, 2026-11-04: four
    /// `now` tasks went to retired lanes and sat ready).
    #[test]
    fn a_task_on_a_retired_lane_is_named_and_the_apply_stands() {
        let mut s = world();
        s.write(|tx| {
            testing::seed_active_seat(tx, "p", "hull", SeatRole::Lane, "w1:p2", "codex", NOW)?;
            testing::seed_active_seat(tx, "p", "heat", SeatRole::Lane, "w1:p3", "codex", NOW)?;
            tx.set_seat_state("p:heat", SeatState::Retiring, None, NOW)?;
            tx.set_seat_state("p:heat", SeatState::Retired, None, NOW)?;
            // alfred M1: a lane still coming up at the departure's apply is
            // not retired.
            tx.insert_seat(&gear_store::SeatRow {
                id: "p:keel".into(),
                project: "p".into(),
                role: SeatRole::Lane,
                name: "keel".into(),
                profile: "codex".into(),
                generation: 0,
                state: SeatState::Queued,
                state_since: NOW,
                state_reason: Some("registered".into()),
                task_id: None,
            })
        })
        .unwrap();
        let r = run(
            &mut s,
            &draft_text(
                0,
                "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 30\ndeps: -\n\
                 ## NEW [must] lane=heat\ngoal: B\naccept: b\nestimate: 30\ndeps: -\n\
                 ## NEW [must] lane=hull\ngoal: C\naccept: c\nestimate: 30\ndeps: -\n\
                 ## NEW [must] lane=keel\ngoal: D\naccept: d\nestimate: 30\ndeps: -\n",
            ),
            "r1",
        )
        .unwrap();
        assert_eq!(
            r.warnings,
            vec![
                "warning: T-1 is on lane heat, which is retired: move it to a working lane or bring the lane back",
                "warning: T-2 is on lane heat, which is retired: move it to a working lane or bring the lane back",
            ],
            "{:?}",
            r.warnings
        );
        // The apply stands: the tasks are in the store.
        assert_eq!(
            s.read(|tx| tx.get_task("p", "T-2")).unwrap().unwrap().state,
            TaskState::Ready
        );
    }

    /// T-574: `- merge-first T-<n>` moves a merge that is already queued, and
    /// refuses a task that has none.
    #[test]
    fn merge_first_moves_a_queued_merge_and_refuses_a_task_without_one() {
        let mut s = world();
        run(
            &mut s,
            &draft_text(
                0,
                "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 30\ndeps: -\n",
            ),
            "r1",
        )
        .unwrap();
        let staff = |line: &str| format!("<!-- gear-plan project=p base=1 -->\n# Staff\n{line}\n");

        // No merge is queued for T-1 yet: the line is refused and says so.
        let refused = run(&mut s, &staff("- merge-first T-1"), "r2").unwrap_err();
        assert!(
            refused.detail.contains("has no queued merge"),
            "{}",
            refused.detail
        );
        assert!(
            refused.detail.contains("T-1"),
            "the task is named: {}",
            refused.detail
        );

        // Once the merge waits in the queue, the line marks it.
        s.write(|tx| {
            tx.insert_op(&gear_store::NewOp {
                project: "p".into(),
                seat: "p:heat".into(),
                generation: 1,
                kind: gear_model::OpKind::Merge,
                task: Some("T-1".into()),
                attempt: Some(1),
                ref_msg: None,
                plan_version: None,
                payload: serde_json::json!({"branch": "heat/t1", "candidate": "abc1234"}),
                created: NOW,
            })
        })
        .unwrap();
        run(&mut s, &staff("- merge-first T-1"), "r3").unwrap();
        assert_eq!(
            s.read(|tx| tx.get_meta(&merge_first_key("p")))
                .unwrap()
                .as_deref(),
            Some("T-1")
        );
    }

    #[test]
    fn an_evidence_due_change_opens_a_contract_version() {
        let mut s = world();
        run(
            &mut s,
            &draft_text(0, "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 30\nevidence-due: 60\ndeps: -\n"),
            "r1",
        )
        .unwrap();

        let r = run(
            &mut s,
            &draft_text(
                1,
                "## T-1 [must] lane=heat\ngoal: A\naccept: a\nevidence-due: 90\ndeps: -\n",
            ),
            "r2",
        )
        .unwrap();

        assert_eq!(r.contract_changed, vec![("T-1".to_string(), 2)]);
        let contract = s
            .read(|tx| tx.get_contract("p", "T-1", 2))
            .unwrap()
            .unwrap();
        assert_eq!(contract.evidence_due_min, Some(90));
        assert_eq!(
            s.read(|tx| tx.get_task("p", "T-1"))
                .unwrap()
                .unwrap()
                .contract_version,
            2
        );
    }

    #[test]
    fn a_contract_changed_after_the_hand_in_is_told_to_the_lane_at_once() {
        let mut s = world();
        run(
            &mut s,
            &draft_text(
                0,
                "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 30\ndeps: -\n",
            ),
            "r1",
        )
        .unwrap();
        s.write(|tx| {
            testing::seed_active_seat(tx, "p", "heat", SeatRole::Lane, "w1:p9", "codex", NOW)?;
            crate::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, NOW)?;
            crate::tasks::on_delivery_confirmed(tx, "p", "T-1", 1, NOW)?;
            crate::tasks::submit_result(tx, "p", "T-1", 1, 1, "abc123", "done", NOW + 60)
        })
        .unwrap();

        let r = run(
            &mut s,
            &draft_text(
                1,
                "## T-1 [must] lane=heat\ngoal: A\naccept: a and b\ndeps: -\n",
            ),
            "r2",
        )
        .unwrap();

        assert_eq!(r.changed_under_review, vec![("T-1".to_string(), 1)]);
        let told = s
            .read(|tx| tx.thread_messages("p", "T-1:contract"))
            .unwrap();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].recipient, "p:heat");
        assert!(
            told[0]
                .body
                .contains("T-1 contract changed to v2 while attempt 1 is under review on v1"),
            "{}",
            told[0].body
        );
    }

    #[test]
    fn clearing_the_evidence_files_opens_a_contract_version() {
        let mut s = world();
        run(
            &mut s,
            &draft_text(0, "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 30\nevidence-files: notes/x.md\ndeps: -\n"),
            "r1",
        )
        .unwrap();

        let r = run(
            &mut s,
            &draft_text(
                1,
                "## T-1 [must] lane=heat\ngoal: A\naccept: a\nevidence-files:\ndeps: -\n",
            ),
            "r2",
        )
        .unwrap();

        assert_eq!(r.contract_changed, vec![("T-1".to_string(), 2)]);
        let contract = s
            .read(|tx| tx.get_contract("p", "T-1", 2))
            .unwrap()
            .unwrap();
        assert!(contract.evidence_files.is_empty(), "the files were cleared");
    }

    #[test]
    fn a_mechanical_task_stores_its_reason_and_the_block_shows_it() {
        // T-272: the queue field is a contract field: `mechanical: <reason>`
        // says the gate alone proves the change, so no review is needed.
        let mut s = world();
        run(
            &mut s,
            &draft_text(0, "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 30\nmechanical: delete three dead fns\ndeps: -\n"),
            "r1",
        )
        .unwrap();

        let contract = s
            .read(|tx| tx.get_contract("p", "T-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(
            contract.mechanical.as_deref(),
            Some("delete three dead fns")
        );

        // `gear plan show` prints it as a field the captain can edit back in.
        let shown = s.read(|tx| show(tx, "p", "T-1")).unwrap();
        assert!(
            shown.contains("mechanical: delete three dead fns"),
            "{shown}"
        );
    }

    #[test]
    fn clearing_the_mechanical_reason_opens_a_contract_version() {
        // Re-applying the block without the field clears it, the way
        // `evidence-due` does: the queue item is the contract as the captain
        // wants it.
        let mut s = world();
        run(
            &mut s,
            &draft_text(0, "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 30\nmechanical: delete three dead fns\ndeps: -\n"),
            "r1",
        )
        .unwrap();

        let r = run(
            &mut s,
            &draft_text(1, "## T-1 [must] lane=heat\ngoal: A\naccept: a\ndeps: -\n"),
            "r2",
        )
        .unwrap();

        assert_eq!(r.contract_changed, vec![("T-1".to_string(), 2)]);
        let contract = s
            .read(|tx| tx.get_contract("p", "T-1", 2))
            .unwrap()
            .unwrap();
        assert_eq!(contract.mechanical, None);
        assert_eq!(
            s.read(|tx| tx.get_task("p", "T-1"))
                .unwrap()
                .unwrap()
                .contract_version,
            2
        );
    }

    #[test]
    fn a_mechanical_field_without_a_reason_is_refused() {
        let text = draft_text(
            0,
            "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 30\nmechanical:\ndeps: -\n",
        );
        let err = parse(&text).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadFormat);
        assert!(
            err.detail
                .contains("`mechanical` needs the reason the gate alone proves this change"),
            "{}",
            err.detail
        );
    }

    #[test]
    fn a_stale_base_is_reported_before_an_unsupported_section() {
        let mut s = world();
        run(
            &mut s,
            &draft_text(
                0,
                "## NEW [must] lane=heat\ngoal: A\naccept: a\nestimate: 30\ndeps: -\n",
            ),
            "r1",
        )
        .unwrap();

        let text = "<!-- gear-plan project=p base=0 -->\n# Staff\n- temp R-4 task=T-1 profile=opencode-review\n";
        let draft = parse(text).unwrap();
        let (env, fp) = cap();
        let err = apply(&mut s, &env, Some(&fp), None, &draft, text, "r2", NOW).unwrap_err();
        assert_eq!(
            err.code,
            ErrorCode::StaleVersion,
            "step 3 is checked before step 4"
        );
    }

    /// A voyage of the T-588 fixtures: `None` means it never departed.
    fn a_voyage(tx: &Tx<'_>, milestone: &str, departure: Option<Ts>) {
        tx.upsert_voyage(&gear_store::VoyageRow {
            project: "p".into(),
            milestone: milestone.into(),
            title: format!("voyage {milestone}"),
            done: Some("it ships".into()),
            bar: Some("FASTEST".into()),
            eta: Some("4h".into()),
            departure,
            departure_tasks: departure.map(|_| 1),
            departure_estimate_min: departure.map(|_| 30),
            updated: NOW,
        })
        .unwrap();
    }

    /// One task of a voyage, in the state the test needs (T-588).
    fn a_task(tx: &Tx<'_>, id: &str, rank: i64, milestone: &str, state: TaskState) {
        tx.insert_task(&TaskRow {
            repo: None,
            base: None,
            gate: None,
            rework_estimate_min: None,
            project: "p".into(),
            id: id.into(),
            rank,
            state,
            priority: "must".into(),
            lane: Some("heat".into()),
            milestone: Some(milestone.into()),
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
        })
        .unwrap();
    }

    /// T-588: the last departed voyage finished, an older departed one open →
    /// the open one, not the newest departure.
    #[test]
    fn the_current_voyage_is_the_last_departed_one_that_is_still_open() {
        let mut s = world();
        s.write(|tx| {
            a_voyage(tx, "M1", Some(NOW - 7_200));
            a_voyage(tx, "M2", Some(NOW - 3_600));
            a_task(tx, "T-1", 1, "M1", TaskState::Ready);
            a_task(tx, "T-2", 2, "M2", TaskState::Done);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            s.read(|tx| current_voyage(tx, "p")).unwrap(),
            "M1",
            "M2 departed last but has no open task: M1 still runs"
        );
    }

    /// T-588: nothing open gives the last departed voyage — the answer of a
    /// project between voyages, and empty for one that never departed.
    #[test]
    fn nothing_open_gives_the_last_departed_voyage() {
        let mut s = world();
        assert_eq!(s.read(|tx| current_voyage(tx, "p")).unwrap(), "");
        s.write(|tx| {
            a_voyage(tx, "M1", Some(NOW - 7_200));
            a_voyage(tx, "M2", Some(NOW - 3_600));
            a_task(tx, "T-1", 1, "M1", TaskState::Done);
            a_task(tx, "T-2", 2, "M2", TaskState::Cancelled);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            s.read(|tx| current_voyage(tx, "p")).unwrap(),
            "M2",
            "both are finished: the last departure"
        );
    }

    /// T-588: no depart line anywhere, yet open tasks — the voyage with the
    /// most open tasks, ties by name (GEAR M6.2's case, T-586's fixture).
    #[test]
    fn a_milestone_without_a_depart_line_is_the_voyage_while_it_has_the_most_open_tasks() {
        let mut s = world();
        s.write(|tx| {
            for milestone in ["M1", "M2", "M3"] {
                a_voyage(tx, milestone, None);
            }
            a_task(tx, "T-1", 1, "M1", TaskState::Ready);
            a_task(tx, "T-2", 2, "M2", TaskState::Ready);
            a_task(tx, "T-3", 3, "M2", TaskState::Running);
            a_task(tx, "T-4", 4, "M3", TaskState::Ready);
            a_task(tx, "T-5", 5, "M3", TaskState::Running);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            s.read(|tx| current_voyage(tx, "p")).unwrap(),
            "M2",
            "M2 and M3 both have two open tasks: the name decides"
        );
        // One of M2's tasks lands: M3 is the one with the most open work.
        s.write(|tx| {
            let mut task = tx.get_task("p", "T-3")?.expect("T-3");
            task.state = TaskState::Done;
            tx.update_task(&task)
        })
        .unwrap();
        assert_eq!(
            s.read(|tx| current_voyage(tx, "p")).unwrap(),
            "M3",
            "the busiest open milestone, not the first name"
        );
    }
}

/// One line for a voyage (T-22): the milestone, its planned landing, the
/// sentence it is judged by, the quality bar and where it departed from.
pub fn voyage_line(voyage: &gear_store::VoyageRow) -> String {
    let mut line = match (&voyage.done, &voyage.bar, &voyage.eta) {
        (Some(done), Some(bar), Some(eta)) => format!(
            "Voyage {} {} · eta {} · done: {} · bar: {}",
            voyage.milestone, voyage.title, eta, done, bar
        ),
        // Tasks predate the first block: the departure is known, the words are not.
        _ => format!(
            "Voyage {} {} · not described yet (no `# Voyage {}` block)",
            voyage.milestone, voyage.title, voyage.milestone
        ),
    };
    match (voyage.departure, voyage.departure_tasks) {
        (Some(departure), Some(tasks)) => line.push_str(&format!(
            " · departed {} with {tasks} tasks",
            utc_date(departure)
        )),
        _ => line.push_str(" · not departed yet"),
    }
    line
}

/// `YYYY-MM-DD` for unix seconds (civil-from-days, no extra crate) — enough to
/// date a departure without pulling a time library in.
pub fn utc_date(ts: i64) -> String {
    let (days, _) = (ts.div_euclid(86_400), ts.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Whether refill/idle warnings are suppressed by the captain's tail decision.
///
/// The tail can end by itself (B6): `- tail: heat until=T-12` stops silencing
/// the lane when T-12 is done, `- tail: heat until=2026-10-26T18:00:00Z` when
/// that time has come. The callers that have no clock of their own get the
/// wall clock — a deadline is a wall-clock stamp, so that is the clock it is
/// compared with.
pub fn lane_in_tail(tx: &Tx<'_>, project: &str, lane: &str) -> GearResult<bool> {
    lane_in_tail_now(tx, project, lane, wall_clock(), true)
}

/// The same, with the caller's clock, writing nothing: the read-only callers
/// (the plan's own checks) see the tail as it is, without ending it.
pub fn lane_in_tail_at(tx: &Tx<'_>, project: &str, lane: &str, now: Ts) -> GearResult<bool> {
    lane_in_tail_now(tx, project, lane, now, false)
}

/// Whether the captain's tail silences this lane now, and — when the caller
/// writes — the end of a tail that has ended.
///
/// The end is written once: the lanes the tail silences go back to "not
/// tailed" and the declaration is marked spent. A task that is reopened for a
/// rework (a failed merge, a fail verdict) therefore never revives a tail
/// that has already ended (design §10.7, row B6).
fn lane_in_tail_now(
    tx: &Tx<'_>,
    project: &str,
    lane: &str,
    now: Ts,
    write: bool,
) -> GearResult<bool> {
    if tx
        .get_meta(&format!("lane-tail:{project}:{lane}"))?
        .as_deref()
        != Some("1")
    {
        return Ok(false);
    }
    if !tail_is_over(tx, project, now)? {
        return Ok(true);
    }
    if write {
        persist_tail_end(tx, project)?;
    }
    Ok(false)
}

/// Write the end of a tail: the lanes it silences go back to "not tailed" and
/// the declaration is marked spent — a later apply of the same line (it is
/// still in the plan file) does not revive it.
fn persist_tail_end(tx: &Tx<'_>, project: &str) -> GearResult<()> {
    let mut lanes: Vec<String> = Vec::new();
    for seat in tx.seats_of_project(project)? {
        if seat.role != SeatRole::Lane {
            continue;
        }
        if tx
            .get_meta(&format!("lane-tail:{project}:{}", seat.name))?
            .as_deref()
            == Some("1")
        {
            lanes.push(seat.name);
        }
    }
    if lanes.is_empty() {
        return Ok(());
    }
    lanes.sort();
    let until = tx
        .get_meta(&format!("lane-tail-until:{project}"))?
        .unwrap_or_default();
    let declaration = tail_declaration(&lanes, &until);
    for lane in &lanes {
        tx.set_meta(&format!("lane-tail:{project}:{lane}"), "0")?;
    }
    tx.set_meta(&format!("lane-tail-spent:{project}"), &declaration)?;
    Ok(())
}

/// The fingerprint of a tail declaration: the lanes it silences and its end.
/// The same declaration replayed (the line is still in the plan file) has the
/// same fingerprint.
fn tail_declaration(lanes: &[String], until: &str) -> String {
    format!("{}|{}", lanes.join(","), until)
}

/// When the captain's tail ends by itself (B6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailUntil {
    /// The tail ends when the task is over (done, failed or cancelled).
    Task(String),
    /// The tail ends at this moment (unix seconds).
    At(Ts),
}

impl TailUntil {
    /// The form the store keeps it in.
    fn as_stored(&self) -> String {
        match self {
            TailUntil::Task(task) => format!("task:{task}"),
            TailUntil::At(at) => format!("at:{at}"),
        }
    }

    /// The form the store keeps it in, read back.
    fn from_stored(text: &str) -> Option<TailUntil> {
        let (kind, value) = text.split_once(':')?;
        match kind {
            "task" => Some(TailUntil::Task(value.to_string())),
            "at" => value.parse().ok().map(TailUntil::At),
            _ => None,
        }
    }

    /// The text the captain reads (in the plan and in the apply's output).
    pub fn as_text(&self) -> String {
        match self {
            TailUntil::Task(task) => format!("until={task}"),
            TailUntil::At(at) => format!("until={}", rfc3339(*at)),
        }
    }
}

/// The tail's end, when it has one.
pub fn tail_until(tx: &Tx<'_>, project: &str) -> GearResult<Option<TailUntil>> {
    Ok(tx
        .get_meta(&format!("lane-tail-until:{project}"))?
        .and_then(|text| TailUntil::from_stored(&text)))
}

/// Whether the tail is over: its end has come (B6).
fn tail_is_over(tx: &Tx<'_>, project: &str, now: Ts) -> GearResult<bool> {
    let Some(until) = tail_until(tx, project)? else {
        return Ok(false);
    };
    match until {
        // The task the tail waits for is over: done, failed or cancelled. A
        // task that failed can be reworked by a new attempt, but the wait is
        // over — the captain decides what happens next.
        TailUntil::Task(task) => Ok(match tx.get_task(project, &task)? {
            Some(row) => matches!(
                row.state,
                TaskState::Done | TaskState::Failed | TaskState::Cancelled
            ),
            // A task that does not exist will never be done.
            None => true,
        }),
        TailUntil::At(at) => Ok(now >= at),
    }
}

/// The lanes the captain's tail silences right now (B5: the apply says which
/// ones, so a lane that gets no warning is not a mystery). The end of a tail
/// that has ended is written here, so the apply's path ends it too.
pub fn tailed_lanes(tx: &Tx<'_>, project: &str, now: Ts) -> GearResult<Vec<String>> {
    let mut tailed = Vec::new();
    for seat in tx.seats_of_project(project)? {
        if seat.role != SeatRole::Lane {
            continue;
        }
        if lane_in_tail_now(tx, project, &seat.name, now, true)? {
            tailed.push(seat.name);
        }
    }
    Ok(tailed)
}

/// The wall clock, for the callers that have none. A tail's deadline is a
/// wall-clock stamp, so the wall clock is the clock it is compared with.
fn wall_clock() -> Ts {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs() as i64)
        .unwrap_or(0)
}

/// A lane that is about to stand idle after an apply (T-58, gear/voyages/M2.1/lessons.md 7a).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleLane {
    /// The lane's name.
    pub lane: String,
    /// The lane's current task, when it has one: the task it is working on
    /// (Running), waiting on (Waiting) or in review (Verifying).
    pub current: Option<String>,
    /// The lane's queued tasks that wait for a dependency that is not done.
    pub blocked: Vec<String>,
}

impl IdleLane {
    /// The warning the captain reads after an apply (T-58):
    /// `warning: lane heat has nothing to start after T-3 (1 queued behind deps: T-5)`.
    pub fn warning(&self) -> String {
        let after = self.current.clone().unwrap_or_else(|| "now".to_string());
        let queued = if self.blocked.is_empty() {
            "0 queued behind deps".to_string()
        } else {
            format!(
                "{} queued behind deps: {}",
                self.blocked.len(),
                self.blocked.join(", ")
            )
        };
        format!(
            "warning: lane {} has nothing to start after {after} ({queued})",
            self.lane
        )
    }
}

/// The lanes that are **about to** stand idle after an apply (T-58, gear/voyages/M2.1/lessons.md
/// 7a): a lane that is up (Active or Standby — the states the engine's feed
/// watches), **not** in the voyage's tail, with no queued task it could start
/// now — every dependency of its queued tasks is still open.
///
/// The lane is told before it stands idle, not after: a lane working on its
/// last task with nothing queued behind it is warned too (the user: warn
/// before the lane runs dry — idle is only the last net).
///
/// A task in Verifying does not occupy the lane: it handed the task in and the
/// review runs in the background (never-stop), so the lane may take the next
/// one — and stands idle when there is none.
///
/// Read-only: the apply is not changed by this, the captain is only told.
pub fn idle_lanes(tx: &Tx<'_>, project: &str, now: Ts) -> GearResult<Vec<IdleLane>> {
    let tasks = tx.tasks_of_project(project)?;
    let done: BTreeSet<&str> = tasks
        .iter()
        .filter(|task| task.state == TaskState::Done)
        .map(|task| task.id.as_str())
        .collect();
    let mut idle = Vec::new();
    for seat in tx.seats_of_project(project)? {
        if seat.role != SeatRole::Lane
            || !matches!(seat.state, SeatState::Active | SeatState::Standby)
        {
            continue;
        }
        // The captain's tail: these lanes may stand idle (design/05). The
        // read does not end a tail (the apply's path does).
        if lane_in_tail_at(tx, project, &seat.name, now)? {
            continue;
        }
        // A lane that helps on an unanswered instruction of the captain is
        // busy, not idle (T-323).
        if gear_board::idle::helping(tx, project, &seat, now)?.is_some() {
            continue;
        }
        let lane_tasks: Vec<&TaskRow> = tasks
            .iter()
            .filter(|task| task.lane.as_deref() == Some(seat.name.as_str()))
            .collect();
        // The lane's current task: the one it is working on, waiting on, or
        // in review (the board's wording).
        let current = lane_tasks
            .iter()
            .find(|task| task.state == TaskState::Running)
            .or_else(|| {
                lane_tasks
                    .iter()
                    .find(|task| task.state == TaskState::Waiting)
            })
            .or_else(|| {
                lane_tasks
                    .iter()
                    .find(|task| task.state == TaskState::Verifying)
            })
            .map(|task| task.id.clone());
        // The lane's queued tasks: the one it can start now, and the ones
        // that wait for a dependency that is not done.
        let mut startable = false;
        let mut blocked = Vec::new();
        for task in lane_tasks
            .iter()
            .filter(|task| task.state == TaskState::Ready)
            .filter(|task| task.priority != "wont")
        {
            if task.deps.iter().all(|dep| done.contains(dep.as_str())) {
                startable = true;
            } else {
                blocked.push(task.id.clone());
            }
        }
        if startable {
            continue;
        }
        idle.push(IdleLane {
            lane: seat.name.clone(),
            current,
            blocked,
        });
    }
    idle.sort_by(|a, b| a.lane.cmp(&b.lane));
    Ok(idle)
}

/// `# Decisions` / `- tail: heat wire` replaces the named tail lanes;
/// `- tail: -` clears the declaration. Omitted declarations keep the state.
///
/// The tail can end by itself (B6): `- tail: heat until=T-12` (the tail ends
/// when T-12 is over) or `- tail: heat until=2026-10-26T18:00:00Z` (at that
/// time). The end belongs to the declaration: a tail without one lasts until
/// the captain clears it.
///
/// Every tail line is validated, but only the final effective declaration
/// writes: the `# Decisions` history is retained, and an earlier line must
/// neither clear the spent marker nor revive a tail that has ended (T-191).
fn record_tail_decisions(tx: &Tx<'_>, project: &str, draft: &Draft) -> GearResult<()> {
    // Every tail line is validated (a broken one refuses the whole apply),
    // but only the final effective declaration writes: the `# Decisions`
    // history is retained, and an earlier line must never clear the spent
    // marker or revive a tail that has ended (T-191).
    let mut decls: Vec<TailDecl> = Vec::new();
    for decision in &draft.decisions {
        let Some(rest) = decision.strip_prefix("tail:") else {
            continue;
        };
        let mut lanes: BTreeSet<String> = BTreeSet::new();
        let mut until: Option<TailUntil> = None;
        for token in rest.split(|c: char| c.is_whitespace() || c == ',') {
            if token.is_empty() {
                continue;
            }
            if let Some(value) = token.strip_prefix("until=") {
                if until.is_some() {
                    return Err(bad(1, "tail: takes one `until=`"));
                }
                until = Some(parse_tail_until(value)?);
                continue;
            }
            lanes.insert(token.to_string());
        }
        if lanes.is_empty() {
            return Err(bad(1, "tail: needs lane names, or - to clear"));
        }
        let seats = tx.seats_of_project(project)?;
        for name in &lanes {
            if *name != "-"
                && !seats
                    .iter()
                    .any(|s| s.role == SeatRole::Lane && s.name == *name)
            {
                return Err(bad(1, format!("tail: unknown lane {name}")));
            }
        }
        if lanes.contains("-") && lanes.len() != 1 {
            return Err(bad(1, "tail: - cannot be combined with lane names"));
        }
        // The end of the tail: a task that must be over, or a moment.
        if let Some(TailUntil::Task(task)) = &until {
            if tx.get_task(project, task)?.is_none() {
                return Err(bad(1, format!("tail: unknown task {task}")));
            }
        }
        if lanes.contains("-") && until.is_some() {
            return Err(bad(1, "tail: - clears the tail, it takes no `until=`"));
        }
        let until_stored = until.as_ref().map(TailUntil::as_stored).unwrap_or_default();
        decls.push(TailDecl {
            lanes: lanes.into_iter().collect(),
            until: until_stored,
        });
    }
    // A tail line replaces the set of lanes it silences: the last line is the
    // effective declaration, the earlier ones are history.
    let Some(effective) = decls.last() else {
        // No tail line at all: the state is preserved.
        return Ok(());
    };
    // The same declaration, replayed (its line is still in the plan file),
    // must not revive a tail that has already ended: only a genuinely new
    // declaration resets it. The marker is read before this replay writes
    // anything — an earlier line in the retained history never clears it.
    let spent_before = tx
        .get_meta(&format!("lane-tail-spent:{project}"))?
        .unwrap_or_default();
    let declaration = tail_declaration(&effective.lanes, &effective.until);
    let spent = spent_before == declaration;
    let seats = tx.seats_of_project(project)?;
    for seat in seats.iter().filter(|s| s.role == SeatRole::Lane) {
        tx.set_meta(
            &format!("lane-tail:{project}:{}", seat.name),
            if spent {
                "0"
            } else if effective.lanes.contains(&seat.name) {
                "1"
            } else {
                "0"
            },
        )?;
    }
    if !spent {
        tx.set_meta(&format!("lane-tail-spent:{project}"), "")?;
    }
    tx.set_meta(&format!("lane-tail-until:{project}"), &effective.until)?;
    Ok(())
}

/// A tail declaration, as the captain wrote it: the lanes it silences and
/// its end.
struct TailDecl {
    /// The lanes it names (`-` alone clears the tail).
    lanes: Vec<String>,
    /// Its end, in the form the store keeps ("" when it has none).
    until: String,
}

/// The end of a tail: a task id or an RFC3339 moment.
fn parse_tail_until(value: &str) -> GearResult<TailUntil> {
    let is_task = match value.strip_prefix("T-") {
        Some(number) => !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    };
    if is_task {
        return Ok(TailUntil::Task(value.to_string()));
    }
    match parse_rfc3339(value) {
        Some(at) => Ok(TailUntil::At(at)),
        None => Err(bad(
            1,
            format!("tail: `until=` needs a task id or an RFC3339 time, got {value:?}"),
        )),
    }
}

/// An RFC3339 moment (`2026-10-26T18:00:00Z`, with an optional `+HH:MM` or
/// `-HH:MM` offset) as unix seconds. `None` when the text is not one.
///
/// No time library: the civil date is counted from the Unix epoch, the same
/// way [`utc_date`] counts back.
pub fn parse_rfc3339(text: &str) -> Option<Ts> {
    let text = text.trim();
    let (date, time) = text.split_once(['T', 't', ' '])?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    // The day must exist in that month: 2026-02-31 is not a date, and
    // counting it as one would end the tail in March.
    if date_parts.next().is_some()
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        return None;
    }
    // The zone: `Z`, `+HH:MM`, `-HH:MM` or nothing (UTC).
    let (clock, zone) = match time.find(['+', '-']) {
        Some(at) => (&time[..at], &time[at..]),
        None => {
            // The zone may be the `Z` at the end: it is not part of the clock.
            let clock = time
                .strip_suffix('Z')
                .or_else(|| time.strip_suffix('z'))
                .unwrap_or(time);
            (clock, "Z")
        }
    };
    let mut clock_parts = clock.split(':');
    let hour: i64 = clock_parts.next()?.parse().ok()?;
    let minute: i64 = clock_parts.next().unwrap_or("0").parse().ok()?;
    // The seconds, with an optional fraction (`18:00:00.123`).
    let (seconds_text, fraction) = match clock_parts.next() {
        Some(text) => match text.split_once('.') {
            Some((seconds, fraction)) => (seconds, Some(fraction)),
            None => (text, None),
        },
        None => ("0", None),
    };
    let second: i64 = seconds_text.parse().ok()?;
    if clock_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // The fraction: digits only, and a nonzero one rounds the moment up to the
    // next second — the tail must not end before the instant the captain
    // named.
    let mut second = second;
    if let Some(fraction) = fraction {
        if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        if fraction.bytes().any(|byte| byte != b'0') {
            second += 1;
        }
    }
    let offset = match zone {
        "Z" | "z" => 0,
        _ => {
            let sign = match zone.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let (hours, minutes) = zone[1..].split_once(':')?;
            let hours: i64 = hours.parse().ok()?;
            let minutes: i64 = minutes.parse().ok()?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            sign * (hours * 3600 + minutes * 60)
        }
    };
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

/// The civil date of a moment as `YYYY-MM-DDTHH:MM:SSZ` (the inverse of
/// [`parse_rfc3339`]).
fn rfc3339(ts: Ts) -> String {
    let days = ts.div_euclid(86_400);
    let seconds = ts.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60
    )
}

/// The days in a month of a year (0 for a month that does not exist).
fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// The days since the Unix epoch of a civil date (Howard Hinnant's civil
/// calendar algorithms).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = floor_div(year, 400);
    let year_of_era = year - era * 400;
    let month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The civil date of a number of days since the Unix epoch.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = floor_div(z, 146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// The floor of a division (Rust's `/` truncates towards zero).
fn floor_div(a: i64, b: i64) -> i64 {
    let q = a / b;
    if a % b != 0 && (a < 0) != (b < 0) {
        q - 1
    } else {
        q
    }
}

/// Empty the departure of every milestone that has no task left (T-239): the
/// id is free to be reused, and its history must not start at the emptied
/// drafts. A departure is set by `record_voyages` from the milestone block's
/// `depart: now` line (T-473), never here.
fn fix_departures(tx: &Tx<'_>, project: &str, now: Ts) -> GearResult<()> {
    let mut counts: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for task in tx.tasks_of_project(project)? {
        if let Some(milestone) = task.milestone {
            *counts.entry(milestone).or_insert(0) += 1;
        }
    }
    for voyage in tx.voyages_of_project(project)? {
        if voyage.departure.is_none() || counts.contains_key(&voyage.milestone) {
            continue;
        }
        tx.clear_voyage_departure(project, &voyage.milestone)?;
    }
    // A voyage that departed before its estimate was recorded recovers the
    // estimate from the oldest plan that carried its tasks; the departure
    // itself is never moved (T-473: it came from the explicit line).
    for (milestone, _tasks) in counts {
        let voyage = tx.get_voyage(project, &milestone)?;
        let Some(voyage) = voyage else {
            continue;
        };
        if voyage.departure.is_none() || voyage.departure_estimate_min.is_some() {
            continue;
        }
        if let Some((departure, at_departure, estimate)) =
            departure_from_history(tx, project, &milestone)?
        {
            tx.set_voyage_departure(project, &milestone, departure, at_departure, now)?;
            if let Some(estimate) = estimate {
                tx.set_voyage_departure_estimate(project, &milestone, estimate)?;
            }
        }
    }
    Ok(())
}

/// Where a milestone that predates the voyage record departed from: the oldest
/// plan version whose draft already had tasks on it, with how many. The plan's
/// stored drafts are the persisted history (tasks carry no creation time). Its
/// departure is only used when the voyage has one; the estimate it recovers is
/// the departure's scope.
fn departure_from_history(
    tx: &Tx<'_>,
    project: &str,
    milestone: &str,
) -> GearResult<Option<(Ts, i64, Option<i64>)>> {
    let newest = tx.plan_version(project)?;
    let oldest = tx.oldest_plan_version(project)?.unwrap_or(1);
    // T-646: the store keeps only the newest plan versions. When the oldest
    // stored draft already carries the milestone's tasks, the voyage's first
    // draft is gone: no departure or estimate is recovered rather than a
    // wrong one.
    if oldest > 1 {
        if let Some(plan) = tx.get_plan(project, oldest)? {
            if let Ok(draft) = crate::draft::parse(&plan.draft) {
                if draft
                    .queue
                    .iter()
                    .any(|item| item.milestone.as_deref() == Some(milestone))
                {
                    return Ok(None);
                }
            }
        }
    }
    for version in oldest..=newest {
        let Some(plan) = tx.get_plan(project, version)? else {
            continue;
        };
        let Ok(draft) = crate::draft::parse(&plan.draft) else {
            continue;
        };
        let items: Vec<_> = draft
            .queue
            .iter()
            .filter(|item| item.milestone.as_deref() == Some(milestone))
            .collect();
        if !items.is_empty() {
            let estimate = items
                .iter()
                .map(|item| {
                    item.estimate.map(i64::from).or_else(|| {
                        item.goal
                            .as_deref()
                            .and_then(gear_board::voyage::estimate_from_goal)
                    })
                })
                .sum();
            return Ok(Some((plan.applied, items.len() as i64, estimate)));
        }
    }
    Ok(None)
}

/// The milestones whose voyage had departed before this apply (T-410): their
/// `done:`, `bar:` and `eta:` change only with the user's confirmation. Read
/// before `fix_departures`, so a departure this apply fixes (a reused id,
/// T-239) is not one of them.
fn departed_voyages(tx: &Tx<'_>, project: &str) -> GearResult<std::collections::BTreeSet<String>> {
    Ok(tx
        .voyages_of_project(project)?
        .into_iter()
        .filter(|voyage| voyage.departure.is_some())
        .map(|voyage| voyage.milestone)
        .collect())
}

/// T-473: whether the draft's block for `milestone` carries `depart: now`.
fn departs_now(draft: &Draft, milestone: &str) -> bool {
    draft.milestones.iter().any(|(header, body)| {
        let (id, _) = crate::draft::milestone_parts(header);
        id == milestone && crate::draft::milestone_depart(body).as_deref() == Some("now")
    })
}

/// T-461: the departures and the moves a draft would make, read before the
/// queue writes. A milestone that already carried tasks keeps its departure;
/// one that had none — a new voyage, or a reused id after T-239 emptied it —
/// departs when this draft gives it its first tasks.
fn planned_guard(
    tx: &Tx<'_>,
    project: &str,
    draft: &Draft,
) -> GearResult<(BTreeSet<String>, Vec<(String, String, String)>)> {
    let existing: BTreeMap<String, TaskRow> = tx
        .tasks_of_project(project)?
        .into_iter()
        .map(|task| (task.id.clone(), task))
        .collect();
    let mut after: BTreeMap<String, Option<String>> = existing
        .iter()
        .map(|(id, task)| (id.clone(), task.milestone.clone()))
        .collect();
    let mut moved: Vec<(String, String, String)> = Vec::new();
    for (index, item) in draft.queue.iter().enumerate() {
        let key = match &item.id {
            Some(id) => id.clone(),
            None => format!("#{index}"),
        };
        let old = after.get(&key).cloned().unwrap_or(None);
        if let (Some(old), Some(new)) = (&old, &item.milestone) {
            if old != new {
                moved.push((key.clone(), old.clone(), new.clone()));
            }
        }
        after.insert(key, item.milestone.clone());
    }
    let mut counts_after: BTreeMap<String, usize> = BTreeMap::new();
    for milestone in after.values().flatten() {
        *counts_after.entry(milestone.clone()).or_default() += 1;
    }
    let mut departing: BTreeSet<String> = BTreeSet::new();
    for milestone in counts_after.keys() {
        let voyage = tx.get_voyage(project, milestone)?;
        if voyage.as_ref().is_some_and(|v| v.departure.is_some()) {
            continue;
        }
        // T-473: a milestone departs only on its explicit `depart: now` line,
        // whether it is new or already carried tasks without one.
        if !departs_now(draft, milestone) {
            continue;
        }
        departing.insert(milestone.clone());
    }
    Ok((departing, moved))
}

/// Whether the fleet stands still while the departed voyage holds work back:
/// no lane that is up has a task it can start (after its current one), and
/// the voyage has tasks on hold or ready for a held or parked lane. `Some`
/// names the voyage and the work held back.
fn fleet_withheld(tx: &Tx<'_>, project: &str, now: Ts) -> GearResult<Option<String>> {
    let voyage = current_voyage(tx, project)?;
    if voyage.is_empty()
        || !tx
            .get_voyage(project, &voyage)?
            .is_some_and(|v| v.departure.is_some())
    {
        return Ok(None);
    }
    let seats = tx.seats_of_project(project)?;
    let lane_down = |lane: &str| {
        seats.iter().any(|seat| {
            seat.role == SeatRole::Lane
                && seat.name == lane
                && matches!(seat.state, SeatState::Held | SeatState::Parked)
        })
    };
    // A captain alone has no fleet to stand still: a task it sets aside is
    // its own call, and the idle bell still counts it as left.
    if project_config(tx, project)?.is_some_and(|c| c.captain_alone()) {
        return Ok(None);
    }
    let (mut held, mut ready_for_down) = (0, 0);
    for task in tx.tasks_of_project(project)? {
        if task.milestone.as_deref() != Some(voyage.as_str()) {
            continue;
        }
        match task.state {
            // A hold until a date waits for time, not for a decision.
            TaskState::Draft if crate::tasks::held_until(tx, &task, now)?.is_some() => {}
            TaskState::Draft => held += 1,
            TaskState::Ready if task.lane.as_deref().is_some_and(lane_down) => ready_for_down += 1,
            _ => {}
        }
    }
    if held + ready_for_down == 0 {
        return Ok(None);
    }
    let idle: BTreeSet<String> = idle_lanes(tx, project, now)?
        .into_iter()
        .map(|lane| lane.lane)
        .collect();
    let working = seats.iter().any(|seat| {
        seat.role == SeatRole::Lane
            && matches!(seat.state, SeatState::Active | SeatState::Standby)
            && !idle.contains(&seat.name)
            && !lane_in_tail_at(tx, project, &seat.name, now).unwrap_or(false)
    });
    if working {
        return Ok(None);
    }
    Ok(Some(format!(
        "{voyage} holds {} tasks back ({held} on hold, {ready_for_down} ready for held or parked lanes)",
        held + ready_for_down
    )))
}

/// The tasks of `milestone` that stand outside any feature: not cancelled,
/// no `feature:`, not a feature's integration task, not an audit and not
/// mechanical. Each is reviewed and gated on its own.
fn standalone_tasks(tx: &Tx<'_>, project: &str, milestone: &str) -> GearResult<Vec<String>> {
    let tasks: Vec<TaskRow> = tx
        .tasks_of_project(project)?
        .into_iter()
        .filter(|task| task.milestone.as_deref() == Some(milestone))
        .filter(|task| task.state != TaskState::Cancelled)
        .collect();
    let mut carriers: BTreeSet<String> = BTreeSet::new();
    let mut marked: BTreeSet<String> = BTreeSet::new();
    for task in &tasks {
        if let Some(feature) = tx.task_feature(project, &task.id)? {
            if !feature.is_empty() {
                marked.insert(task.id.clone());
                if let Some(carrier) = tx.feature_carrier(project, &feature)? {
                    carriers.insert(carrier);
                }
            }
        }
    }
    let mut loose = Vec::new();
    for task in &tasks {
        if marked.contains(&task.id)
            || carriers.contains(&task.id)
            || tx
                .get_contract(project, &task.id, task.contract_version)?
                .is_some_and(|contract| contract.mechanical.is_some())
            || tx.task_audit(project, &task.id)? == Some(true)
        {
            continue;
        }
        loose.push(task.id.clone());
    }
    Ok(loose)
}

/// alfred M1, 2026-11-19: a voyage departed with every task loose, and each
/// of its small tasks queued its own full review and gate; two reviewers
/// behind five lanes made every hand-in wait 40 to 50 minutes. Decompose
/// rule 8 asked for features, and nothing checked it. A departing voyage, or
/// an apply that adds loose `NEW` tasks to a voyage, whose loose tasks exceed
/// `[conventions] standalone_max_tasks` is refused unless `# Decisions`
/// carries a `standalone:` line saying why they are unrelated.
fn standalone_guard(
    tx: &Tx<'_>,
    project: &str,
    draft: &Draft,
    departing: &BTreeSet<String>,
) -> GearResult<()> {
    let Some(config) = project_config(tx, project)? else {
        return Ok(());
    };
    let cap = config.conventions.standalone_max_tasks;
    if cap == 0 || config.captain_alone() {
        return Ok(());
    }
    let stated = draft.decisions.iter().any(|line| {
        let decision = crate::decision::parse(line);
        decision.kind == "standalone" && !decision.note
    });
    if stated {
        return Ok(());
    }
    let mut milestones: BTreeSet<String> = departing.clone();
    for item in &draft.queue {
        let loose_new = item.id.is_none()
            && item.feature.as_deref().is_none_or(str::is_empty)
            && item.audit != Some(true)
            && item.mechanical.is_none();
        if loose_new {
            if let Some(milestone) = &item.milestone {
                milestones.insert(milestone.clone());
            }
        }
    }
    for milestone in &milestones {
        let loose = standalone_tasks(tx, project, milestone)?;
        if loose.len() as u32 > cap {
            return Err(GearError::new(
                ErrorCode::BadFormat,
                format!(
                    "voyage {milestone} holds {} tasks outside any feature, over the project's cap of {cap} ([conventions] standalone_max_tasks): each is reviewed and gated on its own, so the reviewers queue behind the lanes. Cut the tasks of one capability as `feature: F-<n>` (`gear --skill decompose` rule 8): members get a light check and the feature one full review and one gate. If these tasks are truly unrelated, say so in # Decisions: `- <YYYY-MM-DD HH:MM> standalone: {milestone} keeps {} loose tasks | why: <why they share no capability>`",
                    loose.len(),
                    loose.len()
                ),
            ));
        }
    }
    Ok(())
}

/// T-461: a new milestone's departure and a move between milestones are
/// applied only with `--confirmed` and a `confirmed:` line in this same
/// `# Decisions`; without both the apply is refused and nothing is written.
fn require_confirmed_changes(
    draft: &Draft,
    departing: &BTreeSet<String>,
    moved: &[(String, String, String)],
) -> GearResult<()> {
    // T-467: a raise of a count is the user's change too: it needs the same
    // `--confirmed` and `confirmed:` line as a departure or a move.
    let raises: Vec<(String, u32, String)> = draft
        .staff
        .iter()
        .filter_map(|item| match item {
            StaffItem::Raise {
                role, to, until, ..
            } => Some((role.clone(), *to, until.clone())),
            _ => None,
        })
        .collect();
    if departing.is_empty() && moved.is_empty() && raises.is_empty() {
        return Ok(());
    }
    if !draft.confirmed {
        let what = if !raises.is_empty() {
            let (role, to, until) = &raises[0];
            format!("the raise of {role} to {to} until {until} in this apply")
        } else if !departing.is_empty() {
            format!(
                "milestone {} departs in this apply",
                departing.iter().cloned().collect::<Vec<_>>().join(", ")
            )
        } else {
            let (id, old, new) = &moved[0];
            format!("{id} moves from {old} to {new} in this apply")
        };
        return Err(GearError::new(
            ErrorCode::BadFormat,
            format!(
                "{what}: a raise, a departure and a move between milestones are the user's. Once the user has agreed (now, or in an authorization they gave earlier: name where in the why), apply again with --confirmed and this line in # Decisions: {}",
                confirmed_example(departing, moved, &raises)
            ),
        ));
    }
    let confirmed = confirmed_decisions(draft);
    if confirmed.is_empty() {
        return Err(GearError::new(
            ErrorCode::BadFormat,
            format!(
                "this apply changes {} but # Decisions carries no `confirmed:` line: add this line in this same apply: {}",
                guarded_summary(departing, moved, &raises),
                confirmed_example(departing, moved, &raises)
            ),
        ));
    }
    for (role, to, until) in &raises {
        // The captain's line names the role and the raised count; its
        // `until ...` wording is the captain's own, so it is not matched
        // word for word against the staff line's end condition.
        let named = confirmed.iter().any(|decision| {
            decision.what.contains(role.as_str()) && decision.what.contains(&to.to_string())
        });
        if !named {
            return Err(GearError::new(
                ErrorCode::BadFormat,
                format!(
                    "the raise of {role} to {to} until {until} needs its own `confirmed:` line: add `- <time> confirmed: {role} <from> -> {to} until {until} | why: <the user's reason>` in this same apply"
                ),
            ));
        }
    }
    Ok(())
}

/// The `confirmed:` lines of a draft (T-461): the captain's record of the
/// user's word, `- <time> confirmed: <what changes, before -> after> | why:
/// <the user's reason>`. A malformed line is a note and does not count.
fn confirmed_decisions(draft: &Draft) -> Vec<crate::decision::Decision> {
    draft
        .decisions
        .iter()
        .map(|line| crate::decision::parse(line))
        .filter(|decision| decision.kind == "confirmed" && !decision.note)
        .collect()
}

/// The `confirmed:` line a guarded apply needs, ready to copy: the first
/// guarded change filled in, the time and the user's reason left to write.
fn confirmed_example(
    departing: &BTreeSet<String>,
    moved: &[(String, String, String)],
    raises: &[(String, u32, String)],
) -> String {
    let what = if let Some(milestone) = departing.iter().next() {
        format!("milestone {milestone} departs")
    } else if let Some((role, to, until)) = raises.first() {
        format!("{role} <from> -> {to} until {until}")
    } else if let Some((id, old, new)) = moved.first() {
        format!("{id} moves from {old} -> {new}")
    } else {
        "<what changes, before -> after>".to_string()
    };
    format!("`- <YYYY-MM-DD HH:MM> confirmed: {what} | why: <the user's words, or where they authorized it>`")
}

/// What a guarded apply changes, for the refusal that names it (T-461).
fn guarded_summary(
    departing: &std::collections::BTreeSet<String>,
    moved: &[(String, String, String)],
    raises: &[(String, u32, String)],
) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (role, to, until) in raises {
        parts.push(format!("the raise of {role} to {to} until {until}"));
    }
    if !departing.is_empty() {
        parts.push(format!(
            "the departure of {}",
            departing.iter().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    for (id, old, new) in moved {
        parts.push(format!("{id} moving from {old} to {new}"));
    }
    parts.join(" and ")
}

/// T-461: a cancel line changes the state only. Every other field it carries
/// must be the task's current one; a difference is refused, so a cut never
/// hides a move, a lane change or a reworded contract.
fn cancel_changes_only_state(
    tx: &Tx<'_>,
    project: &str,
    item: &QueueItem,
    task: &TaskRow,
) -> GearResult<()> {
    let id = task.id.as_str();
    let mut changed: Vec<String> = Vec::new();
    if item.milestone != task.milestone {
        changed.push(format!(
            "milestone (stored {:?}, got {:?})",
            task.milestone, item.milestone
        ));
    }
    if item.lane != task.lane {
        changed.push(format!(
            "lane (stored {:?}, got {:?})",
            task.lane, item.lane
        ));
    }
    let priority = priority_str(item.priority).to_string();
    if priority != task.priority {
        changed.push(format!(
            "priority (stored {:?}, got {priority:?})",
            task.priority
        ));
    }
    if item.required != task.required {
        changed.push(format!(
            "required (stored {}, got {})",
            task.required, item.required
        ));
    }
    if item.deps != task.deps {
        changed.push(format!(
            "deps (stored {:?}, got {:?})",
            task.deps, item.deps
        ));
    }
    if let Some(estimate) = item.estimate {
        if Some(i64::from(estimate)) != task.estimate_min {
            changed.push(format!(
                "estimate (stored {:?}, got {estimate})",
                task.estimate_min
            ));
        }
    }
    if let Some(followup) = &item.followup_of {
        if Some(followup.clone()) != task.followup_of {
            changed.push(format!(
                "followup-of (stored {:?}, got {followup:?})",
                task.followup_of
            ));
        }
    }
    if let Some(issue) = item.issue {
        let issue = i64::try_from(issue).ok();
        if issue != task.issue {
            changed.push(format!("issue (stored {:?}, got {:?})", task.issue, issue));
        }
    }
    // The station is a field too (M5 S3): a block without `station=` clears
    // it, so a cancel that carries a different one is refused.
    let stored_station = tx.task_station(project, id)?;
    if item.station != stored_station {
        changed.push(format!(
            "station (stored {:?}, got {:?})",
            stored_station, item.station
        ));
    }
    if let Some(contract) = tx.get_contract(project, id, task.contract_version)? {
        if let Some(goal) = &item.goal {
            if *goal != contract.goal {
                changed.push(format!("goal (stored {:?}, got {goal:?})", contract.goal));
            }
        }
        if let Some(accept) = &item.accept {
            if *accept != contract.accept {
                changed.push(format!(
                    "accept (stored {:?}, got {accept:?})",
                    contract.accept
                ));
            }
        }
        if item.evidence_files != contract.evidence_files {
            changed.push(format!(
                "evidence-files (stored {:?}, got {:?})",
                contract.evidence_files, item.evidence_files
            ));
        }
        if item.evidence_due.map(i64::from) != contract.evidence_due_min {
            changed.push(format!(
                "evidence-due (stored {:?}, got {:?})",
                contract.evidence_due_min, item.evidence_due
            ));
        }
        if item.mechanical != contract.mechanical {
            changed.push(format!(
                "mechanical (stored {:?}, got {:?})",
                contract.mechanical, item.mechanical
            ));
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    Err(bad(
        item.line,
        format!(
            "{id}: a cancel line changes the state only: it also changes {}; write the change on its own line",
            changed.join(", ")
        ),
    ))
}

/// Record the draft's milestone blocks as voyages (T-22).
///
/// Every block in the draft must carry `done:`, `bar:` and `eta:` — the one
/// sentence the phase is judged by, the quality bar, and its planned landing;
/// a block missing one is `BadFormat`, naming the milestone. A milestone that
/// the draft does not mention keeps what it has (grandfathered): the
/// requirement applies to what the captain edits, not to old plans.
///
/// Finish a task the captain cancels from the plan (T-93): every open attempt
/// becomes Abandoned, so the lane is free for its next task, and the lane gets
/// one line telling it to stop. The message is created once, when the task is
/// newly cancelled.
fn cancel_task(
    tx: &Tx<'_>,
    project: &str,
    task: &TaskRow,
    by_seat: &str,
    by_gen: i64,
    now: Ts,
) -> GearResult<()> {
    let closed = abandon_open_attempts(tx, project, &task.id, now)?;
    // The `fresh:` mark of a task is about the round that starts it (T-481):
    // a cancelled task carries none.
    tx.clear_task_fresh(project, &task.id)?;
    // The lane that was working on it hears why, in one line.
    let Some(lane) = task.lane.as_deref() else {
        return Ok(());
    };
    let lane_seat = format!("{project}:{lane}");
    if closed && tx.get_seat(&lane_seat)?.is_some() {
        tx.insert_message(&NewMessage {
            meta: None,
            project: project.to_string(),
            thread: format!("{}:cancel", task.id),
            task: Some(task.id.clone()),
            attempt: None,
            sender: by_seat.to_string(),
            sender_gen: by_gen,
            recipient: lane_seat,
            kind: MsgKind::Instruction,
            urgent: true,
            body: format!(
                "{} is cancelled; stop work on it, nothing to hand in",
                task.id
            ),
            reply_to: None,
            needs_ack: false,
            state: MsgState::Open,
            created: now,
        })?;
    }
    Ok(())
}

/// Set a running task aside for more urgent work (`state: hold` on a
/// running or waiting task): its open attempt closes, so the lane's seat is
/// free for the next task, and the lane is told to save its work on the
/// task's branch. The task keeps its branch and comes back with `state: ready`.
fn set_aside_task(
    tx: &Tx<'_>,
    project: &str,
    task: &TaskRow,
    by_seat: &str,
    by_gen: i64,
    now: Ts,
) -> GearResult<()> {
    let closed = abandon_open_attempts(tx, project, &task.id, now)?;
    let Some(lane) = task.lane.as_deref() else {
        return Ok(());
    };
    let lane_seat = format!("{project}:{lane}");
    if closed && tx.get_seat(&lane_seat)?.is_some() {
        tx.insert_message(&NewMessage {
            meta: None,
            project: project.to_string(),
            thread: format!("{}:hold", task.id),
            task: Some(task.id.clone()),
            attempt: None,
            sender: by_seat.to_string(),
            sender_gen: by_gen,
            recipient: lane_seat,
            kind: MsgKind::Instruction,
            urgent: true,
            body: format!(
                "{} is set aside for more urgent work: commit and push what you have to its branch now, then end your turn; nothing to hand in. It comes back later on the same branch.",
                task.id
            ),
            reply_to: None,
            needs_ack: false,
            state: MsgState::Open,
            created: now,
        })?;
    }
    Ok(())
}

/// Close every open attempt of a task (T-93, T-311): a cancelled task and a
/// task that moves to another lane both finish with their attempts abandoned,
/// so the seat is free for the next task. Returns whether one was closed.
fn abandon_open_attempts(tx: &Tx<'_>, project: &str, task_id: &str, now: Ts) -> GearResult<bool> {
    let mut closed = false;
    for mut attempt in tx.attempts_of_task(project, task_id)? {
        if attempt.state.is_terminal() {
            continue;
        }
        if !AttemptState::can_transition(attempt.state, AttemptState::Abandoned) {
            // The model keeps UNKNOWN from Abandoned directly — the engine
            // never guesses an outcome. A cancelled task does not guess
            // either: it stops the attempt first, then abandons it, so the
            // lane is not left busy with a task nobody wants (T-93).
            if attempt.state == AttemptState::Unknown
                && AttemptState::can_transition(AttemptState::Unknown, AttemptState::Stopped)
                && AttemptState::can_transition(AttemptState::Stopped, AttemptState::Abandoned)
            {
                attempt.state = AttemptState::Stopped;
                attempt.updated = now;
                tx.update_attempt(&attempt)?;
            } else {
                return Err(GearError::new(
                    ErrorCode::BadTransition,
                    format!(
                        "attempt {} of task {} is {}, it cannot be abandoned",
                        attempt.n,
                        task_id,
                        attempt.state.as_str()
                    ),
                ));
            }
        }
        attempt.state = AttemptState::Abandoned;
        attempt.updated = now;
        tx.update_attempt(&attempt)?;
        closed = true;
    }
    Ok(closed)
}

/// Clear a task's wait: the wait and its condition go, and the wait pause of
/// every seat that was working on the task closes. The plan does it for a
/// contract change (T-8) and for a task moved to another lane (T-311); the
/// seats are the attempts' ones, read before the attempts are closed.
fn clear_wait(
    tx: &Tx<'_>,
    project: &str,
    task: &mut TaskRow,
    seats: &[String],
    now: Ts,
) -> GearResult<()> {
    if task.wait_on.take().is_none() {
        return Ok(());
    }
    task.wait_cond = None;
    let pauses = tx.pauses_of_project(project)?;
    for seat in seats {
        if pauses
            .iter()
            .any(|p| p.seat == *seat && p.kind == "wait" && p.end_at.is_none())
        {
            tx.close_pause(project, seat, "wait", now)?;
        }
    }
    Ok(())
}

/// The voyage a plan is for: the last milestone block of the file (the
/// current one). A plan with no milestone block — a decisions-only or
/// staff-only apply — belongs to the voyage the project is in, the one that
/// departed last (the same rule the config logging uses).
fn voyage_of(tx: &Tx<'_>, project: &str, draft: &Draft) -> GearResult<String> {
    if let Some((header, _)) = draft.milestones.last() {
        return Ok(crate::draft::milestone_parts(header).0.to_string());
    }
    current_voyage(tx, project)
}

/// The voyage the project is in (T-588): open work first, then the last
/// departure.
///
/// 1. Among the voyages that departed, the last departed one that still has a
///    task that is not terminal.
/// 2. When no departed voyage has open work but a milestone has, that
///    milestone — the one with the most open tasks, ties by name.
/// 3. When nothing is open, the last departed voyage.
/// 4. Empty when the project never departed and no task is open.
///
/// Why open work comes first: GEAR M6.2 ran without a depart line while M6.1
/// was finished and departed, so a rule that took the last departure answered
/// M6.1 and every surface took the finished voyage while M6.2's work waited.
/// The rule lives here and nowhere else, so no caller decides it on its own —
/// T-586 taught the page and the doorbell drifted apart.
pub fn current_voyage(tx: &Tx<'_>, project: &str) -> GearResult<String> {
    let tasks = tx.tasks_of_project(project)?;
    let open = |milestone: &str| {
        tasks
            .iter()
            .any(|task| task.milestone.as_deref() == Some(milestone) && !task.state.is_terminal())
    };
    let mut departed: Option<(Ts, String)> = None;
    let mut departed_open: Option<(Ts, String)> = None;
    for voyage in tx.voyages_of_project(project)? {
        let Some(departure) = voyage.departure else {
            continue;
        };
        let later = |seen: &Option<(Ts, String)>| {
            seen.as_ref().map(|(at, _)| departure > *at).unwrap_or(true)
        };
        if later(&departed) {
            departed = Some((departure, voyage.milestone.clone()));
        }
        if open(&voyage.milestone) && later(&departed_open) {
            departed_open = Some((departure, voyage.milestone));
        }
    }
    if let Some((_, milestone)) = departed_open {
        return Ok(milestone);
    }
    // A milestone may still be running without a depart line (T-586, GEAR
    // M6.2): that milestone, the one with the most open tasks. The map is in
    // name order, so a tie keeps the first name.
    let mut by_milestone: BTreeMap<&str, usize> = BTreeMap::new();
    for task in &tasks {
        if task.state.is_terminal() {
            continue;
        }
        if let Some(milestone) = task.milestone.as_deref() {
            *by_milestone.entry(milestone).or_insert(0) += 1;
        }
    }
    let mut busiest: Option<&str> = None;
    for (milestone, count) in &by_milestone {
        if busiest.is_none_or(|name| *count > by_milestone[name]) {
            busiest = Some(milestone);
        }
    }
    if let Some(milestone) = busiest {
        return Ok(milestone.to_string());
    }
    Ok(departed.map(|(_, milestone)| milestone).unwrap_or_default())
}

/// Record a decision of the captain (§7.3): the line as it was written, its
/// parts, and its key — the sha256 of the line with its whitespace collapsed.
/// A line that is already in the log is skipped, and an edited line is a new
/// decision (the table is append-only).
fn record_decision(
    tx: &Tx<'_>,
    project: &str,
    voyage: &str,
    version: i64,
    line: &str,
    decision: &crate::decision::Decision,
    now: Ts,
) -> GearResult<()> {
    tx.insert_decision_if_new(&gear_store::NewDecision {
        project: project.to_string(),
        key: crate::decision::key(line),
        voyage: voyage.to_string(),
        at: if decision.at.is_empty() {
            crate::decision::apply_time(now)
        } else {
            decision.at.clone()
        },
        kind: decision.kind.clone(),
        what: decision.what.clone(),
        why: decision.why.clone(),
        alt: decision.alt.clone(),
        changes: decision.changes.clone(),
        star: decision.star,
        source: "plan".to_string(),
        line: Some(line.to_string()),
        plan_version: Some(version),
    })?;
    Ok(())
}

/// Record an entry GEAR writes itself (§7.4): the event, its kind and what it
/// was about. The key is the sha256 of the entry's own text, so the same event
/// is recorded once.
fn record_gear_decision(
    tx: &Tx<'_>,
    project: &str,
    voyage: &str,
    version: i64,
    kind: &str,
    what: &str,
    why: Option<String>,
    event: &str,
    now: Ts,
) -> GearResult<()> {
    let text = format!("{kind}|{event}|{what}|{}", why.clone().unwrap_or_default());
    tx.insert_decision_if_new(&gear_store::NewDecision {
        project: project.to_string(),
        key: crate::decision::key_of(&text),
        voyage: voyage.to_string(),
        at: crate::decision::apply_time(now),
        kind: kind.to_string(),
        what: what.to_string(),
        why,
        alt: None,
        changes: None,
        // GEAR's own entries are never starred (§7.2).
        star: false,
        source: "gear".to_string(),
        line: None,
        plan_version: Some(version),
    })?;
    Ok(())
}

/// The text of a staff line as the captain wrote it (§7.4: the `staff`
/// entry's "what" is the line).
fn staff_text(item: &StaffItem) -> String {
    match item {
        StaffItem::Temp { id, task, .. } => format!("temp {id} task={task}"),
        StaffItem::Park {
            lane,
            until,
            until_task,
            ..
        } => match (until, until_task) {
            (Some(until), _) => format!("park {lane} until={until}"),
            (_, Some(task)) => format!("park {lane} until-task={task}"),
            _ => format!("park {lane}"),
        },
        StaffItem::Hold { lane, reason, .. } => format!("hold {lane} reason={reason}"),
        StaffItem::Retire { lane, .. } => format!("retire {lane}"),
        StaffItem::Retry { lane, .. } => format!("retry {lane}"),
        StaffItem::Release { name, .. } => format!("release {name}"),
        StaffItem::Restart { name, .. } => format!("restart {name}"),
        StaffItem::Remerge { task, .. } => format!("remerge {task}"),
        StaffItem::MergeFirst { task, .. } => format!("merge-first {task}"),
        StaffItem::Rebind {
            lane, repo, owns, ..
        } => {
            let repo = if repo.is_empty() { "." } else { repo.as_str() };
            format!("rebind {lane} repo={repo} owns=[{}]", owns.join(", "))
        }
        StaffItem::RebindCancel { lane, .. } => format!("rebind {lane} cancel"),
        StaffItem::Drop { milestone, .. } => format!("drop {milestone}"),
        StaffItem::Raise {
            role,
            to,
            until,
            reason,
            ..
        } => format!("raise {role} to={to} until={until} reason={reason}"),
    }
}

/// The why of the decision line that names this task (§7.4: the `cut` entry's
/// why is the one the captain wrote, or `(no why written)`).
///
/// A whole identifier only: `T-1` does not name `T-10`.
fn why_naming(decisions: &[crate::decision::Decision], task: &str) -> Option<String> {
    decisions
        .iter()
        .filter(|decision| crate::decision::names_task(&decision.what, task))
        .find_map(|decision| decision.why.clone())
}

/// The departure is fixed when the milestone gets its first task: the time of
/// that apply (the tasks it creates are created then) and how many tasks the
/// milestone holds. Later applies update the words but never move it.
///
/// The `eta:` must read as a duration (`8h`, `1d 4h`) and nothing else: the
/// board, the stations and the forecast measure against it, so a block whose
/// eta reads as prose is refused with nothing written (T-387), for every
/// block, departed or not — such a voyage cannot depart either.
///
/// A departed voyage's `title`, `done:`, `bar:`, `eta:` and stations change
/// only when the user asked for it and confirmed it (T-410, T-331): without
/// `--confirmed` the whole apply is refused with nothing written, and with it
/// the change applies and a starred decision of kind `user` records it. A
/// voyage that had not departed before this apply states its words freely; a
/// departed voyage with no stations yet gets its first list freely too.
/// T-473 F1: the project's scheduled departure (`[schedule] depart_at`), when
/// the stored config names one that parses; a block without `depart:` departs
/// then. A config that cannot be parsed names no schedule.
fn scheduled_departure(tx: &Tx<'_>, project: &str) -> GearResult<Option<Ts>> {
    let Some(row) = tx.get_project(project)? else {
        return Ok(None);
    };
    let Ok(config) = crate::config::parse(&row.config_toml) else {
        return Ok(None);
    };
    Ok(config
        .schedule
        .as_ref()
        .and_then(|schedule| schedule.depart_at.as_deref())
        .and_then(parse_rfc3339))
}

fn record_voyages(
    tx: &Tx<'_>,
    project: &str,
    draft: &crate::draft::Draft,
    departed: &std::collections::BTreeSet<String>,
    now: Ts,
) -> GearResult<()> {
    // The plan version this apply writes (T-458): a repeated confirmed change
    // is a decision of its own, and the version keeps its key apart.
    let version = tx.plan_version(project)?;
    for (header, body) in &draft.milestones {
        let (id, title) = crate::draft::milestone_parts(header);
        let (done, bar, eta) = crate::draft::milestone_fields(body);
        for (field, value) in [("done", &done), ("bar", &bar), ("eta", &eta)] {
            if value.as_deref().map(str::is_empty).unwrap_or(true) {
                return Err(GearError::new(
                    ErrorCode::BadFormat,
                    format!(
                        "milestone {id} needs a `{field}:` line: done, bar and eta make a voyage (T-22)"
                    ),
                ));
            }
        }
        if let Some(eta) = eta.as_deref() {
            if crate::station::eta_seconds(eta).is_none() {
                let got: String = eta.chars().take(40).collect();
                return Err(bad(
                    0,
                    format!(
                        "milestone {id}: eta must be a duration GEAR measures the voyage against, e.g. `eta: 8h` or `eta: 1d 4h`; reasons go in # Decisions; got \"{got}\""
                    ),
                ));
            }
        }
        // T-410 (T-331: title and stations too): a departed voyage's goal, bar,
        // eta and stations change only when the user asked for it and
        // confirmed it. No stored field is exempt: a voyage that departed with
        // no words gets them only with the confirmation. The one exception is
        // the first station list of a voyage that has none yet.
        if departed.contains(id) {
            let stored = tx.get_voyage(project, id)?;
            let stored = stored.as_ref();
            let stored_stations = tx.voyage_stations(project, id)?;
            let mut fields: Vec<(&str, Option<&str>, Option<&str>)> = vec![
                (
                    "done",
                    stored.and_then(|v| v.done.as_deref()),
                    done.as_deref(),
                ),
                ("bar", stored.and_then(|v| v.bar.as_deref()), bar.as_deref()),
                ("eta", stored.and_then(|v| v.eta.as_deref()), eta.as_deref()),
                ("title", stored.map(|v| v.title.as_str()), Some(title)),
            ];
            let old_stations;
            let new_stations;
            if !stored_stations.is_empty() {
                let block_stations = crate::draft::milestone_stations(body).map_err(|e| {
                    GearError::new(ErrorCode::BadFormat, format!("milestone {id}: {e}"))
                })?;
                old_stations = joined_stations(&stored_stations);
                new_stations = joined_stations(&block_stations);
                fields.push(("stations", Some(&old_stations), Some(&new_stations)));
            }
            for (field, old, new) in fields {
                let old = old.unwrap_or("").trim();
                let new = new.unwrap_or("").trim();
                if old == new {
                    continue;
                }
                if !draft.confirmed {
                    return Err(bad(
                        0,
                        format!(
                            "milestone {id}: {field} changed after departure (stored \"{old:.40}\", got \"{new:.40}\"): the goal, the bar and the eta change only when the user asks; confirm it with them, then apply again with --confirmed"
                        ),
                    ));
                }
                // T-461: the flag alone is not the record. The user's word is
                // the `confirmed:` line in the same `# Decisions`; without it
                // the change is refused like a change nobody asked for.
                if confirmed_decisions(draft).is_empty() {
                    return Err(bad(
                        0,
                        format!(
                            "milestone {id}: {field} changed after departure (stored \"{old:.40}\", got \"{new:.40}\"): --confirmed is set but # Decisions carries no `confirmed:` line: add `- <time> confirmed: <what changes, before -> after> | why: <the user's reason>` in this same apply"
                        ),
                    ));
                }
                // The user's confirmation is a starred decision (T-410).
                let what = format!("{field} of {id} changed from \"{old}\" to \"{new}\"");
                let why = "confirmed by the user".to_string();
                // T-458: the key names the plan version too. A voyage that goes
                // back and forth (8h, 10h, 8h) confirms the same transition
                // twice, and the second confirmation is a decision of its own
                // (M5: the key held only the field and the two texts, so the
                // repeat was dropped as a duplicate).
                let key = format!("user|{project}|{id}|{field}|{old}|{new}|v{version}");
                tx.insert_decision_if_new(&gear_store::NewDecision {
                    project: project.to_string(),
                    key: crate::decision::key_of(&key),
                    voyage: id.to_string(),
                    at: crate::decision::apply_time(now),
                    kind: "user".to_string(),
                    what: what.clone(),
                    why: Some(why.clone()),
                    alt: None,
                    changes: None,
                    star: true,
                    source: "gear".to_string(),
                    line: Some(format!("{what} | why: {why}")),
                    plan_version: Some(version),
                })?;
            }
        }
        // T-473: a milestone departs only on its explicit `depart: now` line.
        // A timed departure is `[schedule] depart_at` in the config, not a
        // second way here.
        if let Some(depart) = crate::draft::milestone_depart(body) {
            if depart != "now" {
                return Err(bad(
                    0,
                    format!(
                        "milestone {id}: depart is `now` (a timed departure is [schedule] depart_at in gear.toml), got {depart:?}"
                    ),
                ));
            }
        }
        // The stations the block names, in plan order (M5 S3), then the words;
        // a departure is set once and never moved by a later block.
        let stations = crate::draft::milestone_stations(body)
            .map_err(|e| GearError::new(ErrorCode::BadFormat, format!("milestone {id}: {e}")))?;
        tx.upsert_voyage(&gear_store::VoyageRow {
            project: project.to_string(),
            milestone: id.to_string(),
            title: title.to_string(),
            done,
            bar,
            eta,
            departure: None,
            departure_tasks: None,
            departure_estimate_min: None,
            updated: now,
        })?;
        tx.set_voyage_stations(project, id, &stations)?;
        // T-473: `depart: now` departs at the apply; a block with no `depart:`
        // line takes the project's `[schedule] depart_at` when the config
        // names one (F1: a timed voyage keeps its eta and its scheduled end).
        let departure = match crate::draft::milestone_depart(body).as_deref() {
            Some("now") => Some(now),
            _ => scheduled_departure(tx, project)?,
        };
        if let Some(at) = departure {
            let voyage = tx.get_voyage(project, id)?;
            if voyage
                .as_ref()
                .is_none_or(|voyage| voyage.departure.is_none())
            {
                let tasks: Vec<TaskRow> = tx
                    .tasks_of_project(project)?
                    .into_iter()
                    .filter(|task| task.milestone.as_deref() == Some(id))
                    .collect();
                if !tasks.is_empty() {
                    let estimate: i64 = tasks
                        .iter()
                        .map(|task| gear_board::voyage::estimate_of(tx, project, task))
                        .collect::<GearResult<Vec<_>>>()?
                        .into_iter()
                        .flatten()
                        .sum();
                    tx.set_voyage_departure(project, id, at, tasks.len() as i64, now)?;
                    tx.set_voyage_departure_estimate(project, id, estimate)?;
                }
            }
        }
    }
    Ok(())
}

/// T-473: remove a milestone with no task and no history. A milestone the
/// plan still describes is not removed: its block would create it again. A
/// milestone with a task, a departure, a decision or a station is history and
/// stays.
fn drop_milestone(
    tx: &Tx<'_>,
    project: &str,
    draft: &Draft,
    milestone: &str,
    line: usize,
) -> GearResult<()> {
    if draft
        .milestones
        .iter()
        .any(|(header, _)| crate::draft::milestone_parts(header).0 == milestone)
    {
        return Err(bad(
            line,
            format!("milestone {milestone} is described by this plan: remove its block too"),
        ));
    }
    let voyage = tx
        .get_voyage(project, milestone)?
        .ok_or_else(|| bad(line, format!("no milestone {milestone} in this project")))?;
    if tx
        .tasks_of_project(project)?
        .iter()
        .any(|task| task.milestone.as_deref() == Some(milestone))
    {
        return Err(bad(
            line,
            format!("milestone {milestone} still has a task: move or cancel it first"),
        ));
    }
    if voyage.departure.is_some() {
        return Err(bad(
            line,
            format!("milestone {milestone} departed: a voyage that sailed is history and stays"),
        ));
    }
    if !tx.decisions_of(project, milestone)?.is_empty() {
        return Err(bad(
            line,
            format!("milestone {milestone} has decisions: it is history and stays"),
        ));
    }
    if !tx.voyage_stations(project, milestone)?.is_empty() {
        return Err(bad(
            line,
            format!("milestone {milestone} has stations: it is history and stays"),
        ));
    }
    tx.delete_voyage(project, milestone)?;
    Ok(())
}

/// T-563: one warning per open task on a lane no seat works (no seat of the
/// lane is Active or Standby), in plan order:
/// `warning: T-3 is on lane heat, which is retired: move it to a working lane or
/// bring the lane back`. Read-only: the apply writes what it wrote.
fn retired_lane_warnings(
    tx: &Tx<'_>,
    project: &str,
    revived: &[String],
) -> GearResult<Vec<String>> {
    let seats = tx.seats_of_project(project)?;
    let mut warnings = Vec::new();
    for task in tx.tasks_of_project(project)? {
        if matches!(task.state, TaskState::Done | TaskState::Cancelled) {
            continue;
        }
        let Some(lane) = task.lane.as_deref() else {
            continue;
        };
        if revived.iter().any(|name| name == lane) {
            continue;
        }
        let worked = seats.iter().any(|seat| {
            seat.role == SeatRole::Lane
                && seat.name == lane
                // A lane still coming up is not retired (alfred M1: the
                // departure's apply named every lane while they started).
                && matches!(
                    seat.state,
                    SeatState::Active
                        | SeatState::Standby
                        | SeatState::Queued
                        | SeatState::Starting
                )
        });
        if worked {
            continue;
        }
        warnings.push(format!(
            "warning: {} is on lane {lane}, which is retired: move it to a working lane or bring the lane back",
            task.id
        ));
    }
    Ok(warnings)
}

/// T-473: one warning per file two Ready tasks on different lanes name. The
/// names come from each task's goal text (a path such as `crates/x/src/y.rs`)
/// and its evidence files. A path a goal names counts only when it lies in the
/// task's lane's own paths (`owns`): a lane edits only what it owns, and a
/// goal that names another lane's file as a shape to match does not edit it
/// (selina T-23, 2026-11-17). A warning, never a refusal: a lane works its
/// queue in order, but the file may need both.
fn shared_file_warnings(tx: &Tx<'_>, project: &str) -> GearResult<Vec<String>> {
    let owns: std::collections::BTreeMap<String, Vec<String>> = tx
        .get_project(project)?
        .and_then(|row| crate::config::parse(&row.config_toml).ok())
        .map(|config| {
            config
                .lanes
                .into_iter()
                .map(|lane| (lane.name, lane.owns))
                .collect()
        })
        .unwrap_or_default();
    let mut by_file: std::collections::BTreeMap<String, Vec<(String, String)>> =
        std::collections::BTreeMap::new();
    for task in tx
        .tasks_of_project(project)?
        .iter()
        .filter(|task| task.state == TaskState::Ready)
    {
        let Some(contract) = tx.get_contract(project, &task.id, task.contract_version)? else {
            continue;
        };
        let lane = task.lane.clone().unwrap_or_default();
        let mut files: std::collections::BTreeSet<String> = files_of(&contract.goal)
            .into_iter()
            .filter(|file| {
                owns.get(&lane)
                    .is_none_or(|owned| crate::config::owns_path(owned, file))
            })
            .collect();
        files.extend(contract.evidence_files.iter().cloned());
        for file in files {
            by_file
                .entry(file)
                .or_default()
                .push((task.id.clone(), lane.clone()));
        }
    }
    let mut warnings = Vec::new();
    for (file, users) in by_file {
        let lanes: std::collections::BTreeSet<&str> =
            users.iter().map(|(_, lane)| lane.as_str()).collect();
        if lanes.len() < 2 {
            continue;
        }
        let named: Vec<String> = users
            .iter()
            .map(|(id, lane)| format!("{id} ({lane})"))
            .collect();
        warnings.push(format!(
            "{} name {file}: Ready tasks on different lanes share one file",
            named.join(", ")
        ));
    }
    Ok(warnings)
}

/// The file paths a goal text names: a token with a slash and a file extension
/// in its last part, not a URL. Surrounding punctuation is cut.
fn files_of(text: &str) -> Vec<String> {
    let mut files = Vec::new();
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(|c: char| {
            matches!(
                c,
                ',' | ';' | ':' | '(' | ')' | '.' | '`' | '\'' | '"' | '*' | '[' | ']' | '>' | '<'
            )
        });
        if token.contains("://") || !token.contains('/') {
            continue;
        }
        let last = token.rsplit('/').next().unwrap_or("");
        if !last.is_empty() && last.contains('.') {
            files.push(token.to_string());
        }
    }
    files
}

/// The stations of a block as one text for the confirmation guard and its
/// decision (T-331): `<id>: <needs>`, joined by `"; "`.
fn joined_stations(stations: &[gear_store::VoyageStation]) -> String {
    stations
        .iter()
        .map(|station| format!("{}: {}", station.id, station.needs))
        .collect::<Vec<String>>()
        .join("; ")
}

/// The station each task belongs to (M5 S3): a queue block's `station=<id>` is
/// written to its task, and a block without one clears the task's station (a
/// block always carries every field). A station must be one the task's
/// milestone block names, else nothing is written.
fn record_task_stations(
    tx: &Tx<'_>,
    project: &str,
    draft: &crate::draft::Draft,
    created: &[String],
) -> GearResult<()> {
    let mut new_items = 0;
    for item in &draft.queue {
        let task = match &item.id {
            Some(task) => task.clone(),
            None => {
                let at = new_items;
                new_items += 1;
                match created.get(at) {
                    Some(task) => task.clone(),
                    None => continue,
                }
            }
        };
        let Some(station) = item.station.as_deref() else {
            tx.set_task_station(project, &task, None)?;
            continue;
        };
        let milestone = match item.milestone.clone() {
            Some(milestone) => Some(milestone),
            None => tx.get_task(project, &task)?.and_then(|row| row.milestone),
        };
        let Some(milestone) = milestone else {
            return Err(GearError::new(
                ErrorCode::BadFormat,
                format!("{task} names station {station} but has no milestone"),
            ));
        };
        let stations = tx.voyage_stations(project, &milestone)?;
        if !stations.iter().any(|named| named.id == station) {
            return Err(GearError::new(
                ErrorCode::BadFormat,
                format!(
                    "{task} names station {station}, but milestone {milestone} has no `station {station}:` line"
                ),
            ));
        }
        tx.set_task_station(project, &task, Some(station))?;
    }
    Ok(())
}

/// The task packet a lane reads (`gear --show T-n`, design/05 "Views"),
/// rendered from the contract version the seat's open attempt adopted (else
/// the task's current version). Plain text, in this order:
/// `# <task> — <goal>` / `Lane: <lane> · Contract: v<n> · State: <state>` /
/// `## Goal` goal / `## Acceptance` accept / `## Evidence` files and due (only
/// when set) / `## Report` with the copyable commands
/// `gear send --kind progress "…"` and
/// `gear send --kind result --task <T> --attempt <n> --contract <v> --candidate <commit> "Report: <reports_dir>/T-<n>.md"`
/// (attempt number of the open attempt; `<n>` literally when there is none;
/// the reports folder is the voyage's, T-257, and `<path>` stays for a task
/// without milestone).
/// A pending newer contract version is appended as `## Pending update: v<m>`
/// followed by that version's goal and acceptance and the line saying a bare
/// `gear` adopts it (T-378).
/// Missing task → `NoTarget`. Read-only.
pub fn render_task_packet(
    tx: &gear_store::Tx<'_>,
    project: &str,
    task: &str,
) -> GearResult<String> {
    let row = tx.get_task(project, task)?.ok_or_else(|| {
        GearError::new(
            ErrorCode::NoTarget,
            format!("no task {task} in project {project}"),
        )
    })?;

    // The seat's open attempt for this task fixes the contract version the
    // packet renders from; without one the task's current version applies.
    let mut adopted = row.contract_version;
    let mut attempt_arg = "<n>".to_string();
    let mut open_n: Option<i64> = None;
    if let Some(lane) = &row.lane {
        let seat_id = format!("{project}:{lane}");
        if let Some(open) = tx
            .open_attempts_of_seat(&seat_id)?
            .into_iter()
            .rfind(|candidate| candidate.task == task)
        {
            adopted = open.adopted_version;
            attempt_arg = open.n.to_string();
            open_n = Some(open.n);
        }
    }
    let contract = tx.get_contract(project, task, adopted)?.ok_or_else(|| {
        GearError::new(
            ErrorCode::NoTarget,
            format!("task {task} has no contract v{adopted}"),
        )
    })?;

    // The rework round this packet is for (T-118): the attempt that failed
    // and the attempt that works on it now. A lane that read the first
    // round's report found nothing to fix in it and handed the same
    // candidate in again (trial B02-06) — so the packet leads with the
    // captain's rework text and the older reports become history.
    //
    // A finished task is not in a rework round any more: its packet keeps the
    // plain review history.
    let failed_round = failed_round_of(tx, project, task)?;
    let rework_n = failed_round
        .filter(|_| !row.state.is_terminal())
        .map(|failed| open_n.map_or(failed + 1, |n| n.max(failed + 1)));

    let mut text = String::new();
    // T-465: the incoming agent's packet starts with the handover of the
    // agent whose seat this one takes over, when the engine wrote one for this
    // generation and this attempt. It is part 1 of handover.md part A and
    // points at the document with the outgoing agent's own summary and notes.
    if let (Some(lane), Some(n)) = (&row.lane, open_n) {
        let seat_id = format!("{project}:{lane}");
        if let Some(seat) = tx.get_seat(&seat_id)? {
            if let Some(raw) = tx.get_meta(&format!("engine.handover.{seat_id}"))? {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if value["generation"].as_i64() == Some(seat.generation)
                        && value["task"].as_str() == Some(task)
                        && value["attempt"].as_i64() == Some(n)
                    {
                        if let Some(block) = value["block"].as_str() {
                            text.push_str(block);
                        }
                    }
                }
            }
        }
    }
    text.push_str(&format!("# {task} — {}\n", contract.goal));
    text.push_str(&format!(
        "Lane: {} · Contract: v{} · State: {}\n",
        row.lane.as_deref().unwrap_or("-"),
        adopted,
        row.state.as_str()
    ));
    // The planned time of the task (T-38): the lane knows its budget.
    if let Some(minutes) = row.estimate_min {
        text.push_str(&format!("Estimate: {minutes} minutes\n"));
    }
    // The round's budget (design §5.1) and what a hand-in past it must carry
    // (design §6.2): the friction report is then required.
    if let Some(n) = open_n {
        let role = if n >= 2 { "rework" } else { "dev" };
        let budget = tx.round_budget_min(project, task, n, role, None)?;
        text.push_str(&format!(
            "Budget: {budget} min. Past it, your hand-in must carry --friction \"…\" \
             (a permission you lacked and worked around, a test or build that took far too long, \
             an unclear contract, a missing tool or fixture, a step that cost much time).\n"
        ));
    }
    // A round that could not continue the earlier conversation because its CLI
    // changed (T-481, design/10 §resume rules): the packet points the lane at
    // the session its earlier work ran in, so it can read it if its CLI can.
    if let Some(n) = open_n {
        if let Some((cli, session)) = tx.session_recovery(project, task, n)? {
            text.push_str(&format!(
                "Earlier work on this task ran in {cli} session {session}; \
                 read it for reference if your CLI can.\n"
            ));
        }
    }
    // The project standard (T-84): the writer judges against it too.
    if let Some(line) = crate::standard::line_for(tx, project)? {
        text.push_str(&line);
        text.push('\n');
    }
    // The voyage this task sails on (T-22): the one sentence the phase is
    // judged by, its quality bar, the planned landing and where it departed.
    if let Some(milestone) = row.milestone.as_deref() {
        if let Some(voyage) = tx.get_voyage(project, milestone)? {
            text.push_str(&format!("{}\n", voyage_line(&voyage)));
        }
    }
    // The rework of this round comes before the contract (T-118): it is what
    // this hand-in is about.
    if let (Some(n), Some(failed)) = (rework_n, failed_round) {
        text.push_str(&format!(
            "\n## Rework (attempt {n}, from the review of attempt {failed})\n"
        ));
        let note = row.rework_note.as_deref().unwrap_or_default().trim();
        if note.is_empty() {
            text.push_str("(no rework note was written; the review of that attempt is below)\n");
        } else {
            text.push_str(note);
            text.push('\n');
        }
    }
    text.push_str(&format!("\n## Goal\n{}\n", contract.goal));
    text.push_str(&format!("\n## Acceptance\n{}\n", contract.accept));
    text.push_str("\n## Evidence\n");
    for file in &contract.evidence_files {
        text.push_str(&format!("{file}\n"));
    }
    if let Some(minutes) = contract.evidence_due_min {
        text.push_str(&format!("Due: {minutes} minutes\n"));
    }
    // A mechanical task (T-272): the gate alone proves the change, so no
    // reviewer looks at it — the lane knows what its hand-in rests on. The
    // engine runs the gate at the merge (T-437), so the lane does not.
    if let Some(reason) = &contract.mechanical {
        text.push_str(&format!(
            "Review: none — mechanical ({reason}): the engine runs the merge gate at the merge, \
             and it is the only check; run only the acceptance commands above, \
             never the gate yourself.\n"
        ));
    }
    text.push_str("\n## Report\n");
    text.push_str("gear send --kind progress \"…\"\n");
    // Where the report goes: the voyage's reports folder (T-257), one folder
    // per voyage, unless the task has no milestone — then any path will do.
    let report = match row.milestone.as_deref() {
        Some(milestone) => format!(
            "Report: {}/T-<n>.md",
            gear_model::layout::reports_dir(
                &crate::tasks::conventions_of(tx, project).voyage_dir,
                project,
                milestone
            )
        ),
        None => "Report: <path>".to_string(),
    };
    text.push_str(&format!(
        "gear send --kind result --task {task} --attempt {attempt_arg} --contract {adopted} --candidate <commit> \"{report}\"\n"
    ));
    // The review records of the task: what a temp reviewer already handed in
    // (T-2). The captain decides on them; they settle nothing by themselves.
    // With a rework round they are history: the rework above is what this
    // round is about (T-118).
    let reviews = tx.review_verdicts_of_task(project, task)?;
    if !reviews.is_empty() {
        if rework_n.is_some() {
            text.push_str("\n## Earlier reviews (history)\n");
        } else {
            text.push_str("\n## Review\n");
        }
        for review in &reviews {
            text.push_str(&format!(
                "attempt {} · {} · {}\n",
                review.attempt,
                if review.passed { "pass" } else { "fail" },
                review.by_seat
            ));
            text.push_str(&format!("{}\n", review.findings));
        }
    }
    if row.contract_version > adopted {
        // The bare header alone left the lane unable to read what the newer
        // contract asks for without `gear plan show` (T-378, F-133), so the
        // packet carries its wording too.
        let pending = tx
            .get_contract(project, task, row.contract_version)?
            .ok_or_else(|| {
                GearError::new(
                    ErrorCode::NoTarget,
                    format!("task {task} has no contract v{}", row.contract_version),
                )
            })?;
        text.push_str(&format!(
            "\n## Pending update: v{}\nGoal (v{}):\n{}\n\nAcceptance (v{}):\n{}\n\nRun `gear` (no arguments) to adopt it, then work and hand in to v{}.\n",
            row.contract_version, row.contract_version, pending.goal, row.contract_version, pending.accept, row.contract_version
        ));
    }
    // T-195: a CLI that takes no rules at its start (OpenCode, Grok) gets its
    // role's rules — the lane's charter and the working rules — in the packet.
    if let Some(rules) = packet_rules(tx, project, row.lane.as_deref())? {
        text.push_str(&format!("\n## Your role\n{rules}"));
    }
    // The stance is the lane's charter when the project wrote one (T-469):
    // the footer repeats only the default stance, never over a charter.
    let chartered = match row.lane.as_deref() {
        Some(lane) => project_config(tx, project)?.is_some_and(|config| {
            config
                .lanes
                .iter()
                .any(|l| l.name == lane && l.charter.is_some())
        }),
        None => false,
    };
    if chartered {
        text.push_str("\nYour charter says how you work on this task. If anything here contradicts the design or a message, send gear send --kind question (Question / Options / Context / Default) and go on with your default. Commit and push this branch at least every 15 minutes.\n");
    } else {
        text.push_str("\nYou implement; you never design. If anything here is unclear or contradicts the design or a message, stop and send gear send --kind question (Question / Options / Context / Default) at once, then go on with your default. Commit and push this branch at least every 15 minutes.\n");
    }
    Ok(text)
}

/// The rules a lane's agent gets in its packet (T-195): only when its CLI
/// takes none when it starts, so an agent is never told them twice.
fn packet_rules(tx: &Tx<'_>, project: &str, lane: Option<&str>) -> GearResult<Option<String>> {
    let Some(lane) = lane else {
        return Ok(None);
    };
    let seat_id = format!("{project}:{lane}");
    let Some(seat) = tx.get_seat(&seat_id)? else {
        return Ok(None);
    };
    let Some(binding) = tx.get_binding(&seat_id, seat.generation)? else {
        return Ok(None);
    };
    let takes_rules_at_start = gear_herdr::profile::builtin(&binding.kind)
        .is_none_or(|profile| !profile.instructions_args.is_empty());
    if takes_rules_at_start {
        return Ok(None);
    }
    crate::charter::current_text(tx, project, gear_model::SeatRole::Lane, lane)
}

/// The attempt whose round failed, if the task has one (T-118): the highest
/// attempt a review failed or a captain failed on.
///
/// A review verdict and a captain verdict are the same kind of record — the
/// findings of the round — so the highest of both is the round the task is
/// in. `None` when nothing failed yet: a first hand-in is not a rework.
fn failed_round_of(tx: &gear_store::Tx<'_>, project: &str, task: &str) -> GearResult<Option<i64>> {
    let mut failed: Option<i64> = None;
    let mut note = |attempt: i64, passed: bool| {
        if !passed {
            failed = Some(failed.map_or(attempt, |n: i64| n.max(attempt)));
        }
    };
    for review in tx.review_verdicts_of_task(project, task)? {
        note(review.attempt, review.passed);
    }
    for verdict in tx.verdicts_of_task(project, task)? {
        note(verdict.attempt, verdict.passed);
    }
    Ok(failed)
}

#[cfg(test)]
mod tail_time_tests {
    use super::parse_rfc3339;

    #[test]
    fn parses() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-10-26T18:00:00Z"), Some(1793037600));
        assert_eq!(
            parse_rfc3339("2026-10-26T18:00:00+01:00"),
            Some(1793037600 - 3600)
        );
        assert_eq!(parse_rfc3339("tomorrow"), None);
    }
}

#[cfg(test)]
mod integration_check_tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// M7.3: a candidate landed by a squash is on the integration branch
    /// through the `Gear-Candidate` trailer, though its own sha is no
    /// ancestor; an unrelated commit is not.
    #[test]
    fn a_squashed_candidate_is_on_the_integration_branch() {
        let root = tempfile::tempdir().unwrap();
        let origin = root.path().join("origin.git");
        let work = root.path().join("work");
        git(
            root.path(),
            &["init", "-q", "--bare", origin.to_str().unwrap()],
        );
        git(
            root.path(),
            &["init", "-q", "-b", "dev", work.to_str().unwrap()],
        );
        std::fs::write(work.join("base.txt"), "base\n").unwrap();
        git(&work, &["add", "base.txt"]);
        git(&work, &["commit", "-q", "-m", "base"]);
        git(
            &work,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&work, &["push", "-q", "origin", "dev"]);
        // The candidate on a branch of its own.
        git(&work, &["checkout", "-q", "-b", "side"]);
        std::fs::create_dir_all(work.join("src/heat")).unwrap();
        std::fs::write(work.join("src/heat/x.rs"), "the work\n").unwrap();
        git(&work, &["add", "src/heat/x.rs"]);
        git(&work, &["commit", "-q", "-m", "the work"]);
        let candidate = git(&work, &["rev-parse", "HEAD"]);
        // The squash on dev names it.
        git(&work, &["checkout", "-q", "dev"]);
        git(
            &work,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                &format!("T-1: the goal\n\nGear-Candidate: {candidate}"),
            ],
        );
        git(&work, &["push", "-q", "origin", "dev"]);
        let config = crate::config::parse(&format!(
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
name = "heat"
duty = "everything"
owns = ["src/"]
kind = "opencode"
profile = "opencode"

[conventions]
integration = "dev"
gate = "make test"
"#,
            work.display()
        ))
        .unwrap();
        assert_eq!(on_integration(&config, Some("heat"), &candidate), Ok(true));
        assert_eq!(on_integration(&config, Some("heat"), "deadbeef"), Ok(false));
    }
}

#[cfg(test)]
mod shared_file_tests {
    use super::shared_file_warnings;
    use gear_model::TaskState;
    use gear_store::{testing, ContractRow, Store, TaskRow};

    const CONFIG: &str = r#"[project]
id = "s"
herdr_session = "sess"
repo = "/repo"

[quota]
lanes = 2
temps = 0

[captain]
pane = "w1:p1"
kind = "codex"
profile = "codex"

[[lanes]]
name = "api"
duty = "server"
owns = ["server/"]
kind = "codex"
profile = "codex"

[[lanes]]
name = "web"
duty = "web"
owns = ["web/src/"]
kind = "codex"
profile = "codex"

[conventions]
gate = "true"
"#;

    fn task(tx: &gear_store::Tx<'_>, id: &str, lane: &str, goal: &str, evidence: &[&str]) {
        tx.insert_task(&TaskRow {
            repo: None,
            base: None,
            gate: None,
            rework_estimate_min: None,
            project: "s".into(),
            id: id.into(),
            rank: 1,
            state: TaskState::Ready,
            priority: "must".into(),
            lane: Some(lane.into()),
            milestone: Some("M1".into()),
            required: false,
            contract_version: 1,
            deps: Vec::new(),
            followup_of: None,
            wait_on: None,
            wait_cond: None,
            rework_note: None,
            estimate_min: Some(30),
            issue: None,
            updated: 1,
        })
        .unwrap();
        tx.insert_contract(&ContractRow {
            project: "s".into(),
            task: id.into(),
            version: 1,
            goal: goal.into(),
            accept: "it works".into(),
            evidence_files: evidence.iter().map(|file| file.to_string()).collect(),
            evidence_due_min: None,
            body: String::new(),
            created: 1,
            mechanical: None,
        })
        .unwrap();
    }

    /// selina T-23, 2026-11-17: a goal naming another lane's file as a shape
    /// to match does not edit it; only a path in the lane's own paths counts.
    #[test]
    fn a_file_another_lane_owns_named_as_a_shape_is_not_shared() {
        let mut store = Store::open_in_memory().unwrap();
        let warnings = store
            .write(|tx| {
                let mut row = testing::seed_project(tx, "s", "sess", 1)?;
                row.config_toml = CONFIG.into();
                tx.update_project(&row)?;
                task(
                    tx,
                    "T-23",
                    "api",
                    "a reply shaped as web/src/api.ts Message in server/chat.go",
                    &[],
                );
                task(tx, "T-33", "web", "add retries to web/src/api.ts", &[]);
                shared_file_warnings(tx, "s")
            })
            .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// A file both tasks list as evidence is still named.
    #[test]
    fn an_evidence_file_two_lanes_name_is_shared() {
        let mut store = Store::open_in_memory().unwrap();
        let warnings = store
            .write(|tx| {
                let mut row = testing::seed_project(tx, "s", "sess", 1)?;
                row.config_toml = CONFIG.into();
                tx.update_project(&row)?;
                task(tx, "T-1", "api", "server side", &["docs/api.md"]);
                task(tx, "T-2", "web", "web side", &["docs/api.md"]);
                shared_file_warnings(tx, "s")
            })
            .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("docs/api.md"), "{}", warnings[0]);
    }
}
