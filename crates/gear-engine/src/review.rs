//! Starting a reviewer when a lane hands in a result (design/10 temp workers,
//! conventions 17 §8, plan T-5).
//!
//! One temp reviewer per attempt that a lane handed in: the task is
//! `Verifying`, the attempt is `Submitted` with a candidate, and no temp seat
//! is bound to that task yet. The reviewer gets
//!
//! - its own worktree (`review/t<n>`), cut at the candidate,
//! - its own agent (the `[temps]` kind) on a model of its own: the first of
//!   `[models].review` that differs from the writer's,
//! - a review packet with the goal, the accept criteria, the candidate, the
//!   diff range, the rules (`gear --skill review`) and the exact command to
//!   hand the verdict in.
//!
//! The lane is never blocked: the reviewer is a seat of its own.

use gear_app::config::{ModelEntry, ProjectConfig, Repo};
use gear_app::origin::Origin;
use gear_herdr::{HerdrAct, Outcome, Profile};
use gear_model::state::require_transition;
use gear_model::{
    AttemptState, ErrorCode, GearError, GearResult, MsgKind, MsgState, OpKind, OpState, SeatRole,
    SeatState, TaskState, Ts,
};
use gear_store::{BindingStatus, NewMessage, NewOp, SeatRow, Store, Tx};

use crate::model::model_start;
use crate::EngineCfg;

/// What the review step did in one tick.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewReport {
    /// The reviewer seats that were started (their seat id).
    pub started: Vec<String>,
    /// The tasks whose review still waits: no free temp slot, or a reviewer
    /// that is not up yet.
    pub waiting: Vec<String>,
    /// `project:task/attempt` of the hand-ins settled this tick without a
    /// reviewer: a mechanical task (T-273) or a member of a feature (T-589).
    pub settled: Vec<String>,
    /// `project:task/attempt: CODE: detail` of the hand-ins whose settlement
    /// without a reviewer failed this tick: reported, never fatal; the hand-in
    /// is reviewed as today (contract v2 of T-273).
    pub settle_failed: Vec<String>,
}

/// Start the reviewers the project needs.
///
/// Per task whose attempt a lane handed in and that no reviewer is bound to:
/// create the temp seat (bound to that task for life), and — when a temp slot
/// is free — give it a worktree, an agent and the review packet. A task
/// without a free slot waits: the captain is told once, and the lane carries
/// on with its next task.
pub fn start_reviews(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, gear_herdr::Profile>,
    project: &str,
    now: Ts,
) -> GearResult<ReviewReport> {
    let mut tips = RepoTips::new();
    start_reviews_with_tips(store, herdr, cfg, profiles, &mut tips, project, now)
}

/// The same step, reading each repository's branch tips from `tips` (T-386):
/// the caller that runs a whole tick fills one map and every step reads a
/// repository once.
pub fn start_reviews_with_tips(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, gear_herdr::Profile>,
    tips: &mut RepoTips,
    project: &str,
    now: Ts,
) -> GearResult<ReviewReport> {
    let mut report = ReviewReport::default();

    let Some(row) = store.read(|tx| tx.get_project(project))? else {
        return Ok(report);
    };
    let config = match gear_app::config::parse_row(&row) {
        Ok(config) => config,
        // A config that does not parse: the project is parked elsewhere and
        // no reviewer is started for it.
        Err(_) => return Ok(report),
    };
    // Without `[temps]` there is no reviewer to start. A hand-in would wait in
    // Submitted with nothing telling the captain (another project's M0), so
    // the captain is told to settle it (v0.4.8).
    if config.temps.is_none() {
        // T-273 (F1 of its review): a mechanical hand-in merges on its gate
        // alone, and that settlement needs no reviewer at all. It is settled
        // here, before a missing `[temps]` turns into a manual-settlement
        // request; the ordinary and stale-contract hand-ins keep today's
        // notice.
        let hand_ins = tasks_to_review(store, project)?;
        start_hand_in_reviews(
            store,
            herdr,
            cfg,
            &config,
            profiles,
            project,
            &hand_ins,
            &mut report,
            now,
        )?;
        tell_captain_of_hand_ins_without_reviewers(store, project, now)?;
        return Ok(report);
    }

    // A hand-in takes priority over a direction reviewer that has reserved a
    // seat but has not started yet. Keep the reservation and let ordinary
    // full-review startup continue it on the same seat.
    yield_starting_direction_jobs(store, project)?;

    // A reviewer that the old activation/delivery pair could leave without its
    // packet gets it before anything else is started.
    report.started.extend(recover_missing_packets(
        store, herdr, cfg, project, &config, now,
    )?);

    let hand_ins = tasks_to_review(store, project)?;
    start_hand_in_reviews(
        store,
        herdr,
        cfg,
        &config,
        profiles,
        project,
        &hand_ins,
        &mut report,
        now,
    )?;
    finish_direction_results(store, cfg, tips, &config, project, now)?;
    // A direction result can free the seat of a hand-in that waited behind its
    // own direction check: the hand-in is eligible now (F1 of the T-199
    // review, round 2). The hand-in comes first (design §14): it takes the
    // seat, and no direction check starts in this tick.
    let mut late_hand_ins: Vec<ReviewTask> = Vec::new();
    for task in tasks_to_review(store, project)? {
        // Only a hand-in that waited for a seat: one that got its reviewer
        // above is served.
        if !report.waiting.contains(&task.task) {
            continue;
        }
        // A seat that is already this task's is its reviewer already.
        if temp_seat_of(store, project, &task.task)?.is_some() {
            continue;
        }
        late_hand_ins.push(task);
    }
    if late_hand_ins.is_empty() {
        if report.waiting.is_empty() {
            start_direction_checks(
                store,
                herdr,
                cfg,
                profiles,
                tips,
                project,
                &config,
                &mut report,
                now,
            )?;
        }
    } else {
        start_hand_in_reviews(
            store,
            herdr,
            cfg,
            &config,
            profiles,
            project,
            &late_hand_ins,
            &mut report,
            now,
        )?;
    }
    // T-590: a member of a feature whose attempt was accepted gets the
    // feature's light stage check, on the seat of the feature's reviewer. It
    // never blocks anything: a hand-in that still waits for a seat comes
    // first, and the check itself is no verdict.
    let hand_ins_wait = !report.waiting.is_empty();
    start_stage_checks(
        store,
        herdr,
        cfg,
        profiles,
        project,
        &config,
        &mut report,
        hand_ins_wait,
        now,
    )?;
    // T-376: the hand-in pass is done. A hand-in that still waits for a
    // reviewer 20 minutes after it was handed in rings the captain: the
    // "every temp seat is in use" notice covers only a full quota, and a
    // hand-in that reached no reviewer at all said nothing (another project's
    // T-117: 70 minutes Submitted while seats were free).
    tell_captain_of_a_review_stall(store, project, &config, now)?;
    Ok(report)
}

/// Keep the project's reviewer seats up (T-630).
///
/// While the current voyage has open tasks and is not landed, the engine keeps
/// `[quota] temps` reviewer seats up: when fewer seats occupy the quota than it
/// allows and no review waits for a seat, it starts one reviewer a tick in
/// `Standby` — its seat worktree on its seat branch, its agent up, no job — so
/// the next review finds a warm seat instead of a cold start (Lawrence M2,
/// 2026-11-06: three idle reviewers were released to pick up a fixed account,
/// and GEAR started only the one a review was due for).
///
/// A landed voyage starts none: its reviewers are released (T-546). A hand-in
/// that waits for a seat comes first (T-424): its review takes the seat.
pub fn keep_reviewer_seats(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, Profile>,
    project: &str,
    now: Ts,
) -> GearResult<Vec<String>> {
    let mut started = Vec::new();
    let Some(row) = store.read(|tx| tx.get_project(project))? else {
        return Ok(started);
    };
    let Ok(config) = gear_app::config::parse_row(&row) else {
        return Ok(started);
    };
    // Without `[temps]` there is no reviewer to keep up.
    let Some(temps) = config.temps.as_ref() else {
        return Ok(started);
    };
    // The voyage: open tasks and not landed.
    let voyage = store.read(|tx| gear_app::plan::current_voyage(tx, project))?;
    if voyage.is_empty() {
        return Ok(started);
    }
    let open = store.read(|tx| {
        Ok(tx.tasks_of_project(project)?.iter().any(|task| {
            task.milestone.as_deref() == Some(voyage.as_str()) && !task.state.is_terminal()
        }))
    })?;
    if !open {
        return Ok(started);
    }
    if store.read(|tx| crate::quiet::voyage_landed(tx, project, &voyage))? {
        return Ok(started);
    }
    // A review that waits for a seat comes first (T-424).
    if crate::release::hand_ins_waiting(store, project)? > 0 {
        return Ok(started);
    }
    // T-467: the reviewer count in effect: a raise the user confirmed, else
    // the configured `[quota].temps`.
    let quota = i64::from(crate::release::effective_temps(
        store,
        project,
        config.quota.temps,
    )?);
    if !has_free_slot(store, herdr, project, quota, None)? {
        return Ok(started);
    }
    // The model and the CLI a review of this project would run: the review
    // chain's first entry, else the temps kind.
    let entry = crate::model::review_entry_for(&config, None, None);
    let kind = entry
        .and_then(ModelEntry::cli)
        .unwrap_or(temps.kind.as_str())
        .to_string();
    let selected = if kind == temps.kind {
        profiles
            .get(&temps.profile)
            .map(|profile| (temps.profile.as_str(), profile))
    } else {
        crate::restart::profile_for_kind(profiles, &kind)
    };
    let Some((profile_name, profile)) = selected else {
        return Ok(started);
    };
    // An unverified profile may not take over a real project (design/04).
    if !profile.verified {
        return Ok(started);
    }
    // A free seat: one that was released (its worktree and cache stay), else a
    // new one.
    let seat = match free_released_seat(store, herdr, project)? {
        Some(seat) => seat,
        None => create_standby_seat(store, project, profile_name, now)?,
    };
    store.write(|tx| tx.set_seat_profile(&seat.id, profile_name))?;
    if let Started::Yes = start_standby_reviewer(
        store, herdr, cfg, &config, &seat, entry, &kind, profile, now,
    )? {
        started.push(seat.id);
    }
    Ok(started)
}

/// A reviewer seat that was released and runs no agent: its worktree and build
/// cache stay, so the next start is warm (17 §8a). A seat whose pane still
/// holds an agent is not picked (T-561): it is a reviewer the user sees.
fn free_released_seat(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
) -> GearResult<Option<SeatRow>> {
    let mut free = Vec::new();
    for seat in store.read(|tx| tx.seats_of_project(project))? {
        if seat.role != SeatRole::Temp || seat.state != SeatState::Released {
            continue;
        }
        if seat.task_id.is_some() {
            continue;
        }
        if shows_an_agent(store, herdr, &seat)? {
            continue;
        }
        free.push(seat);
    }
    free.sort_by_key(|seat| seat.state_since);
    Ok(free.into_iter().next())
}

/// Create a temp seat for a warm start: no job, no reservation (T-630).
fn create_standby_seat(
    store: &mut Store,
    project: &str,
    profile: &str,
    now: Ts,
) -> GearResult<SeatRow> {
    store.write(|tx| {
        let name = next_temp_name(tx, project)?;
        let seat = SeatRow {
            id: format!("{project}:{name}"),
            project: project.to_string(),
            role: SeatRole::Temp,
            name,
            profile: profile.to_string(),
            generation: 0,
            state: SeatState::Queued,
            state_since: now,
            state_reason: Some("kept warm for the next review".to_string()),
            task_id: None,
        };
        tx.insert_seat(&seat)?;
        Ok(seat)
    })
}

/// A task that waits is named once: the report says which tasks wait, not
/// how often they were asked for a seat.
fn note_waiting(report: &mut ReviewReport, task: &str) {
    if !report.waiting.iter().any(|id| id == task) {
        report.waiting.push(task.to_string());
    }
}

/// Start the full reviews of the hand-ins that wait for a reviewer.
///
/// A hand-in comes before a direction check (design §14): the hand-in that
/// waits for a seat takes it, and no direction check starts in the same tick.
fn start_hand_in_reviews(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    config: &ProjectConfig,
    profiles: &std::collections::BTreeMap<String, Profile>,
    project: &str,
    tasks: &[ReviewTask],
    report: &mut ReviewReport,
    now: Ts,
) -> GearResult<()> {
    // T-467: the reviewer count in effect: a raise the user confirmed, else
    // the configured `[quota].temps`.
    let quota = i64::from(crate::release::effective_temps(
        store,
        project,
        config.quota.temps,
    )?);
    for task in tasks {
        // T-589: a member of a feature is not reviewed at its hand-in. Its work
        // lands on the feature's branch through the light merge (a conflict
        // check and the feature's own check), and its review is the light check
        // of the next task (stage 2). The attempt is settled as accepted here,
        // so the merge is queued at once and no review seat is taken. A rework
        // (the captain's attempt n >= 2) settles the same way; the feature's
        // own integration task is reviewed as any hand-in is.
        if let Some(feature) = feature_member(store, project, &task.task)? {
            match settle_feature_member(store, project, task, &feature, now) {
                Ok(()) => {
                    report
                        .settled
                        .push(format!("{project}:{}/{}", task.task, task.attempt));
                    continue;
                }
                // The same rule as the mechanical settlement's (contract v2 of
                // T-273): no error of this step stops the tick; the failure is
                // reported and the hand-in is then reviewed as today.
                Err(err) => report.settle_failed.push(format!(
                    "{project}:{}/{}: {}: {}",
                    task.task, task.attempt, err.code, err.detail
                )),
            }
        }
        // T-273: a mechanical task is not reviewed. The attempt is settled as
        // a pass in this tick, and the merge gate decides; a task without
        // `mechanical` is reviewed as before.
        if let Some(reason) = mechanical_reason(store, project, &task.task, task.attempt)? {
            match settle_mechanical(store, project, task, &reason, now) {
                Ok(()) => {
                    report
                        .settled
                        .push(format!("{project}:{}/{}", task.task, task.attempt));
                    continue;
                }
                // Contract v2 (hull's question M-4507): no error of this step
                // stops the tick. The failure is reported like a review's own
                // settle failure (R-67), and the hand-in is then reviewed as
                // today.
                Err(err) => report.settle_failed.push(format!(
                    "{project}:{}/{}: {}: {}",
                    task.task, task.attempt, err.code, err.detail
                )),
            }
        }
        // Without `[temps]` there is no reviewer to start (T-273, F1 of its
        // review): this guard comes **after** the settlements without a
        // reviewer, so such a hand-in is settled in a project without reviewers
        // too. The remaining hand-ins keep
        // `tell_captain_of_hand_ins_without_reviewers`.
        let Some(temps) = config.temps.as_ref() else {
            continue;
        };
        // T-69 / B02-04 / T-425: an attempt whose checkout failed on two
        // different seats — the candidate itself cannot be checked out — is
        // not tried again. A recovered seat (the park's slot freed) must not
        // restart the loop with a fresh generation and a fresh budget; a new
        // attempt of the task has a fresh budget and its own key.
        if checkout_stuck(store, project, &task.task, task.attempt)? {
            continue;
        }
        // 1. the model the reviewer runs on: the first entry of the review
        //    chain that differs from the writer's **current** model (T-35).
        //    Without a review chain the model is not managed.
        let writer = writer_current_model(store, config, &task.writer)?;
        let review_model = store.read(|tx| tx.task_review_model(project, &task.task))?;
        let entry =
            crate::model::review_entry_for(config, writer.as_deref(), review_model.as_deref());
        if entry.is_none() && !config.models.review.is_empty() {
            note_waiting(report, &task.task);
            tell_captain(
                store,
                project,
                task,
                "no review model differs from the writer's current model",
                now,
            )?;
            continue;
        }
        // The CLI that runs it: the entry names it, else the temps kind.
        let kind = entry
            .and_then(ModelEntry::cli)
            .unwrap_or(temps.kind.as_str())
            .to_string();
        let selected = if kind == temps.kind {
            profiles
                .get(&temps.profile)
                .map(|profile| (temps.profile.as_str(), profile))
        } else {
            crate::restart::profile_for_kind(profiles, &kind)
        };
        let Some((profile_name, profile)) = selected else {
            continue;
        };
        // An unverified profile may not take over a real project (design/04).
        if !profile.verified {
            continue;
        }
        // T-590: a feature's integration task is reviewed by the one seat
        // that light-checks the feature, waited for while it is busy. Its one
        // review continues the conversation the light checks ran in.
        let carrier = carrier_feature(store, project, &task.task)?;
        let reserved = match &carrier {
            Some(feature) => feature_reviewer_seat(store, project, feature)?,
            None => None,
        };
        // 2. the reviewer seat: created once and bound to the task for life.
        // T-480: a rework's review is the continuation of the review of the
        // attempt before it. It goes to the seat that reviewed attempt n-1 and
        // waits for that seat while it is busy — never another seat while that
        // seat lives, because another seat starts a new conversation and reads
        // the whole change again (rule V1 resumes the earlier one).
        let rework_seat = if task.attempt >= 2 {
            earlier_review_seat(store, project, &task.task, task.attempt)?
        } else {
            None
        };
        let seat = if let Some(seat) = reserved {
            if !feature_seat_free(store, herdr, project, &seat, &task.task)? {
                note_waiting(report, &task.task);
                tell_captain(
                    store,
                    project,
                    task,
                    "the feature's reviewer is busy with its stage check",
                    now,
                )?;
                continue;
            }
            take_seat(store, &seat, &task.task, task.attempt, profile_name, now)?
        } else {
            match temp_seat_of(store, project, &task.task)? {
                Some(seat)
                    if matches!(seat.state, SeatState::Standby | SeatState::Released)
                        || (seat.state == SeatState::Starting && seat.task_id.is_some()) =>
                {
                    take_seat(store, &seat, &task.task, task.attempt, profile_name, now)?
                }
                Some(seat) => seat,
                None => match rework_seat {
                    Some(seat) if rework_seat_free(store, herdr, project, &seat, &task.task)? => {
                        take_seat(store, &seat, &task.task, task.attempt, profile_name, now)?
                    }
                    Some(_) => {
                        note_waiting(report, &task.task);
                        tell_captain(
                            store,
                            project,
                            task,
                            &format!(
                                "the seat that reviewed attempt {} is busy",
                                task.attempt - 1
                            ),
                            now,
                        )?;
                        continue;
                    }
                    // A seat that finished its last job is warm: the job takes it
                    // rather than building a new worktree (17 §8a).
                    None => match free_seat(store, herdr, project, &task.task, &kind)? {
                        Some(seat) => {
                            take_seat(store, &seat, &task.task, task.attempt, profile_name, now)?
                        }
                        // No warm seat free: a new one only while the quota has
                        // room. Otherwise the job waits for a seat instead of
                        // building a cold extra worktree (finding 2 of the T-18
                        // review).
                        None => match seats_free_for_new(store, herdr, project, quota)? {
                            true => {
                                create_temp_seat(store, project, &task.task, profile_name, now)?
                            }
                            false => {
                                note_waiting(report, &task.task);
                                tell_captain(
                                    store,
                                    project,
                                    task,
                                    "every temp seat is in use",
                                    now,
                                )?;
                                continue;
                            }
                        },
                    },
                },
            }
        };
        // T-590: the seat the feature's reviewer is, recorded with the first
        // job that takes one; every later light check and this review come
        // back to it.
        if let Some(feature) = &carrier {
            store.write(|tx| {
                tx.set_feature_reviewer(project, feature, &seat.id)?;
                tx.set_feature_seat(project, &seat.id, feature)
            })?;
        }

        // T-501: a reviewer that fell back stays on the model it fell back to
        // until the model it left resets — its next job takes that entry, and
        // the warm seat is not released for a model move before the reset
        // (T-429 below).
        let (entry, kind, profile_name, profile) =
            match crate::quota::fallback_review_entry(store, config, &seat, now)? {
                Some(fallback_entry) => {
                    let fallback_kind = fallback_entry
                        .cli()
                        .unwrap_or(temps.kind.as_str())
                        .to_string();
                    let selected = if fallback_kind == temps.kind {
                        profiles
                            .get(&temps.profile)
                            .map(|profile| (temps.profile.clone(), profile))
                    } else {
                        profiles
                            .get(&fallback_kind)
                            .filter(|profile| profile.kind == fallback_kind)
                            .or_else(|| {
                                profiles
                                    .iter()
                                    .find(|(_, profile)| profile.kind == fallback_kind)
                                    .map(|(_, profile)| profile)
                            })
                            .map(|profile| (fallback_kind.clone(), profile))
                    };
                    match selected {
                        Some((name, selected)) if selected.verified => {
                            (Some(fallback_entry), fallback_kind, name, selected)
                        }
                        _ => (entry, kind.to_string(), profile_name.to_string(), profile),
                    }
                }
                None => (entry, kind.to_string(), profile_name.to_string(), profile),
            };

        // 2. a seat that is already up needs nothing; a seat that was parked
        //    (unknown, needs check, missing) is never retried (design/10).
        if !matches!(
            seat.state,
            SeatState::Queued | SeatState::Starting | SeatState::Released | SeatState::Standby
        ) {
            continue;
        }

        // 3. a free temp slot? A reviewer that already holds one (starting)
        //    carries on; **every** other seat — a warm or recovered one
        //    included — needs a slot before it starts, and a queued one waits,
        //    and the captain is told once (design/10: QUEUED happens only when
        //    the quota is exhausted; the quota is the project config's
        //    `[quota].temps`). A `Released` seat used to skip this check, so
        //    several seats recovered by `release_dead_temps` started at once
        //    and passed the quota (F1 of the T-116 review).
        if !occupies_quota(seat.state)
            && !has_free_slot(store, herdr, project, quota, Some(&seat.id))?
        {
            note_waiting(report, &task.task);
            tell_captain(store, project, task, "every temp seat is in use", now)?;
            continue;
        }

        // The same task can choose another CLI after the writer falls back.
        store.write(|tx| tx.set_seat_profile(&seat.id, &profile_name))?;
        // 4. the reviewer: worktree, environment, agent, review packet.
        match start_reviewer(
            store, herdr, cfg, config, &seat, task, entry, &kind, profile, false, now,
        )? {
            Started::Yes => report.started.push(seat.id.clone()),
            // The pane of a fresh worktree needs a few seconds (the shell is
            // still starting): the next tick tries again, this is not a
            // failure.
            Started::NotYet => report.waiting.push(task.task.clone()),
        }
    }
    Ok(())
}

/// T-589: the feature whose member `task` is, if it is one: a task that stores a
/// feature and is not that feature's integration task. Its work merges into the
/// feature's branch through the light merge, and its review is the light check
/// of the next task (stage 2), so its hand-in is accepted without a reviewer.
/// The integration task brings the whole feature to the integration branch and
/// is reviewed once with the full gate (stage 1); a task with no feature is
/// reviewed as today.
fn feature_member(store: &mut Store, project: &str, task: &str) -> GearResult<Option<String>> {
    store.read(|tx| {
        let Some(feature) = tx.task_feature(project, task)? else {
            return Ok(None);
        };
        if tx.feature_carrier(project, &feature)?.as_deref() == Some(task) {
            return Ok(None);
        }
        Ok(Some(feature))
    })
}

/// T-273: the reason the attempt's **adopted** contract is mechanical, if it
/// is. A mechanical task is not reviewed at all: it merges on its gate alone.
///
/// Contract v2 (hull's question M-4507): only a hand-in that works to the
/// contract the task carries **now** is mechanical. A task whose contract
/// changed during the attempt is reviewed as today — its pass could not be
/// written anyway (a pass needs the task's current contract), and the reviewer
/// judges what the change asks for.
fn mechanical_reason(
    store: &mut Store,
    project: &str,
    task: &str,
    attempt: i64,
) -> GearResult<Option<String>> {
    store.read(|tx| {
        let Some(attempt) = tx.get_attempt(project, task, attempt)? else {
            return Ok(None);
        };
        let Some(row) = tx.get_task(project, task)? else {
            return Ok(None);
        };
        if attempt.adopted_version != row.contract_version {
            return Ok(None);
        }
        Ok(tx
            .get_contract(project, task, row.contract_version)?
            .and_then(|contract| contract.mechanical))
    })
}

/// What a settlement without a reviewer tells the captain, once per task: the
/// stem of the meta key that remembers it, the thread the line goes on, and the
/// line itself.
struct NoReviewTold {
    key: &'static str,
    thread: &'static str,
    body: String,
}

/// T-273: settle a mechanical hand-in as a pass without a reviewer. The
/// verdict is the same one a captain's pass writes, so the merge follows
/// exactly as for a captain's pass (the merge step queues the op from it), and
/// the captain is told once, on the thread `mechanical:<task>`.
fn settle_mechanical(
    store: &mut Store,
    project: &str,
    task: &ReviewTask,
    reason: &str,
    now: Ts,
) -> GearResult<()> {
    settle_without_review(
        store,
        project,
        task,
        format!("mechanical: {reason}"),
        NoReviewTold {
            key: "mechanical_told",
            thread: "mechanical",
            body: format!(
                "{} settled without review: mechanical ({reason}); the merge gate decides",
                task.task
            ),
        },
        now,
    )
}

/// T-589: settle a feature member's hand-in as a pass without a reviewer. The
/// verdict and the merge that follows are the same as for a mechanical task or
/// a captain's pass; what decides is the light merge into the feature's branch,
/// so the captain is told once, on the thread `feature:<task>`.
fn settle_feature_member(
    store: &mut Store,
    project: &str,
    task: &ReviewTask,
    feature: &str,
    now: Ts,
) -> GearResult<()> {
    settle_without_review(
        store,
        project,
        task,
        format!("feature {feature}: accepted at hand-in without a review"),
        NoReviewTold {
            key: "feature_member_told",
            thread: "feature",
            body: format!(
                "{} settled without review: a member of feature {feature}; its merge into \
                 the feature's branch and the feature check decide",
                task.task
            ),
        },
        now,
    )
}

/// Settle a hand-in as a pass without a reviewer, on the path a mechanical task
/// (T-273) and a feature's member (T-589) share. The verdict is the same one a
/// captain's pass writes, so the merge follows exactly as for a captain's pass
/// (the merge step queues the op from it), and the captain is told once.
fn settle_without_review(
    store: &mut Store,
    project: &str,
    task: &ReviewTask,
    evidence: String,
    told: NoReviewTold,
    now: Ts,
) -> GearResult<()> {
    store.write(|tx| {
        let Some(attempt) = tx.get_attempt(project, &task.task, task.attempt)? else {
            return Ok(());
        };
        let verdict = gear_app::tasks::Verdict {
            project: project.to_string(),
            task: task.task.clone(),
            attempt: task.attempt,
            contract_version: attempt.adopted_version,
            candidate: task.candidate.clone(),
            pass: true,
            evidence: Some(evidence),
            rework: None,
            integrated_by: None,
            by_seat: "engine".into(),
        };
        gear_app::tasks::settle(tx, &verdict, now)?;
        // One message, not one per tick.
        let told_key = format!("engine.{}.{project}.{}", told.key, task.task);
        if tx.get_meta(&told_key)?.is_some() {
            return Ok(());
        }
        if let Some(captain) = tx.captain_of(project)? {
            tx.insert_message(&NewMessage {
                meta: None,
                project: project.to_string(),
                thread: format!("{}:{}", told.thread, task.task),
                task: Some(task.task.clone()),
                attempt: Some(task.attempt),
                sender: "engine".into(),
                sender_gen: 0,
                recipient: captain.id.clone(),
                kind: MsgKind::System,
                urgent: false,
                body: told.body,
                reply_to: None,
                needs_ack: false,
                state: MsgState::Info,
                created: now,
            })?;
            tx.set_meta(&told_key, "1")?;
        }
        Ok(())
    })
}

fn yield_starting_direction_jobs(store: &mut Store, project: &str) -> GearResult<()> {
    store.write(|tx| {
        for task in tx.tasks_of_project(project)? {
            if task.state != TaskState::Verifying {
                continue;
            }
            let Some(attempt) = tx.attempts_of_task(project, &task.id)?.into_iter().last() else {
                continue;
            };
            if attempt.state != AttemptState::Submitted {
                continue;
            }
            let key = direction_key(project, &task.id, attempt.n);
            let Some(job) = tx
                .get_meta(&key)?
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            else {
                continue;
            };
            if job["state"] != "starting" {
                continue;
            }
            let Some(seat_id) = job["seat"].as_str() else {
                continue;
            };
            let pending_key = pending_review_key(seat_id);
            if tx
                .get_meta(&pending_key)?
                .as_deref()
                .is_some_and(|value| value == task.id)
                || tx
                    .get_seat(seat_id)?
                    .is_some_and(|seat| seat.task_id.as_deref() == Some(task.id.as_str()))
            {
                tx.set_meta(&key, "")?;
            }
        }
        Ok(())
    })
}

pub(crate) fn direction_key(project: &str, task: &str, attempt: i64) -> String {
    format!("engine.direction.{project}.{task}.{attempt}")
}

fn prepare_job_session(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    seat: &SeatRow,
    task: &ReviewTask,
    direction: bool,
    now: Ts,
) -> GearResult<crate::session::Prep> {
    let role = if direction {
        crate::session::Role::Direction
    } else {
        crate::session::Role::Review
    };
    crate::session::prepare_review_role(
        store,
        herdr,
        cfg,
        seat,
        &task.task,
        task.attempt,
        role,
        now,
    )
}

/// The rework text that governs attempt `n >= 2` (T-456): the task's latest
/// applied rework, shown above the goal because where it differs from the
/// goal it is the instruction the reviewer judges against. Four M5 rounds
/// quoted the original goal over the rework that had narrowed it.
fn rework_section(
    store: &mut Store,
    project: &str,
    task: &str,
    attempt: i64,
    candidate: &str,
    remote: &Origin,
) -> GearResult<String> {
    if attempt < 2 {
        return Ok(String::new());
    }
    // The round before is the last attempt that was not set aside: an attempt
    // abandoned before its hand-in (hold, a contract renewal) has no review and
    // no verdict (spider T-14: attempt 2's reviewer looked for attempt 1's).
    let (note, earlier) = store.read(|tx| {
        let earlier: Vec<gear_store::AttemptRow> = tx
            .attempts_of_task(project, task)?
            .into_iter()
            .filter(|row| row.n < attempt)
            .collect();
        Ok((
            tx.get_task(project, task)?
                .and_then(|row| row.rework_note)
                .unwrap_or_default(),
            earlier,
        ))
    })?;
    let reviewed = earlier
        .iter()
        .rev()
        .find(|row| row.state != AttemptState::Abandoned);
    let set_aside: Vec<String> = earlier
        .iter()
        .filter(|row| row.state == AttemptState::Abandoned && reviewed.is_none_or(|r| row.n > r.n))
        .map(|row| row.n.to_string())
        .collect();
    let aside = if set_aside.is_empty() {
        String::new()
    } else {
        format!(
            "Attempt {} was set aside before its hand-in: it has no review and no verdict.\n",
            set_aside.join(", ")
        )
    };
    let Some(reviewed) = reviewed else {
        return Ok(format!(
            "\n## Earlier attempts\n{aside}No earlier attempt was reviewed: review this one in full against the goal below.\n"
        ));
    };
    let note = note.trim();
    let body = if note.is_empty() {
        "(no rework note was written; the verdict of the round before is the instruction)\n"
    } else {
        note
    };
    // T-480: the rework's review is the continuation of the review of the
    // round before. The delta between the two candidates is the change to
    // judge first; the whole change is still named below.
    let fetch = fetch_and(remote);
    let delta = match reviewed.candidate.as_deref() {
        Some(previous) => format!(
            "The change to judge first: `{fetch}git diff {previous}..{candidate}` (two dots: what attempt {attempt} changed since attempt {})\n",
            reviewed.n
        ),
        None => String::new(),
    };
    Ok(format!(
        "\n## Rework (attempt {attempt}, applied to the round before) — where it differs from the goal below, this text governs\n{aside}{body}\n{delta}"
    ))
}

fn job_packet(
    store: &mut Store,
    config: &ProjectConfig,
    task: &ReviewTask,
    direction: bool,
    worktree: &str,
) -> GearResult<String> {
    // T-590: a member's light stage check has its own packet; the direction
    // and review packets below are untouched. The marker on the attempt is
    // what names the job, so every path that rebuilds a packet (a start, a
    // recovered delivery, a nudge) rebuilds the same one.
    let stage = store
        .read(|tx| tx.stage_check(&config.project.id, &task.task, task.attempt))?
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|marker| marker["feature"].as_str().map(str::to_string));
    if let Some(feature) = stage {
        return stage_packet(store, config, task, &feature, worktree);
    }
    if !direction {
        return review_packet_for(
            store,
            config,
            &task.task,
            task.attempt,
            &task.candidate,
            worktree,
        );
    }
    let saved = store.read(|tx| tx.get_task(&config.project.id, &task.task))?;
    let repo = saved
        .as_ref()
        .map(|row| config.repo_of_task(row))
        .unwrap_or_else(|| config.repo_of_lane(&task.lane));
    // The direction reviewer's own branch, not the lane's (T-456, T-474): its
    // worktree is cut at the candidate on the project's
    // `[conventions].direction_branch`, and the binding names it.
    let branch = gear_model::branch::direction_branch(
        &config.conventions.direction_branch,
        &config.project.id,
        &task.lane,
        &task.task,
    );
    // The contract the lane works to (T-282): the task's current version, read
    // here so the direction reviewer judges this text and never has to guess
    // which version `gear --show` names for its own view.
    let (version, goal, accept) = match saved.as_ref() {
        Some(row) => {
            let version = row.contract_version;
            match store.read(|tx| tx.get_contract(&config.project.id, &task.task, version))? {
                Some(contract) => (version, contract.goal, contract.accept),
                None => (version, String::new(), String::new()),
            }
        }
        None => (1, String::new(), String::new()),
    };
    // T-456: a rework round's direction check carries the applied rework above
    // the goal, as the review packet does.
    let rework = rework_section(
        store,
        &config.project.id,
        &task.task,
        task.attempt,
        &task.candidate,
        &config.conventions.remote,
    )?;
    // T-267: the reviewer's first `gear` is what confirms the delivery, so the
    // direction packet asks for it as the review packet does.
    Ok(format!(
        "Direction check of {task} attempt {attempt}. Binding: task {task}, attempt {attempt}, \
         candidate {candidate}, branch {branch}, worktree {worktree}. Check the binding before \
         reading: `pwd` must be the worktree, `git rev-parse --abbrev-ref HEAD` must be the \
         branch, and `git rev-parse HEAD` must be the candidate.\n\
         Run `gear` first (it records that you got this). Read the contract below and the diff \
         from {base}. Answer one question: is this work going the way the \
         contract asks (right files, right approach, contract read correctly)? Do not judge what \
         is not built yet; no line-level remarks; no build, no tests; at most 10 minutes. Hand in \
         only this command: gear send --kind result --task {task} --attempt {attempt} --direction \
         \"ok\" when nothing is misread, else --direction \"<up to three problems: the contract \
         sentence misread and what to do instead>\".\n\
         {rework}\n\
         Contract v{version} (the task's current contract; the lane works to it — judge against \
         this text, not an older version `gear --show` may name):\nGoal: {goal}\nAccept: {accept}",
        task = task.task,
        attempt = task.attempt,
        candidate = task.candidate,
        branch = branch,
        worktree = worktree,
        base = config.conventions.remote.short(&repo.integration),
        rework = rework,
        version = version,
        goal = goal,
        accept = accept,
    ))
}

/// T-590: the packet of a feature member's light stage check. It names the
/// feature and the goal of its integration task, and asks only for the
/// direction and plain breakage: the full review comes once, on the
/// integration task. Its result is a direction result, never a verdict.
fn stage_packet(
    store: &mut Store,
    config: &ProjectConfig,
    task: &ReviewTask,
    feature: &str,
    worktree: &str,
) -> GearResult<String> {
    // The check's own branch, not the lane's (as a direction check): its
    // worktree is cut at the candidate on the project's `direction_branch`.
    let branch = gear_model::branch::direction_branch(
        &config.conventions.direction_branch,
        &config.project.id,
        &task.lane,
        &task.task,
    );
    // The goal of the feature is the goal of its integration task (M6.2).
    let goal = match store.read(|tx| {
        let Some(carrier) = tx.feature_carrier(&config.project.id, feature)? else {
            return Ok(None);
        };
        let Some(row) = tx.get_task(&config.project.id, &carrier)? else {
            return Ok(None);
        };
        tx.get_contract(&config.project.id, &carrier, row.contract_version)
    })? {
        Some(contract) => contract.goal,
        None => "(the feature has no integration task yet)".to_string(),
    };
    let repo = store
        .read(|tx| tx.get_task(&config.project.id, &task.task))?
        .map(|row| config.repo_of_task(&row))
        .unwrap_or_else(|| config.repo_of_lane(&task.lane));
    Ok(format!(
        "Stage check of {task} attempt {attempt} in feature {feature} (goal of the feature: \
         {goal}). Check the direction and plain breakage against the feature's goal; the full \
         review comes once, on the feature's integration task. Report findings; you block \
         nothing. Binding: task {task}, attempt {attempt}, candidate {candidate}, branch \
         {branch}, worktree {worktree}. Check the binding before reading: `pwd` must be the \
         worktree, `git rev-parse --abbrev-ref HEAD` must be the branch, and `git rev-parse \
         HEAD` must be the candidate.\n\
         Run `gear` first (it records that you got this). No build, no tests; at most 10 \
         minutes. Read the diff from {base}. Hand in only this command: gear \
         send --kind result --task {task} --attempt {attempt} --direction \"<what you found; \
         write `ok` first when nothing is misread>.\" The result is recorded on the member as \
         a direction result and is never a verdict.",
        task = task.task,
        attempt = task.attempt,
        feature = feature,
        goal = goal,
        candidate = task.candidate,
        branch = branch,
        worktree = worktree,
        base = config.conventions.remote.short(&repo.integration),
    ))
}

/// A direction check passed when the first word of its body is `ok`, in any
/// case and without a trailing `.`, `,`, `;`, `:` or `!`: the lane often writes
/// `ok. Candidate follows contract v4 …` and that is a pass, not a problem
/// list (T-230).
fn direction_passed(body: &str) -> bool {
    let first = body.trim().split_whitespace().next().unwrap_or("");
    first
        .trim_end_matches(['.', ',', ';', ':', '!'])
        .to_lowercase()
        == "ok"
}

fn finish_direction_results(
    store: &mut Store,
    cfg: &EngineCfg,
    tips: &mut RepoTips,
    config: &ProjectConfig,
    project: &str,
    now: Ts,
) -> GearResult<()> {
    // T-283: the tip of every live check's branch, read before the write
    // transaction as `start_direction_checks` reads it. A failing result on a
    // candidate the lane has already moved past is what the reviewer saw then,
    // not an instruction: it reaches the captain as information (M4.2 T-237,
    // M-4110/M-4119 — the `misread` was already fixed on the newer push). A
    // read that fails leaves the job out of the map: it behaves as today.
    let mut current: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for task in store.read(|tx| tx.tasks_of_project(project))? {
        for attempt in store.read(|tx| tx.attempts_of_task(project, &task.id))? {
            if attempt.state != AttemptState::Started {
                continue;
            }
            let key = direction_key(project, &task.id, attempt.n);
            let Some(job) = store
                .read(|tx| tx.get_meta(&key))?
                .and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok())
            else {
                continue;
            };
            if job["state"] != "running" {
                continue;
            }
            let Some(lane) = task.lane.clone() else {
                continue;
            };
            let repo = config.repo_of_task(&task);
            // T-602: one place names the branch of a known task — a member of a
            // feature is pushed on the feature's branch, so that is the branch
            // whose tip this check reads.
            let branch = store.read(|tx| {
                gear_app::base::task_branch_of(tx, &config.conventions, project, &lane, &task.id)
            })?;
            let Some(tip) = repo_tips(tips, cfg, &repo.path, &config.conventions.remote)
                .get(&branch)
                .map(|(sha, _)| sha.clone())
            else {
                continue;
            };
            if tip.is_empty() {
                continue;
            }
            current.insert(key, tip);
        }
    }
    // T-474: the direction branch a closed job held, deleted after the write
    // (a git call never runs inside the store's transaction).
    let mut closed_jobs: Vec<(String, Option<String>, String)> = Vec::new();
    store.write(|tx| {
        for task in tx.tasks_of_project(project)? {
            for attempt in tx.attempts_of_task(project, &task.id)? {
                let key = direction_key(project, &task.id, attempt.n);
                let Some(job) = tx.get_meta(&key)?.and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok()) else { continue };
                if job["state"] != "running" { continue }
                let (Some(seat_id), Some(sha), Some(generation)) = (job["seat"].as_str(), job["sha"].as_str(), job["generation"].as_i64()) else { continue };
                // A check never outlives the attempt it was started for: once
                // that attempt is no longer `Started` (the lane handed in, or
                // the attempt ended any other way) the job is closed, whether
                // or not a result came (T-258).
                // T-590: a member's light stage check runs on an accepted
                // attempt and waits for its result as a live check does.
                let stage = tx.stage_check(project, &task.id, attempt.n)?.is_some();
                let live = attempt.state == AttemptState::Started || stage;
                let result = tx.direction_results_of_attempt(project, &task.id, attempt.n)?.into_iter().find(|m| {
                    m.sender == seat_id && m.sender_gen == generation && m.meta.as_deref().and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()).is_some_and(|v| v["direction"] == true && v["sha"] == sha)
                });
                // A live check waits for its result; a dead one does not.
                if live && result.is_none() { continue }
                if let Some(result) = &result {
                    if !direction_passed(&result.body) {
                        let captain = tx.captain_of(project)?;
                        // T-283: a live check whose sha is no longer the branch
                        // tip judged a candidate the lane has already left. Its
                        // failing result is the captain's information, not the
                        // lane's instruction: the lane is not told.
                        let superseded = live && current.get(&key).is_some_and(|tip| tip.as_str() != sha);
                        let body = if superseded {
                            format!("Direction check of {} attempt {} on {:.8} (superseded: the branch is at {:.8} now, so the lane is not told): {}", task.id, attempt.n, sha, current[&key], result.body)
                        } else {
                            format!("Direction check of {} attempt {}: {}", task.id, attempt.n, result.body)
                        };
                        // A late or superseded verdict reaches nobody but the
                        // captain: the lane is not told about the attempt it
                        // handed in, nor about a candidate it moved past.
                        // T-590: a stage check's findings are the captain's
                        // information too — the check blocks nothing and is
                        // never a verdict.
                        let recipients = if live && !superseded && !stage {
                            vec![(Some(attempt.seat.clone()), MsgKind::Instruction, true, MsgState::Open), (captain.map(|s| s.id), MsgKind::System, false, MsgState::Info)]
                        } else {
                            vec![(captain.map(|s| s.id), MsgKind::System, false, MsgState::Info)]
                        };
                        for (recipient, kind, urgent, state) in recipients {
                            if let Some(recipient) = recipient {
                                tx.insert_message(&NewMessage { meta: None, project: project.into(), thread: format!("direction:{}:{}:{sha}", task.id, attempt.n), task: Some(task.id.clone()), attempt: Some(attempt.n), sender: "engine".into(), sender_gen: 0, recipient, kind, urgent, body: body.clone(), reply_to: None, needs_ack: false, state, created: now })?;
                            }
                        }
                    }
                }
                // T-444: a check closed without a result tells the seat that held
                // it, so the reviewer stops checking a job its `gear send` no
                // longer holds. The job is closed in this same transaction, so
                // the message is sent once; a result or a live check sends none.
                if !live && result.is_none()
                    && tx.get_seat(seat_id)?.is_some_and(|s| s.state == SeatState::Active && s.generation == generation && s.task_id.as_deref() == Some(task.id.as_str()))
                {
                    let body = gear_store::direction_closed_notice_body(&task.id, attempt.n);
                    tx.insert_message(&NewMessage { meta: None, project: project.into(), thread: format!("direction:{}:{}:{sha}", task.id, attempt.n), task: Some(task.id.clone()), attempt: Some(attempt.n), sender: "engine".into(), sender_gen: 0, recipient: seat_id.into(), kind: MsgKind::Instruction, urgent: false, body, reply_to: None, needs_ack: false, state: MsgState::Open, created: now })?;
                }
                tx.set_meta(&key, &serde_json::json!({"checked_sha":sha}).to_string())?;
                // T-590: a stage check that ended is `done`; the attempt is
                // checked once, whatever its job's meta becomes.
                if let Some(raw) = tx.stage_check(project, &task.id, attempt.n)? {
                    let feature = serde_json::from_str::<serde_json::Value>(&raw)
                        .ok()
                        .and_then(|marker| marker["feature"].as_str().map(str::to_string))
                        .unwrap_or_default();
                    tx.set_stage_check(
                        project,
                        &task.id,
                        attempt.n,
                        &serde_json::json!({"feature":feature,"state":"done"}).to_string(),
                    )?;
                }
                if tx.get_seat(seat_id)?.is_some_and(|s| s.state == SeatState::Active && s.generation == generation && s.task_id.as_deref() == Some(task.id.as_str())) {
                    tx.set_seat_state(seat_id, SeatState::Standby, Some("direction check done"), now)?;
                    tx.clear_seat_task(seat_id)?;
                }
                // T-474: the check's own branch (its job meta names it; an
                // older job falls back to the branch its checkout recorded).
                let repo = config.repo_of_task(&task);
                let branch = job["branch"].as_str().map(str::to_string).or(tx
                    .get_meta(&branch_key(seat_id, &repo.path))?
                    .filter(|branch| !branch.is_empty()));
                let path = tx
                    .get_meta(&repo_path_key(seat_id, &repo.path))?
                    .filter(|path| !path.is_empty());
                if let Some(branch) = branch {
                    closed_jobs.push((repo.path.clone(), path, branch));
                }
            }
        }
        Ok(())
    })?;
    // A direction branch is the check's own: it is deleted, locally in the
    // reviewer's worktree and on the remote, once the job closes. Detaching the
    // worktree is how git lets the branch go; the next job checks out its own.
    for (repo_path, worktree, branch) in closed_jobs {
        if let Some(worktree) = worktree {
            let git = cfg.review_git.as_ref();
            let _ = review_git(git, &worktree, &["checkout", "--detach"]);
            let _ = review_git(git, &worktree, &["branch", "-D", &branch]);
        }
        // Local mode: the local branch went with `branch -D` above.
        if let Some(remote) = config.conventions.remote.name() {
            cfg.remote
                .delete(std::path::Path::new(&repo_path), remote, &branch);
        }
    }
    Ok(())
}

fn start_direction_checks(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, Profile>,
    tips: &mut RepoTips,
    project: &str,
    config: &ProjectConfig,
    report: &mut ReviewReport,
    now: Ts,
) -> GearResult<()> {
    let Some(temps) = config.temps.as_ref() else {
        return Ok(());
    };
    // T-467: the same effective count as the hand-in reviews.
    let quota = i64::from(crate::release::effective_temps(
        store,
        project,
        config.quota.temps,
    )?);
    for row in store.read(|tx| tx.tasks_of_project(project))? {
        let Some(attempt) = store
            .read(|tx| tx.attempts_of_task(project, &row.id))?
            .into_iter()
            .last()
        else {
            continue;
        };
        if attempt.state != AttemptState::Started {
            continue;
        }
        // T-480: a rework attempt (n >= 2) starts no direction check. The lane
        // already works from the captain's rework, and the attempt's review is
        // the continuation of the review of attempt n-1 (its seat and its
        // conversation), not a fresh look at the whole change.
        if attempt.n >= 2 {
            continue;
        }
        // T-273: a mechanical task's push starts no direction check — no
        // reviewer judges it, the merge gate alone decides.
        let mechanical =
            store.read(|tx| tx.get_contract(project, &row.id, row.contract_version))?;
        if mechanical.is_some_and(|contract| contract.mechanical.is_some()) {
            continue;
        }
        let Some(lane) = row.lane.clone() else {
            continue;
        };
        let key = direction_key(project, &row.id, attempt.n);
        let existing = store
            .read(|tx| tx.get_meta(&key))?
            .and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok());
        if existing.as_ref().is_some_and(|v| v["state"] == "running") {
            continue;
        }
        let repo = config.repo_of_task(&row);
        // T-602: one place names the branch of a known task — a member of a
        // feature is pushed on the feature's branch, so that is the branch
        // whose tip this check reads.
        let branch = store.read(|tx| {
            gear_app::base::task_branch_of(tx, &config.conventions, project, &lane, &row.id)
        })?;
        let sha = if let Some(sha) = existing
            .as_ref()
            .filter(|v| v["state"] == "starting")
            .and_then(|v| v["sha"].as_str())
        {
            sha.to_string()
        } else {
            // The project's own remote (T-262): the branch is read from the
            // ref its `[conventions].remote` names.
            let remote = &config.conventions.remote;
            let Some(sha) = repo_tips(tips, cfg, &repo.path, remote)
                .get(&branch)
                .map(|(sha, _)| sha.clone())
            else {
                continue;
            };
            if sha.is_empty()
                || existing.as_ref().and_then(|v| v["checked_sha"].as_str()) == Some(sha.as_str())
            {
                continue;
            }
            let Ok(base) = review_git(
                cfg.review_git.as_ref(),
                &repo.path,
                &["merge-base", &remote.short(&repo.integration), &sha],
            ) else {
                continue;
            };
            let Ok(diff) = review_git(
                cfg.review_git.as_ref(),
                &repo.path,
                &["diff", "--name-only", base.trim(), &sha],
            ) else {
                continue;
            };
            // A push that only writes the voyage's reports or reviews starts no
            // direction check (T-262): reporting is not the work the contract
            // asks about. The folders are the project's own templates; a task
            // with no milestone has neither, so only an empty diff is skipped.
            let dirs: Vec<String> = row
                .milestone
                .as_deref()
                .map(|milestone| {
                    vec![
                        format!(
                            "{}/",
                            gear_model::layout::reports_dir(
                                &config.conventions.voyage_dir,
                                project,
                                milestone
                            )
                        ),
                        format!(
                            "{}/",
                            gear_model::layout::reviews_dir(
                                &config.conventions.voyage_dir,
                                project,
                                milestone
                            )
                        ),
                    ]
                })
                .unwrap_or_default();
            if diff
                .lines()
                .filter(|p| !p.is_empty())
                .all(|p| dirs.iter().any(|dir| p.starts_with(dir.as_str())))
            {
                continue;
            }
            sha
        };
        let writer = writer_current_model(store, config, &attempt.seat)?;
        let review_model = store.read(|tx| tx.task_review_model(project, &row.id))?;
        let entry =
            crate::model::review_entry_for(config, writer.as_deref(), review_model.as_deref());
        if entry.is_none() && !config.models.review.is_empty() {
            continue;
        }
        let kind = entry
            .and_then(ModelEntry::cli)
            .unwrap_or(temps.kind.as_str())
            .to_string();
        let selected = if kind == temps.kind {
            profiles
                .get(&temps.profile)
                .map(|p| (temps.profile.as_str(), p))
        } else {
            crate::restart::profile_for_kind(profiles, &kind)
        };
        let Some((profile_name, profile)) = selected.filter(|(_, p)| p.verified) else {
            continue;
        };
        let existing_seat = existing
            .as_ref()
            .filter(|v| v["state"] == "starting")
            .and_then(|v| v["seat"].as_str());
        let seat = if let Some(id) = existing_seat {
            store.read(|tx| tx.get_seat(id))?
        } else {
            None
        };
        let seat = match seat {
            Some(seat) => seat,
            None => match free_seat(store, herdr, project, &row.id, &kind)? {
                Some(seat) => take_seat(store, &seat, &row.id, attempt.n, profile_name, now)?,
                None if seats_free_for_new(store, herdr, project, quota)? => {
                    create_temp_seat(store, project, &row.id, profile_name, now)?
                }
                None => continue,
            },
        };
        if !occupies_quota(seat.state)
            && !has_free_slot(store, herdr, project, quota, Some(&seat.id))?
        {
            continue;
        }
        let direction_branch = gear_model::branch::direction_branch(
            &config.conventions.direction_branch,
            project,
            &lane,
            &row.id,
        );
        store.write(|tx| {
            tx.set_meta(
                &key,
                &serde_json::json!({"seat":seat.id,"sha":sha,"state":"starting","branch":direction_branch}).to_string(),
            )
        })?;
        let task = ReviewTask {
            task: row.id.clone(),
            attempt: attempt.n,
            writer: attempt.seat,
            lane,
            candidate: sha,
        };
        if matches!(
            start_reviewer(
                store, herdr, cfg, config, &seat, &task, entry, &kind, profile, true, now
            )?,
            Started::Yes
        ) {
            report.started.push(seat.id);
        }
    }
    Ok(())
}

/// T-590 (feature stage 2): the light stage check of a feature member.
///
/// When a member's attempt was accepted — settled at hand-in, stage 2 of the
/// feature work — the feature's reviewer looks at it once, on the member's
/// candidate: a direction job (`start_direction_checks`' job and branch) whose
/// packet asks for the direction and plain breakage against the feature's
/// goal. It is no verdict: its result is a direction result on the member, and
/// the feature's one full review waits for the integration task.
///
/// One reviewer per feature: the first check takes a seat as a review does and
/// records it (`feature_reviewer`); every later check goes to that seat and
/// waits while it is busy, so it continues the conversation instead of
/// starting a fresh one. A retired seat falls back to a new one, recorded in
/// its place.
fn start_stage_checks(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, Profile>,
    project: &str,
    config: &ProjectConfig,
    report: &mut ReviewReport,
    hand_ins_wait: bool,
    now: Ts,
) -> GearResult<()> {
    let Some(temps) = config.temps.as_ref() else {
        return Ok(());
    };
    // T-467: the same effective count as the hand-in reviews.
    let quota = i64::from(crate::release::effective_temps(
        store,
        project,
        config.quota.temps,
    )?);
    let mut checks: Vec<StageCheck> = store.read(|tx| {
        let mut checks = Vec::new();
        for row in tx.tasks_of_project(project)? {
            let Some(feature) = tx.task_feature(project, &row.id)? else {
                continue;
            };
            // The feature's integration task is reviewed, not stage-checked.
            let carrier = tx.feature_carrier(project, &feature)?;
            if carrier.as_deref() == Some(row.id.as_str()) {
                continue;
            }
            // A feature whose integration task is finished has had its full
            // review: a light check of its members is history (GEAR M6.2 had
            // landed when review-9 was still started, failed and started
            // again for F-1's and F-2's members every few minutes).
            if let Some(carrier) = carrier.as_deref() {
                if tx
                    .get_task(project, carrier)?
                    .is_some_and(|task| task.state.is_terminal())
                {
                    continue;
                }
            }
            let Some(attempt) = tx.attempts_of_task(project, &row.id)?.into_iter().last() else {
                continue;
            };
            if attempt.state != AttemptState::Accepted {
                continue;
            }
            let Some(candidate) = attempt.candidate.clone() else {
                continue;
            };
            // Already checked (its result is in): never again for this attempt.
            let marker = tx
                .stage_check(project, &row.id, attempt.n)?
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
            if marker
                .as_ref()
                .is_some_and(|marker| marker["state"] == "done")
            {
                continue;
            }
            checks.push(StageCheck {
                task: row.id.clone(),
                attempt: attempt.n,
                feature,
                candidate,
                lane: row.lane.clone().unwrap_or_default(),
                writer: attempt.seat,
            });
        }
        checks.sort_by(|a, b| a.task.cmp(&b.task));
        Ok(checks)
    })?;
    for check in checks.drain(..) {
        let key = direction_key(project, &check.task, check.attempt);
        let existing = store
            .read(|tx| tx.get_meta(&key))?
            .and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok());
        // A check whose seat still works it is left alone; one whose seat is
        // gone (released, retired, rebound) is started again below.
        if let Some(job) = existing.as_ref().filter(|job| job["state"] == "running") {
            if stage_job_live(store, job, &check.task)? {
                continue;
            }
        }
        // The model the reviewer runs on, read as a direction check reads it.
        let writer = writer_current_model(store, config, &check.writer)?;
        let review_model = store.read(|tx| tx.task_review_model(project, &check.task))?;
        let entry =
            crate::model::review_entry_for(config, writer.as_deref(), review_model.as_deref());
        if entry.is_none() && !config.models.review.is_empty() {
            continue;
        }
        let kind = entry
            .and_then(ModelEntry::cli)
            .unwrap_or(temps.kind.as_str())
            .to_string();
        let selected = if kind == temps.kind {
            profiles
                .get(&temps.profile)
                .map(|p| (temps.profile.as_str(), p))
        } else {
            crate::restart::profile_for_kind(profiles, &kind)
        };
        let Some((profile_name, profile)) = selected.filter(|(_, p)| p.verified) else {
            continue;
        };
        // The seat: this check's own start in flight, else the feature's
        // recorded reviewer (waited for), else the first check of the feature
        // takes a seat as a review does and records it.
        let starting_seat = match existing
            .as_ref()
            .filter(|job| job["state"] == "starting")
            .and_then(|job| job["seat"].as_str())
        {
            Some(id) => store
                .read(|tx| tx.get_seat(id))?
                .filter(|seat| seat.state != SeatState::Retired),
            None => None,
        };
        let seat = match starting_seat {
            Some(seat) => seat,
            None => match feature_reviewer_seat(store, project, &check.feature)? {
                Some(seat) => {
                    if !feature_seat_free(store, herdr, project, &seat, &check.task)? {
                        // The feature's one reviewer is busy: wait, never skip.
                        note_waiting(report, &check.task);
                        continue;
                    }
                    seat
                }
                None => {
                    // A hand-in that still waits for a seat comes first.
                    if hand_ins_wait {
                        continue;
                    }
                    // A seat another feature already reviews on is not taken.
                    let chosen = match free_seat(store, herdr, project, &check.task, &kind)? {
                        Some(seat) if !seat_held_by_live_feature(store, project, &seat.id)? => {
                            Some(seat)
                        }
                        _ => None,
                    };
                    match chosen {
                        Some(seat) => {
                            take_seat(store, &seat, &check.task, check.attempt, profile_name, now)?
                        }
                        None if seats_free_for_new(store, herdr, project, quota)? => {
                            create_temp_seat(store, project, &check.task, profile_name, now)?
                        }
                        None => continue,
                    }
                }
            },
        };
        if !occupies_quota(seat.state)
            && !has_free_slot(store, herdr, project, quota, Some(&seat.id))?
        {
            continue;
        }
        let direction_branch = gear_model::branch::direction_branch(
            &config.conventions.direction_branch,
            project,
            &check.lane,
            &check.task,
        );
        store.write(|tx| {
            tx.set_feature_reviewer(project, &check.feature, &seat.id)?;
            tx.set_feature_seat(project, &seat.id, &check.feature)?;
            tx.set_stage_check(
                project,
                &check.task,
                check.attempt,
                &serde_json::json!({"feature":check.feature,"state":"running"}).to_string(),
            )?;
            tx.set_meta(
                &key,
                &serde_json::json!({"seat":seat.id,"sha":check.candidate,"state":"starting","branch":direction_branch}).to_string(),
            )
        })?;
        let task = ReviewTask {
            task: check.task.clone(),
            attempt: check.attempt,
            writer: check.writer,
            lane: check.lane,
            candidate: check.candidate,
        };
        if matches!(
            start_reviewer(
                store, herdr, cfg, config, &seat, &task, entry, &kind, profile, true, now
            )?,
            Started::Yes
        ) {
            report.started.push(seat.id);
        } else {
            note_waiting(report, &task.task);
        }
    }
    Ok(())
}

/// T-590: an accepted member's light stage check, as one tick reads it.
struct StageCheck {
    task: String,
    attempt: i64,
    feature: String,
    candidate: String,
    lane: String,
    writer: String,
}

/// T-590: whether a running stage check's seat still works its job. A seat
/// that was released, retired or rebound holds no job any more: the check
/// starts again (on the feature's seat, or on the new seat a retired one falls
/// back to).
fn stage_job_live(store: &mut Store, job: &serde_json::Value, task: &str) -> GearResult<bool> {
    let Some(id) = job["seat"].as_str() else {
        return Ok(false);
    };
    let Some(seat) = store.read(|tx| tx.get_seat(id))? else {
        return Ok(false);
    };
    if !matches!(
        seat.state,
        SeatState::Active | SeatState::Starting | SeatState::Queued
    ) {
        return Ok(false);
    }
    if job["generation"]
        .as_i64()
        .is_some_and(|generation| generation != seat.generation)
    {
        return Ok(false);
    }
    let pending = store
        .read(|tx| tx.get_meta(&pending_review_key(&seat.id)))?
        .filter(|value| !value.is_empty());
    Ok(seat.task_id.as_deref() == Some(task) || pending.as_deref() == Some(task))
}

/// The reviewers whose verdict is in go to `Standby` (design §3.6).
///
/// A reviewer that handed in its verdict keeps its agent and its pane: the
/// seat is idle, not gone, and it can take the next review. What ends is its
/// **job binding** (`seats.task_id = NULL`): the seat waits for work, it does
/// not work on a task any more.
///
/// A reviewer that handed in no verdict is not put on standby: a reviewer
/// whose job is gone (the task was cancelled, a newer attempt was handed in)
/// is released by `release.rs`.
///
/// The transition `Active → Standby` is not in the model's table yet (§3.6 is
/// new): the captain's own `- release <reviewer>` states its transition the
/// same way (`gear-app/src/plan.rs`).
pub fn standby_after_verdict(store: &mut Store, project: &str, now: Ts) -> GearResult<Vec<String>> {
    let mut standby = Vec::new();
    let seats = store.read(|tx| tx.seats_of_project(project))?;
    for seat in seats {
        // Only a reviewer that is up: a queued or starting one has no agent
        // yet, and one on its way out is already leaving.
        if seat.role != SeatRole::Temp || seat.state != SeatState::Active {
            continue;
        }
        let Some(task) = seat.task_id.clone() else {
            continue;
        };
        if !handed_a_verdict(store, project, &seat, &task)? {
            continue;
        }
        store.write(|tx| {
            // Active → Standby (design §3.6): the model knows the transition.
            require_transition(
                SeatState::can_transition(SeatRole::Temp, SeatState::Active, SeatState::Standby),
                "seat",
                SeatState::Active.as_str(),
                SeatState::Standby.as_str(),
            )?;
            tx.set_seat_state(&seat.id, SeatState::Standby, Some("review done"), now)?;
            // The job binding ends: the seat waits for the next review.
            tx.clear_seat_task(&seat.id)?;
            Ok(())
        })?;
        standby.push(seat.id.clone());
    }
    Ok(standby)
}

/// Whether this reviewer handed in the verdict of the job it works on.
///
/// The job is the attempt its own review packet named — the seat's last
/// `Deliver` op — and the verdict must be that attempt's: an earlier verdict
/// of the same task does not end the review that runs now. A rework is a new
/// attempt of the same task, and it is judged by its own verdict (F1 of the
/// T-143 review).
///
/// The round the seat works on now names the job first (T-375): a seat that
/// judges a rework has its session resumed before the round's packet exists,
/// and the last packet is still the one of the round that ended — using it
/// would let the earlier verdict park the seat in the middle of the new
/// review.
///
/// A seat with no packet (a legacy seat, a seat of an older engine) has no
/// job to name: the latest attempt of the task is its job then.
fn handed_a_verdict(
    store: &mut Store,
    project: &str,
    seat: &SeatRow,
    task: &str,
) -> GearResult<bool> {
    store.read(|tx| {
        let round = tx
            .open_round_of_seat(&seat.id)?
            .filter(|round| round.role == "review" && round.task == task);
        let attempt = match round {
            // The open review round of this seat: the job it works on now.
            Some(round) => Some(round.attempt),
            None => match tx.last_op(&seat.id, OpKind::Deliver)? {
                // The packet of the job: it must be about this seat's task.
                Some(op) => {
                    if op.task.as_deref() != Some(task) {
                        return Ok(false);
                    }
                    op.attempt
                }
                // A seat with no packet: the latest attempt of the task is its job.
                None => tx
                    .attempts_of_task(project, task)?
                    .into_iter()
                    .last()
                    .map(|attempt| attempt.n),
            },
        };
        let Some(attempt) = attempt else {
            return Ok(false);
        };
        Ok(tx
            .get_review_verdict(project, task, attempt)?
            .is_some_and(|verdict| verdict.by_seat == seat.id))
    })
}

/// An attempt a lane handed in that no reviewer is bound to.
struct ReviewTask {
    task: String,
    attempt: i64,
    /// The seat that handed the result in.
    writer: String,
    /// The lane that wrote the work: the task's repo is that lane's repo
    /// (T-53).
    lane: String,
    candidate: String,
}

/// The tasks of the project whose attempt was handed in and that no temp seat
/// is bound to yet, the oldest hand-in first.
///
/// T-427: the list used to follow the plan rank (`tx.tasks_of_project`), so a
/// task that stands early in the plan but was handed in last took a free seat
/// while older hand-ins waited — the user read that as last in, first served
/// (the other project's T-166/T-168 before T-169/T-170/T-209). The hand-in
/// time decides now; an attempt with no hand-in time goes after those that
/// have one, and the plan rank, then the task id, break a tie.
fn tasks_to_review(store: &mut Store, project: &str) -> GearResult<Vec<ReviewTask>> {
    store.read(|tx| {
        let seats = tx.seats_of_project(project)?;
        // (hand-in time, plan rank, task id, job), ordered at the end.
        let mut wanted: Vec<(Option<Ts>, i64, ReviewTask)> = Vec::new();
        for task in tx.tasks_of_project(project)? {
            // The lane handed a result in: the task is Verifying and its
            // attempt is Submitted with a candidate.
            if task.state != TaskState::Verifying {
                continue;
            }
            let Some(attempt) = tx.attempts_of_task(project, &task.id)?.into_iter().last() else {
                continue;
            };
            if attempt.state != AttemptState::Submitted {
                continue;
            }
            // Its verdict is in: the review is done and waits for settlement,
            // not for another reviewer (L-61: with reviewers released on their
            // verdict, this stops a start/release loop).
            if tx
                .get_review_verdict(project, &task.id, attempt.n)?
                .is_some()
            {
                continue;
            }
            let Some(candidate) = attempt.candidate.clone() else {
                continue;
            };
            // A reviewer that is up already: it is not started twice. A
            // reviewer that waits (queued) or is not up yet (starting) is
            // still this task's reviewer: the tick starts it when it can.
            // A released (or retired) reviewer is finished: a rework attempt,
            // or a task whose reviewer was lost, gets a new one.
            let mut already_reviewing = false;
            for seat in &seats {
                if direction_seat(tx, project, &task.id, attempt.n, seat)? {
                    continue;
                }
                if seat.role == SeatRole::Temp
                    && seat.task_id.as_deref() == Some(task.id.as_str())
                    && !matches!(
                        seat.state,
                        SeatState::Queued
                            | SeatState::Starting
                            | SeatState::Released
                            | SeatState::Retired
                    )
                {
                    already_reviewing = true;
                    break;
                }
            }
            if already_reviewing {
                continue;
            }
            let handed_in = tx.attempt_times(project, &task.id, attempt.n)?.handed_in;
            wanted.push((
                handed_in,
                task.rank,
                ReviewTask {
                    task: task.id.clone(),
                    attempt: attempt.n,
                    writer: attempt.seat.clone(),
                    lane: task.lane.clone().unwrap_or_default(),
                    candidate,
                },
            ));
        }
        wanted.sort_by(|a, b| {
            a.0.is_none()
                .cmp(&b.0.is_none())
                .then_with(|| a.0.cmp(&b.0))
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.task.cmp(&b.2.task))
        });
        Ok(wanted.into_iter().map(|(_, _, job)| job).collect())
    })
}

/// The temp seat bound to `task`, if there is one.
fn temp_seat_of(store: &mut Store, project: &str, task: &str) -> GearResult<Option<SeatRow>> {
    store.read(|tx| {
        let attempt = tx
            .attempts_of_task(project, task)?
            .into_iter()
            .last()
            .map(|a| a.n)
            .unwrap_or_default();
        for seat in tx.seats_of_project(project)? {
            if direction_seat(tx, project, task, attempt, &seat)? {
                continue;
            }
            let pending = tx
                .get_meta(&pending_review_key(&seat.id))?
                .filter(|v| !v.is_empty());
            let job = pending.as_deref().or(seat.task_id.as_deref());
            if seat.role == SeatRole::Temp && seat.state != SeatState::Retired && job == Some(task)
            {
                return Ok(Some(seat));
            }
        }
        Ok(None)
    })
}

fn direction_seat(
    tx: &Tx<'_>,
    project: &str,
    task: &str,
    attempt: i64,
    seat: &SeatRow,
) -> GearResult<bool> {
    Ok(tx
        .get_meta(&direction_key(project, task, attempt))?
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .is_some_and(|job| {
            matches!(job["state"].as_str(), Some("starting" | "running")) && job["seat"] == seat.id
        }))
}

/// T-480: the seat that reviewed attempt `attempt - 1` of the task, if it
/// still exists. A rework's review goes to that seat, so rule V1 continues
/// the review's own conversation instead of a new reviewer reading the whole
/// change again.
fn earlier_review_seat(
    store: &mut Store,
    project: &str,
    task: &str,
    attempt: i64,
) -> GearResult<Option<SeatRow>> {
    store.read(|tx| {
        let Some(round) = tx
            .rounds_of_task(project, task)?
            .into_iter()
            .rev()
            .find(|round| round.role == "review" && round.attempt == attempt - 1)
        else {
            return Ok(None);
        };
        // A retired seat is gone: the rework falls back to the ordinary seat
        // choice.
        Ok(tx
            .get_seat(&round.seat)?
            .filter(|seat| seat.state != SeatState::Retired))
    })
}

/// T-480: whether the seat that reviewed the attempt before this rework can
/// take it now. A seat that is busy — it waits (`Queued`, `Starting`), works
/// (`Active`), is parked (`Unknown`), still runs its last turn, or holds
/// another job — is waited for, never skipped.
fn rework_seat_free(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    seat: &SeatRow,
    task: &str,
) -> GearResult<bool> {
    if !matches!(seat.state, SeatState::Standby | SeatState::Released) {
        return Ok(false);
    }
    if store
        .read(|tx| tx.get_meta(&pending_review_key(&seat.id)))?
        .is_some_and(|value| !value.is_empty() && value != task)
    {
        return Ok(false);
    }
    if !agent_idle(store, herdr, seat)? {
        return Ok(false);
    }
    if seat.state == SeatState::Standby && !last_job_recorded(store, project, seat)? {
        return Ok(false);
    }
    Ok(true)
}

/// T-590: the feature whose integration task this task is, if it is one. The
/// carrier is the generated task the feature's plan creates; the store keeps
/// only `feature_carrier:<feature> → task`, so the pair is found from the
/// members' marks.
fn carrier_feature(store: &mut Store, project: &str, task: &str) -> GearResult<Option<String>> {
    store.read(|tx| {
        for row in tx.tasks_of_project(project)? {
            let Some(feature) = tx.task_feature(project, &row.id)? else {
                continue;
            };
            if tx.feature_carrier(project, &feature)?.as_deref() == Some(task) {
                return Ok(Some(feature));
            }
        }
        Ok(None)
    })
}

/// T-592: the members of a feature whose integration task is under review, each
/// with the goal it carries and what its light check found. The integration
/// task's review is the feature's one full review: it judges the whole branch,
/// so it sees the members and the findings their light checks left — else the
/// reviewer would judge work it never saw a note about.
fn feature_review_section(store: &mut Store, project: &str, feature: &str) -> GearResult<String> {
    let mut members: Vec<(String, String, Option<(i64, Vec<String>)>, bool)> =
        store.read(|tx| {
            let mut members = Vec::new();
            for row in tx.tasks_of_project(project)? {
                if tx.task_feature(project, &row.id)?.as_deref() != Some(feature) {
                    continue;
                }
                // The carrier is the task this packet is for; a cancelled member is
                // no part of the branch.
                if tx.feature_carrier(project, feature)?.as_deref() == Some(row.id.as_str()) {
                    continue;
                }
                if row.state == TaskState::Cancelled {
                    continue;
                }
                let goal = tx
                    .get_contract(project, &row.id, row.contract_version)?
                    .map(|contract| contract.goal)
                    .unwrap_or_default();
                let check = light_check_findings(tx, project, feature, &row.id)?;
                // T-652: an accepted member whose last attempt carries no finished
                // light check marker got none — the packet says to review it in full.
                let unchecked = match tx.attempts_of_task(project, &row.id)?.into_iter().last() {
                    Some(attempt) if attempt.state == AttemptState::Accepted => tx
                        .stage_check(project, &row.id, attempt.n)?
                        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                        .is_none_or(|marker| marker["state"] != "done"),
                    _ => false,
                };
                members.push((row.id.clone(), goal, check, unchecked));
            }
            members.sort_by_key(|(id, _, _, _)| {
                id.trim_start_matches("T-").parse::<i64>().unwrap_or(0)
            });
            Ok(members)
        })?;
    if members.is_empty() {
        return Ok(String::new());
    }
    let mut section = format!(
        "\n## The feature {feature}: its members and their light checks\n\
         This is the feature's full review: judge the whole branch against the integration \
         branch; a fail names every finding, the owner lane fixes them in one rework.\n\
         Each member, with the goal it was judged by and what its light check found:\n"
    );
    let mut unchecked: Vec<String> = Vec::new();
    for (task, goal, check, member_unchecked) in members.drain(..) {
        section.push_str(&format!("- {task} — {goal}\n"));
        if member_unchecked {
            unchecked.push(task.clone());
        }
        match check {
            Some((attempt, findings)) if !findings.is_empty() => {
                section.push_str(&format!("  light check (attempt {attempt}):\n"));
                for finding in findings {
                    section.push_str(&format!("  {finding}\n"));
                }
            }
            Some((attempt, _)) => section.push_str(&format!(
                "  light check (attempt {attempt}): no result was recorded\n"
            )),
            None => section.push_str("  light check: none ran\n"),
        }
    }
    if !unchecked.is_empty() {
        section.push_str(&format!(
            "Members without a light check: {}: review their changes in full.\n",
            unchecked.join(", ")
        ));
    }
    Ok(section)
}

/// T-592: the light check of the last attempt of `task` the feature checked —
/// the attempt and the findings its reviewer wrote, as `gear send --direction`
/// recorded them. A result that names another sha judges a push the member no
/// longer has, so it is not the member's finding.
fn light_check_findings(
    tx: &Tx<'_>,
    project: &str,
    feature: &str,
    task: &str,
) -> GearResult<Option<(i64, Vec<String>)>> {
    let mut checked: Option<(i64, Vec<String>)> = None;
    for attempt in tx.attempts_of_task(project, task)? {
        let marker = tx
            .stage_check(project, task, attempt.n)?
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        if marker
            .as_ref()
            .and_then(|marker| marker["feature"].as_str())
            != Some(feature)
        {
            continue;
        }
        let job = tx
            .get_meta(&direction_key(project, task, attempt.n))?
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        let sha = job.as_ref().and_then(|job| {
            job["checked_sha"]
                .as_str()
                .or_else(|| job["sha"].as_str())
                .map(str::to_string)
        });
        let seat = job
            .as_ref()
            .and_then(|job| job["seat"].as_str())
            .map(str::to_string);
        let mut findings = Vec::new();
        for result in tx.direction_results_of_attempt(project, task, attempt.n)? {
            let meta = result
                .meta
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
            if !meta.as_ref().is_some_and(|meta| meta["direction"] == true) {
                continue;
            }
            if let Some(sha) = sha.as_deref() {
                if meta.as_ref().and_then(|meta| meta["sha"].as_str()) != Some(sha) {
                    continue;
                }
            }
            if let Some(seat) = seat.as_deref() {
                if result.sender != seat {
                    continue;
                }
            }
            let body = result.body.trim();
            if !body.is_empty() {
                findings.push(body.to_string());
            }
        }
        checked = Some((attempt.n, findings));
    }
    Ok(checked)
}

/// T-652: whether a seat's `feature_seat` stamp belongs to a feature still
/// live — one whose carrier has not finished. A stamp left by a feature whose
/// integration task is done (or whose carrier row is gone) is history: the seat
/// is free for another feature's first light check.
fn seat_held_by_live_feature(store: &mut Store, project: &str, seat: &str) -> GearResult<bool> {
    store.read(|tx| {
        let Some(feature) = tx.feature_seat(project, seat)? else {
            return Ok(false);
        };
        let Some(carrier) = tx.feature_carrier(project, &feature)? else {
            return Ok(true);
        };
        Ok(match tx.get_task(project, &carrier)? {
            Some(task) => !task.state.is_terminal(),
            None => false,
        })
    })
}

/// T-590: the seat recorded as a feature's reviewer, while it still exists and
/// has not retired. A retired seat falls back to a new one, which is recorded
/// in its place.
fn feature_reviewer_seat(
    store: &mut Store,
    project: &str,
    feature: &str,
) -> GearResult<Option<SeatRow>> {
    store.read(|tx| {
        let Some(id) = tx.feature_reviewer(project, feature)? else {
            return Ok(None);
        };
        Ok(tx
            .get_seat(&id)?
            .filter(|seat| seat.state != SeatState::Retired))
    })
}

/// T-590: whether the feature's reviewer seat can take `task` now. A seat that
/// is busy — it works another job, waits for its agent, is parked, or holds
/// another reservation — is waited for, never skipped (as T-480's
/// `rework_seat_free` waits for a rework's seat). A `Starting` seat with this
/// very job reserved is its own start in flight: the next tick goes on with
/// it.
fn feature_seat_free(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    seat: &SeatRow,
    task: &str,
) -> GearResult<bool> {
    let pending = store
        .read(|tx| tx.get_meta(&pending_review_key(&seat.id)))?
        .filter(|value| !value.is_empty());
    match seat.state {
        SeatState::Retired => Ok(false),
        SeatState::Queued | SeatState::Starting => Ok(pending.as_deref() == Some(task)),
        SeatState::Standby | SeatState::Released => {
            if pending.is_some_and(|value| value != task) {
                return Ok(false);
            }
            if !agent_idle(store, herdr, seat)? {
                return Ok(false);
            }
            if seat.state == SeatState::Standby && !last_job_recorded(store, project, seat)? {
                return Ok(false);
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// A seat that finished its last job and holds no live one: a warm worktree
/// with its build cache waiting for the next review (17 §8a).
///
/// T-455 (F-215): a warm seat is free only when its agent is idle and its last
/// job's verdict or direction result is recorded. Until then the next job
/// waits or takes another seat, so a review that still runs never has its
/// worktree switched under it. A released seat has no agent and its job is
/// over (the release rules decided that): it is free as it was.
fn free_seat(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    task: &str,
    kind: &str,
) -> GearResult<Option<SeatRow>> {
    let ordered = store.read(|tx| {
        let mut seats = Vec::new();
        for seat in tx.seats_of_project(project)? {
            let compatible = seat.state != SeatState::Standby
                || tx
                    .get_binding(&seat.id, seat.generation)?
                    .is_some_and(|binding| {
                        binding.kind == kind && binding.status == BindingStatus::Active
                    });
            if compatible
                && tx
                    .get_meta(&pending_review_key(&seat.id))?
                    .is_none_or(|v| v.is_empty())
            {
                seats.push(seat);
            }
        }
        // A warm start cut short (its agent was not up yet when a hand-in
        // came, and a waiting hand-in stops the warm starts) is free too: the
        // job carries the start on (toylocal M2: the seat stayed `Starting`
        // with no task and held the only slot, so no review ever started).
        let available = |seat: &&SeatRow| {
            seat.role == SeatRole::Temp
                && (matches!(seat.state, SeatState::Standby | SeatState::Released)
                    || (seat.state == SeatState::Starting && seat.task_id.is_none()))
                && seat.name.starts_with("review-")
        };
        let mut ordered: Vec<SeatRow> = Vec::new();
        // V1: prefer the seat of this task's earlier review on the same CLI.
        for round in tx.rounds_of_task(project, task)?.into_iter().rev() {
            if round.role == "review" && round.cli == kind {
                if let Some(seat) = seats
                    .iter()
                    .filter(available)
                    .find(|seat| seat.id == round.seat)
                {
                    if !ordered.iter().any(|seen| seen.id == seat.id) {
                        ordered.push(seat.clone());
                    }
                }
            }
        }
        // V2: a live standby seat before a released seat.
        for seat in seats
            .iter()
            .filter(available)
            .filter(|seat| seat.state == SeatState::Standby)
        {
            if !ordered.iter().any(|seen| seen.id == seat.id) {
                ordered.push(seat.clone());
            }
        }
        for seat in seats
            .iter()
            .filter(available)
            .filter(|seat| matches!(seat.state, SeatState::Starting | SeatState::Released))
        {
            if !ordered.iter().any(|seen| seen.id == seat.id) {
                ordered.push(seat.clone());
            }
        }
        Ok(ordered)
    })?;
    for seat in ordered {
        if !agent_idle(store, herdr, &seat)? {
            continue;
        }
        if seat.state == SeatState::Standby && !last_job_recorded(store, project, &seat)? {
            continue;
        }
        return Ok(Some(seat));
    }
    Ok(None)
}

/// Whether the seat's agent is idle: a seat takes the next job only once its
/// agent ended its turn (T-455, F-215).
///
/// A pane that cannot be read is not known idle (design/08): the next job
/// waits or takes another seat rather than switch the tree under an agent that
/// may still work. A seat whose binding is void has no pane of its own: it is
/// idle.
fn agent_idle(store: &mut Store, herdr: &mut dyn HerdrAct, seat: &SeatRow) -> GearResult<bool> {
    let binding = store.read(|tx| tx.get_binding(&seat.id, seat.generation))?;
    let Some(binding) = binding.filter(|binding| binding.status != BindingStatus::Void) else {
        return Ok(true);
    };
    match herdr.agent_get(&binding.pane_id) {
        Ok(None) => Ok(true),
        Ok(Some(info)) => Ok(matches!(
            info.agent_status,
            gear_herdr::AgentStatus::Idle | gear_herdr::AgentStatus::Done
        )),
        Err(_) => Ok(false),
    }
}

/// Whether the seat handed in the job its last packet named: the review
/// verdict of that attempt, or the direction result of that check, is
/// recorded (T-455). A seat that never got a packet has no job to wait for.
fn last_job_recorded(store: &mut Store, project: &str, seat: &SeatRow) -> GearResult<bool> {
    store.read(|tx| {
        let Some(op) = tx.last_op(&seat.id, OpKind::Deliver)? else {
            return Ok(true);
        };
        let (Some(task), Some(attempt)) = (op.task.clone(), op.attempt) else {
            return Ok(true);
        };
        // The seat's own latest round of that attempt says which kind of job
        // it was: a direction check reports a direction result, a review a
        // verdict.
        let latest = tx
            .rounds_of_task(project, &task)?
            .into_iter()
            .filter(|round| round.seat == seat.id && round.attempt == attempt)
            .max_by_key(|round| round.start_at);
        // A direction job that opened no round on this seat is still a
        // direction job: its packet says so.
        let direction = match &latest {
            Some(round) => round.role == "direction",
            None => op.payload["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("Direction check of ")),
        };
        if direction {
            let job = tx
                .get_meta(&direction_key(project, &task, attempt))?
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
            // The check this seat ran is the job record only while the record
            // still names this seat: a later check of the same attempt (a new
            // candidate) on another seat rewrites the record, and this seat's
            // own result then answers for its own job.
            let own_job = job
                .as_ref()
                .is_some_and(|job| job["seat"].as_str().is_none_or(|owner| owner == seat.id));
            let sha = job.as_ref().filter(|_| own_job).and_then(|job| {
                job["checked_sha"]
                    .as_str()
                    .or_else(|| job["sha"].as_str())
                    .map(str::to_string)
            });
            let recorded = tx
                .direction_results_of_attempt(project, &task, attempt)?
                .iter()
                .any(|message| {
                    if message.sender != seat.id || message.sender_gen != seat.generation {
                        return false;
                    }
                    let Some(sha) = sha.as_deref() else {
                        return true;
                    };
                    message
                        .meta
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                        .is_some_and(|meta| meta["direction"] == true && meta["sha"] == sha)
                });
            if recorded {
                return Ok(true);
            }
            // A check the engine closed without a result (T-258) is a
            // recorded ending too: its seat was told the check is closed
            // (T-444), and the seat comes free with it.
            return Ok(job.as_ref().is_some_and(|job| {
                job["checked_sha"].is_string()
                    && job["state"]
                        .as_str()
                        .is_none_or(|state| state != "running" && state != "starting")
            }));
        }
        // A feature member's stage check ends with its marker (Lawrence M2:
        // review-3's stage check of T-66 was done, T-66 was accepted at
        // hand-in with no review verdict, and the seat stayed "busy", so the
        // feature's integration task T-96 was never reviewed).
        let stage_done = tx
            .stage_check(project, &task, attempt)?
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .is_some_and(|marker| {
                marker["state"]
                    .as_str()
                    .is_some_and(|state| state != "running" && state != "starting")
            });
        if stage_done {
            return Ok(true);
        }
        // A verdict on that attempt ends the job, whoever recorded it: a
        // direction check whose round was never written, or a review another
        // seat finished, must not hold this seat forever.
        Ok(tx.get_review_verdict(project, &task, attempt)?.is_some())
    })
}

pub trait ReviewGit: std::fmt::Debug + Send + Sync {
    fn run(&self, path: &str, args: &[&str]) -> Result<String, String>;
}

#[derive(Debug)]
pub struct RealReviewGit;
impl ReviewGit for RealReviewGit {
    fn run(&self, path: &str, args: &[&str]) -> Result<String, String> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .output()
            .map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

#[cfg(test)]
thread_local! {
    static REVIEW_GIT_FAKE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REVIEW_GIT_CALLS: std::cell::RefCell<Vec<(String, Vec<String>)>> = const { std::cell::RefCell::new(Vec::new()) };
    static REVIEW_GIT_FAIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Fail only the calls in the worktrees whose path contains this text
    /// (T-425): the incident's one broken worktree, not every seat's.
    static REVIEW_GIT_FAIL_ON: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    /// What a failing call reports (T-561): a remote's own words make the
    /// failure an outage, not a broken worktree.
    static REVIEW_GIT_FAIL_TEXT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
#[derive(Debug)]
struct FakeReviewGit;
#[cfg(test)]
impl ReviewGit for FakeReviewGit {
    fn run(&self, path: &str, args: &[&str]) -> Result<String, String> {
        REVIEW_GIT_CALLS.with(|calls| {
            calls
                .borrow_mut()
                .push((path.into(), args.iter().map(|s| (*s).into()).collect()))
        });
        let only = REVIEW_GIT_FAIL_ON.with(|on| on.borrow().clone());
        if REVIEW_GIT_FAIL.with(|fail| fail.get()) || only.is_some_and(|only| path.contains(&only))
        {
            Err(REVIEW_GIT_FAIL_TEXT
                .with(|text| text.borrow().clone())
                .unwrap_or_else(|| "injected git failure".into()))
        } else {
            Ok(String::new())
        }
    }
}

/// Run git without sending shell text to a reviewer pane.
pub(crate) fn review_git(git: &dyn ReviewGit, path: &str, args: &[&str]) -> Result<String, String> {
    #[cfg(test)]
    if REVIEW_GIT_FAKE.with(|fake| fake.get()) {
        return FakeReviewGit.run(path, args);
    }
    git.run(path, args)
}

/// The tips of the repositories one step read this tick (T-386), by path: the
/// step runs one `for-each-ref` per repository, however many tasks or lanes it
/// serves.
pub(crate) type RepoTips =
    std::collections::HashMap<String, std::collections::HashMap<String, (String, Ts)>>;

/// `repo`'s branch tips among the repositories a step has read (T-386): the
/// `git for-each-ref` below runs once per repository and tick, and every later
/// question about that repository is answered from the map.
pub(crate) fn repo_tips<'a>(
    tips: &'a mut RepoTips,
    cfg: &EngineCfg,
    repo: &str,
    remote: &gear_app::origin::Origin,
) -> &'a std::collections::HashMap<String, (String, Ts)> {
    tips.entry(repo.to_string())
        .or_insert_with(|| branch_tips(cfg, repo, remote))
}

/// The tip of every remote branch of `repo`, in one `git for-each-ref` per
/// repository and tick (T-386): the sha and the commit time of
/// `refs/remotes/<remote>/<branch>` (`refs/heads/<branch>` in local mode),
/// keyed by `<branch>`. It replaces the `rev-parse` per started attempt and
/// the `git log -1` per lane.
///
/// A read that fails is an empty map: a caller keeps its behaviour on a branch
/// it cannot read.
pub(crate) fn branch_tips(
    cfg: &EngineCfg,
    repo: &str,
    remote: &gear_app::origin::Origin,
) -> std::collections::HashMap<String, (String, Ts)> {
    let mut tips = std::collections::HashMap::new();
    let format = "--format=%(refname:short) %(objectname) %(committerdate:unix)";
    let Ok(listing) = review_git(
        cfg.review_git.as_ref(),
        repo,
        &["for-each-ref", format, &remote.ref_prefix()],
    ) else {
        return tips;
    };
    let prefix = remote.short("");
    for line in listing.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(sha), Some(at)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Ok(at) = at.parse::<Ts>() else { continue };
        // `refname:short` names a remote branch as `<remote>/<branch>` (a
        // local one as `<branch>`); the callers name the branch alone.
        let Some(branch) = name.strip_prefix(prefix.as_str()) else {
            continue;
        };
        tips.insert(branch.to_string(), (sha.to_string(), at));
    }
    tips
}

/// Preserve uncommitted evidence and tell the captain where it went.
fn stash_review_tree(
    git: &dyn ReviewGit,
    store: &mut Store,
    project: &str,
    path: &str,
    task: &str,
    attempt: i64,
    now: Ts,
) -> GearResult<()> {
    let git_error =
        |e| GearError::new(ErrorCode::BadFormat, format!("review worktree {path}: {e}"));
    if review_git(git, path, &["status", "--porcelain"])
        .map_err(git_error)?
        .is_empty()
    {
        return Ok(());
    }
    let label = format!("gear: before review of {task} attempt {attempt}");
    review_git(
        git,
        path,
        &["stash", "push", "--include-untracked", "-m", &label],
    )
    .map_err(git_error)?;
    let stash = review_git(git, path, &["stash", "list", "-1", "--format=%gd %H %gs"])
        .map_err(git_error)?;
    store.write(|tx| {
        if let Some(captain) = tx.captain_of(project)? {
            tx.insert_message(&NewMessage {
                meta: None,
                project: project.into(),
                thread: format!("review-stash:{task}:{attempt}"),
                task: Some(task.into()),
                attempt: Some(attempt),
                sender: "engine".into(),
                sender_gen: 0,
                recipient: captain.id,
                kind: MsgKind::System,
                urgent: false,
                body: format!("Preserved changes in {path}: {}", stash.trim()),
                reply_to: None,
                needs_ack: false,
                state: MsgState::Open,
                created: now,
            })?;
        }
        Ok(())
    })
}

/// Prepare a checkout; a live reviewer on an unfinished job keeps its branch.
#[allow(clippy::too_many_arguments)]
fn prepare_review_tree(
    git: &dyn ReviewGit,
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    repo: &str,
    path: &str,
    remote: &Origin,
    branch: &str,
    task: &ReviewTask,
    direction: bool,
    now: Ts,
) -> GearResult<bool> {
    let git_error =
        |e| GearError::new(ErrorCode::BadFormat, format!("review checkout {path}: {e}"));
    let same_path = |a: &str, b: &str| {
        a == b
            || std::fs::canonicalize(a)
                .ok()
                .zip(std::fs::canonicalize(b).ok())
                .is_some_and(|(a, b)| a == b)
    };
    // T-425: a warm worktree may still hold a half-done merge that an
    // interrupted job left behind, and git refuses the stash and the checkout
    // in it ("could not write index"). `merge --abort` clears the merge, then
    // `reset --hard` clears what is left — both **before** the stash, because
    // an abort can fail when a cleanly merged file was edited again ("Entry 'b'
    // not uptodate") and the fallible stash would then return before the reset
    // (F2 of the review). Both are ignored: no merge in progress is no error.
    let _ = review_git(git, path, &["merge", "--abort"]);
    let _ = review_git(git, path, &["reset", "--hard"]);
    stash_review_tree(git, store, project, path, &task.task, task.attempt, now)?;
    let listing = review_git(git, repo, &["worktree", "list", "--porcelain"]).map_err(git_error)?;
    for entry in listing.split("\n\n") {
        let mut lines = entry.lines();
        let Some(holder) = lines.next().and_then(|line| line.strip_prefix("worktree ")) else {
            continue;
        };
        if same_path(holder, path)
            || !lines.any(|line| line == format!("branch refs/heads/{branch}"))
        {
            continue;
        }
        let seats = store.read(|tx| tx.seats_of_project(project))?;
        for seat in seats.into_iter().filter(|s| s.role == SeatRole::Temp) {
            let recorded = store.read(|tx| tx.get_meta(&repo_path_key(&seat.id, repo)))?;
            if !recorded
                .as_deref()
                .is_some_and(|recorded| same_path(recorded, holder))
            {
                continue;
            }
            let job_active = store.read(|tx| {
                let pending = tx.get_meta(&pending_review_key(&seat.id))?;
                Ok(
                    match pending
                        .as_deref()
                        .filter(|id| !id.is_empty())
                        .or(seat.task_id.as_deref())
                    {
                        Some(id) => {
                            let verifying = tx
                                .get_task(project, id)?
                                .is_some_and(|t| t.state == TaskState::Verifying);
                            let attempt = tx.attempts_of_task(project, id)?.into_iter().last();
                            verifying
                                && match attempt {
                                    Some(a) => tx.get_review_verdict(project, id, a.n)?.is_none(),
                                    None => false,
                                }
                        }
                        None => false,
                    },
                )
            })?;
            if job_active {
                let binding = store.read(|tx| tx.get_binding(&seat.id, seat.generation))?;
                if let Some(binding) = binding {
                    // An unreadable agent is not evidence that it is gone.
                    if !matches!(herdr.agent_get(&binding.pane_id), Ok(None)) {
                        return Ok(false);
                    }
                }
            }
        }
        stash_review_tree(git, store, project, holder, &task.task, task.attempt, now)?;
        review_git(git, holder, &["checkout", "--detach"]).map_err(git_error)?;
    }
    // Local mode: the candidate is a commit of this repository already.
    if let Some(remote) = remote.name() {
        review_git(git, path, &["fetch", remote]).map_err(git_error)?;
    }
    review_git(
        git,
        path,
        &["checkout", "-f", "-B", branch, &task.candidate],
    )
    .map_err(git_error)?;
    // T-558: the review branch stays local — the reviewer works on it inside
    // its own worktree (git refuses one branch in two worktrees, and the lane's
    // worktree may hold the task branch), and pushes its review commit onto the
    // TASK branch. So no branch of the review's own is created on the remote
    // any more; `prepare_review_tree` only cuts the local one at the candidate.
    let _ = (remote, direction);
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn prepare_seat_tree(
    git: &dyn ReviewGit,
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
    repo: &str,
    path: &str,
    remote: &Origin,
    branch: &str,
    task: &ReviewTask,
    direction: bool,
    now: Ts,
) -> GearResult<bool> {
    let key = format!("engine.review_tree.{}", seat.id);
    let job = format!(
        "{}:{}:{}:{}:{}",
        task.task, task.attempt, task.candidate, repo, branch
    );
    if store.read(|tx| tx.get_meta(&key))?.as_deref() == Some(job.as_str()) {
        return Ok(true);
    }
    match prepare_review_tree(
        git,
        store,
        herdr,
        &seat.project,
        repo,
        path,
        remote,
        branch,
        task,
        direction,
        now,
    ) {
        Ok(true) => {}
        Ok(false) => return Ok(false),
        Err(error) => {
            // T-561: a remote that cannot be reached says nothing about the
            // worktree. The failure is not counted, the attempt is not stuck,
            // the seat is not retired: the next tick tries again, and the
            // captain hears of it only when it has lasted half an hour.
            if remote_failed(&error.detail) {
                return note_remote_outage(store, seat, path, &error.detail, now).map(|()| false);
            }
            // T-425: the failure is counted on the **seat**, not on the task:
            // a worktree that cannot check out fails every job it is given,
            // and the hand-in must go on to another seat.
            let fails = checkout_fails_key(&seat.id);
            let used = store.write(|tx| {
                let used = tx
                    .get_meta(&fails)?
                    .and_then(|n| n.parse::<u32>().ok())
                    .unwrap_or(0)
                    + 1;
                tx.set_meta(&fails, &used.to_string())?;
                Ok(used)
            })?;
            let reason = format!("review checkout in {path} failed: {}", error.detail);
            // The attempt is stuck only when the candidate itself cannot be
            // checked out: two **different** seats failed on it (T-425).
            let seats = store.write(|tx| {
                let key = checkout_failed_seats_key(&seat.project, &task.task, task.attempt);
                let mut seats: Vec<String> = tx
                    .get_meta(&key)?
                    .unwrap_or_default()
                    .split(',')
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .collect();
                if !seats.iter().any(|id| id == &seat.id) {
                    seats.push(seat.id.clone());
                    tx.set_meta(&key, &seats.join(","))?;
                }
                Ok(seats)
            })?;
            if seats.len() >= 2 {
                mark_checkout_stuck(store, &seat.project, &task.task, task.attempt, &reason)?;
                tell_captain(store, &seat.project, task, &reason, now)?;
                // F1 of the T-425 review: a stuck attempt is skipped on every
                // later tick, so this seat would never reach its third failure
                // — end its assignment here, or a warm seat keeps it forever.
                end_stuck_seat_assignment(store, herdr, seat, now)?;
            }
            // The third failure on one seat is the worktree's, not the task's:
            // the seat leaves the pool and the captain removes the worktree.
            if used >= 3 {
                retire_checkout_seat(store, herdr, seat, path, &error.detail, now)?;
            }
            return Ok(false);
        }
    }
    store.write(|tx| {
        tx.set_meta(&branch_key(&seat.id, repo), branch)?;
        tx.set_meta(&key, &job)?;
        // A checkout that lands clears the seat's failures: the count is of
        // failures in a row, not of a seat's whole life.
        tx.set_meta(&checkout_fails_key(&seat.id), "")?;
        // A remote that is back clears its outage (T-561).
        tx.set_meta(&remote_outage_key(&seat.id), "")
    })?;
    Ok(true)
}

/// The git errors that mean "the remote could not be reached" (T-561): the
/// transport words `merge.rs` treats as unreachable, plus the connection and
/// timeout failures an SSH or HTTPS transport reports.
const REMOTE_WORDS: &[&str] = &[
    "fetch remote failed: ",
    "Permission denied (publickey)",
    "Could not read from remote repository",
    "Could not resolve host",
    "Connection refused",
    "Connection timed out",
    "Connection closed by",
    "Operation timed out",
    "Network is unreachable",
    "ssh: connect to host",
    "kex_exchange_identification",
];

/// Whether a checkout failed only because the remote could not be reached
/// (T-561): the worktree is sound, so nothing about it is counted.
fn remote_failed(detail: &str) -> bool {
    REMOTE_WORDS.iter().any(|word| detail.contains(word))
}

fn remote_outage_key(seat: &str) -> String {
    format!("engine.review_remote_outage.{seat}")
}

fn remote_outage_told_key(seat: &str) -> String {
    format!("engine.review_remote_outage_told.{seat}")
}

/// How long a remote outage may last before the captain hears of it (T-561).
const REMOTE_OUTAGE_S: i64 = 30 * 60;

/// Record a checkout that failed on the remote, and tell the captain once when
/// the outage has lasted half an hour (T-561). A short outage is retried on the
/// next tick in silence: at 04:36 a GitHub SSH refusal retired a sound seat,
/// and nothing on the screen said the worktree was fine.
fn note_remote_outage(
    store: &mut Store,
    seat: &SeatRow,
    path: &str,
    error: &str,
    now: Ts,
) -> GearResult<()> {
    let key = remote_outage_key(&seat.id);
    store.write(|tx| {
        if tx.get_meta(&key)?.is_none_or(|seen| seen.trim().is_empty()) {
            tx.set_meta(&key, &now.to_string())?;
        }
        Ok(())
    })?;
    let Some(first) = store
        .read(|tx| tx.get_meta(&key))?
        .and_then(|seen| seen.parse::<i64>().ok())
    else {
        return Ok(());
    };
    if now - first < REMOTE_OUTAGE_S {
        return Ok(());
    }
    store.write(|tx| {
        let told = remote_outage_told_key(&seat.id);
        if tx.get_meta(&told)?.is_some() {
            return Ok(());
        }
        let Some(captain) = tx.captain_of(&seat.project)? else {
            return Ok(());
        };
        tx.insert_message(&NewMessage {
            meta: None,
            project: seat.project.clone(),
            thread: format!("review-remote:{}", seat.id),
            task: None,
            attempt: None,
            sender: "engine".into(),
            sender_gen: 0,
            recipient: captain.id,
            kind: MsgKind::System,
            urgent: false,
            body: format!(
                "reviewer {} could not reach the remote for {} min, so its worktree {path} \
                 has not been checked out: {error}. The worktree is not broken and the seat \
                 stays in the pool; the checkout is retried on every tick.",
                seat.id,
                (now - first) / 60
            ),
            reply_to: None,
            needs_ack: false,
            state: MsgState::Info,
            created: now,
        })?;
        tx.set_meta(&told, &now.to_string())
    })
}

/// Whether the project may add a seat: fewer seats exist than the quota allows,
/// and fewer live reviewer agents than the quota allows (T-561). The second
/// count is Herdr's: a seat the store calls `Released` whose agent still runs
/// is a reviewer the user sees, so a start waits for it.
fn seats_free_for_new(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    quota: i64,
) -> GearResult<bool> {
    let seats = store.read(|tx| {
        Ok(tx
            .seats_of_project(project)?
            .into_iter()
            .filter(|seat| seat.role == SeatRole::Temp && seat.state != SeatState::Retired)
            .count() as i64)
    })?;
    if seats >= quota {
        return Ok(false);
    }
    let live = crate::names::live_of_role(store, herdr, project, SeatRole::Temp, None);
    Ok((live.len() as i64) < quota)
}

/// Bind a free seat to the new job. The seat keeps its worktree and its
/// cache; only the job it serves changes. The seat's profile follows the CLI
/// that runs the review's model (T-35).
///
/// T-455 (T-283): a job whose binding the seat loses is told at once — it
/// stops and ends its turn, instead of judging the old candidate and failing
/// its hand-in with NO_TARGET.
fn take_seat(
    store: &mut Store,
    seat: &SeatRow,
    task: &str,
    attempt: i64,
    profile: &str,
    now: Ts,
) -> GearResult<SeatRow> {
    store.write(|tx| {
        // The job the seat holds now (its binding): the one that loses it
        // when the new job takes the seat. Its attempt is the one the seat's
        // last packet named.
        let old = seat.task_id.clone().filter(|value| !value.is_empty());
        let old_attempt = match old.as_deref() {
            Some(old) => tx
                .last_op(&seat.id, OpKind::Deliver)?
                .filter(|op| op.task.as_deref() == Some(old))
                .and_then(|op| op.attempt),
            None => None,
        };
        tx.set_meta(&pending_review_key(&seat.id), task)?;
        tx.clear_seat_task(&seat.id)?;
        tx.set_seat_profile(&seat.id, profile)?;
        if let Some(old) = old.filter(|old| {
            old != task || old_attempt.is_some_and(|attempted| attempted != attempt)
        }) {
            let body = match old_attempt {
                Some(attempted) if old == task => format!(
                    "The seat is bound to a new job: {task} attempt {attempt}. Stop the review of {old} attempt {attempted}; end your turn."
                ),
                Some(attempted) => format!(
                    "The seat is bound to a new job: {task} attempt {attempt}. Stop working on {old} attempt {attempted}; end your turn."
                ),
                None => format!(
                    "The seat is bound to a new job: {task} attempt {attempt}. Stop working on {old}; end your turn."
                ),
            };
            tx.insert_message(&NewMessage {
                meta: None,
                project: seat.project.clone(),
                thread: format!("review:{old}:{}", old_attempt.unwrap_or_default()),
                task: Some(old.clone()),
                attempt: old_attempt,
                sender: "engine".into(),
                sender_gen: 0,
                recipient: seat.id.clone(),
                kind: MsgKind::Instruction,
                urgent: false,
                body,
                reply_to: None,
                needs_ack: false,
                state: MsgState::Open,
                created: now,
            })?;
        }
        Ok(())
    })?;
    let mut reserved = seat.clone();
    reserved.task_id = None;
    Ok(reserved)
}

pub(crate) fn pending_review_key(seat: &str) -> String {
    format!("engine.review_pending.{seat}")
}

pub(crate) fn review_model_key(seat: &str) -> String {
    format!("engine.review_model_entry.{seat}")
}

fn review_model_entry(kind: &str, entry: Option<&ModelEntry>) -> String {
    serde_json::json!({ "cli": kind, "model": entry.map(ModelEntry::model), "args": entry.map(ModelEntry::args).unwrap_or(&[]) }).to_string()
}

/// Create the temp seat bound to `task`: one transaction, so two ticks cannot
/// create two seats for the same task.
///
/// The seat is created `Queued` — a temp worker that waits for a slot
/// (design/10: QUEUED happens only when the quota is exhausted) — and bound
/// to the task for life, so the reviewer of that task is found again.
fn create_temp_seat(
    store: &mut Store,
    project: &str,
    task: &str,
    profile: &str,
    now: Ts,
) -> GearResult<SeatRow> {
    store.write(|tx| {
        let name = next_temp_name(tx, project)?;
        let id = format!("{project}:{name}");
        let seat = SeatRow {
            id: id.clone(),
            project: project.to_string(),
            role: SeatRole::Temp,
            name,
            profile: profile.to_string(),
            generation: 0,
            state: SeatState::Queued,
            state_since: now,
            state_reason: Some("waiting for a review".to_string()),
            task_id: None,
        };
        tx.insert_seat(&seat)?;
        tx.set_meta(&pending_review_key(&id), task)?;
        Ok(seat)
    })
}

/// The next free seat name: `review-1`, `review-2`, … (a warm review seat,
/// conventions 17 §8a).
fn next_temp_name(tx: &Tx<'_>, project: &str) -> GearResult<String> {
    let seats = tx.seats_of_project(project)?;
    let mut n = 1;
    loop {
        let name = format!("review-{n}");
        if !seats.iter().any(|seat| seat.name == name) {
            return Ok(name);
        }
        n += 1;
        if n > 1000 {
            return Err(GearError::new(
                ErrorCode::BadFormat,
                format!("project {project} has too many temp seats"),
            ));
        }
    }
}

/// Whether a temp slot is free: the seats that occupy the quota are the ones
/// with a live agent or starting — `Active`, `Standby`, `Starting` and
/// `Releasing` (design §3.6, the captain's decision of M-2603). A `Released`
/// seat holds no slot, and a parked (`Unknown`) one holds its slot only while
/// Herdr shows an agent in its pane (B02-04: a parked reviewer is a reviewer
/// a human has to look at).
fn has_free_slot(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    quota: i64,
    except: Option<&str>,
) -> GearResult<bool> {
    let seats = store.read(|tx| tx.seats_of_project(project))?;
    let mut occupying = 0;
    for seat in seats {
        if seat.role != SeatRole::Temp {
            continue;
        }
        if occupies_quota(seat.state) {
            occupying += 1;
            continue;
        }
        if seat.state == SeatState::Unknown && shows_an_agent(store, herdr, &seat)? {
            occupying += 1;
        }
    }
    // T-561: the seats are not the whole count. A reviewer whose seat says
    // `Released` but whose agent is still in a pane holds a slot the user sees
    // (the seat that is being started itself does not add one).
    let live = crate::names::live_of_role(store, herdr, project, SeatRole::Temp, except);
    Ok(occupying < quota && (live.len() as i64) < quota)
}

/// Whether Herdr shows an agent in the seat's pane: a parked (`Unknown`)
/// seat holds a temp slot only while its agent is there (design §3.6).
///
/// A pane that cannot be read is not an absence: the seat keeps its slot
/// (design/08).
pub(crate) fn shows_an_agent(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
) -> GearResult<bool> {
    let Some(binding) = store.read(|tx| tx.get_binding(&seat.id, seat.generation))? else {
        return Ok(false);
    };
    match herdr.agent_get(&binding.pane_id) {
        Ok(Some(_)) => Ok(true),
        Ok(None) => Ok(false),
        Err(_) => Ok(true),
    }
}

/// The states in which a temp seat occupies the quota (design §3.6): a live
/// agent (`Active`, `Standby`), one that is starting, and one on its way out
/// (`Releasing` — its agent is still leaving).
pub(crate) fn occupies_quota(state: SeatState) -> bool {
    matches!(
        state,
        SeatState::Active | SeatState::Standby | SeatState::Starting | SeatState::Releasing
    )
}

/// The outcome of one reviewer start.
enum Started {
    /// The agent is up; the review packet was delivered.
    Yes,
    /// The agent is not up: either a step to retry on the next tick (a pane
    /// that is still starting) or a seat that was parked for a human — its
    /// state says which.
    NotYet,
}

/// Start a reviewer in `Standby` with no job (T-630): the pane, the
/// environment and the agent of `start_reviewer`, without the job's branch and
/// packet. The seat's worktree is opened or created on its seat branch at the
/// integration branch, so the next review finds a warm seat.
fn start_standby_reviewer(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    config: &ProjectConfig,
    seat: &SeatRow,
    entry: Option<&ModelEntry>,
    kind: &str,
    profile: &Profile,
    now: Ts,
) -> GearResult<Started> {
    let repo = config.root_repo();
    let seat_branch = gear_model::branch::expand_seat(
        &config.conventions.seat_branch,
        &config.project.id,
        &seat.name,
        &store.read(|tx| gear_app::plan::current_voyage(tx, &config.project.id))?,
    );
    let seat_label = worktree_label(config, &seat.name, &repo);
    let label = agent_name(config, &seat.name);
    let model = entry.map(ModelEntry::model);

    // 1. the pane: the seat's, from its binding, else the seat's worktree —
    //    opened, or created once at the integration branch.
    let binding = store.read(|tx| tx.get_binding(&seat.id, seat.generation))?;
    let live = binding
        .as_ref()
        .filter(|binding| binding.status != BindingStatus::Void);
    let pane = match live.map(|binding| binding.pane_id.clone()) {
        Some(pane) => pane,
        None => {
            let by_path = match worktree_in(store, &seat.id, &repo, &config.root_repo().path)? {
                Some(path) => herdr.worktree_open_path(&repo.path, &path, &seat_label),
                None => Outcome::Refused {
                    code: "worktree_not_found".into(),
                    message: String::new(),
                },
            };
            let opened = match by_path {
                Outcome::Refused { code, .. } if code == "worktree_not_found" => {
                    herdr.worktree_open(&repo.path, &seat_branch, &seat_label)
                }
                other => other,
            };
            let worktree = match opened {
                Outcome::Ok(worktree) => worktree,
                Outcome::Refused { code, .. } if code == "worktree_not_found" => {
                    // T-622: a missing integration branch is cut from the release
                    // branch before the worktree.
                    if let Err(reason) = crate::onboard::ensure_integration(
                        store,
                        &config.project.id,
                        config,
                        &repo,
                        now,
                    ) {
                        park(store, &seat.id, &reason, now)?;
                        return Ok(Started::NotYet);
                    }
                    match herdr.worktree_create(
                        &repo.path,
                        &seat_branch,
                        &repo.integration,
                        &seat_label,
                    ) {
                        Outcome::Ok(worktree) => worktree,
                        other => {
                            park(
                                store,
                                &seat.id,
                                &step_failure("worktree_create", &other),
                                now,
                            )?;
                            return Ok(Started::NotYet);
                        }
                    }
                }
                Outcome::Uncertain { .. } => return Ok(Started::NotYet),
                other => {
                    park(store, &seat.id, &step_failure("worktree_open", &other), now)?;
                    return Ok(Started::NotYet);
                }
            };
            if let Err(reason) = crate::onboard::check_worktree(
                store,
                &seat.project,
                &seat.name,
                &repo.path,
                &worktree.path,
                now,
            ) {
                park(store, &seat.id, &reason, now)?;
                return Ok(Started::NotYet);
            }
            if let Err(reason) =
                crate::onboard::forget_gear_hooks(std::path::Path::new(&worktree.path))
            {
                park(store, &seat.id, &format!("old hook: {reason}"), now)?;
                return Ok(Started::NotYet);
            }
            store.write(|tx| {
                if let Some(previous) = tx.get_meta(&path_key(&seat.id))? {
                    let previous_repo = tx
                        .get_meta(&repo_key(&seat.id))?
                        .unwrap_or_else(|| config.root_repo().path);
                    tx.set_meta(&repo_path_key(&seat.id, &previous_repo), &previous)?;
                }
                tx.set_meta(&repo_path_key(&seat.id, &repo.path), &worktree.path)?;
                tx.set_meta(&path_key(&seat.id), &worktree.path)?;
                tx.set_meta(&repo_key(&seat.id), &repo.path)
            })?;
            worktree.pane_id
        }
    };

    // 2. a new start is a new generation of the seat: the previous binding is
    //    voided and a pending one is opened on the same pane. An interrupted
    //    start keeps the pending binding it already has.
    let pending = binding
        .as_ref()
        .map(|binding| binding.status == BindingStatus::Pending)
        .unwrap_or(false);
    let generation = if pending {
        seat.generation
    } else {
        seat.generation + 1
    };
    if !pending {
        if let Err(reason) = store.write(|tx| {
            gear_app::seats::begin_onboard(tx, &seat.id, &pane, kind, now)?;
            Ok(())
        }) {
            park(
                store,
                &seat.id,
                &format!("begin_onboard: {}", reason.detail),
                now,
            )?;
            return Ok(Started::NotYet);
        }
    }

    // 3. the occupant of the pane: an agent this engine started for this very
    //    generation is adopted; any other agent is never typed into.
    let occupant = match herdr.agent_get(&pane) {
        Ok(info) => info,
        Err(error) => {
            park(store, &seat.id, &format!("agent_get: {}", error.0), now)?;
            return Ok(Started::NotYet);
        }
    };
    if occupant.as_ref().is_some_and(|agent| {
        !matches!(
            agent.agent_status,
            gear_herdr::AgentStatus::Idle | gear_herdr::AgentStatus::Done
        )
    }) {
        return Ok(Started::NotYet);
    }
    if occupant.is_some() && !recorded_start(store, &seat.id, generation, &pane, kind)? {
        park(
            store,
            &seat.id,
            "the reviewer's pane is held by another agent",
            now,
        )?;
        return Ok(Started::NotYet);
    }
    let Some(path) = worktree_path(store, &seat.id)? else {
        park(store, &seat.id, "the seat's worktree path is unknown", now)?;
        return Ok(Started::NotYet);
    };
    store.write(|tx| tx.set_meta(&crate::onboard::worktree_path_key(&seat.id), &path))?;

    if occupant.is_none() {
        // 4. the environment: the call context and the model when the CLI
        //    takes one, in the confirmed shell.
        let mut env_command = match crate::onboard::tmpdir_prefix(
            &config.conventions,
            &config.project.id,
            &seat.name,
            Some(&path),
        ) {
            Some(prefix) => format!(
                "{prefix}export GEAR_CTX={}:{}:{}; export GEAR_DB={}; {}",
                config.project.id,
                seat.name,
                generation,
                cfg.db_path,
                crate::onboard::EDITOR_ENV
            ),
            None => format!(
                "export GEAR_CTX={}:{}:{}; export GEAR_DB={}; {}",
                config.project.id,
                seat.name,
                generation,
                cfg.db_path,
                crate::onboard::EDITOR_ENV
            ),
        };
        if let Some(start) = model.and_then(|model| model_start(kind, model)) {
            if !start.env.is_empty() {
                env_command = format!("{env_command}; {}", start.env);
            }
        }
        if let Some(prefix) = crate::onboard::setup_prefix(&config.conventions) {
            env_command = format!("{prefix}{env_command}");
        }
        if !env_ready(store, herdr, &seat.id, generation, &pane, &env_command)? {
            return Ok(Started::NotYet);
        }
        record_start(store, &seat.id, generation, &pane, kind, &label)?;
        if let Some(model) = model {
            store.write(|tx| tx.set_meta(&crate::model::model_meta_key(&seat.id), model))?;
        }
    }

    let started = match occupant {
        Some(info) => {
            if !recorded_start(store, &seat.id, generation, &pane, kind)? {
                park(
                    store,
                    &seat.id,
                    "the reviewer's pane is held by another agent",
                    now,
                )?;
                return Ok(Started::NotYet);
            }
            info
        }
        None => {
            // 5. the agent's args: the profile's unattended args, the rules,
            //    the model when the CLI takes one and the chain entry's
            //    arguments.
            let mut args = reviewer_args(store, config, profile, kind, entry, "")?;
            let rules = crate::rules::arguments(
                store,
                &seat.project,
                seat.role,
                &seat.name,
                &cfg.db_path,
                profile,
                false,
            )?;
            args.splice(
                profile.unattended_args.len()..profile.unattended_args.len(),
                rules,
            );
            if kind == "opencode" {
                if let Some(model) = model.filter(|model| !model.is_empty()) {
                    match crate::opencode::start_args(
                        store,
                        herdr,
                        &seat.id,
                        generation,
                        &path,
                        config,
                        model,
                        cfg.model_list_wait_s,
                        cfg.model_list_poll_ms,
                    ) {
                        Ok(session_args) => args.extend(session_args),
                        Err(reason) => {
                            park(store, &seat.id, &reason, now)?;
                            return Ok(Started::NotYet);
                        }
                    }
                }
            }
            record_start(store, &seat.id, generation, &pane, kind, &label)?;
            if let Err(reason) = crate::trust::trust_worktree(kind, &path, now) {
                store.write(|tx| tx.set_meta(&start_key(&seat.id, generation), ""))?;
                park(store, &seat.id, &format!("trust: {reason}"), now)?;
                return Ok(Started::NotYet);
            }
            let args = gear_herdr::render_args(&args, &path);
            match herdr.agent_start(&label, kind, &pane, &args) {
                Outcome::Ok(info) => info,
                Outcome::Refused { code, .. } if code == "agent_pane_busy" => {
                    return Ok(Started::NotYet);
                }
                other => {
                    let tail = herdr.read_tail(&pane, 16).unwrap_or_default();
                    let reason = match crate::start::cli_missing(&tail, kind) {
                        Some(line) => crate::start::cli_missing_text(kind, &line),
                        None => step_failure("agent_start", &other),
                    };
                    park(store, &seat.id, &reason, now)?;
                    return Ok(Started::NotYet);
                }
            }
        }
    };

    // The chain's model before the reviewer gets any work (T-33, F5).
    if let Some(model) = model.filter(|_| kind == "opencode") {
        match crate::switch::ensure_model(store, herdr, seat, profile, config, model, now)? {
            crate::switch::ModelGate::Ready => {}
            crate::switch::ModelGate::Waiting => return Ok(Started::NotYet),
            crate::switch::ModelGate::Failed(reason) => {
                park(store, &seat.id, &reason, now)?;
                return Ok(Started::NotYet);
            }
        }
    }

    // 6. the seat is up and warm: no job, no packet. The binding becomes the
    //    seat's live one and the seat waits in `Standby` for the next review.
    let session_ref = started
        .agent_session
        .as_ref()
        .map(|session| session.value.as_str());
    store
        .write(|tx| {
            gear_app::seats::finish_onboard(tx, &seat.id, generation, session_ref, now)?;
            tx.set_meta(
                &review_model_key(&seat.id),
                &review_model_entry(kind, entry),
            )?;
            if let Some(model) = model {
                tx.set_meta(&crate::model::model_meta_key(&seat.id), model)?;
            }
            require_transition(
                SeatState::can_transition(SeatRole::Temp, SeatState::Active, SeatState::Standby),
                "seat",
                SeatState::Active.as_str(),
                SeatState::Standby.as_str(),
            )?;
            tx.set_seat_state(
                &seat.id,
                SeatState::Standby,
                Some("kept warm for the next review"),
                now,
            )
        })
        .map_err(|e| GearError::new(e.code, format!("finish_onboard: {}", e.detail)))?;
    Ok(Started::Yes)
}

/// Give the reviewer its worktree, its environment, its agent and the review
/// packet.
///
/// The worktree is the one of the branch `review/t<n>`, cut at the candidate
/// the writer handed in, so the reviewer reads the code that was handed in.
/// A fresh worktree's shell needs a few seconds: `agent_pane_busy` right
/// after `worktree_create` is not a failure, the next tick tries again.
fn start_reviewer(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    config: &ProjectConfig,
    seat: &SeatRow,
    task: &ReviewTask,
    entry: Option<&ModelEntry>,
    kind: &str,
    profile: &Profile,
    direction: bool,
    now: Ts,
) -> GearResult<Started> {
    // The repo the work is in: the repo of the lane that wrote it (T-53).
    // The reviewer's worktree, its branch and the diff the packet names all
    // belong to that repo.
    let saved = store.read(|tx| tx.get_task(&config.project.id, &task.task))?;
    let repo = saved
        .as_ref()
        .map(|row| config.repo_of_task(row))
        .unwrap_or_else(|| config.repo_of_lane(&task.lane));
    // The job's branch, and the seat's own anchor (its workspace label is
    // long-lived; the reviewer's agent carries its seat's name, T-482).
    let branch = if direction {
        gear_model::branch::direction_branch(
            &config.conventions.direction_branch,
            &config.project.id,
            &task.lane,
            &task.task,
        )
    } else {
        gear_model::branch::review_branch(
            &config.conventions.review_branch,
            &config.project.id,
            &task.lane,
            &task.task,
        )
    };
    let seat_branch = gear_model::branch::expand_seat(
        &config.conventions.seat_branch,
        &config.project.id,
        &seat.name,
        &store.read(|tx| gear_app::plan::current_voyage(tx, &config.project.id))?,
    );
    let seat_label = worktree_label(config, &seat.name, &repo);
    let label = agent_name(config, &seat.name);
    let model = entry.map(ModelEntry::model);

    // 1. the pane: the seat's, from its binding (an interrupted start or a new
    //    job on a warm seat), else the seat's worktree — opened, or created
    //    once at the integration branch.
    let binding = store.read(|tx| tx.get_binding(&seat.id, seat.generation))?;
    let live = binding
        .as_ref()
        .filter(|binding| binding.status != BindingStatus::Void);
    let pane = match live.map(|binding| binding.pane_id.clone()) {
        Some(pane) => pane,
        None => {
            // A warm seat is reopened by its path: its checkout is on the last
            // job's review branch, not on the seat's own branch. A seat keeps
            // one checkout per repo (T-53): a seat whose last worktree is in
            // another repo gets one in this repo — the checkout of another
            // repo holds none of this repo's branches — and a seat that comes
            // back to a repo it used before finds its own checkout there.
            let by_path = match worktree_in(store, &seat.id, &repo, &config.root_repo().path)? {
                Some(path) => herdr.worktree_open_path(&repo.path, &path, &seat_label),
                None => Outcome::Refused {
                    code: "worktree_not_found".into(),
                    message: String::new(),
                },
            };
            let opened = match by_path {
                Outcome::Refused { code, .. } if code == "worktree_not_found" => {
                    herdr.worktree_open(&repo.path, &seat_branch, &seat_label)
                }
                other => other,
            };
            let worktree = match opened {
                Outcome::Ok(worktree) => worktree,
                Outcome::Refused { code, .. } if code == "worktree_not_found" => {
                    // T-622: a missing integration branch is cut from the release
                    // branch before the worktree.
                    if let Err(reason) = crate::onboard::ensure_integration(
                        store,
                        &config.project.id,
                        config,
                        &repo,
                        now,
                    ) {
                        park(store, &seat.id, &reason, now)?;
                        return Ok(Started::NotYet);
                    }
                    match herdr.worktree_create(
                        &repo.path,
                        &seat_branch,
                        &repo.integration,
                        &seat_label,
                    ) {
                        Outcome::Ok(worktree) => worktree,
                        other => {
                            park(
                                store,
                                &seat.id,
                                &step_failure("worktree_create", &other),
                                now,
                            )?;
                            return Ok(Started::NotYet);
                        }
                    }
                }
                // The answer could not be read: a detached checkout (its HEAD
                // is kept, the branch let go of — T-69) answers without a
                // branch, and the worktree may well be open. The seat waits:
                // it is not parked, so it holds no temp slot, and the next
                // tick opens the worktree again.
                Outcome::Uncertain { .. } => return Ok(Started::NotYet),
                other => {
                    park(store, &seat.id, &step_failure("worktree_open", &other), now)?;
                    return Ok(Started::NotYet);
                }
            };
            // T-253: the worktree must belong to the repo the review runs in.
            // Herdr places worktrees by the repo folder's name and the branch,
            // so a same-named repo came back with another repository's
            // checkout. It is not used, and the captain hears about it.
            if let Err(reason) = crate::onboard::check_worktree(
                store,
                &seat.project,
                &seat.name,
                &repo.path,
                &worktree.path,
                now,
            ) {
                park(store, &seat.id, &reason, now)?;
                return Ok(Started::NotYet);
            }
            // T-107: a reviewer's worktree left with GEAR's old pre-push hook
            // loses it before the agent starts.
            if let Err(reason) =
                crate::onboard::forget_gear_hooks(std::path::Path::new(&worktree.path))
            {
                park(store, &seat.id, &format!("old hook: {reason}"), now)?;
                return Ok(Started::NotYet);
            }
            store.write(|tx| {
                // Archive the previous checkout before replacing the current
                // path. Older seats have only that path; a missing repo means root.
                if let Some(previous) = tx.get_meta(&path_key(&seat.id))? {
                    let previous_repo = tx
                        .get_meta(&repo_key(&seat.id))?
                        .unwrap_or_else(|| config.root_repo().path);
                    tx.set_meta(&repo_path_key(&seat.id, &previous_repo), &previous)?;
                }
                tx.set_meta(&repo_path_key(&seat.id, &repo.path), &worktree.path)?;
                // Checkout submission still reads the current-path key.
                tx.set_meta(&path_key(&seat.id), &worktree.path)?;
                tx.set_meta(&repo_key(&seat.id), &repo.path)
            })?;
            worktree.pane_id
        }
    };

    if seat.state == SeatState::Standby {
        let ready = herdr.agent_get(&pane).ok().flatten().is_some_and(|agent| {
            matches!(
                agent.agent_status,
                gear_herdr::AgentStatus::Idle | gear_herdr::AgentStatus::Done
            )
        });
        // A warm seat resuming the conversation of an earlier review quits its
        // agent and starts it again: between the two it is neither idle nor
        // done, and this pass is the only thing that drives that switch
        // (selina T-17, 2026-11-17: the switch stopped after its first step,
        // the review waited two minutes until the seat was released as gone).
        if !ready && !crate::release::a_session_switch_is_in_flight(store, seat, now)? {
            return Ok(Started::NotYet);
        }
        let current_repo = store
            .read(|tx| tx.get_meta(&repo_key(&seat.id)))?
            .unwrap_or_else(|| config.root_repo().path);
        if current_repo != repo.path {
            crate::release::release_one(store, herdr, &seat.project, seat, None, now, "repo")
                .map_err(|reason| GearError::new(ErrorCode::BadFormat, reason))?;
            return Ok(Started::NotYet);
        }
        // T-429: the review chain changed since this seat's last review — the
        // model the chain names, or the CLI that runs it. A warm seat is reused
        // only on the seat the chain asks for now: a reviewer kept warm through
        // review after review would otherwise run the old model for ever. The
        // seat is released (the agent's pane with it) and the next tick starts
        // the review on a free seat, as it does for any other job. A seat whose
        // model is unset, or the chain's model, is adopted as before.
        let current_model =
            store.read(|tx| tx.get_meta(&crate::model::model_meta_key(&seat.id)))?;
        let model_moved = current_model
            .is_some_and(|current| entry.is_some_and(|entry| current != entry.model()));
        let started_kind = recorded_start_kind(store, &seat.id, seat.generation)?;
        let cli_moved = entry.and_then(ModelEntry::cli).is_some_and(|cli| {
            started_kind
                .as_deref()
                .is_some_and(|started| started != cli)
        });
        // The chain's arguments alone (a reasoning effort, say) are a change
        // too: the warm agent was started with the old ones.
        // Compared only for the model the seat was started on: a seat that
        // fell back to another model keeps that model's own arguments.
        let recorded = store
            .read(|tx| tx.get_meta(&review_model_key(&seat.id)))?
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        let args_moved = entry.zip(recorded).is_some_and(|(entry, recorded)| {
            recorded.get("model").and_then(|m| m.as_str()) == Some(entry.model())
                && recorded.get("args") != Some(&serde_json::json!(entry.args()))
        });
        if model_moved || cli_moved || args_moved {
            crate::release::release_one(
                store,
                herdr,
                &seat.project,
                seat,
                None,
                now,
                "the review chain changed",
            )
            .map_err(|reason| GearError::new(ErrorCode::BadFormat, reason))?;
            return Ok(Started::NotYet);
        }
        let Some(path) = worktree_path(store, &seat.id)? else {
            return Ok(Started::NotYet);
        };
        if !prepare_seat_tree(
            cfg.review_git.as_ref(),
            store,
            herdr,
            seat,
            &repo.path,
            &path,
            &config.conventions.remote,
            &branch,
            task,
            direction,
            now,
        )? {
            return Ok(Started::NotYet);
        }
        if prepare_job_session(store, herdr, cfg, seat, task, direction, now)?
            != crate::session::Prep::Ready
        {
            return Ok(Started::NotYet);
        }
        let packet = job_packet(store, config, task, direction, &path)?;
        store.write(|tx| {
            tx.set_seat_state(&seat.id, SeatState::Active, Some("review assigned"), now)?;
            tx.set_seat_task(&seat.id, &task.task)?;
            if direction { tx.set_meta(&direction_key(&config.project.id, &task.task, task.attempt), &serde_json::json!({"seat":seat.id,"generation":seat.generation,"sha":task.candidate,"state":"running","branch":branch}).to_string())?; }
            if direction {
                if let Some(binding) = tx.get_binding(&seat.id, seat.generation)? {
                    if let Some(session) = binding.session_ref.as_deref().filter(|s| !s.is_empty()) {
                        crate::rounds::add_session(tx, &gear_store::RoundKey { project: config.project.id.clone(), task: task.task.clone(), attempt: task.attempt, role: "direction".into() }, session, &binding.kind)?;
                    }
                }
            }
            tx.set_meta(&pending_review_key(&seat.id), "")?;
            tx.set_meta(&branch_key(&seat.id, &repo.path), &branch)?;
            let packet = with_rules(tx, &config.project.id, &seat.name, &packet)?;
            tx.insert_op(&NewOp { project: config.project.id.clone(), seat: seat.id.clone(), generation: seat.generation,
                kind: OpKind::Deliver, task: Some(task.task.clone()), attempt: Some(task.attempt), ref_msg: None,
                plan_version: None, payload: serde_json::json!({ "text": packet }), created: now })?;
            Ok(())
        })?;
        return Ok(Started::Yes);
    }

    // 2. a new job is a new generation of the seat: the previous binding is
    //    voided and a pending one is opened on the same pane. An interrupted
    //    start keeps the pending binding it already has.
    let pending = binding
        .as_ref()
        .map(|binding| binding.status == BindingStatus::Pending)
        .unwrap_or(false);
    let generation = if pending {
        seat.generation
    } else {
        seat.generation + 1
    };
    if !pending {
        if let Err(reason) = store.write(|tx| {
            let generation = gear_app::seats::begin_onboard(tx, &seat.id, &pane, kind, now)?;
            if seat.state == SeatState::Released {
                tx.set_meta(
                    &format!("engine.review_released.{}.{generation}", seat.id),
                    "1",
                )?;
            }
            Ok(())
        }) {
            park(
                store,
                &seat.id,
                &format!("begin_onboard: {}", reason.detail),
                now,
            )?;
            return Ok(Started::NotYet);
        }
    }

    // 3. the occupant of the pane. An agent this engine started for this very
    //    job is adopted (an engine restart cuts a start in half); any other
    //    agent is never typed into — the environment and the checkout would go
    //    into its conversation instead of into the shell's (F2 and F5 of the
    //    T-18 review).
    let occupant = match herdr.agent_get(&pane) {
        Ok(info) => info,
        Err(error) => {
            // The pane could not be looked at: never start on a guess.
            park(store, &seat.id, &format!("agent_get: {}", error.0), now)?;
            return Ok(Started::NotYet);
        }
    };

    if occupant.as_ref().is_some_and(|agent| {
        !matches!(
            agent.agent_status,
            gear_herdr::AgentStatus::Idle | gear_herdr::AgentStatus::Done
        )
    }) {
        return Ok(Started::NotYet);
    }
    if occupant.is_some() && !recorded_start(store, &seat.id, generation, &pane, kind)? {
        park(
            store,
            &seat.id,
            "the reviewer's pane is held by another agent",
            now,
        )?;
        return Ok(Started::NotYet);
    }
    let Some(path) = worktree_path(store, &seat.id)? else {
        park(store, &seat.id, "the seat's worktree path is unknown", now)?;
        return Ok(Started::NotYet);
    };
    // T-420 (F1 of the review of attempt 2): the checkout the reviewer runs in
    // is the seat's worktree, and release looks for the scratch directory
    // through it (`<worktree>/.gear/tmp` when the project names none). The path
    // is refreshed on every start, so a reopened checkout is the one released.
    store.write(|tx| tx.set_meta(&crate::onboard::worktree_path_key(&seat.id), &path))?;
    if !prepare_seat_tree(
        cfg.review_git.as_ref(),
        store,
        herdr,
        seat,
        &repo.path,
        &path,
        &config.conventions.remote,
        &branch,
        task,
        direction,
        now,
    )? {
        return Ok(Started::NotYet);
    }

    if occupant.is_none() {
        // T-420: the reviewer's temp files go in its own scratch directory,
        // the same line every other seat gets.
        let mut env_command = match crate::onboard::tmpdir_prefix(
            &config.conventions,
            &config.project.id,
            &seat.name,
            Some(&path),
        ) {
            Some(prefix) => format!(
                "{prefix}export GEAR_CTX={}:{}:{}; export GEAR_DB={}; {}",
                config.project.id,
                seat.name,
                generation,
                cfg.db_path,
                crate::onboard::EDITOR_ENV
            ),
            None => format!(
                "export GEAR_CTX={}:{}:{}; export GEAR_DB={}; {}",
                config.project.id,
                seat.name,
                generation,
                cfg.db_path,
                crate::onboard::EDITOR_ENV
            ),
        };
        if let Some(start) = model.and_then(|model| model_start(kind, model)) {
            if !start.env.is_empty() {
                env_command = format!("{env_command}; {}", start.env);
            }
        }
        if let Some(prefix) = crate::onboard::setup_prefix(&config.conventions) {
            env_command = format!("{prefix}{env_command}");
        }
        if !env_ready(store, herdr, &seat.id, generation, &pane, &env_command)? {
            return Ok(Started::NotYet);
        }
        record_start(store, &seat.id, generation, &pane, kind, &label)?;
        if let Some(model) = model {
            store.write(|tx| tx.set_meta(&crate::model::model_meta_key(&seat.id), model))?;
        }
    }
    let mut current_seat = store
        .read(|tx| tx.get_seat(&seat.id))?
        .ok_or_else(|| GearError::new(ErrorCode::NoTarget, "review seat disappeared"))?;
    if store
        .read(|tx| tx.get_meta(&format!("engine.review_released.{}.{generation}", seat.id)))?
        .as_deref()
        == Some("1")
    {
        current_seat.state = SeatState::Released;
    }
    if prepare_job_session(store, herdr, cfg, &current_seat, task, direction, now)?
        != crate::session::Prep::Ready
    {
        return Ok(Started::NotYet);
    }

    let started = match occupant {
        // The start was accepted before the restart: adopt it. Nothing is
        // typed into it — not the environment, not the checkout.
        Some(info) => {
            if !recorded_start(store, &seat.id, generation, &pane, kind)? {
                // Another agent is in the pane: do not start, and never take
                // the pane from it. A human decides.
                park(
                    store,
                    &seat.id,
                    "the reviewer's pane is held by another agent",
                    now,
                )?;
                return Ok(Started::NotYet);
            }
            info
        }
        None => {
            // 4. the environment: the call context, and the model when the CLI
            //    takes one. It is set in the confirmed shell — the pane holds
            //    no agent — and before the checkout, so the shell has applied
            //    it long before the reviewer starts.
            // 5. the seat's checkout takes the job's branch at the approved
            //    candidate: this is also where the previous job's uncommitted
            //    changes go (never the ignored files, so `target/` and the
            //    build cache survive). The reviewer starts only once the
            //    engine has *seen* the checkout land on the candidate (F1).
            // 6. the agent's args: the profile's unattended args, the model
            //    when the CLI takes one, the arguments of the chain entry and
            //    the session of an earlier review of the same task when the
            //    reviewer resumes it (F3).
            let mut args = reviewer_args(store, config, profile, kind, entry, &task.task)?;
            let rules = crate::rules::arguments(
                store,
                &seat.project,
                seat.role,
                &seat.name,
                &cfg.db_path,
                profile,
                false,
            )?;
            args.splice(
                profile.unattended_args.len()..profile.unattended_args.len(),
                rules,
            );
            // T-531: an OpenCode reviewer is switched through its session API
            // once it runs, so its session is made before the TUI starts — as
            // onboarding and the restart path already do. Without one the
            // model gate could only flag the seat.
            if kind == "opencode" {
                if let Some(model) = model.filter(|model| !model.is_empty()) {
                    match crate::opencode::start_args(
                        store,
                        herdr,
                        &seat.id,
                        generation,
                        &path,
                        config,
                        model,
                        cfg.model_list_wait_s,
                        cfg.model_list_poll_ms,
                    ) {
                        Ok(session_args) => args.extend(session_args),
                        Err(reason) => {
                            park(store, &seat.id, &reason, now)?;
                            return Ok(Started::NotYet);
                        }
                    }
                }
            }

            // The start is recorded before Herdr is asked: an engine restart
            // between the two must find the intent and adopt the agent it
            // asked for, and nothing else.
            record_start(store, &seat.id, generation, &pane, kind, &label)?;
            // A grok worktree is trusted before its agent starts: grok asks on
            // the first start, while Herdr reports it idle, and the prompt
            // would be lost.
            if let Err(reason) = crate::trust::trust_worktree(kind, &path, now) {
                // Nothing started, so the request goes: it must not authorize
                // the adoption of an agent that is not ours.
                store.write(|tx| tx.set_meta(&start_key(&seat.id, generation), ""))?;
                park(store, &seat.id, &format!("trust: {reason}"), now)?;
                return Ok(Started::NotYet);
            }
            // T-76: the reviewer runs in its own worktree; the args name it.
            let args = gear_herdr::render_args(&args, &path);
            match herdr.agent_start(&label, kind, &pane, &args) {
                Outcome::Ok(info) => info,
                Outcome::Refused { code, .. } if code == "agent_pane_busy" => {
                    // The shell of a fresh worktree is still starting: the next
                    // tick tries again (the seat keeps its binding).
                    return Ok(Started::NotYet);
                }
                other => {
                    // A CLI that is not installed says so on the pane (T-286):
                    // the seat is parked for the install, not for a model move.
                    let tail = herdr.read_tail(&pane, 16).unwrap_or_default();
                    let reason = match crate::start::cli_missing(&tail, kind) {
                        Some(line) => crate::start::cli_missing_text(kind, &line),
                        None => step_failure("agent_start", &other),
                    };
                    park(store, &seat.id, &reason, now)?;
                    return Ok(Started::NotYet);
                }
            }
        }
    };

    // The chain's model before the reviewer gets any work (T-33, F5): OpenCode
    // ignores the start environment through its shared service, so the status
    // bar decides. Waiting keeps the start pending; the packet waits with it.
    if let Some(model) = model.filter(|_| kind == "opencode") {
        match crate::switch::ensure_model(store, herdr, seat, profile, config, model, now)? {
            crate::switch::ModelGate::Ready => {}
            crate::switch::ModelGate::Waiting => return Ok(Started::NotYet),
            crate::switch::ModelGate::Failed(reason) => {
                park(store, &seat.id, &reason, now)?;
                return Ok(Started::NotYet);
            }
        }
    }

    // 5. the seat is up and has its packet: one transaction. A crash between
    //    the two would leave a live reviewer that every later tick skips (an
    //    Active temp is not started again) and that never gets a job.
    let session_ref = started
        .agent_session
        .as_ref()
        .map(|session| session.value.as_str());
    let packet = job_packet(store, config, task, direction, &path)?;
    store.write(|tx| {
        gear_app::seats::finish_onboard(tx, &seat.id, generation, session_ref, now)?;
        tx.set_seat_task(&seat.id, &task.task)?;
        if direction { tx.set_meta(&direction_key(&config.project.id, &task.task, task.attempt), &serde_json::json!({"seat":seat.id,"generation":generation,"sha":task.candidate,"state":"running","branch":branch}).to_string())?; }
        if direction {
            if let Some(session) = session_ref.filter(|s| !s.is_empty()) {
                crate::rounds::add_session(tx, &gear_store::RoundKey { project: config.project.id.clone(), task: task.task.clone(), attempt: task.attempt, role: "direction".into() }, session, kind)?;
            }
        }
        tx.set_meta(&pending_review_key(&seat.id), "")?;
        tx.set_meta(&review_model_key(&seat.id), &review_model_entry(kind, entry))?;
        if let Some(model) = model { tx.set_meta(&crate::model::model_meta_key(&seat.id), model)?; }
        // The task's reviewer session is kept: a re-review of the same task
        // resumes it instead of starting a new conversation (F3).
        tx.set_meta(&session_cli_key(&config.project.id, &task.task), kind)?;
        if let Some(session) = session_ref.filter(|session| !session.is_empty()) {
            tx.set_meta(&session_key(&config.project.id, &task.task), session)?;
        }
        let packet = with_rules(tx, &config.project.id, &seat.name, &packet)?;
        tx.insert_op(&NewOp {
            project: config.project.id.clone(),
            seat: seat.id.clone(),
            generation,
            kind: OpKind::Deliver,
            task: Some(task.task.clone()),
            attempt: Some(task.attempt),
            ref_msg: None,
            plan_version: None,
            payload: serde_json::json!({ "text": packet }),
            created: now,
        })?;
        Ok(())
    })
    .map_err(|e| GearError::new(e.code, format!("finish_onboard: {}", e.detail)))?;
    Ok(Started::Yes)
}

/// The key of a seat's environment: set once per generation, before the
/// checkout, so the shell has applied it before the reviewer starts.
fn env_key(seat: &str, generation: i64) -> String {
    format!("engine.review_env.{seat}.{generation}")
}

/// Whether the environment of the seat's generation is set. It is set once: the
/// export is submitted before the checkout, so the shell applies it first and
/// the reviewer inherits it.
fn env_ready(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &str,
    generation: i64,
    pane: &str,
    command: &str,
) -> GearResult<bool> {
    let key = env_key(seat, generation);
    if store
        .read(|tx| tx.get_meta(&key))?
        .is_some_and(|done| !done.is_empty())
    {
        return Ok(true);
    }
    if let Outcome::Ok(()) = herdr.pane_run(pane, command) {
        store.write(|tx| tx.set_meta(&key, "1"))?;
        Ok(true)
    } else {
        // The pane refused the text: the next tick tries again.
        Ok(false)
    }
}

/// The key of the recorded start: the agent this engine asked Herdr to start
/// for that generation. Only such an agent may be adopted (F5).
fn start_key(seat: &str, generation: i64) -> String {
    format!("engine.review_start.{seat}.{generation}")
}

/// The key of a task's reviewer session: the session a re-review resumes (F3).
fn session_cli_key(project: &str, task: &str) -> String {
    format!("engine.review_session_cli.{project}.{task}")
}

fn session_key(project: &str, task: &str) -> String {
    format!("engine.review_session.{project}.{task}")
}

/// The branch a seat's recorded checkout took in a repo (R1 of the T-69
/// review): set with the checkout and kept after the seat is released — the
/// released reviewer still owns that checkout until its next job (R4).
fn branch_key(seat: &str, repo: &str) -> String {
    format!("engine.review_branch.{seat}.{repo}")
}

/// What the engine should do after reading the checkout's state.

/// How often a checkout is submitted before the seat is parked and the captain
/// is rung (T-69).

/// What the checkout chain reported.

/// Read the checkout's report out of the pane's tail.
///
/// Only a line that *is* the report counts: the pane also shows the echo of
/// the command line, and that echo names no commit.

/// Whether `text` looks like a git object id: hex, at least seven characters.

/// Whether the commit `sha` is the one `candidate` names (a candidate may be
/// short: seven characters are enough to name a commit).

/// Make sure the seat's worktree is at the job's branch and candidate — and
/// that the engine has *seen* it happen.
///
/// The first call submits the checkout and waits: `pane_run` only submits the
/// text, it neither waits for git nor reports the exit status, so the engine
/// reads the pane and looks for the chain's own report. A pending or a failed
/// chain starts no reviewer (F1 of the T-18 review).

/// Count one failed checkout for this seat generation.

/// The key of an attempt whose checkout failed on two different seats.
fn checkout_stuck_key(project: &str, task: &str, attempt: i64) -> String {
    format!("engine.review_checkout_stuck.{project}.{task}.{attempt}")
}

/// Remember that this attempt's checkout is stuck: the candidate itself cannot
/// be checked out, so the attempt is not handed to another seat again (B02-04:
/// a recovered seat would restart the loop with a fresh budget). A new attempt
/// of the task has its own key.
fn mark_checkout_stuck(
    store: &mut Store,
    project: &str,
    task: &str,
    attempt: i64,
    reason: &str,
) -> GearResult<()> {
    store.write(|tx| tx.set_meta(&checkout_stuck_key(project, task, attempt), reason))
}

/// The count of failed checkouts on this seat (T-425): kept per seat, not per
/// task, so a broken worktree is found whichever hand-in it is tried on.
fn checkout_fails_key(seat: &str) -> String {
    format!("engine.review_checkout_fails.{seat}")
}

/// The seats an attempt's checkout failed on (T-425): the attempt is stuck
/// only when a **second** seat fails too — the candidate itself cannot be
/// checked out, not one seat's broken worktree.
fn checkout_failed_seats_key(project: &str, task: &str, attempt: i64) -> String {
    format!("engine.review_checkout_seats.{project}.{task}.{attempt}")
}

/// End the assignment of the seat whose checkout turned an attempt stuck
/// (F1 of the T-425 review). The attempt is skipped on every later tick, so the
/// seat never comes back for its next job and would keep what it holds now: a
/// warm `Standby` seat keeps `engine.review_pending.<seat>`, so `free_seat`,
/// `release_idle_standby` and `release_finished_reviews` all leave it and at
/// quota no other hand-in starts. Its reservation is cleared; a seat that is
/// still onboarding goes through the normal release, which voids its pending
/// binding, clears its reservation and frees its temp slot.
fn end_stuck_seat_assignment(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
    now: Ts,
) -> GearResult<()> {
    // The seat in the store is the one that holds the reservation: the caller's
    // row may predate the start it just tried.
    let current = store
        .read(|tx| tx.get_seat(&seat.id))?
        .unwrap_or_else(|| seat.clone());
    if current.state == SeatState::Standby {
        store.write(|tx| tx.set_meta(&pending_review_key(&current.id), ""))?;
        return Ok(());
    }
    let _ = crate::release::release_one(
        store,
        herdr,
        &current.project,
        &current,
        None,
        now,
        "checkout stuck",
    )
    .map_err(|reason| GearError::new(ErrorCode::BadFormat, reason))?;
    Ok(())
}

/// Retire a seat whose worktree failed its checkout three times (T-425): the
/// worktree is broken, so it leaves the pool (a `Retired` temp seat is never
/// reused), its pending review is cleared so the hand-in goes to another seat
/// on the next tick, and the captain is told once to remove the worktree.
///
/// T-561: the seat's agent leaves first, through the release every other exit
/// uses ([`crate::release::release_one`]) — a retired seat with a live agent
/// was four reviewers on a quota of three. A release that cannot close the
/// pane does not keep the seat: the tick's sweep closes that pane, and the
/// seat is retired all the same.
fn retire_checkout_seat(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
    path: &str,
    error: &str,
    now: Ts,
) -> GearResult<()> {
    let mut reason =
        format!("its worktree {path} failed three checkouts: {error}; remove that worktree");
    store.write(|tx| tx.set_meta(&pending_review_key(&seat.id), ""))?;
    // The row the release works on is the store's: the caller's may predate the
    // failures that led here.
    let current = store
        .read(|tx| tx.get_seat(&seat.id))?
        .unwrap_or_else(|| seat.clone());
    if !matches!(current.state, SeatState::Released | SeatState::Retired) {
        match crate::release::release_one(
            store,
            herdr,
            &current.project,
            &current,
            None,
            now,
            "checkout",
        ) {
            // The pane is closed and the seat is `Releasing`: it is retired
            // now (a reviewer sent on its way out is never reused) and its
            // pane closed again by the sweep if the agent lingers.
            Ok(_) => {}
            Err(failure) => {
                reason.push_str(&format!("; its pane could not be closed: {failure}"));
            }
        }
    }
    store.write(|tx| tx.set_seat_state(&seat.id, SeatState::Retired, Some(&reason), now))?;
    tell_captain_of_retired_seat(store, &seat.project, seat, &reason, now)
}

/// Tell the captain, once per seat, that a retired reviewer's worktree must be
/// removed (T-425).
fn tell_captain_of_retired_seat(
    store: &mut Store,
    project: &str,
    seat: &SeatRow,
    reason: &str,
    now: Ts,
) -> GearResult<()> {
    store.write(|tx| {
        // No captain: nobody to tell.
        let Some(captain) = tx.captain_of(project)? else {
            return Ok(());
        };
        let told = format!("engine.review_retired_told.{}", seat.id);
        if tx.get_meta(&told)?.is_some() {
            return Ok(());
        }
        tx.insert_message(&NewMessage {
            meta: None,
            project: project.to_string(),
            thread: format!("review-seat:{}", seat.id),
            task: None,
            attempt: None,
            sender: "engine".into(),
            sender_gen: 0,
            recipient: captain.id,
            kind: MsgKind::System,
            urgent: false,
            body: format!(
                "Reviewer {} is retired: {reason}. No review starts on it again, and the \
                 hand-in it was given goes to another seat.",
                seat.name
            ),
            reply_to: None,
            needs_ack: false,
            state: MsgState::Info,
            created: now,
        })?;
        tx.set_meta(&told, &now.to_string())
    })
}

/// The seats that already left, closed and named (T-561).
///
/// The quota is a promise to the user — "planned three, four appeared, never
/// acceptable" — and a seat's state in the store is not the promise: a seat the
/// store calls `Released` or `Retired` may still have its agent in a pane (a
/// release whose close was lost, a retire that only wrote the row). Every tick,
/// every pane whose agent carries such a seat's name (`<project>-<seat>`) is
/// closed, and the captain hears of it once per seat.
///
/// `names` is the tick's snapshot of Herdr's agent names: an unreadable list
/// closes nothing (it is no evidence of an agent).
pub fn close_gone_seats(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    names: &std::collections::BTreeMap<String, Option<String>>,
    now: Ts,
) -> GearResult<Vec<String>> {
    let mut closed = Vec::new();
    // T-605: the old pane of a seat's own CLI switch belongs to the switch; it
    // is closed by the restart's Close phase, never as a stray here.
    let switching = crate::names::switching_old_panes(store, project);
    for seat in store.read(|tx| tx.seats_of_project(project))? {
        if !matches!(seat.state, SeatState::Retired | SeatState::Released) {
            continue;
        }
        // A captain's pane is the user's and the captain's: the sweep never
        // closes it (Prometheus, 2026-11-05).
        if seat.role == SeatRole::Captain {
            continue;
        }
        let wanted = crate::names::desired(&seat);
        let panes: Vec<String> = names
            .iter()
            .filter(|(_, name)| name.as_deref() == Some(wanted.as_str()))
            .map(|(pane, _)| pane.clone())
            .collect();
        for pane in panes {
            if switching.iter().any(|old| old == &pane) {
                continue;
            }
            // A pane that is already gone is fine; nothing here may fail the
            // tick for the other seats.
            if let Outcome::Ok(()) = crate::panes::close_seat_pane(store, herdr, &pane, &seat.id)? {
                closed.push(pane.clone());
                let told = format!("engine.seat_pane_closed.{}", seat.id);
                let first = store.write(|tx| {
                    if tx.get_meta(&told)?.is_some() {
                        return Ok(false);
                    }
                    let Some(captain) = tx.captain_of(project)? else {
                        return Ok(false);
                    };
                    tx.insert_message(&NewMessage {
                        meta: None,
                        project: project.to_string(),
                        thread: format!("seat-pane:{}", seat.id),
                        task: None,
                        attempt: None,
                        sender: "engine".into(),
                        sender_gen: 0,
                        recipient: captain.id,
                        kind: MsgKind::System,
                        urgent: false,
                        body: format!(
                            "{} ({}) is {} but its agent was still running in pane {pane}: \
                             the pane is closed, so the live agents stay within the quota.",
                            seat.id,
                            seat.name,
                            seat.state.as_str()
                        ),
                        reply_to: None,
                        needs_ack: false,
                        state: MsgState::Info,
                        created: now,
                    })?;
                    tx.set_meta(&told, &now.to_string())?;
                    Ok(true)
                })?;
                let _ = first;
            }
        }
    }
    Ok(closed)
}

/// Whether this attempt's checkout is already stuck (two different seats
/// failed on it): no reviewer is started for it until a new attempt is handed
/// in.
fn checkout_stuck(store: &mut Store, project: &str, task: &str, attempt: i64) -> GearResult<bool> {
    Ok(store
        .read(|tx| tx.get_meta(&checkout_stuck_key(project, task, attempt)))?
        .is_some_and(|reason| !reason.is_empty()))
}

/// Submit the checkout of a job and remember its token, so that the next tick
/// can read the chain's report.

/// A fresh token for a checkout: every submission gets its own, so the report
/// of an earlier attempt is never read as this one's.

/// Whether this engine recorded the start of the agent in `pane`: an adopt is
/// only allowed for a start GEAR itself asked for, never for an agent that
/// happens to be of the same kind (F5 of the T-18 review).
fn recorded_start(
    store: &mut Store,
    seat: &str,
    generation: i64,
    pane: &str,
    kind: &str,
) -> GearResult<bool> {
    let Some(raw) = store.read(|tx| tx.get_meta(&start_key(seat, generation)))? else {
        return Ok(false);
    };
    let Ok(record) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(false);
    };
    Ok(
        record.get("pane").and_then(|value| value.as_str()) == Some(pane)
            && record.get("kind").and_then(|value| value.as_str()) == Some(kind),
    )
}

/// The CLI the seat's agent was recorded as started with in `generation`
/// (T-429): the recorded start's kind, when there is one.
fn recorded_start_kind(
    store: &mut Store,
    seat: &str,
    generation: i64,
) -> GearResult<Option<String>> {
    let Some(raw) = store.read(|tx| tx.get_meta(&start_key(seat, generation)))? else {
        return Ok(None);
    };
    let Ok(record) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(None);
    };
    Ok(record
        .get("kind")
        .and_then(|value| value.as_str())
        .map(str::to_string))
}

/// Record that this engine is about to start `label` in `pane`. The record is
/// written before Herdr is asked, so a restart in between still knows which
/// agent it may adopt.
fn record_start(
    store: &mut Store,
    seat: &str,
    generation: i64,
    pane: &str,
    kind: &str,
    label: &str,
) -> GearResult<()> {
    let record = serde_json::json!({ "pane": pane, "kind": kind, "label": label });
    store.write(|tx| tx.set_meta(&start_key(seat, generation), &record.to_string()))
}

/// The args a reviewer starts with: the profile's unattended args, the model
/// when the CLI takes one and the arguments of the chain entry (T-35).
/// Session resumption belongs to `prepare_review`, which checks the seat.
fn reviewer_args(
    _store: &mut Store,
    _config: &ProjectConfig,
    profile: &Profile,
    kind: &str,
    entry: Option<&ModelEntry>,
    _task: &str,
) -> GearResult<Vec<String>> {
    let mut args = profile.unattended_args.clone();
    if let Some(start) = entry.and_then(|entry| crate::model::entry_args(kind, entry)) {
        args.extend(start);
    }
    Ok(args)
}

/// The model the writer of an attempt runs on **now**: the one the engine
/// recorded for that seat (a fallback changed it), else the writer's primary
/// (T-35). The reviewer never runs the writer's current model.
fn writer_current_model(
    store: &mut Store,
    config: &ProjectConfig,
    writer: &str,
) -> GearResult<Option<String>> {
    let recorded = store
        .read(|tx| tx.get_meta(&crate::model::model_meta_key(writer)))?
        .filter(|model| !model.is_empty());
    Ok(recorded.or_else(|| crate::model::writer_model(config, writer)))
}

/// The review job a reviewer seat holds: the task it is bound to, the attempt
/// under review and the full packet (T-115). `None` when the seat holds no
/// job, the attempt carries no candidate, or the verdict is already in: a
/// restarted reviewer must not be sent work that no longer waits for it.
pub(crate) struct ReviewJob {
    pub task: String,
    pub attempt: i64,
    pub packet: String,
}

/// The job of a reviewer seat, with its packet — what a reviewer is given
/// again when its model changed under it (T-115).
pub(crate) fn job_for_seat(
    store: &mut Store,
    project: &str,
    seat: &SeatRow,
) -> GearResult<Option<ReviewJob>> {
    let pending = store
        .read(|tx| tx.get_meta(&pending_review_key(&seat.id)))?
        .filter(|task| !task.is_empty());
    let Some(task) = pending.or_else(|| seat.task_id.clone()) else {
        return Ok(None);
    };
    let worktree = worktree_path(store, &seat.id)?.unwrap_or_default();
    let Some(row) = store.read(|tx| tx.get_project(project))? else {
        return Ok(None);
    };
    let Ok(config) = gear_app::config::parse_row(&row) else {
        return Ok(None);
    };
    let Some(attempt) = store
        .read(|tx| tx.attempts_of_task(project, &task))?
        .into_iter()
        .last()
    else {
        return Ok(None);
    };
    let direction = store
        .read(|tx| tx.get_meta(&direction_key(project, &task, attempt.n)))?
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .filter(|job| {
            job["seat"] == seat.id
                && job["generation"] == seat.generation
                && job["state"] == "running"
        });
    if let Some(sha) = direction.as_ref().and_then(|job| job["sha"].as_str()) {
        let row = store.read(|tx| tx.get_task(project, &task))?;
        let job = ReviewTask {
            task: task.clone(),
            attempt: attempt.n,
            writer: attempt.seat.clone(),
            lane: row.and_then(|r| r.lane).unwrap_or_default(),
            candidate: sha.to_string(),
        };
        return Ok(Some(ReviewJob {
            task,
            attempt: attempt.n,
            packet: job_packet(store, &config, &job, true, &worktree)?,
        }));
    }
    if store
        .read(|tx| tx.get_review_verdict(project, &task, attempt.n))?
        .is_some()
    {
        return Ok(None);
    }
    let Some(candidate) = attempt.candidate.clone() else {
        return Ok(None);
    };
    let packet = review_packet_for(store, &config, &task, attempt.n, &candidate, &worktree)?;
    Ok(Some(ReviewJob {
        task,
        attempt: attempt.n,
        packet,
    }))
}

/// The model a reviewer seat runs on now (T-115): the one a fallback recorded,
/// else the entry it was started on — the first review model that differs from
/// its writer's current model (the rule `start_reviews` uses).
pub(crate) fn seat_current_model(
    store: &mut Store,
    project: &str,
    config: &ProjectConfig,
    seat: &SeatRow,
) -> GearResult<Option<String>> {
    let recorded = store
        .read(|tx| tx.get_meta(&crate::model::model_meta_key(&seat.id)))?
        .filter(|model| !model.is_empty());
    if recorded.is_some() {
        return Ok(recorded);
    }
    let pending = store
        .read(|tx| tx.get_meta(&pending_review_key(&seat.id)))?
        .filter(|task| !task.is_empty());
    let Some(task) = pending.or_else(|| seat.task_id.clone()) else {
        return Ok(None);
    };
    let writer = store
        .read(|tx| tx.attempts_of_task(project, &task))?
        .into_iter()
        .last()
        .map(|attempt| attempt.seat);
    let writer_model = match writer {
        Some(writer) => writer_current_model(store, config, &writer)?,
        None => None,
    };
    let review_model = store.read(|tx| tx.task_review_model(project, &task))?;
    Ok(
        crate::model::review_entry_for(config, writer_model.as_deref(), review_model.as_deref())
            .map(|entry| entry.model().to_string()),
    )
}

/// The review packet of an attempt: the contract's goal and accept, the
/// candidate, the diff range, the rules and the verdict command.
fn review_packet_for(
    store: &mut Store,
    config: &ProjectConfig,
    task: &str,
    attempt: i64,
    candidate: &str,
    worktree: &str,
) -> GearResult<String> {
    // The version the hand-in was made against: the attempt's adopted contract
    // (a hand-in must name it, T-8), never an older one the attempt once had
    // (T-63: T-58's reviewer was sent v1 after the lane reworked to v2).
    let (version, goal, accept, done, bar, lane) = store.read(|tx| {
        let version = tx
            .get_attempt(&config.project.id, task, attempt)?
            .map(|row| row.adopted_version)
            .unwrap_or(1);
        let (goal, accept) = match tx.get_contract(&config.project.id, task, version)? {
            Some(contract) => (contract.goal, contract.accept),
            None => (String::new(), String::new()),
        };
        // The voyage the task sails on (T-22): the sentence the phase is
        // judged by and its quality bar (T-23). The lane is the task's lane:
        // the repo the work is in (T-53).
        let (done, bar, lane) = match tx.get_task(&config.project.id, task)? {
            Some(row) => {
                let lane = row.lane.clone().unwrap_or_default();
                let (done, bar) = match row
                    .milestone
                    .as_deref()
                    .map(|milestone| tx.get_voyage(&config.project.id, milestone))
                {
                    Some(Ok(Some(voyage))) => (
                        voyage.done.clone().unwrap_or_default(),
                        voyage.bar.clone().unwrap_or_default(),
                    ),
                    _ => (String::new(), String::new()),
                };
                (done, bar, lane)
            }
            None => (String::new(), String::new(), String::new()),
        };
        Ok((version, goal, accept, done, bar, lane))
    })?;
    // T-456: the packet names the candidate the attempt was handed in with. A
    // packet rendered for any other candidate is refused, so a reviewer never
    // reads and judges a stale commit (M-3715: the seat was rebound while its
    // old job still reviewed an earlier commit).
    if let Some(stored) = store
        .read(|tx| tx.get_attempt(&config.project.id, task, attempt))?
        .and_then(|row| row.candidate)
    {
        if stored != candidate {
            return Err(GearError::new(
                ErrorCode::BadFormat,
                format!(
                    "{task} attempt {attempt} was handed in at {stored}, not at {candidate}: the review packet is refused, so no reviewer judges a stale candidate"
                ),
            ));
        }
    }
    // The diff is against the integration branch of the repo the work is in
    // (T-53): a child repo has its own branch.
    let saved = store.read(|tx| tx.get_task(&config.project.id, task))?;
    let repo = saved
        .as_ref()
        .map(|row| config.repo_of_task(row))
        .unwrap_or_else(|| config.repo_of_lane(&lane));
    // The task's current contract (T-282): when it moved past the version this
    // hand-in was made against, the reviewer is told so and judges the hand-in
    // against its own version.
    let current = saved
        .as_ref()
        .map(|row| row.contract_version)
        .unwrap_or(version);
    // The commit message the project asks of a reviewer (T-300): its
    // `[conventions].review_message`, filled with what is known here. `{what}`
    // stays in the text — what the commit does is the reviewer's to write.
    let commit = gear_model::commit::fill(
        &config.conventions.review_message,
        &[
            ("project", &config.project.id),
            ("task", task),
            ("attempt", &attempt.to_string()),
        ],
    );
    // T-505: an audit has no change to review — it checks the promise in the
    // goal against the integration branch, end to end.
    let audit = store
        .read(|tx| tx.task_audit(&config.project.id, task))?
        .is_some();
    // T-592: the integration task's review is the feature's one full review. It
    // judges the whole branch, so it sees every member with its goal and what
    // the member's light check found; a task that is no carrier has no section.
    let feature = carrier_feature(store, &config.project.id, task)?;
    let feature = match feature {
        Some(feature) => feature_review_section(store, &config.project.id, &feature)?,
        None => String::new(),
    };
    // T-558: the review commit is pushed onto the task branch, not onto a
    // branch of the review's own. T-602: the task branch is the task's own when
    // it names one (a member of a feature: the feature's branch — GEAR F-2's
    // reviewer was told `mast/t600`, and its hand-in was refused until it
    // pushed to the feature's branch).
    let task_branch = store.read(|tx| {
        gear_app::base::task_branch_of(tx, &config.conventions, &config.project.id, &lane, task)
    })?;
    let packet = review_packet(
        task,
        attempt,
        version,
        current,
        &goal,
        &accept,
        &done,
        &bar,
        candidate,
        &config.conventions.remote,
        &repo.integration,
        audit,
        &gear_model::branch::review_branch(
            &config.conventions.review_branch,
            &config.project.id,
            &lane,
            task,
        ),
        &task_branch,
        &commit,
        worktree,
        &review_recovery_line(store, config, task, attempt)?,
        &rework_section(
            store,
            &config.project.id,
            task,
            attempt,
            candidate,
            &config.conventions.remote,
        )?,
        &feature,
    );
    // The review's own budget (design §5.1) and what a verdict past it must
    // carry (design §6.2): the reviewer is charged from its own start, and a
    // verdict past its budget needs the friction report.
    let budget = store.read(|tx| {
        let model = tx
            .rounds_of_task(&config.project.id, task)?
            .iter()
            .find(|round| round.attempt == attempt && round.role == "review")
            .and_then(|round| round.model.clone());
        tx.round_budget_min(
            &config.project.id,
            task,
            attempt,
            "review",
            model.as_deref(),
        )
    })?;
    let packet = format!(
        "{packet}\nBudget: {budget} min. Past it, your hand-in must carry --friction \"…\" \
         (a permission you lacked and worked around, a test or build that took far too long, \
         an unclear contract, a missing tool or fixture, a step that cost much time)."
    );
    // T-84: the reviewer judges against the project standard when it has one.
    Ok(match gear_app::standard::line(&config.project.repo) {
        Some(line) => format!("{packet}\n{line}"),
        None => packet,
    })
}

/// The packet with the reviewer's rules when its seat must be told them
/// (`gear_app::charter::packet_section`), recorded in the same write as the
/// delivery.
fn with_rules(
    tx: &gear_store::Tx<'_>,
    project: &str,
    seat: &str,
    packet: &str,
) -> GearResult<String> {
    Ok(
        match gear_app::charter::packet_section(tx, project, gear_model::SeatRole::Temp, seat)? {
            Some(section) => format!("{packet}\n{section}"),
            None => packet.to_string(),
        },
    )
}

/// Reviewers that are up but never got their packet — the state an engine
/// restart could leave behind before the activation and the delivery were one
/// transaction. Each one gets its packet here, once: the absence of any
/// Deliver op for that seat is the guard, so the next tick adds nothing.
fn recover_missing_packets(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    project: &str,
    config: &ProjectConfig,
    now: Ts,
) -> GearResult<Vec<String>> {
    let mut recovered = Vec::new();
    let seats = store.read(|tx| tx.seats_of_project(project))?;
    for seat in seats {
        if seat.role != SeatRole::Temp || seat.state != SeatState::Active {
            continue;
        }
        let Some(task) = seat.task_id.clone() else {
            continue;
        };
        if store
            .read(|tx| tx.last_op(&seat.id, OpKind::Deliver))?
            .is_some_and(|op| {
                !matches!(
                    op.state,
                    gear_model::OpState::Failed | gear_model::OpState::Void
                )
            })
        {
            // It has its packet, or it is sending it. A refused send (Failed,
            // e.g. `agent_not_ready` right after the start) is sent again.
            continue;
        }
        let Some(attempt) = store
            .read(|tx| tx.attempts_of_task(project, &task))?
            .into_iter()
            .last()
        else {
            continue;
        };
        let direction = store
            .read(|tx| tx.get_meta(&direction_key(project, &task, attempt.n)))?
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .filter(|job| {
                job["state"] == "running"
                    && job["seat"] == seat.id
                    && job["generation"] == seat.generation
            });
        let candidate = match direction.as_ref().and_then(|job| job["sha"].as_str()) {
            Some(sha) => sha.to_string(),
            None => match attempt.candidate.clone() {
                Some(candidate) => candidate,
                None => continue,
            },
        };
        let role = if direction.is_some() {
            crate::session::Role::Direction
        } else {
            crate::session::Role::Review
        };
        if crate::session::prepare_review_role(
            store, herdr, cfg, &seat, &task, attempt.n, role, now,
        )? != crate::session::Prep::Ready
        {
            continue;
        }
        let review_task = ReviewTask {
            task: task.clone(),
            attempt: attempt.n,
            writer: attempt.seat.clone(),
            lane: store
                .read(|tx| tx.get_task(project, &task))?
                .and_then(|row| row.lane)
                .unwrap_or_default(),
            candidate: candidate.clone(),
        };
        let worktree = worktree_path(store, &seat.id)?.unwrap_or_default();
        let packet = job_packet(store, config, &review_task, direction.is_some(), &worktree)?;
        let generation = seat.generation;
        store.write(|tx| {
            let packet = with_rules(tx, project, &seat.name, &packet)?;
            tx.insert_op(&NewOp {
                project: project.to_string(),
                seat: seat.id.clone(),
                generation,
                kind: OpKind::Deliver,
                task: Some(task.clone()),
                attempt: Some(attempt.n),
                ref_msg: None,
                plan_version: None,
                payload: serde_json::json!({ "text": packet }),
                created: now,
            })?;
            Ok(())
        })?;
        recovered.push(seat.id.clone());
    }
    Ok(recovered)
}

/// Where a seat's worktree path is kept (the seat row has no field for it).
fn path_key(seat: &str) -> String {
    format!("engine.review_path.{seat}")
}

/// The repo path of the seat's current checkout (the existing metadata format).
fn repo_key(seat: &str) -> String {
    format!("engine.review_repo.{seat}")
}

/// The seat's current worktree, used to submit its checkout command.
fn worktree_path(store: &mut Store, seat: &str) -> GearResult<Option<String>> {
    store.read(|tx| tx.get_meta(&path_key(seat)))
}

/// A seat keeps a checkout in each repo it has reviewed.
fn repo_path_key(seat: &str, repo: &str) -> String {
    format!("engine.review_path.{seat}.{repo}")
}

/// Reopen a repo's saved checkout even after the seat worked in another repo.
/// Fall back to the current-path metadata for seats created before this change.
fn worktree_in(
    store: &mut Store,
    seat: &str,
    repo: &Repo,
    root: &str,
) -> GearResult<Option<String>> {
    if let Some(path) = store.read(|tx| tx.get_meta(&repo_path_key(seat, &repo.path)))? {
        return Ok(Some(path));
    }
    let current = store.read(|tx| tx.get_meta(&repo_key(seat)))?;
    if current.as_deref().unwrap_or(root) == repo.path {
        worktree_path(store, seat)
    } else {
        Ok(None)
    }
}

/// The label of a review seat's worktree: `<project>-<seat>`, plus the repo
/// name for a seat that works in a child repo (T-53) — one seat, one
/// worktree per repo.
fn worktree_label(config: &ProjectConfig, seat: &str, repo: &Repo) -> String {
    if repo.name.is_empty() {
        format!("{}-{}", config.project.id, seat)
    } else {
        format!("{}-{}-{}", config.project.id, seat, repo.name)
    }
}

/// The Herdr agent name of a reviewer: its seat's name, `<project>-review-<k>`
/// (T-482) — the seat is long-lived, the task under review shows in its title.
fn agent_name(config: &ProjectConfig, seat: &str) -> String {
    // One rule with `names::desired` (T-134 review F1): the agent carries the
    // seat's name, so a name Herdr cleared is restored to the same name the
    // review started with.
    crate::names::agent_name(&config.project.id, seat)
}

/// The packet the reviewer gets: what to review, where the rules are and the
/// exact command to hand the verdict in.
/// T-499: the line a re-review's packet carries when it cannot resume the
/// conversation of the review it continues — the session that review ran in
/// and the review file it wrote, as T-481 does for a lane. Empty when the
/// re-review resumes or keeps that conversation, and for attempt 1.
fn review_recovery_line(
    store: &mut Store,
    config: &ProjectConfig,
    task: &str,
    attempt: i64,
) -> GearResult<String> {
    if attempt < 2 {
        return Ok(String::new());
    }
    let (earlier, milestone) = store.read(|tx| {
        let round = tx
            .rounds_of_task(&config.project.id, task)?
            .into_iter()
            .rev()
            .find(|round| round.role == "review" && round.attempt == attempt - 1);
        let milestone = tx
            .get_task(&config.project.id, task)?
            .and_then(|row| row.milestone);
        Ok((round, milestone))
    })?;
    let Some(round) = earlier else {
        return Ok(String::new());
    };
    let action = store
        .read(|tx| {
            tx.get_meta(&crate::session::review_action_key(
                &config.project.id,
                task,
                attempt,
            ))
        })?
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|json| json["action"].as_str().map(str::to_string))
        .unwrap_or_default();
    // `keep`: the agent already runs on the earlier review's conversation;
    // `resume`: the start resumes it. Everything else starts a new one.
    if matches!(action.as_str(), "keep" | "resume") {
        return Ok(String::new());
    }
    let file = match milestone {
        Some(milestone) => format!(
            "{}/{}.md",
            gear_model::layout::reviews_dir(
                &config.conventions.voyage_dir,
                &config.project.id,
                &milestone
            ),
            task
        ),
        None => format!("{task}.md"),
    };
    let line = match round.sessions.last() {
        Some(session) => format!(
            "The earlier review of this task ran in {} session {session}; its review file is {file}. Read it for reference if your CLI can.\n",
            round.cli
        ),
        None => format!("The earlier review of this task is at {file}; read it for reference.\n"),
    };
    Ok(line)
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn review_packet(
    task: &str,
    attempt: i64,
    version: i64,
    current: i64,
    goal: &str,
    accept: &str,
    done: &str,
    bar: &str,
    candidate: &str,
    remote: &Origin,
    integration: &str,
    audit: bool,
    branch: &str,
    task_branch: &str,
    commit: &str,
    worktree: &str,
    recovery: &str,
    rework: &str,
    feature: &str,
) -> String {
    // Where the review commit goes. In local mode (no remote) it stays on the
    // review's own branch, a local branch the merge takes with the candidate:
    // the task branch is checked out in the lane's worktree, and nothing is
    // pushed.
    let write = match remote.name() {
        Some(remote) => format!(
            "Write the review in your worktree at the path your project uses for reviews, commit it \
             on `{branch}` with the message `{commit}` (replace `{{what}}` with what the commit does) \
             and push it with exactly `git push {remote} HEAD:refs/heads/{task_branch}` (the review \
             commit goes onto the task branch, which is what merges; GEAR refuses the verdict until \
             `{remote}/{task_branch}` holds your commit). If that push is refused because the lane \
             pushed meanwhile, `git pull --no-rebase {remote} {task_branch}` (a merge, never a \
             rebase), then push again."
        ),
        None => format!(
            "Write the review in your worktree at the path your project uses for reviews and commit it \
             on `{branch}` with the message `{commit}` (replace `{{what}}` with what the commit does). \
             There is no remote: nothing is pushed, and the merge takes `{branch}` with the candidate."
        ),
    };
    // T-505: the change-review instruction, or — for a voyage audit — what the
    // audit checks instead: there is no diff, and every gap it finds is a
    // finding.
    let change = if audit {
        format!(
            "Audit {task}: no diff. Check the promise in the goal against the {integration} \
             branch at {candidate}, end to end in normal use. For each point of the promise say \
             met or not, with the evidence (a command and its output). Every gap is a finding, \
             also one outside this audit's slice."
        )
    } else {
        format!(
            "Diff to review: `{fetch}git diff {base}...{candidate}` \
             (three dots: the change since the merge base)",
            fetch = fetch_and(remote),
            base = remote.short(integration),
        )
    };
    // T-282: the task's contract moved past the one this hand-in was made
    // against — the reviewer is told, and still judges the hand-in by its own.
    let newer = if current > version {
        format!("Newer contract: v{current} was written after this hand-in; judge against v{version} and log what v{current} changes.\n")
    } else {
        String::new()
    };
    format!(
        "Review {task} attempt {attempt}. Binding: task {task}, attempt {attempt}, candidate \
         {candidate}, branch {branch}, worktree {worktree}. Check the binding before reading: \
         `pwd` must be the worktree, `git rev-parse --abbrev-ref HEAD` must be the branch, and \
         `git rev-parse HEAD` must be the candidate.\n\
         Run `gear` first (it records that you got this).\n\
         {recovery}{rework}\n\
         Contract: v{version} (the version this hand-in was made against)\n\
         {newer}Goal: {goal}\n\
         Accept: {accept}\n\
         Done (the milestone's sentence): {done}\n\
         Bar (the quality this phase needs): {bar}\n\
         Candidate: {candidate}\n\
         {change}\n\
         {feature}Your worktree: branch `{branch}`, checked out at the candidate.\n\
         \n\
         Rules: `gear --skill review` — the mechanical acceptance you run yourself, \
         the findings with their severity, the review template and the verdict rule.\n\
         \n\
         {write}\n\
         \n\
         Every finding is either blocking or logged: a blocking finding names the part of the \
         done-sentence or the bar it breaks. Fail only for a failed mechanical fact, a P0, or a \
         blocking finding; everything else is logged and does not block.\n\
         \n\
         Hand your verdict in with exactly (the findings as text, one per line, each starting \
         with its id; `--blocking` names the ones that block):\n\
         gear send --kind review --task {task} --attempt {attempt} --verdict <pass|fail> \
         [--blocking <ids>] \"<the path to your review file, or the text>\"\n\
         \n\
         GEAR reads the file and keeps the text of your findings, so the writer reads them from \
         GEAR (the rework note and the task packet): your worktree and your branch may be gone \
         afterwards.\n\
         \n\
         A `fail` becomes the writer's rework: write every finding so the writer can act on it \
         without asking."
    )
}

/// The fetch a diff command starts with: `git fetch <remote> && `, nothing in
/// local mode (every commit is in the one repository).
fn fetch_and(remote: &Origin) -> String {
    match remote.name() {
        Some(remote) => format!("git fetch {remote} && "),
        None => String::new(),
    }
}

/// The key that remembers that the captain was told that the review of a
/// task's attempt waits. The notice is told once per attempt (T-214): a
/// resolved item does not bring the same news back.
fn review_wait_told_key(project: &str, task: &str, attempt: i64) -> String {
    format!("engine.review_wait_told.{project}.{task}.{attempt}")
}

/// Tell the captain that a review waits: one message per task, so the tick
/// does not fill the inbox with the same news. The news is information, not an
/// item that asks the captain for an action (T-370): the lane is not blocked.
fn tell_captain(
    store: &mut Store,
    project: &str,
    task: &ReviewTask,
    reason: &str,
    now: Ts,
) -> GearResult<()> {
    store.write(|tx| {
        let captain = tx.captain_of(project)?.ok_or_else(|| {
            GearError::new(
                ErrorCode::NoTarget,
                format!("project {project} has no captain"),
            )
        })?;
        let told_key = review_wait_told_key(project, &task.task, task.attempt);
        // One message per task: the captain is told once, not every tick.
        // And once per attempt: a resolved item does not bring the same news
        // back on the next tick (T-214).
        let already = tx.get_meta(&told_key)?.is_some()
            || tx
                .actionable_for(project, &captain.id, now)?
                .into_iter()
                .any(|message| message.task.as_deref() == Some(task.task.as_str()));
        if already {
            return Ok(());
        }
        let seq = next_thread_seq(tx, project, &captain.id, now, &task.task)?;
        let sender_gen = tx
            .get_seat(&task.writer)?
            .map(|seat| seat.generation)
            .unwrap_or(0);
        let message = NewMessage {
            meta: None,
            project: project.to_string(),
            thread: format!("{}:{seq}", task.task),
            task: Some(task.task.clone()),
            attempt: Some(task.attempt),
            sender: task.writer.clone(),
            sender_gen,
            recipient: captain.id.clone(),
            kind: MsgKind::System,
            urgent: false,
            body: format!(
                "The review of {} (attempt {}) waits: {reason}, so the \
                 reviewer is queued. The lane is not blocked and carries on with its next task.",
                task.task, task.attempt
            ),
            reply_to: None,
            needs_ack: false,
            state: MsgState::Info,
            created: now,
        };
        tx.insert_message(&message)?;
        // The notice is told once per attempt: remember it, so a later tick
        // does not add it again after the captain resolved the item.
        tx.set_meta(&told_key, &now.to_string())?;
        Ok(())
    })
}

/// The key that remembers that the captain was told that an attempt was handed
/// in while the project has no reviewers to settle it (`[temps]` absent).
fn verdict_wait_key(project: &str, task: &str, attempt: i64) -> String {
    format!("engine.verdict_wait.{project}.{task}.{attempt}")
}

/// A project without `[temps]` has no reviewer: a hand-in would wait in
/// Submitted with nothing telling the captain (another project's M0). Tell the
/// captain once per attempt, on the thread `verdict:<task>:<attempt>`, to
/// settle the attempt in `# Verdicts`.
fn tell_captain_of_hand_ins_without_reviewers(
    store: &mut Store,
    project: &str,
    now: Ts,
) -> GearResult<()> {
    let hand_ins = tasks_to_review(store, project)?;
    if hand_ins.is_empty() {
        return Ok(());
    }
    store.write(|tx| {
        // No captain: nobody to tell.
        let Some(captain) = tx.captain_of(project)? else { return Ok(()) };
        for task in &hand_ins {
            // One message per attempt: a tick does not bring the same news
            // back, and a resolved item stays resolved.
            let key = verdict_wait_key(project, &task.task, task.attempt);
            if tx.get_meta(&key)?.is_some() {
                continue;
            }
            tx.insert_message(&NewMessage {
                meta: None,
                project: project.to_string(),
                thread: format!("verdict:{}:{}", task.task, task.attempt),
                task: Some(task.task.clone()),
                attempt: Some(task.attempt),
                sender: "engine".into(),
                sender_gen: 0,
                recipient: captain.id.clone(),
                kind: MsgKind::System,
                urgent: true,
                body: format!(
                    "{} attempt {} was handed in and this project has no reviewers \
                     ([temps]): settle it in # Verdicts (pass with evidence=, or fail with rework=)",
                    task.task, task.attempt
                ),
                reply_to: None,
                needs_ack: false,
                state: MsgState::Open,
                created: now,
            })?;
            tx.set_meta(&key, &now.to_string())?;
        }
        Ok(())
    })
}

/// T-376: how long a hand-in may wait for its review packet before the
/// captain is rung.
const REVIEW_STALL_S: i64 = 1200;

/// The key that remembers that the captain was told that a hand-in waits
/// without a reviewer's packet.
fn review_stall_key(project: &str, task: &str, attempt: i64) -> String {
    format!("engine.review_stall.{project}.{task}.{attempt}")
}

/// The key that remembers the first tick a reviewer could take a hand-in
/// (T-514): the stall counts from there, not from the hand-in.
fn review_free_since_key(project: &str, task: &str, attempt: i64) -> String {
    format!("engine.review_free_since.{project}.{task}.{attempt}")
}

/// The value of that key while every reviewer held another task's review: a
/// seat that frees later starts the count then (T-514).
const BUSY_SEEN: &str = "-";

/// Whether a reviewer could take a hand-in right now (T-514): a temp seat free
/// for it — a warm `Standby` seat with no review in flight, or a `Released`
/// one — or fewer temp seats holding a slot than the effective count, so a
/// new one can be started. A seat that is starting, working or parked on
/// another task holds its slot and takes no second job.
fn reviewer_free_for_a_hand_in(tx: &Tx<'_>, project: &str, quota: i64) -> GearResult<bool> {
    let mut occupying = 0;
    for seat in tx.seats_of_project(project)? {
        if seat.role != SeatRole::Temp || seat.state == SeatState::Retired {
            continue;
        }
        let in_flight = tx
            .get_meta(&pending_review_key(&seat.id))?
            .is_some_and(|value| !value.is_empty());
        if occupies_quota(seat.state) || seat.state == SeatState::Unknown {
            // A warm seat with no job of its own takes this hand-in, a warm
            // start cut short too.
            if !in_flight
                && (seat.state == SeatState::Standby
                    || (seat.state == SeatState::Starting && seat.task_id.is_none()))
            {
                return Ok(true);
            }
            occupying += 1;
            continue;
        }
        // Released, or any other state outside the quota: free when nothing is
        // queued on it.
        if !in_flight {
            return Ok(true);
        }
    }
    Ok(occupying < quota)
}

/// T-376: ring the captain, once per attempt, for every hand-in that has
/// waited `REVIEW_STALL_S` without a reviewer's packet: no Confirmed `Deliver`
/// op of a temp seat exists for that task and attempt, so the packet never
/// reached a reviewer. The message names the seats (their state and task) so
/// the captain can look at the reviewer panes, or settle the attempt himself.
fn tell_captain_of_a_review_stall(
    store: &mut Store,
    project: &str,
    config: &ProjectConfig,
    now: Ts,
) -> GearResult<()> {
    let hand_ins = tasks_to_review(store, project)?;
    if hand_ins.is_empty() {
        return Ok(());
    }
    // T-514: the reviewer count in effect, as the hand-in pass reads it.
    let quota = i64::from(crate::release::effective_temps(
        store,
        project,
        config.quota.temps,
    )?);
    store.write(|tx| {
        let reviewer_free = reviewer_free_for_a_hand_in(tx, project, quota)?;
        // No captain: nobody to tell.
        let Some(captain) = tx.captain_of(project)? else {
            return Ok(());
        };
        // The temp seats of the project: the reviewers the captain looks at.
        let mut seats = Vec::new();
        for seat in tx.seats_of_project(project)? {
            if seat.role != SeatRole::Temp || seat.state == SeatState::Retired {
                continue;
            }
            seats.push(format!(
                "{}: {}, {}",
                seat.id,
                seat.state.as_str(),
                seat.task_id.as_deref().unwrap_or("-")
            ));
        }
        for task in &hand_ins {
            // One message per attempt: a tick does not bring the same news
            // back, and a resolved item stays resolved.
            let key = review_stall_key(project, &task.task, task.attempt);
            if tx.get_meta(&key)?.is_some() {
                continue;
            }
            let Some(handed_in) = tx
                .attempt_times(project, &task.task, task.attempt)?
                .handed_in
            else {
                continue;
            };
            // A packet the reviewer confirmed reached a reviewer: the hand-in
            // is not stalled, whatever the tick's report says — and the count
            // of a later hand-in of the same attempt starts over (T-514).
            // T-523: the project's confirmed deliveries, read by kind.
            let reached = tx
                .ops_of_kind_in_states(project, OpKind::Deliver, &[OpState::Confirmed])?
                .into_iter()
                .any(|op| {
                    op.task.as_deref() == Some(task.task.as_str())
                        && op.attempt == Some(task.attempt)
                        && tx
                            .get_seat(&op.seat)
                            .is_ok_and(|seat| seat.is_some_and(|seat| seat.role == SeatRole::Temp))
                });
            if reached {
                tx.set_meta(
                    &review_free_since_key(project, &task.task, task.attempt),
                    "",
                )?;
                continue;
            }
            // T-480: a rework's review waits for the seat that reviewed the
            // attempt before it. While that seat works on another review the
            // hand-in is queued behind it by design, not stalled.
            if task.attempt >= 2 {
                let waits_for_its_reviewer = tx
                    .rounds_of_task(project, &task.task)?
                    .into_iter()
                    .rev()
                    .find(|round| round.role == "review" && round.attempt == task.attempt - 1)
                    .map(|round| tx.get_seat(&round.seat))
                    .transpose()?
                    .flatten()
                    .is_some_and(|seat| {
                        seat.state == SeatState::Active
                            && seat.task_id.as_deref().is_some_and(|t| t != task.task)
                    });
                if waits_for_its_reviewer {
                    continue;
                }
            }
            // T-514: the 20 minutes count from the first tick a reviewer could
            // take this hand-in. While every seat is on another task's review
            // the hand-in is next in line, not stalled: nothing rings, and the
            // count starts again once a seat frees.
            let free_key = review_free_since_key(project, &task.task, task.attempt);
            let free_since = if reviewer_free {
                match tx.get_meta(&free_key)?.as_deref() {
                    // The count is already running.
                    Some(value) if !value.is_empty() && value != BUSY_SEEN => {
                        value.parse::<i64>().unwrap_or(now)
                    }
                    // A seat was busy on an earlier tick: the count starts now.
                    Some(BUSY_SEEN) => {
                        tx.set_meta(&free_key, &now.to_string())?;
                        now
                    }
                    // A seat was free from the hand-in on: the count is the
                    // hand-in's, as before (T-514).
                    _ => {
                        tx.set_meta(&free_key, &handed_in.to_string())?;
                        handed_in
                    }
                }
            } else {
                // Every seat is on another task's review: nothing rings, and
                // the count of a later free seat starts when it frees.
                tx.set_meta(&free_key, BUSY_SEEN)?;
                continue;
            };
            if now - free_since < REVIEW_STALL_S {
                continue;
            }
            tx.insert_message(&NewMessage {
                meta: None,
                project: project.to_string(),
                thread: format!("review-stall:{}:{}", task.task, task.attempt),
                task: Some(task.task.clone()),
                attempt: Some(task.attempt),
                sender: "engine".into(),
                sender_gen: 0,
                recipient: captain.id.clone(),
                kind: MsgKind::System,
                urgent: true,
                body: format!(
                    "{} attempt {} was handed in {} min ago and no reviewer has its packet: \
                     the seats are {}; look at the reviewer panes, or settle it in # Verdicts \
                     after reading the candidate yourself",
                    task.task,
                    task.attempt,
                    (now - handed_in) / 60,
                    seats.join("; ")
                ),
                reply_to: None,
                needs_ack: false,
                state: MsgState::Open,
                created: now,
            })?;
            tx.set_meta(&key, &now.to_string())?;
        }
        Ok(())
    })
}

/// The next free thread number for `prefix`: the highest one still open, plus
/// one, skipping threads that exist (the same rule as `gear send`).
fn next_thread_seq(
    tx: &Tx<'_>,
    project: &str,
    recipient: &str,
    now: Ts,
    prefix: &str,
) -> GearResult<u32> {
    let mut seq = tx
        .actionable_for(project, recipient, now)?
        .iter()
        .filter_map(|message| {
            message
                .thread
                .strip_prefix(prefix)?
                .strip_prefix(':')?
                .parse::<u32>()
                .ok()
        })
        .max()
        .unwrap_or(0);
    loop {
        seq += 1;
        if seq > 10_000 {
            return Err(GearError::new(
                ErrorCode::BadFormat,
                format!("too many threads named {prefix}:* in project {project}"),
            ));
        }
        if tx
            .thread_messages(project, &format!("{prefix}:{seq}"))?
            .is_empty()
        {
            return Ok(seq);
        }
    }
}

/// Why a Herdr step did not succeed; the step is named in the reason.
fn step_failure<T>(step: &str, outcome: &Outcome<T>) -> String {
    match outcome {
        Outcome::Refused { code, message } => {
            format!("{step}: refused ({code}): {message}")
        }
        Outcome::Uncertain { reason } => format!("{step}: uncertain: {reason}"),
        Outcome::Ok(_) => format!("{step}: succeeded"),
    }
}

/// A failed start: the seat's outcome is unknown, a human decides (design/10:
/// "Start timeout / unknown outcome → UNKNOWN (occupies quota); no second one
/// is opened"). A temp seat has no direct way from Queued to Unknown, so it
/// passes through Starting (gear-model's temp transitions).
fn park(store: &mut Store, seat_id: &str, reason: &str, now: Ts) -> GearResult<()> {
    store.write(|tx| {
        let seat = tx
            .get_seat(seat_id)?
            .ok_or_else(|| GearError::new(ErrorCode::NoTarget, format!("no seat {seat_id}")))?;
        // A queued or freed (warm) seat that fails to start passes through
        // Starting, so its failure is recorded instead of failing the tick.
        let from = if matches!(seat.state, SeatState::Queued | SeatState::Released) {
            gear_model::state::require_transition(
                SeatState::can_transition(seat.role, seat.state, SeatState::Starting),
                "seat",
                seat.state.as_str(),
                SeatState::Starting.as_str(),
            )?;
            tx.set_seat_state(seat_id, SeatState::Starting, Some("starting"), now)?;
            SeatState::Starting
        } else {
            seat.state
        };
        // A seat already Active (a feature's reviewer kept for its next light
        // check) may not go to Unknown: it goes to NeedsCheck, and a seat that
        // can take neither stays as it is. A failed start never fails the tick
        // (GEAR 2026-11-05: `seat: active -> unknown` stopped every tick of the
        // project for 40 minutes and held T-602's merge).
        let to = if SeatState::can_transition(seat.role, from, SeatState::Unknown) {
            SeatState::Unknown
        } else if SeatState::can_transition(seat.role, from, SeatState::NeedsCheck) {
            SeatState::NeedsCheck
        } else {
            return Ok(());
        };
        tx.set_seat_state(seat_id, to, Some(reason), now)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gear_herdr::fake::{Call, FakeHerdr};
    use gear_model::{OpState, TaskState};
    use gear_store::{
        testing, AttemptRow, BindingRow, BindingStatus, ContractRow, ProjectRow, TaskRow,
    };

    const T0: i64 = 1_800_000_000;

    /// The worktree path a rendered packet names in the tests (T-456).
    const WORKTREE: &str = "/fake-worktrees/review-t1";

    /// The review chain of the test config: the **entry form** (T-35) — the
    /// CLI and the reasoning effort are the entry's.
    const REVIEW_CHAIN: &str = r#"review = [{ model = "gpt-6.1-sol", cli = "codex", args = ["-c", "model_reasoning_effort=high"] }]"#;
    /// The same chain in the old plain form: the CLI is the temps kind.
    const REVIEW_CHAIN_PLAIN: &str = r#"review = ["gpt-6.1-sol"]"#;

    /// A project with one lane, one reviewer kind (codex) and one free temp
    /// slot.
    const CONFIG: &str = r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"

[quota]
lanes = 1
temps = 1

[captain]
pane = "w1:p9"
kind = "claude"
profile = "claude"

[[lanes]]
name = "heat"
duty = "everything"
owns = ["src/"]
kind = "opencode"
profile = "opencode"

[temps]
kind = "codex"
profile = "codex"

[models]
lanes = ["minimax-cn/MiniMax-M3.1-Flash"]
review = [{ model = "gpt-6.1-sol", cli = "codex", args = ["-c", "model_reasoning_effort=high"] }]
"#;

    /// The same project without a free temp slot.
    const CONFIG_NO_SLOT: &str = r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"

[quota]
lanes = 1
temps = 0

[captain]
pane = "w1:p9"
kind = "claude"
profile = "claude"

[[lanes]]
name = "heat"
duty = "everything"
owns = ["src/"]
kind = "opencode"
profile = "opencode"

[temps]
kind = "codex"
profile = "codex"

[models]
lanes = ["minimax-cn/MiniMax-M3.1-Flash"]
review = [{ model = "gpt-6.1-sol", cli = "codex", args = ["-c", "model_reasoning_effort=high"] }]
"#;

    /// The same project with room for two temp seats: both can be busy.
    const CONFIG_TWO_SLOTS: &str = r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"

[quota]
lanes = 1
temps = 2

[captain]
pane = "w1:p9"
kind = "claude"
profile = "claude"

[[lanes]]
name = "heat"
duty = "everything"
owns = ["src/"]
kind = "opencode"
profile = "opencode"

[temps]
kind = "codex"
profile = "codex"

[models]
lanes = ["minimax-cn/MiniMax-M3.1-Flash"]
review = [{ model = "gpt-6.1-sol", cli = "codex", args = ["-c", "model_reasoning_effort=high"] }]
"#;

    /// The same project with no `[temps]` at all: no reviewer can start.
    const CONFIG_NO_REVIEWERS: &str = r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"

[quota]
lanes = 1
temps = 1

[captain]
pane = "w1:p9"
kind = "claude"
profile = "claude"

[[lanes]]
name = "heat"
duty = "everything"
owns = ["src/"]
kind = "opencode"
profile = "opencode"

[models]
lanes = ["minimax-cn/MiniMax-M3.1-Flash"]
review = [{ model = "gpt-6.1-sol", cli = "codex", args = ["-c", "model_reasoning_effort=high"] }]
"#;

    /// An engine that knows the codex profile.
    fn cfg() -> EngineCfg {
        let mut cfg = EngineCfg {
            db_path: crate::testtmp::temp("gear-engine-tests")
                .join("gear.db")
                .to_string_lossy()
                .into_owned(),
            ..Default::default()
        };
        for kind in ["codex", "opencode", "claude"] {
            cfg.profiles
                .insert(kind.to_string(), gear_herdr::builtin(kind).unwrap());
        }
        cfg
    }

    /// A project with one lane whose task T-1 was handed in (the attempt is
    /// Submitted with a candidate, the task is Verifying).
    fn world(config_toml: &str) -> Store {
        world_mechanical(config_toml, None)
    }

    /// The verdict the seat handed in for its last review (T-455): a warm seat
    /// is free only when its last job's hand-in is recorded.
    fn judged(
        tx: &gear_store::Tx<'_>,
        task: &str,
        attempt: i64,
        seat: &str,
        passed: bool,
    ) -> GearResult<()> {
        tx.insert_review_verdict(&gear_store::ReviewVerdictRow {
            project: "p".into(),
            task: task.into(),
            attempt,
            passed,
            findings: if passed { "ok".into() } else { "rework".into() },
            by_seat: seat.into(),
            created: T0,
        })
    }

    /// The same world with the contract carrying `mechanical` (T-273): the
    /// reason the task is judged by its merge gate alone.
    fn world_mechanical(config_toml: &str, mechanical: Option<&str>) -> Store {
        REVIEW_GIT_FAKE.with(|fake| fake.set(true));
        REVIEW_GIT_CALLS.with(|calls| calls.borrow_mut().clear());
        REVIEW_GIT_FAIL.with(|fail| fail.set(false));
        REVIEW_GIT_FAIL_ON.with(|on| *on.borrow_mut() = None);
        REVIEW_GIT_FAIL_TEXT.with(|text| *text.borrow_mut() = None);
        let mut store = Store::open_in_memory().unwrap();
        store
            .write(|tx| {
                tx.insert_project(&ProjectRow {
                    id: "p".into(),
                    herdr_session: "sess".into(),
                    config_toml: config_toml.into(),
                    config_version: 1,
                    quota_lanes: 1,
                    quota_temps: 1,
                    quota_includes_captain: false,
                    plan_version: 0,
                    created: T0,
                })?;
                testing::seed_active_seat(
                    tx,
                    "p",
                    "heat",
                    SeatRole::Lane,
                    "w1:p1",
                    "opencode",
                    T0,
                )?;
                testing::seed_active_seat(
                    tx,
                    "p",
                    "captain",
                    SeatRole::Captain,
                    "w1:p9",
                    "claude",
                    T0,
                )?;
                tx.insert_task(&TaskRow {
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                    project: "p".into(),
                    id: "T-1".into(),
                    rank: 1,
                    state: TaskState::Ready,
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
                    estimate_min: None,
                    issue: None,
                    updated: T0,
                })?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    version: 1,
                    goal: "the goal".into(),
                    accept: "the accept criteria".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0,
                    mechanical: mechanical.map(str::to_string),
                })?;
                // The lane hands the result in.
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 1, T0)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    1,
                    1,
                    "abc1234",
                    "ops/reports/T-1.md",
                    T0,
                )?;
                Ok(())
            })
            .unwrap();
        store
    }

    /// The worktrees the engine created: (branch, base).
    fn worktrees(herdr: &FakeHerdr) -> Vec<(String, String)> {
        herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::WorktreeCreate { branch, base, .. } => Some((branch.clone(), base.clone())),
                _ => None,
            })
            .collect()
    }

    /// The agents the engine started: (kind, args).
    fn starts(herdr: &FakeHerdr) -> Vec<(String, Vec<String>)> {
        herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::AgentStart { kind, args, .. } => Some((kind.clone(), args.clone())),
                _ => None,
            })
            .collect()
    }

    /// The messages the captain got on a thread.
    fn thread(store: &mut Store, name: &str) -> Vec<gear_store::MessageRow> {
        store.read(|tx| tx.thread_messages("p", name)).unwrap()
    }

    /// v0.4.8: a hand-in in a project without `[temps]` reaches the captain —
    /// once per attempt, on the thread `verdict:<task>:<attempt>`.
    /// Local mode: the review packet names no remote. The diff is read from
    /// the local integration branch, and the review commit stays on the
    /// review's own branch: nothing to fetch, nothing to push.
    #[test]
    fn a_local_mode_review_packet_names_no_remote_and_no_push() {
        let packet = review_packet(
            "T-1",
            1,
            1,
            1,
            "goal",
            "accept",
            "done",
            "bar",
            "abc123",
            &Origin::Local,
            "dev",
            false,
            "review/t1",
            "heat/t1",
            "review(T-1): {what}",
            "/wt",
            "",
            "",
            "",
        );
        assert!(packet.contains("`git diff dev...abc123`"), "{packet}");
        assert!(packet.contains("commit it on `review/t1`"), "{packet}");
        for word in ["origin", "fetch", "pull", "git push"] {
            assert!(!packet.contains(word), "{word:?} in {packet}");
        }
    }

    #[test]
    fn a_hand_in_without_reviewers_tells_the_captain_once_per_attempt() {
        let mut store = world(CONFIG_NO_REVIEWERS);
        let mut herdr = FakeHerdr::new();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        let told = thread(&mut store, "verdict:T-1:1");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].recipient, "p:captain");
        assert_eq!(told[0].kind, MsgKind::System);
        assert_eq!(told[0].state, MsgState::Open);
        assert!(told[0].urgent);
        assert_eq!(told[0].task.as_deref(), Some("T-1"));
        assert_eq!(told[0].attempt, Some(1));
        assert_eq!(
            told[0].body,
            "T-1 attempt 1 was handed in and this project has no reviewers ([temps]): settle it in # Verdicts (pass with evidence=, or fail with rework=)"
        );
        assert!(store
            .read(|tx| tx.get_meta("engine.verdict_wait.p.T-1.1"))
            .unwrap()
            .is_some());

        // A second tick adds none.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        assert_eq!(thread(&mut store, "verdict:T-1:1").len(), 1);

        // A second attempt of the same task gives one more.
        store
            .write(|tx| {
                tx.insert_review_verdict(&gear_store::ReviewVerdictRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 1,
                    passed: false,
                    findings: "the edge case".into(),
                    by_seat: "p:review-1".into(),
                    created: T0 + 25,
                })?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Rejected;
                tx.update_attempt(&attempt)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Ready;
                tx.update_task(&task)?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 30)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 30)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    2,
                    1,
                    "def5678",
                    "ops/reports/T-1.md",
                    T0 + 30,
                )
                .map(|_| ())
            })
            .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 40,
        )
        .unwrap();
        assert_eq!(
            thread(&mut store, "verdict:T-1:1").len(),
            1,
            "attempt 1 stays one"
        );
        let second = thread(&mut store, "verdict:T-1:2");
        assert_eq!(second.len(), 1, "{second:?}");
        assert!(
            second[0].body.starts_with("T-1 attempt 2 "),
            "{}",
            second[0].body
        );
        assert!(store
            .read(|tx| tx.get_meta("engine.verdict_wait.p.T-1.2"))
            .unwrap()
            .is_some());
    }

    /// With `[temps]` a reviewer starts and the captain hears nothing on the
    /// verdict thread.
    #[test]
    fn with_reviewers_a_hand_in_tells_the_captain_nothing_on_the_verdict_thread() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("wt1:p1", "codex", gear_herdr::AgentStatus::Idle);

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        assert_eq!(thread(&mut store, "verdict:T-1:1").len(), 0);
        assert!(store
            .read(|tx| tx.get_meta("engine.verdict_wait.p.T-1.1"))
            .unwrap()
            .is_none());
    }

    /// T-273: a mechanical hand-in gets no reviewer. It is settled as a pass
    /// in the same tick — accepted with the engine's evidence, the merge op
    /// queued exactly as for a captain's pass — and the captain gets one Info
    /// line on `mechanical:<task>`.
    #[test]
    fn a_mechanical_hand_in_is_settled_without_review() {
        let mut store = world_mechanical(CONFIG, Some("delete three dead fns"));
        let mut herdr = FakeHerdr::new();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        // The tick report says a task settled without a reviewer.
        assert_eq!(report.settled, vec!["p:T-1/1".to_string()], "{report:?}");
        assert!(report.settle_failed.is_empty(), "{report:?}");
        assert!(report.started.is_empty(), "{report:?}");

        // No reviewer: no seat, no worktree, no agent.
        assert!(starts(&herdr).is_empty(), "{:?}", starts(&herdr));
        assert!(worktrees(&herdr).is_empty());
        let temps = store
            .read(|tx| tx.seats_of_project("p"))
            .unwrap()
            .into_iter()
            .filter(|seat| seat.role == SeatRole::Temp)
            .count();
        assert_eq!(temps, 0, "no review seat starts");

        // The attempt is accepted and the task done.
        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.state, AttemptState::Accepted);
        assert_eq!(
            store
                .read(|tx| tx.get_task("p", "T-1"))
                .unwrap()
                .unwrap()
                .state,
            TaskState::Done
        );
        let verdict = store
            .read(|tx| tx.verdicts_of_task("p", "T-1"))
            .unwrap()
            .pop()
            .unwrap();
        assert!(verdict.passed);
        assert_eq!(
            verdict.evidence.as_deref(),
            Some("mechanical: delete three dead fns")
        );
        assert_eq!(verdict.by_seat, "engine");
        assert_eq!(verdict.candidate, "abc1234");
        assert_eq!(verdict.attempt, 1);
        assert_eq!(verdict.contract_version, 1);

        // The merge follows as for a captain's pass: the merge step queues the
        // op for the accepted attempt (the same path a captain's pass takes).
        crate::merge::merge_passed(&mut store, &mut herdr, &cfg(), "p", T0 + 11).unwrap();
        let mut merges: Vec<_> = Vec::new();
        for state in [OpState::Intended, OpState::Executing] {
            merges.extend(
                store
                    .read(|tx| tx.ops_in_state("p", state))
                    .unwrap()
                    .into_iter()
                    .filter(|op| op.kind == OpKind::Merge),
            );
        }
        assert_eq!(merges.len(), 1, "{merges:?}");
        assert_eq!(merges[0].task.as_deref(), Some("T-1"));
        assert_eq!(merges[0].attempt, Some(1));

        // One Info line for the captain.
        let told = thread(&mut store, "mechanical:T-1");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].recipient, "p:captain");
        assert_eq!(told[0].kind, MsgKind::System);
        assert_eq!(told[0].state, MsgState::Info);
        assert!(!told[0].urgent);
        assert_eq!(
            told[0].body,
            "T-1 settled without review: mechanical (delete three dead fns); the merge gate decides"
        );

        // A second tick adds nothing.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        assert_eq!(thread(&mut store, "mechanical:T-1").len(), 1);
        assert_eq!(
            store
                .read(|tx| tx.verdicts_of_task("p", "T-1"))
                .unwrap()
                .len(),
            1
        );
        assert!(starts(&herdr).is_empty());
    }

    /// T-273 (F1 of its review): a mechanical hand-in merges on its gate
    /// alone, so it is settled in a project without `[temps]` too — no
    /// reviewer configuration is needed for that, and the captain gets no
    /// manual-settlement request for it.
    #[test]
    fn a_mechanical_hand_in_settles_without_reviewers() {
        let mut store = world_mechanical(CONFIG_NO_REVIEWERS, Some("delete three dead fns"));
        let mut herdr = FakeHerdr::new();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        assert_eq!(report.settled, vec!["p:T-1/1".to_string()], "{report:?}");
        assert!(report.settle_failed.is_empty(), "{report:?}");
        assert!(report.started.is_empty(), "{report:?}");
        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(
            attempt.state,
            AttemptState::Accepted,
            "no reviewer is needed: {report:?}"
        );
        let verdict = store
            .read(|tx| tx.verdicts_of_task("p", "T-1"))
            .unwrap()
            .pop()
            .unwrap();
        assert!(verdict.passed);
        assert_eq!(
            verdict.evidence.as_deref(),
            Some("mechanical: delete three dead fns")
        );
        assert_eq!(verdict.by_seat, "engine");
        // The merge follows as for a captain's pass.
        crate::merge::merge_passed(&mut store, &mut herdr, &cfg(), "p", T0 + 11).unwrap();
        let mut merges: Vec<_> = Vec::new();
        for state in [OpState::Intended, OpState::Executing] {
            merges.extend(
                store
                    .read(|tx| tx.ops_in_state("p", state))
                    .unwrap()
                    .into_iter()
                    .filter(|op| op.kind == OpKind::Merge),
            );
        }
        assert_eq!(merges.len(), 1, "the merge is queued: {merges:?}");
        assert_eq!(merges[0].task.as_deref(), Some("T-1"));
        // One Info line, and no manual-settlement request for it.
        assert_eq!(thread(&mut store, "mechanical:T-1").len(), 1);
        assert!(
            thread(&mut store, "verdict:T-1:1").is_empty(),
            "no manual-settlement request"
        );
    }

    /// T-273 contract v2 (hull's question M-4507): a mechanical task whose
    /// attempt works to an older contract than the task carries now is
    /// reviewed as today — its pass could not be written, and the reviewer
    /// judges what the change asks for.
    #[test]
    fn a_mechanical_hand_in_on_an_older_contract_is_reviewed() {
        let mut store = world(CONFIG);
        store
            .write(|tx| {
                // The task moved to v2, which is where the reason lives; the
                // hand-in still works to v1.
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    version: 2,
                    goal: "the goal".into(),
                    accept: "the accept criteria".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0 + 1,
                    mechanical: Some("delete three dead fns".into()),
                })?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.contract_version = 2;
                tx.update_task(&task)
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("wt1:p1", "codex", gear_herdr::AgentStatus::Idle);

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.adopted_version, 1);
        assert_eq!(attempt.state, AttemptState::Submitted, "nothing settles it");
        assert!(store
            .read(|tx| tx.verdicts_of_task("p", "T-1"))
            .unwrap()
            .is_empty());
        assert!(
            thread(&mut store, "mechanical:T-1").is_empty(),
            "no mechanical line"
        );
        assert!(report.settled.is_empty(), "{report:?}");
        let temps = store
            .read(|tx| tx.seats_of_project("p"))
            .unwrap()
            .into_iter()
            .filter(|seat| seat.role == SeatRole::Temp)
            .count();
        assert_eq!(temps, 1, "the reviewer judges the change");
    }

    /// The world of T-589: the task handed in by `world_mechanical`, marked with
    /// the feature `feature` and, when `carrier` names one, that feature's
    /// integration task.
    fn world_feature(feature: &str, carrier: Option<&str>) -> Store {
        let mut store = world_mechanical(CONFIG, None);
        store
            .write(|tx| {
                tx.set_task_feature("p", "T-1", feature)?;
                tx.set_feature_carrier("p", feature, carrier.unwrap_or("T-9"))
            })
            .unwrap();
        store
    }

    /// The merge ops the project queued, in any state.
    fn merge_ops(store: &mut Store) -> Vec<gear_store::OpRow> {
        let mut merges: Vec<_> = Vec::new();
        for state in [OpState::Intended, OpState::Executing] {
            merges.extend(
                store
                    .read(|tx| tx.ops_in_state("p", state))
                    .unwrap()
                    .into_iter()
                    .filter(|op| op.kind == OpKind::Merge),
            );
        }
        merges
    }

    /// T-589: a member of a feature is accepted at hand-in — no full review is
    /// started and its merge into the feature's branch queues at once. T-590:
    /// its accepted attempt gets the feature's light stage check.
    #[test]
    fn a_feature_members_hand_in_is_accepted_without_a_review() {
        let mut store = world_feature("F-1", None);
        let mut herdr = FakeHerdr::new();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        assert_eq!(report.settled, vec!["p:T-1/1".to_string()], "{report:?}");
        assert!(report.settle_failed.is_empty(), "{report:?}");
        // T-590: the one seat it starts is the feature's light stage check,
        // never the member's review.
        assert_eq!(report.started, vec!["p:review-1".to_string()], "{report:?}");
        assert!(
            store
                .read(|tx| tx.rounds_of_task("p", "T-1"))
                .unwrap()
                .iter()
                .all(|round| round.role != "review"),
            "no full review of the member starts"
        );
        let marker: serde_json::Value = serde_json::from_str(
            &store
                .read(|tx| tx.stage_check("p", "T-1", 1))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(marker["state"], "running", "its stage check runs");

        // The attempt is accepted and the task done: the review of the next
        // task is where the work is looked at (stage 2).
        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.state, AttemptState::Accepted);
        assert_eq!(
            store
                .read(|tx| tx.get_task("p", "T-1"))
                .unwrap()
                .unwrap()
                .state,
            TaskState::Done
        );
        let verdict = store
            .read(|tx| tx.verdicts_of_task("p", "T-1"))
            .unwrap()
            .pop()
            .unwrap();
        assert!(verdict.passed);
        assert_eq!(
            verdict.evidence.as_deref(),
            Some("feature F-1: accepted at hand-in without a review")
        );
        assert_eq!(verdict.by_seat, "engine");
        assert_eq!(verdict.candidate, "abc1234");

        // The merge queues at once, as for a captain's pass.
        crate::merge::merge_passed(&mut store, &mut herdr, &cfg(), "p", T0 + 11).unwrap();
        let merges = merge_ops(&mut store);
        assert_eq!(merges.len(), 1, "{merges:?}");
        assert_eq!(merges[0].task.as_deref(), Some("T-1"));
        assert_eq!(merges[0].attempt, Some(1));

        // One Info line for the captain, and a second tick adds nothing.
        let told = thread(&mut store, "feature:T-1");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].recipient, "p:captain");
        assert_eq!(told[0].state, MsgState::Info);
        assert!(!told[0].urgent);
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        assert_eq!(thread(&mut store, "feature:T-1").len(), 1);
        assert_eq!(
            store
                .read(|tx| tx.verdicts_of_task("p", "T-1"))
                .unwrap()
                .len(),
            1
        );
    }

    /// T-589: a rework of a member (the captain's attempt 2) is settled the same
    /// way: no reviewer, and its merge queues.
    #[test]
    fn a_feature_members_rework_is_accepted_without_a_review() {
        let mut store = world_feature("F-1", None);
        store
            .write(|tx| {
                tx.insert_attempt(&AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-1".into(),
                    n: 2,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Submitted,
                    candidate: Some("def5678".into()),
                    report: None,
                    safe_point: None,
                    started: T0 + 5,
                    updated: T0 + 5,
                })
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        assert_eq!(report.settled, vec!["p:T-1/2".to_string()], "{report:?}");
        // T-590: the accepted rework gets the feature's light stage check; no
        // full review of the member starts.
        assert!(
            store
                .read(|tx| tx.rounds_of_task("p", "T-1"))
                .unwrap()
                .iter()
                .all(|round| round.role != "review"),
            "no full review of the member starts"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_attempt("p", "T-1", 2))
                .unwrap()
                .unwrap()
                .state,
            AttemptState::Accepted,
            "the rework is accepted at hand-in: {report:?}"
        );
        crate::merge::merge_passed(&mut store, &mut herdr, &cfg(), "p", T0 + 11).unwrap();
        let merges = merge_ops(&mut store);
        assert_eq!(merges.len(), 1, "{merges:?}");
        assert_eq!(merges[0].attempt, Some(2));
    }

    /// T-589: the feature's own integration task is not a member: its hand-in
    /// waits for a review, as stage 1 has it.
    #[test]
    fn a_feature_integration_tasks_hand_in_still_waits_for_a_review() {
        let mut store = world_feature("F-1", Some("T-1"));
        let mut herdr = FakeHerdr::new();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        assert!(report.settled.is_empty(), "{report:?}");
        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.state, AttemptState::Submitted, "nothing settles it");
        assert!(store
            .read(|tx| tx.verdicts_of_task("p", "T-1"))
            .unwrap()
            .is_empty());
        assert!(
            thread(&mut store, "feature:T-1").is_empty(),
            "no feature line"
        );
        let temps = store
            .read(|tx| tx.seats_of_project("p"))
            .unwrap()
            .into_iter()
            .filter(|seat| seat.role == SeatRole::Temp)
            .count();
        assert_eq!(temps, 1, "the reviewer judges the integration");
    }

    /// T-589: a task with no feature is reviewed as today.
    #[test]
    fn a_task_with_no_feature_is_reviewed_as_today() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        assert!(report.settled.is_empty(), "{report:?}");
        assert!(report.settle_failed.is_empty(), "{report:?}");
        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.state, AttemptState::Submitted, "nothing settles it");
        assert!(store
            .read(|tx| tx.verdicts_of_task("p", "T-1"))
            .unwrap()
            .is_empty());
        assert!(
            thread(&mut store, "feature:T-1").is_empty(),
            "no feature line"
        );
        let temps = store
            .read(|tx| tx.seats_of_project("p"))
            .unwrap()
            .into_iter()
            .filter(|seat| seat.role == SeatRole::Temp)
            .count();
        assert_eq!(temps, 1, "the reviewer starts as before");
    }

    /// T-273: a task without `mechanical` is reviewed as today.
    #[test]
    fn a_hand_in_without_mechanical_still_starts_a_review() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("wt1:p1", "codex", gear_herdr::AgentStatus::Idle);

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.state, AttemptState::Submitted, "nothing settles it");
        assert!(store
            .read(|tx| tx.verdicts_of_task("p", "T-1"))
            .unwrap()
            .is_empty());
        assert!(
            thread(&mut store, "mechanical:T-1").is_empty(),
            "no mechanical line"
        );
        let temps = store
            .read(|tx| tx.seats_of_project("p"))
            .unwrap()
            .into_iter()
            .filter(|seat| seat.role == SeatRole::Temp)
            .count();
        assert_eq!(temps, 1, "the reviewer starts as before");
    }

    /// T-273: a push of a mechanical task starts no direction check.
    #[test]
    fn a_push_of_a_mechanical_task_starts_no_direction_check() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm one && git remote add origin ../origin.git");
        publish(&work, "dev");
        publish(&work, "heat/t1");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world_mechanical(&text, Some("delete three dead fns"));
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                task.milestone = Some("M5".into());
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let mut herdr = FakeHerdr::new();

        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        assert_eq!(
            store
                .read(|tx| tx.get_meta(&direction_key("p", "T-1", 1)))
                .unwrap(),
            None,
            "a mechanical task's push starts no direction check"
        );
        let rounds = store.read(|tx| tx.rounds_of_task("p", "T-1")).unwrap();
        assert_eq!(
            rounds
                .iter()
                .filter(|round| round.role == "direction")
                .count(),
            0
        );
        assert!(starts(&herdr).is_empty(), "{:?}", starts(&herdr));
    }

    /// T-63: the reviewer is sent the contract the hand-in was made against —
    /// the newest version at hand-in time, not the attempt's first one (M2.1:
    /// T-58's reviewer got v1 after the lane reworked to v2 and asked the
    /// captain which governs).
    #[test]
    fn the_review_packet_follows_the_hand_ins_contract_version() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .write(|tx| {
                tx.insert_project(&ProjectRow {
                    id: "p".into(),
                    herdr_session: "sess".into(),
                    config_toml: CONFIG.into(),
                    config_version: 1,
                    quota_lanes: 1,
                    quota_temps: 1,
                    quota_includes_captain: false,
                    plan_version: 0,
                    created: T0,
                })?;
                testing::seed_active_seat(
                    tx,
                    "p",
                    "heat",
                    SeatRole::Lane,
                    "w1:p1",
                    "opencode",
                    T0,
                )?;
                testing::seed_active_seat(
                    tx,
                    "p",
                    "captain",
                    SeatRole::Captain,
                    "w1:p9",
                    "claude",
                    T0,
                )?;
                tx.insert_task(&TaskRow {
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                    project: "p".into(),
                    id: "T-1".into(),
                    rank: 1,
                    state: TaskState::Ready,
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
                    estimate_min: None,
                    issue: None,
                    updated: T0,
                })?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    version: 1,
                    goal: "the first goal".into(),
                    accept: "the first criteria".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0,
                    mechanical: None,
                })?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 1, T0)
            })
            .unwrap();
        // The captain rewrites the contract while the lane works on it.
        store
            .write(|tx| {
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    version: 2,
                    goal: "the revised goal".into(),
                    accept: "the revised criteria".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0 + 5,
                    mechanical: None,
                })?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.contract_version = 2;
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.pending_update = Some(2);
                tx.update_attempt(&attempt)
            })
            .unwrap();
        // The lane's page showed v2, so it works to v2 and hands in under it.
        store
            .write(|tx| gear_app::tasks::adopt_contract(tx, "p", "T-1", 1, 2, T0 + 10).map(|_| ()))
            .unwrap();
        store
            .write(|tx| {
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    1,
                    2,
                    "abc1234",
                    "ops/reports/T-1.md",
                    T0 + 20,
                )
            })
            .unwrap();

        let config = gear_app::config::parse(CONFIG).unwrap();
        let packet = review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).unwrap();

        assert!(
            packet.contains("Contract: v2 (the version this hand-in was made against)"),
            "{packet}"
        );
        assert!(packet.contains("Goal: the revised goal"), "{packet}");
        assert!(packet.contains("Accept: the revised criteria"), "{packet}");
        assert!(
            !packet.contains("the first goal"),
            "not the old contract: {packet}"
        );
    }

    /// T-282 (M-3956): a direction reviewer judges the task's current contract,
    /// which travels in its packet; it is never sent to `gear --show` for a
    /// version that follows the reviewer's own view instead of the task.
    #[test]
    fn the_direction_packet_carries_the_tasks_current_contract() {
        let mut store = world(CONFIG);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.contract_version = 3;
                tx.update_task(&task)?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    version: 3,
                    goal: "the third goal".into(),
                    accept: "the third criteria".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0 + 30,
                    mechanical: None,
                })
            })
            .unwrap();
        let config = gear_app::config::parse(CONFIG).unwrap();
        let task = ReviewTask {
            task: "T-1".into(),
            attempt: 1,
            writer: "p:heat".into(),
            lane: "heat".into(),
            candidate: "abc1234".into(),
        };
        let packet = job_packet(&mut store, &config, &task, true, WORKTREE).unwrap();

        assert!(
            packet.contains("Contract v3 (the task's current contract"),
            "{packet}"
        );
        assert!(packet.contains("Goal: the third goal"), "{packet}");
        assert!(packet.contains("Accept: the third criteria"), "{packet}");
        assert!(
            !packet.contains("Read the contract (gear --show"),
            "the reviewer is not sent to a version that follows its own view: {packet}"
        );
    }

    /// T-456: a direction packet's first line names the job a direction check
    /// and opens with the seat's binding (task, attempt, candidate, branch,
    /// worktree), the reviewer checks pwd, branch and HEAD against it, and the
    /// packet gives only the direction command (M-3899: a direction reviewer
    /// read a packet that said "You implement" and gave the lane's command).
    #[test]
    fn a_direction_packet_opens_with_its_binding_and_only_the_direction_command() {
        let mut store = world(CONFIG);
        let config = gear_app::config::parse(CONFIG).unwrap();
        let task = ReviewTask {
            task: "T-1".into(),
            attempt: 1,
            writer: "p:heat".into(),
            lane: "heat".into(),
            candidate: "8da2ef2".into(),
        };
        let packet = job_packet(
            &mut store,
            &config,
            &task,
            true,
            "/fake-worktrees/direction-t1",
        )
        .unwrap();
        let first = packet.lines().next().unwrap();
        assert!(
            first.starts_with("Direction check of T-1 attempt 1."),
            "the first line names the job: {first}"
        );
        for needle in [
            "candidate 8da2ef2",
            "branch p/direction/t-1",
            "worktree /fake-worktrees/direction-t1",
            "`pwd` must be the worktree",
            "`git rev-parse --abbrev-ref HEAD` must be the branch",
            "`git rev-parse HEAD` must be the candidate",
            "gear send --kind result --task T-1 --attempt 1 --direction",
        ] {
            assert!(packet.contains(needle), "missing {needle:?} in\n{packet}");
        }
        assert!(
            !packet.contains("gear send --kind review"),
            "no review command in a direction packet:\n{packet}"
        );
        assert!(
            !packet.contains("--candidate") && !packet.contains("--verdict"),
            "only the direction command:\n{packet}"
        );
        assert!(
            !packet.contains("You implement"),
            "a direction check is not a lane packet:\n{packet}"
        );
    }

    /// T-456: a review packet for a rework round shows the latest applied
    /// rework above the goal, as the text that governs where it differs from
    /// the goal (four M5 rounds quoted the original goal over the rework).
    #[test]
    fn a_rework_packet_shows_the_rework_above_the_goal() {
        let mut store = world(CONFIG);
        store
            .write(|tx| {
                gear_app::tasks::settle(
                    tx,
                    &gear_app::tasks::Verdict {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 1,
                        contract_version: 1,
                        candidate: "abc1234".into(),
                        pass: false,
                        evidence: None,
                        rework: Some("F1: the rework is missing — add the guard".into()),
                        integrated_by: None,
                        by_seat: "p:captain".into(),
                    },
                    T0 + 10,
                )?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 11)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 12)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    2,
                    1,
                    "def5678",
                    "ops/reports/T-1.md",
                    T0 + 13,
                )
            })
            .unwrap();
        let config = gear_app::config::parse(CONFIG).unwrap();
        // The review packet: the rework above the goal.
        let packet = review_packet_for(&mut store, &config, "T-1", 2, "def5678", WORKTREE).unwrap();
        let rework_at = packet
            .find("## Rework (attempt 2")
            .unwrap_or_else(|| panic!("no rework section:\n{packet}"));
        let goal_at = packet.find("Goal:").expect("a goal");
        assert!(rework_at < goal_at, "the rework leads:\n{packet}");
        let rework = &packet[rework_at..goal_at];
        assert!(
            rework.contains("F1: the rework is missing — add the guard"),
            "{rework}"
        );
        assert!(rework.contains("this text governs"), "{rework}");

        // The direction packet of the same round carries it too.
        let task = ReviewTask {
            task: "T-1".into(),
            attempt: 2,
            writer: "p:heat".into(),
            lane: "heat".into(),
            candidate: "def5678".into(),
        };
        let direction = job_packet(&mut store, &config, &task, true, WORKTREE).unwrap();
        let rework_at = direction
            .find("## Rework (attempt 2")
            .unwrap_or_else(|| panic!("no rework section:\n{direction}"));
        let goal_at = direction.find("Goal:").expect("a goal");
        assert!(rework_at < goal_at, "the rework leads:\n{direction}");
        assert!(
            direction[rework_at..goal_at].contains("F1: the rework is missing — add the guard"),
            "{direction}"
        );
    }

    /// spider T-14: attempt 1 was set aside before its hand-in, so attempt 2's
    /// packet says there is no earlier review instead of pointing at a verdict
    /// that does not exist.
    #[test]
    fn a_packet_after_a_set_aside_attempt_says_there_is_no_earlier_review() {
        let mut store = world(CONFIG);
        store
            .write(|tx| {
                let mut first = tx.get_attempt("p", "T-1", 1)?.unwrap();
                first.state = AttemptState::Abandoned;
                first.candidate = None;
                tx.update_attempt(&first)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = gear_model::TaskState::Ready;
                tx.update_task(&task)?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 11)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 12)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    2,
                    1,
                    "def5678",
                    "ops/reports/T-1.md",
                    T0 + 13,
                )
            })
            .unwrap();
        let config = gear_app::config::parse(CONFIG).unwrap();
        let packet = review_packet_for(&mut store, &config, "T-1", 2, "def5678", WORKTREE).unwrap();
        assert!(
            packet.contains(
                "Attempt 1 was set aside before its hand-in: it has no review and no verdict."
            ),
            "{packet}"
        );
        assert!(
            packet.contains("No earlier attempt was reviewed"),
            "{packet}"
        );
        assert!(!packet.contains("## Rework (attempt 2"), "{packet}");
    }

    /// T-456: a review packet is refused when it names a candidate that is not
    /// the attempt's current one, so no reviewer reads and judges a stale
    /// commit (M-3715: the seat was rebound mid-review).
    #[test]
    fn a_review_packet_for_a_stale_candidate_is_refused() {
        let mut store = world(CONFIG);
        let config = gear_app::config::parse(CONFIG).unwrap();
        let err =
            review_packet_for(&mut store, &config, "T-1", 1, "deadbee", WORKTREE).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadFormat, "{err:?}");
        assert!(err.detail.contains("abc1234"), "{err:?}");
        assert!(err.detail.contains("deadbee"), "{err:?}");
        // The attempt's own candidate renders as before.
        assert!(review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).is_ok());
    }

    /// T-282: a hand-in whose task's contract moved past the version it was
    /// made against says so; the reviewer still judges the hand-in by its own
    /// version (T-63) and logs what the newer one changes.
    #[test]
    fn the_review_packet_says_when_the_task_moved_to_a_newer_contract() {
        let mut store = world(CONFIG);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.contract_version = 3;
                tx.update_task(&task)?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    version: 3,
                    goal: "the third goal".into(),
                    accept: "the third criteria".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0 + 30,
                    mechanical: None,
                })?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.adopted_version = 2;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        let config = gear_app::config::parse(CONFIG).unwrap();
        let packet = review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).unwrap();

        assert!(
            packet.contains("Contract: v2 (the version this hand-in was made against)"),
            "{packet}"
        );
        assert!(
            packet.contains("Newer contract: v3 was written after this hand-in; judge against v2 and log what v3 changes."),
            "{packet}"
        );

        // At v2 on a task at v2 there is no newer contract to name.
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.contract_version = 2;
                tx.update_task(&task)
            })
            .unwrap();
        let packet = review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).unwrap();
        assert!(!packet.contains("Newer contract:"), "{packet}");
    }

    /// T-168 (design §6.2): the reviewer's packet says the review's own
    /// budget and what a verdict past it must carry.
    #[test]
    fn the_reviewer_packet_carries_the_budget_and_the_friction_flag() {
        let mut store = world(CONFIG);
        let config = gear_app::config::parse(CONFIG).unwrap();
        let packet = review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).unwrap();

        assert!(
            packet.contains("Budget: 30 min. Past it, your hand-in must carry --friction"),
            "{packet}"
        );
        // The words that belong in a report (design §6.1).
        assert!(packet.contains("a permission you lacked"), "{packet}");
    }

    /// Move `work`'s HEAD onto `branch` in its origin, from the origin's own
    /// side (T-107): the engine's tests never run `git push`.
    fn publish(work: &std::path::Path, branch: &str) {
        sh(
            work,
            &format!(
                "origin=$(git remote get-url origin); \
                 git -C \"$origin\" fetch -q \"$(pwd)\" +HEAD:refs/heads/{branch} && \
                 git fetch -q origin"
            ),
        );
    }

    fn sh(dir: &std::path::Path, command: &str) -> String {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{command}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[derive(Debug)]
    struct DirectionFixtureGit;
    impl ReviewGit for DirectionFixtureGit {
        fn run(&self, path: &str, args: &[&str]) -> Result<String, String> {
            // T-386: the branch tips come from one `for-each-ref` per
            // repository, so the fixture's real git answers that too.
            if matches!(
                args.first(),
                Some(&"rev-parse" | &"merge-base" | &"diff" | &"for-each-ref")
            ) {
                RealReviewGit.run(path, args)
            } else {
                Ok(String::new())
            }
        }
    }

    /// The same fixture, recording every call (T-386): the branch reads of one
    /// tick are counted.
    #[derive(Debug)]
    struct RecordingFixtureGit;
    impl ReviewGit for RecordingFixtureGit {
        fn run(&self, path: &str, args: &[&str]) -> Result<String, String> {
            REVIEW_GIT_CALLS.with(|calls| {
                calls
                    .borrow_mut()
                    .push((path.into(), args.iter().map(|s| (*s).into()).collect()))
            });
            DirectionFixtureGit.run(path, args)
        }
    }

    #[test]
    fn direction_passed_reads_only_the_first_word() {
        for body in ["ok", "OK.", "ok. Candidate follows contract v4"] {
            assert!(direction_passed(body), "{body:?} passes");
        }
        for body in ["okay", "F1: misread the contract sentence", ""] {
            assert!(!direction_passed(body), "{body:?} does not pass");
        }
    }

    /// T-386: one `for-each-ref` answers every remote branch of a repository
    /// with its sha and the commit time the push clock reads.
    #[test]
    fn branch_tips_reads_every_remote_branch_once() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::write(work.join("one"), "one").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm one && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("one"), "two").unwrap();
        sh(&work, "git checkout -q -b heat/t1 && git add -A && git -c user.name=a -c user.email=a@b commit -qm two");
        publish(&work, "heat/t1");
        let tips = branch_tips(&cfg(), work.to_str().unwrap(), &Origin::default());
        for branch in ["dev", "heat/t1"] {
            let sha = sh(
                &work,
                &format!("git rev-parse refs/remotes/origin/{branch}"),
            );
            // The time the push clock read with `git log -1 --format=%ct`.
            let at: Ts = sh(
                &work,
                &format!("git log -1 --format=%ct refs/remotes/origin/{branch}"),
            )
            .parse()
            .unwrap();
            assert_eq!(
                tips.get(branch),
                Some(&(sha.clone(), at)),
                "{branch}: {tips:?}"
            );
        }
        assert_eq!(tips.len(), 2, "{tips:?}");
    }

    /// T-386: two started attempts in one repository are served by a single
    /// `for-each-ref` in the tick, and no `rev-parse` runs for either of them
    /// (the fake git records every call).
    #[test]
    fn a_tick_reads_each_repositorys_branches_once_for_two_attempts() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(&work, "git checkout -q -B heat/t1 && git add -A && git -c user.name=a -c user.email=a@b commit -qm one");
        publish(&work, "heat/t1");
        let first = sh(&work, "git rev-parse HEAD");
        sh(&work, "git checkout -q -B visor/t1 dev");
        std::fs::write(work.join("src/base"), "two").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm two",
        );
        publish(&work, "visor/t1");
        let second = sh(&work, "git rev-parse HEAD");
        let text = CONFIG_TWO_SLOTS.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                task.milestone = Some("M5".into());
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)?;
                // A second lane's task, also started: another started attempt in
                // the same repository.
                testing::seed_active_seat(tx, "p", "visor", SeatRole::Lane, "w1:p2", "codex", T0)?;
                tx.insert_task(&TaskRow {
                    project: "p".into(),
                    id: "T-2".into(),
                    rank: 2,
                    state: TaskState::Ready,
                    priority: "must".into(),
                    lane: Some("visor".into()),
                    milestone: Some("M5".into()),
                    required: false,
                    contract_version: 1,
                    deps: vec![],
                    followup_of: None,
                    wait_on: None,
                    wait_cond: None,
                    rework_note: None,
                    estimate_min: None,
                    issue: None,
                    updated: T0,
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                })?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-2".into(),
                    version: 1,
                    goal: "the other goal".into(),
                    accept: "the other accept".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0,
                    mechanical: None,
                })?;
                gear_app::tasks::start_attempt(tx, "p", "T-2", "p:visor", 1, T0)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-2", 1, T0)?;
                let mut attempt = tx.get_attempt("p", "T-2", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(RecordingFixtureGit);
        let mut herdr = FakeHerdr::new();
        let started = |store: &mut Store, task: &str| {
            store
                .read(|tx| tx.get_attempt("p", task, 1))
                .unwrap()
                .map(|a| a.state)
        };
        assert_eq!(started(&mut store, "T-1"), Some(AttemptState::Started));
        assert_eq!(started(&mut store, "T-2"), Some(AttemptState::Started));
        crate::tick(&mut store, &mut herdr, &config, T0 + 20).unwrap();
        let calls = REVIEW_GIT_CALLS.with(|calls| calls.borrow().clone());
        let for_each = calls
            .iter()
            .filter(|(_, args)| args.first().map(String::as_str) == Some("for-each-ref"))
            .count();
        assert_eq!(
            for_each, 1,
            "one for-each-ref serves both attempts: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .all(|(_, args)| args.first().map(String::as_str) != Some("rev-parse")),
            "no rev-parse: {calls:?}"
        );
        // The check that got the free seat read its branch from that one call;
        // the other attempt's branch was in the same answer (the map test above
        // reads both).
        let job: serde_json::Value = serde_json::from_str(
            &store
                .read(|tx| tx.get_meta(&direction_key("p", "T-1", 1)))
                .unwrap()
                .expect("a direction check starts"),
        )
        .unwrap();
        assert_eq!(
            job["sha"],
            serde_json::json!(first),
            "the first lane's branch"
        );
        assert_ne!(first, second, "the two lanes pushed different branches");
    }

    #[test]
    fn direction_checks_follow_pushes_and_report_results() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm one",
        );
        publish(&work, "heat/t1");
        let first = sh(&work, "git rev-parse HEAD");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        // The task is of a voyage (T-262): its reports live in
        // `gear/voyages/M5/reports`.
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                task.milestone = Some("M5".into());
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(RecordingFixtureGit);
        let pc = gear_app::config::parse(&text).unwrap();
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let key = direction_key("p", "T-1", 1);
        fn job(store: &mut Store, key: &str) -> String {
            store.read(|tx| tx.get_meta(key)).unwrap().unwrap()
        }
        let initial: serde_json::Value = serde_json::from_str(&job(&mut store, &key)).unwrap();
        assert_eq!(initial["state"], "running");
        assert_eq!(initial["sha"], first);
        assert_eq!(initial["branch"], "p/direction/t-1");
        // T-474: the check's branch on the remote is deleted when its job
        // closes (a direction branch of an older job was left there).
        sh(&work, "git push -q origin HEAD:refs/heads/p/direction/t-1");
        assert_eq!(
            store
                .read(|tx| tx.rounds_of_task("p", "T-1"))
                .unwrap()
                .iter()
                .filter(|r| r.role == "direction")
                .count(),
            1
        );
        let packet = store
            .read(|tx| tx.last_op("p:review-1", OpKind::Deliver))
            .unwrap()
            .unwrap()
            .payload["text"]
            .as_str()
            .unwrap()
            .to_string();
        // T-267: the reviewer's first `gear` is what confirms the delivery,
        // so the direction packet asks for it, as the review packet does.
        // T-456: its first line names the job as a direction check and opens
        // with the seat's binding.
        assert!(
            packet.starts_with("Direction check of T-1 attempt 1."),
            "the direction packet opens with its kind and binding: {packet}"
        );
        assert!(packet.contains("Run `gear --session "), "{packet}");
        assert!(
            packet.contains("Binding: task T-1, attempt 1, candidate ")
                && packet
                    .contains(", branch p/direction/t-1, worktree /fake-worktrees/p-review-1-M5."),
            "the binding names the candidate, the branch and the worktree: {packet}"
        );
        let failed = store
            .read(|tx| tx.last_op("p:review-1", OpKind::Deliver))
            .unwrap()
            .unwrap();
        store
            .write(|tx| {
                tx.set_op_state(
                    "p",
                    &failed.id,
                    gear_model::OpState::Failed,
                    Some("agent_not_ready"),
                    T0 + 10,
                )
            })
            .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let replayed = store
            .read(|tx| tx.last_op("p:review-1", OpKind::Deliver))
            .unwrap()
            .unwrap();
        assert_ne!(replayed.id, failed.id);
        assert!(replayed.payload["text"]
            .as_str()
            .unwrap()
            .contains("Direction check of T-1 attempt 1"));
        store
            .write(|tx| {
                tx.set_op_state(
                    "p",
                    &replayed.id,
                    gear_model::OpState::Failed,
                    Some("agent_not_ready"),
                    T0 + 10,
                )
            })
            .unwrap();
        // T-258: a hand-in now closes this running check (and its seat goes to
        // the hand-in's review), so this test keeps the attempt `Started`: it is
        // about pushes and results, and the hand-in is covered by
        // `a_hand_in_takes_the_seat_a_direction_result_frees` and
        // `a_hand_in_closes_a_direction_check_that_never_answers`.
        std::fs::write(work.join("src/base"), "two").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm two",
        );
        publish(&work, "heat/t1");
        let second = sh(&work, "git rev-parse HEAD");
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 11,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&job(&mut store, &key)).unwrap()["sha"],
            first
        );
        let result = |tx: &Tx<'_>, sha: &str, body: &str, time| {
            tx.insert_message(&NewMessage {
                meta: Some(serde_json::json!({"direction":true,"sha":sha}).to_string()),
                project: "p".into(),
                thread: format!("result:{time}"),
                task: Some("T-1".into()),
                attempt: Some(1),
                sender: "p:review-1".into(),
                sender_gen: 1,
                recipient: "p:captain".into(),
                kind: MsgKind::Result,
                urgent: false,
                body: body.into(),
                reply_to: None,
                needs_ack: false,
                state: MsgState::Info,
                created: time,
            })
            .map(|_| ())
        };
        store
            .write(|tx| {
                result(
                    tx,
                    &first,
                    "ok. Candidate follows contract v4; src/base is the right place",
                    T0 + 12,
                )
            })
            .unwrap();
        finish_direction_results(&mut store, &config, &mut RepoTips::new(), &pc, "p", T0 + 13)
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&job(&mut store, &key)).unwrap()
                ["checked_sha"],
            first
        );
        // T-474: the closed check's branch is deleted, locally and on the
        // remote.
        let calls = REVIEW_GIT_CALLS.with(|calls| calls.borrow().clone());
        assert!(
            calls.iter().any(|(path, args)| {
                path == "/fake-worktrees/p-review-1-M5"
                    && args == &["checkout".to_string(), "--detach".to_string()]
            }),
            "the worktree is detached: {calls:?}"
        );
        assert!(
            calls.iter().any(|(path, args)| {
                path == "/fake-worktrees/p-review-1-M5"
                    && args
                        == &[
                            "branch".to_string(),
                            "-D".to_string(),
                            "p/direction/t-1".to_string(),
                        ]
            }),
            "the local branch is deleted: {calls:?}"
        );
        let heads = sh(&work, "git ls-remote --heads origin");
        assert!(
            !heads.contains("p/direction/t-1"),
            "the remote branch is deleted: {heads}"
        );
        let inbox = store
            .read(|tx| tx.actionable_for("p", "p:heat", T0 + 13))
            .unwrap();
        assert_eq!(
            inbox
                .iter()
                .filter(|m| m.kind == MsgKind::Instruction && m.urgent)
                .count(),
            0,
            "a passing direction check sends the lane nothing"
        );
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 14,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&job(&mut store, &key)).unwrap()["sha"],
            second
        );
        store
            .write(|tx| result(tx, &second, "use the required approach", T0 + 15))
            .unwrap();
        finish_direction_results(&mut store, &config, &mut RepoTips::new(), &pc, "p", T0 + 16)
            .unwrap();
        finish_direction_results(&mut store, &config, &mut RepoTips::new(), &pc, "p", T0 + 17)
            .unwrap();
        let inbox = store
            .read(|tx| tx.actionable_for("p", "p:heat", T0 + 17))
            .unwrap();
        assert_eq!(
            inbox
                .iter()
                .filter(|m| m.kind == MsgKind::Instruction && m.urgent)
                .count(),
            1
        );
        // T-262: a push that only writes the voyage's reports starts no
        // direction check (it used to be `ops/`, which this repo left on
        // 2026-10-28).
        sh(&work, "git checkout -q -B reports-only origin/dev && mkdir -p gear/voyages/M5/reports && echo report > gear/voyages/M5/reports/T-1.md && git add -A && git -c user.name=a -c user.email=a@b commit -qm report");
        publish(&work, "heat/t1");
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 18,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&job(&mut store, &key)).unwrap()
                ["checked_sha"],
            second
        );
    }

    /// T-262: a report alone starts no direction check, a report together with
    /// a source file does — the report is a document, the source is the work.
    #[test]
    fn a_report_alone_starts_no_direction_check_but_a_report_and_a_source_file_do() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        // The lane's first push: its report only.
        sh(&work, "git checkout -q -B heat/t1 dev && mkdir -p gear/voyages/M5/reports && echo 'T-1 report' > gear/voyages/M5/reports/T-1.md && git add -A && git -c user.name=a -c user.email=a@b commit -qm report");
        publish(&work, "heat/t1");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                task.milestone = Some("M5".into());
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let mut herdr = FakeHerdr::new();
        let key = direction_key("p", "T-1", 1);
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert_eq!(
            store.read(|tx| tx.get_meta(&key)).unwrap(),
            None,
            "a report alone starts no direction check"
        );
        // The same push with one source file beside the report: the work the
        // contract asks about is there, and the check starts.
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm work",
        );
        publish(&work, "heat/t1");
        let work_sha = sh(&work, "git rev-parse HEAD");
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 11,
        )
        .unwrap();
        let job: serde_json::Value = serde_json::from_str(
            &store
                .read(|tx| tx.get_meta(&key))
                .unwrap()
                .expect("a direction check starts"),
        )
        .unwrap();
        assert_eq!(job["state"], "running");
        assert_eq!(job["sha"], work_sha);
    }

    /// F1 of the T-199 review (round 2): a hand-in waits behind its own
    /// direction check. When the direction result lands, the hand-in takes the
    /// seat the direction check held — and no direction check starts in the
    /// same tick (design §14: hand-ins come first).
    #[test]
    fn a_hand_in_takes_the_seat_a_direction_result_frees() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm one",
        );
        publish(&work, "heat/t1");
        let first = sh(&work, "git rev-parse HEAD");
        std::fs::write(work.join("src/base"), "two").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm two",
        );
        publish(&work, "heat/t2");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.id = "T-2".into();
                task.state = TaskState::Ready;
                tx.insert_task(&task)?;
                let mut contract = tx.get_contract("p", "T-1", 1)?.unwrap();
                contract.task = "T-2".into();
                tx.insert_contract(&contract)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.task = "T-2".into();
                tx.insert_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let mut herdr = FakeHerdr::new();
        // The direction check of T-1 takes the only slot.
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .task_id
                .as_deref(),
            Some("T-1")
        );
        // The lane hands T-1 in while its direction check still runs.
        store
            .write(|tx| {
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    1,
                    1,
                    &first,
                    "ops/reports/T-1.md",
                    T0 + 11,
                )
            })
            .unwrap();
        // The direction check answers ok.
        store
            .write(|tx| {
                tx.insert_message(&NewMessage {
                    meta: Some(serde_json::json!({"direction":true,"sha":first}).to_string()),
                    project: "p".into(),
                    thread: "result:1".into(),
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    sender: "p:review-1".into(),
                    sender_gen: 1,
                    recipient: "p:captain".into(),
                    kind: MsgKind::Result,
                    urgent: false,
                    body: "ok".into(),
                    reply_to: None,
                    needs_ack: false,
                    state: MsgState::Info,
                    created: T0 + 12,
                })
                .map(|_| ())
            })
            .unwrap();
        // The tick that consumes the result: the hand-in takes the seat the
        // direction check held, and no direction check starts for T-2.
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 13,
        )
        .unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&pending_review_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("T-1"),
            "the hand-in took the seat the direction check held"
        );
        assert!(
            store
                .read(|tx| tx.get_meta(&direction_key("p", "T-2", 1)))
                .unwrap()
                .is_none(),
            "no direction check started for T-2: the hand-in came first"
        );
        assert_eq!(
            store.read(|tx| tx.seats_of_project("p")).unwrap().len(),
            3,
            "no seat was created for T-2"
        );
        // The review of T-1 goes on and gets its packet.
        let mut packet = String::new();
        for tick in T0 + 14..T0 + 24 {
            start_reviews(&mut store, &mut herdr, &config, &config.profiles, "p", tick).unwrap();
            packet = store
                .read(|tx| tx.last_op("p:review-1", OpKind::Deliver))
                .unwrap()
                .unwrap()
                .payload["text"]
                .as_str()
                .unwrap()
                .to_string();
            if packet.starts_with("Review T-1 attempt 1") {
                break;
            }
        }
        assert!(packet.starts_with("Review T-1 attempt 1"), "{packet}");
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .task_id
                .as_deref(),
            Some("T-1")
        );
        let job: serde_json::Value = serde_json::from_str(
            &store
                .read(|tx| tx.get_meta(&direction_key("p", "T-1", 1)))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(job["checked_sha"], first);
    }

    /// T-258: a direction check never outlives its attempt's hand-in. The job
    /// that never answers is closed anyway, its seat comes free, and the
    /// hand-in behind it takes the seat on the next `start_reviews` pass.
    #[test]
    fn a_hand_in_closes_a_direction_check_that_never_answers() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm one",
        );
        publish(&work, "heat/t1");
        let first = sh(&work, "git rev-parse HEAD");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let pc = gear_app::config::parse(&text).unwrap();
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let key = direction_key("p", "T-1", 1);
        fn job(store: &mut Store, key: &str) -> serde_json::Value {
            serde_json::from_str(&store.read(|tx| tx.get_meta(key)).unwrap().unwrap()).unwrap()
        }
        assert_eq!(job(&mut store, &key)["state"], "running");
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .task_id
                .as_deref(),
            Some("T-1")
        );
        // The lane hands T-1 in while its direction check still runs, and the
        // check never answers.
        store
            .write(|tx| {
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    1,
                    1,
                    &first,
                    "ops/reports/T-1.md",
                    T0 + 11,
                )
            })
            .unwrap();
        finish_direction_results(&mut store, &config, &mut RepoTips::new(), &pc, "p", T0 + 12)
            .unwrap();
        assert_eq!(
            job(&mut store, &key)["checked_sha"],
            first,
            "the job is closed with its own sha"
        );
        assert_eq!(
            job(&mut store, &key).get("state"),
            None,
            "the job is no longer running"
        );
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Standby,
            "the check's seat comes free"
        );
        assert_eq!(seat.task_id, None, "and holds no task");
        // The hand-in's review starts on the next pass and takes that seat.
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 13,
        )
        .unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&pending_review_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("T-1"),
            "the hand-in's review took the seat the direction check held"
        );
    }

    /// T-444: a direction check closed without its result tells the seat that
    /// held it, once, so the reviewer stops checking a job its `gear send` no
    /// longer holds.
    #[test]
    fn a_closed_direction_check_tells_its_seat_once() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm one",
        );
        publish(&work, "heat/t1");
        let first = sh(&work, "git rev-parse HEAD");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let pc = gear_app::config::parse(&text).unwrap();
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .task_id
                .as_deref(),
            Some("T-1")
        );
        // The lane hands T-1 in while its direction check still runs, and the
        // check never answers.
        store
            .write(|tx| {
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    1,
                    1,
                    &first,
                    "ops/reports/T-1.md",
                    T0 + 11,
                )
            })
            .unwrap();
        finish_direction_results(&mut store, &config, &mut RepoTips::new(), &pc, "p", T0 + 12)
            .unwrap();
        let told = |store: &mut Store| -> Vec<_> {
            store
                .read(|tx| tx.thread_messages("p", &format!("direction:T-1:1:{first}")))
                .unwrap()
                .into_iter()
                .filter(|m| m.sender == "engine" && m.recipient == "p:review-1")
                .collect()
        };
        let messages = told(&mut store);
        assert_eq!(messages.len(), 1, "the seat is told once: {messages:?}");
        assert_eq!(messages[0].body, "The direction check of T-1 attempt 1 is closed: the attempt was handed in or ended. Send nothing for it; end your turn.");
        assert_eq!(messages[0].kind, MsgKind::Instruction);
        assert_eq!(messages[0].state, MsgState::Open);
        // A second pass adds none: the job is closed, so nothing is sent again.
        finish_direction_results(&mut store, &config, &mut RepoTips::new(), &pc, "p", T0 + 13)
            .unwrap();
        assert_eq!(told(&mut store).len(), 1, "the message is sent once only");
    }

    /// T-444: a direction check that answered `ok` before the hand-in sends its
    /// seat no closure message: it has its result, the job closes with it.
    #[test]
    fn a_direction_check_that_answered_before_the_hand_in_tells_its_seat_nothing() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm one",
        );
        publish(&work, "heat/t1");
        let first = sh(&work, "git rev-parse HEAD");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let pc = gear_app::config::parse(&text).unwrap();
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let key = direction_key("p", "T-1", 1);
        // The check answers `ok` before the hand-in.
        store
            .write(|tx| {
                tx.insert_message(&NewMessage {
                    meta: Some(serde_json::json!({"direction":true,"sha":first}).to_string()),
                    project: "p".into(),
                    thread: format!("direction:T-1:1:{first}"),
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    sender: "p:review-1".into(),
                    sender_gen: 1,
                    recipient: "p:captain".into(),
                    kind: MsgKind::Result,
                    urgent: false,
                    body: "ok. Candidate follows contract v4; src/base is the right place".into(),
                    reply_to: None,
                    needs_ack: false,
                    state: MsgState::Info,
                    created: T0 + 11,
                })
                .map(|_| ())
            })
            .unwrap();
        store
            .write(|tx| {
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    1,
                    1,
                    &first,
                    "ops/reports/T-1.md",
                    T0 + 12,
                )
            })
            .unwrap();
        finish_direction_results(&mut store, &config, &mut RepoTips::new(), &pc, "p", T0 + 13)
            .unwrap();
        let job: serde_json::Value =
            serde_json::from_str(&store.read(|tx| tx.get_meta(&key)).unwrap().unwrap()).unwrap();
        assert_eq!(job["checked_sha"], first, "the job closes with its result");
        let told: Vec<_> = store
            .read(|tx| tx.thread_messages("p", &format!("direction:T-1:1:{first}")))
            .unwrap()
            .into_iter()
            .filter(|m| m.sender == "engine" && m.recipient == "p:review-1")
            .collect();
        assert!(
            told.is_empty(),
            "a check with its result sends its seat nothing: {told:?}"
        );
    }

    /// T-258: a failing direction result that arrives after the hand-in is the
    /// captain's to read; the lane, which already handed in, is not told.
    #[test]
    fn a_late_failing_direction_result_reaches_only_the_captain() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm one",
        );
        publish(&work, "heat/t1");
        let first = sh(&work, "git rev-parse HEAD");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let pc = gear_app::config::parse(&text).unwrap();
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let key = direction_key("p", "T-1", 1);
        store
            .write(|tx| {
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    1,
                    1,
                    &first,
                    "ops/reports/T-1.md",
                    T0 + 11,
                )
            })
            .unwrap();
        // The direction check answers `F1` after the hand-in, replayed with its
        // own sha.
        store
            .write(|tx| {
                tx.insert_message(&NewMessage {
                    meta: Some(serde_json::json!({"direction":true,"sha":first}).to_string()),
                    project: "p".into(),
                    thread: format!("direction:T-1:1:{first}"),
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    sender: "p:review-1".into(),
                    sender_gen: 1,
                    recipient: "p:captain".into(),
                    kind: MsgKind::Result,
                    urgent: false,
                    body: "F1: misread the contract sentence".into(),
                    reply_to: None,
                    needs_ack: false,
                    state: MsgState::Info,
                    created: T0 + 12,
                })
                .map(|_| ())
            })
            .unwrap();
        finish_direction_results(&mut store, &config, &mut RepoTips::new(), &pc, "p", T0 + 13)
            .unwrap();
        let job: serde_json::Value =
            serde_json::from_str(&store.read(|tx| tx.get_meta(&key)).unwrap().unwrap()).unwrap();
        assert_eq!(
            job["checked_sha"], first,
            "the late result closes the job too"
        );
        assert!(
            store
                .read(|tx| tx.actionable_for("p", "p:heat", T0 + 13))
                .unwrap()
                .is_empty(),
            "the lane that handed in is sent nothing at all"
        );
        let written: Vec<_> = store
            .read(|tx| tx.thread_messages("p", &format!("direction:T-1:1:{first}")))
            .unwrap()
            .into_iter()
            .filter(|m| m.sender == "engine")
            .collect();
        assert_eq!(written.len(), 1, "one message only: {written:?}");
        assert_eq!(written[0].recipient, "p:captain");
        assert_eq!(written[0].kind, MsgKind::System);
        assert_eq!(written[0].state, MsgState::Info);
        assert!(
            written[0]
                .body
                .contains("F1: misread the contract sentence"),
            "{}",
            written[0].body
        );
    }

    /// T-258: a check on an attempt that is still `Started` keeps waiting for
    /// its result, exactly as before.
    #[test]
    fn a_running_direction_check_on_a_started_attempt_keeps_waiting() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm one",
        );
        publish(&work, "heat/t1");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let pc = gear_app::config::parse(&text).unwrap();
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let key = direction_key("p", "T-1", 1);
        finish_direction_results(&mut store, &config, &mut RepoTips::new(), &pc, "p", T0 + 11)
            .unwrap();
        let job: serde_json::Value =
            serde_json::from_str(&store.read(|tx| tx.get_meta(&key)).unwrap().unwrap()).unwrap();
        assert_eq!(
            job["state"], "running",
            "the check keeps waiting for its result"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Active
        );
    }

    /// T-283: a failing direction result on a candidate the lane has already
    /// moved past (the branch reads B, the job checked A) is the captain's
    /// information, not the lane's instruction — the lane pushed the fix
    /// already (M4.2 T-237, M-4110/M-4119). The job still closes with its own
    /// sha, so the next pass checks the tip by itself.
    #[test]
    fn a_failing_direction_result_on_a_candidate_the_lane_moved_past_reaches_only_the_captain() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm one",
        );
        publish(&work, "heat/t1");
        let first = sh(&work, "git rev-parse HEAD");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let pc = gear_app::config::parse(&text).unwrap();
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let key = direction_key("p", "T-1", 1);
        let job = |store: &mut Store| {
            serde_json::from_str::<serde_json::Value>(
                &store.read(|tx| tx.get_meta(&key)).unwrap().unwrap(),
            )
            .unwrap()
        };
        assert_eq!(job(&mut store)["sha"], first);
        // The lane pushes the fix while the check on A still runs.
        std::fs::write(work.join("src/base"), "two").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm two",
        );
        publish(&work, "heat/t1");
        let second = sh(&work, "git rev-parse HEAD");
        assert_ne!(first, second);
        // The check answers `F1` on the candidate it had, A.
        store
            .write(|tx| {
                tx.insert_message(&NewMessage {
                    meta: Some(serde_json::json!({"direction":true,"sha":first}).to_string()),
                    project: "p".into(),
                    thread: format!("direction:T-1:1:{first}"),
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    sender: "p:review-1".into(),
                    sender_gen: 1,
                    recipient: "p:captain".into(),
                    kind: MsgKind::Result,
                    urgent: false,
                    body: "F1: misread the contract sentence".into(),
                    reply_to: None,
                    needs_ack: false,
                    state: MsgState::Info,
                    created: T0 + 12,
                })
                .map(|_| ())
            })
            .unwrap();
        finish_direction_results(&mut store, &config, &mut RepoTips::new(), &pc, "p", T0 + 13)
            .unwrap();
        assert_eq!(
            job(&mut store)["checked_sha"],
            first,
            "the job closes with its own sha"
        );
        assert_eq!(
            job(&mut store).get("state"),
            None,
            "the job is no longer running"
        );
        assert!(
            store
                .read(|tx| tx.actionable_for("p", "p:heat", T0 + 13))
                .unwrap()
                .is_empty(),
            "a superseded failure is not an instruction for the lane"
        );
        let written: Vec<_> = store
            .read(|tx| tx.thread_messages("p", &format!("direction:T-1:1:{first}")))
            .unwrap()
            .into_iter()
            .filter(|m| m.sender == "engine")
            .collect();
        assert_eq!(written.len(), 1, "one message only: {written:?}");
        assert_eq!(written[0].recipient, "p:captain");
        assert_eq!(written[0].kind, MsgKind::System);
        assert_eq!(written[0].state, MsgState::Info);
        assert!(
            written[0].body.contains("superseded"),
            "{}",
            written[0].body
        );
        assert!(
            written[0]
                .body
                .contains("F1: misread the contract sentence"),
            "{}",
            written[0].body
        );
        // The seat came free, and the next pass checks the tip itself.
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 14,
        )
        .unwrap();
        assert_eq!(
            job(&mut store)["sha"],
            second,
            "the next check is on the branch tip"
        );
    }

    /// T-283: a branch tip that cannot be read decides nothing: the failing
    /// result reaches the lane exactly as before.
    #[test]
    fn a_failing_direction_result_whose_branch_cannot_be_read_reaches_the_lane() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm one",
        );
        publish(&work, "heat/t1");
        let first = sh(&work, "git rev-parse HEAD");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let pc = gear_app::config::parse(&text).unwrap();
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        // The branch ref is gone: the tip cannot be read.
        sh(&work, "git update-ref -d refs/remotes/origin/heat/t1");
        store
            .write(|tx| {
                tx.insert_message(&NewMessage {
                    meta: Some(serde_json::json!({"direction":true,"sha":first}).to_string()),
                    project: "p".into(),
                    thread: format!("direction:T-1:1:{first}"),
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    sender: "p:review-1".into(),
                    sender_gen: 1,
                    recipient: "p:captain".into(),
                    kind: MsgKind::Result,
                    urgent: false,
                    body: "F1: misread the contract sentence".into(),
                    reply_to: None,
                    needs_ack: false,
                    state: MsgState::Info,
                    created: T0 + 12,
                })
                .map(|_| ())
            })
            .unwrap();
        finish_direction_results(&mut store, &config, &mut RepoTips::new(), &pc, "p", T0 + 13)
            .unwrap();
        let inbox = store
            .read(|tx| tx.actionable_for("p", "p:heat", T0 + 13))
            .unwrap();
        assert_eq!(
            inbox
                .iter()
                .filter(|m| m.kind == MsgKind::Instruction && m.urgent)
                .count(),
            1,
            "an unreadable tip decides nothing"
        );
        let written: Vec<_> = store
            .read(|tx| tx.thread_messages("p", &format!("direction:T-1:1:{first}")))
            .unwrap()
            .into_iter()
            .filter(|m| m.sender == "engine")
            .collect();
        assert!(
            !written.iter().any(|m| m.body.contains("superseded")),
            "{written:?}"
        );
    }

    #[test]
    fn direction_check_yields_the_free_seat_to_a_waiting_hand_in() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "change").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm change",
        );
        publish(&work, "heat/t2");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.id = "T-2".into();
                task.state = TaskState::Ready;
                tx.insert_task(&task)?;
                let mut contract = tx.get_contract("p", "T-1", 1)?.unwrap();
                contract.task = "T-2".into();
                tx.insert_contract(&contract)?;
                gear_app::tasks::start_attempt(tx, "p", "T-2", "p:heat", 1, T0 + 1)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-2", 1, T0 + 1)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .task_id
                .as_deref(),
            Some("T-1")
        );
        assert!(store
            .read(|tx| tx.get_meta(&direction_key("p", "T-2", 1)))
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_starting_direction_job_yields_to_a_handin() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "change").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm change",
        );
        publish(&work, "heat/t1");
        let sha = sh(&work, "git rev-parse HEAD");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let mut herdr = FakeHerdr::new();
        herdr.refuse_starts = Some(("agent_pane_busy".into(), 1));
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                &store
                    .read(|tx| tx.get_meta(&direction_key("p", "T-1", 1)))
                    .unwrap()
                    .unwrap()
            )
            .unwrap()["state"],
            "starting"
        );
        store
            .write(|tx| {
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    1,
                    1,
                    &sha,
                    "ops/reports/T-1.md",
                    T0 + 11,
                )
            })
            .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 12,
        )
        .unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&direction_key("p", "T-1", 1)))
                .unwrap()
                .as_deref(),
            Some("")
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Active
        );
        herdr.refuse_starts = None;
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 13,
        )
        .unwrap();
        assert!(starts(&herdr).iter().any(|(kind, _)| kind == "codex"));
        let packet = store
            .read(|tx| tx.ops_of_seat_kind("p:review-1", OpKind::Deliver))
            .unwrap()
            .into_iter()
            .last()
            .unwrap()
            .payload["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(packet.starts_with("Review T-1 attempt 1"), "{packet}");
    }

    /// T-480: a rework attempt (n >= 2) starts no direction check. Attempt 1
    /// keeps its check.
    #[test]
    fn a_rework_attempt_starts_no_direction_check() {
        let root = tempfile::tempdir().unwrap();
        sh(
            root.path(),
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.path().join("work");
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/base"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        std::fs::write(work.join("src/base"), "one").unwrap();
        sh(
            &work,
            "git add -A && git -c user.name=a -c user.email=a@b commit -qm one",
        );
        publish(&work, "heat/t1");
        let text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", work.display()),
        );
        let mut store = world(&text);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Running;
                tx.update_task(&task)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Started;
                attempt.candidate = None;
                tx.update_attempt(&attempt)
            })
            .unwrap();
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut config = cfg();
        config.review_git = std::sync::Arc::new(DirectionFixtureGit);
        let mut herdr = FakeHerdr::new();
        // Attempt 1 is checked as before.
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert!(
            store
                .read(|tx| tx.get_meta(&direction_key("p", "T-1", 1)))
                .unwrap()
                .is_some(),
            "attempt 1 gets its direction check"
        );
        // The lane reworks and attempt 2 is started.
        store
            .write(|tx| {
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Rejected;
                tx.update_attempt(&attempt)?;
                tx.insert_attempt(&AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-1".into(),
                    n: 2,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Started,
                    candidate: None,
                    report: None,
                    safe_point: None,
                    started: T0 + 20,
                    updated: T0 + 20,
                })
            })
            .unwrap();
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 21,
        )
        .unwrap();
        assert!(
            store
                .read(|tx| tx.get_meta(&direction_key("p", "T-1", 2)))
                .unwrap()
                .is_none(),
            "attempt 2 starts no direction check"
        );
        assert!(
            !store
                .read(|tx| tx.rounds_of_task("p", "T-1"))
                .unwrap()
                .iter()
                .any(|round| round.role == "direction" && round.attempt == 2),
            "no direction round of attempt 2"
        );
        assert!(report.started.is_empty(), "{report:?}");
    }

    #[test]
    fn changing_from_direction_to_review_invalidates_checkout_cache() {
        REVIEW_GIT_FAKE.with(|fake| fake.set(true));
        REVIEW_GIT_CALLS.with(|calls| calls.borrow_mut().clear());
        let mut store = world(CONFIG);
        let seat = store
            .write(|tx| {
                let seat = testing::seed_active_seat(
                    tx,
                    "p",
                    "review-9",
                    SeatRole::Temp,
                    "w9:p9",
                    "codex",
                    T0,
                )?;
                tx.set_meta(&path_key(&seat.id), "/fake-review-worktree")?;
                tx.set_meta(&repo_key(&seat.id), "/repo")?;
                Ok(seat)
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        let task = ReviewTask {
            task: "T-1".into(),
            attempt: 1,
            writer: "p:heat".into(),
            lane: "heat".into(),
            candidate: "abc1234".into(),
        };
        prepare_seat_tree(
            &FakeReviewGit,
            &mut store,
            &mut herdr,
            &seat,
            "/repo",
            "/fake-review-worktree",
            &Origin::default(),
            "direction/t-1",
            &task,
            true,
            T0,
        )
        .unwrap();
        prepare_seat_tree(
            &FakeReviewGit,
            &mut store,
            &mut herdr,
            &seat,
            "/repo",
            "/fake-review-worktree",
            &Origin::default(),
            "review/t1",
            &task,
            false,
            T0 + 1,
        )
        .unwrap();
        let branches = REVIEW_GIT_CALLS.with(|calls| {
            calls
                .borrow()
                .iter()
                .filter_map(|(_, args)| {
                    (args.first().map(String::as_str) == Some("checkout")
                        && args.get(2).map(String::as_str) == Some("-B"))
                    .then(|| args.get(3).cloned())
                    .flatten()
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(branches, ["direction/t-1", "review/t1"]);
    }

    #[test]
    fn direct_checkout_stashes_dirty_worktrees_and_reports_them() {
        let root = crate::testtmp::temp("gear-review-direct");
        sh(
            &root,
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.join("work");
        std::fs::write(work.join("readme"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        let candidate = sh(&work, "git rev-parse HEAD");
        sh(&work, "git branch review/t1");
        let old = root.join("old");
        let new = root.join("new");
        sh(
            &work,
            &format!(
                "git worktree add -q {} review/t1 && git worktree add -q -b home/seat {} dev",
                old.display(),
                new.display()
            ),
        );
        std::fs::write(old.join("old-evidence"), "old").unwrap();
        std::fs::write(new.join("new-evidence"), "new").unwrap();
        let mut store = world(CONFIG);
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut herdr = FakeHerdr::new();
        let task = ReviewTask {
            task: "T-1".into(),
            attempt: 1,
            writer: "p:heat".into(),
            lane: "heat".into(),
            candidate,
        };
        store
            .write(|tx| {
                testing::seed_active_seat(
                    tx,
                    "p",
                    "review-9",
                    SeatRole::Temp,
                    "w9:p9",
                    "codex",
                    T0,
                )?;
                tx.set_meta(&pending_review_key("p:review-9"), "T-1")?;
                tx.set_meta(
                    &repo_path_key("p:review-9", work.to_str().unwrap()),
                    old.to_str().unwrap(),
                )
            })
            .unwrap();
        herdr.add_agent("w9:p9", "codex", gear_herdr::AgentStatus::Working);
        assert!(!prepare_review_tree(
            &RealReviewGit,
            &mut store,
            &mut herdr,
            "p",
            work.to_str().unwrap(),
            new.to_str().unwrap(),
            &Origin::default(),
            "review/t1",
            &task,
            false,
            T0
        )
        .unwrap());
        assert_eq!(sh(&old, "git rev-parse --abbrev-ref HEAD"), "review/t1");
        herdr = FakeHerdr::new();
        assert!(prepare_review_tree(
            &RealReviewGit,
            &mut store,
            &mut herdr,
            "p",
            work.to_str().unwrap(),
            new.to_str().unwrap(),
            &Origin::default(),
            "review/t1",
            &task,
            false,
            T0
        )
        .unwrap());
        assert_eq!(sh(&old, "git rev-parse --abbrev-ref HEAD"), "HEAD");
        assert_eq!(sh(&new, "git rev-parse --abbrev-ref HEAD"), "review/t1");
        assert!(!old.join("old-evidence").exists());
        assert!(!new.join("new-evidence").exists());
        assert!(sh(&work, "git stash list").contains("gear: before review of T-1 attempt 1"));
        let messages = store
            .read(|tx| tx.thread_messages("p", "review-stash:T-1:1"))
            .unwrap();
        assert_eq!(
            messages
                .iter()
                .filter(|m| m.body.contains("Preserved changes"))
                .count(),
            2
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// T-425: a warm worktree left mid-merge checks out after the reset: the
    /// half-done merge an interrupted job left behind does not fail it.
    #[test]
    fn a_warm_worktree_left_mid_merge_checks_out_after_the_reset() {
        let root = crate::testtmp::temp("gear-review-mid-merge");
        sh(
            &root,
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.join("work");
        std::fs::write(work.join("readme"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        let candidate = sh(&work, "git rev-parse HEAD");
        // A warm seat's worktree, left with a conflicted merge in it.
        let seat = root.join("seat");
        sh(
            &work,
            &format!("git worktree add -q -b home/seat {} dev", seat.display()),
        );
        std::fs::write(seat.join("readme"), "seat").unwrap();
        sh(
            &seat,
            "git -c user.name=a -c user.email=a@b commit -qam seat",
        );
        std::fs::write(work.join("readme"), "other").unwrap();
        sh(&work, "git checkout -q -b other && git add -A && git -c user.name=a -c user.email=a@b commit -qm other && git checkout -q dev");
        sh(
            &seat,
            "git -c user.name=a -c user.email=a@b merge other; true",
        );
        assert_eq!(
            sh(&seat, "git rev-parse -q --verify MERGE_HEAD").len(),
            40,
            "the worktree is mid-merge"
        );
        let mut store = world(CONFIG);
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut herdr = FakeHerdr::new();
        let task = ReviewTask {
            task: "T-1".into(),
            attempt: 1,
            writer: "p:heat".into(),
            lane: "heat".into(),
            candidate: candidate.clone(),
        };
        assert!(prepare_review_tree(
            &RealReviewGit,
            &mut store,
            &mut herdr,
            "p",
            work.to_str().unwrap(),
            seat.to_str().unwrap(),
            &Origin::default(),
            "review/t1",
            &task,
            false,
            T0
        )
        .unwrap());
        assert_eq!(sh(&seat, "git rev-parse HEAD"), candidate);
        assert_eq!(sh(&seat, "git rev-parse --abbrev-ref HEAD"), "review/t1");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// F2 of the T-425 review: a half-done merge with a cleanly merged file
    /// edited again makes `git merge --abort` fail ("Entry 'b' not uptodate"),
    /// so the ignored reset must run before the fallible evidence stash; the
    /// warm worktree then checks out and counts no seat failure.
    #[test]
    fn a_half_done_merge_with_an_edited_file_checks_out_after_the_reset() {
        let root = crate::testtmp::temp("gear-review-half-merge");
        sh(
            &root,
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.join("work");
        std::fs::write(work.join("a"), "base").unwrap();
        std::fs::write(work.join("b"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        let candidate = sh(&work, "git rev-parse HEAD");
        // The reviewer's merge state: main and other both change a, other also
        // changes b; the merge conflicts in a and merges b cleanly, and b is
        // then edited again without staging.
        let seat = root.join("seat");
        sh(
            &work,
            &format!("git worktree add -q -b home/seat {} dev", seat.display()),
        );
        sh(&seat, "git checkout -q -b other && printf other > a && printf other > b && git add -A && git -c user.name=a -c user.email=a@b commit -qm other");
        sh(&seat, "git checkout -q home/seat && printf main > a && git add a && git -c user.name=a -c user.email=a@b commit -qm main");
        sh(
            &seat,
            "git -c user.name=a -c user.email=a@b merge other; true",
        );
        assert_eq!(
            sh(&seat, "git rev-parse -q --verify MERGE_HEAD").len(),
            40,
            "the worktree is mid-merge"
        );
        std::fs::write(seat.join("b"), "edited again").unwrap();
        // git refuses the abort, and with it the stash: only the reset recovers.
        let abort = sh(&seat, "git merge --abort; echo $?");
        assert_ne!(
            abort.lines().last().unwrap_or_default(),
            "0",
            "the abort refuses the edited file"
        );

        let mut store = world(CONFIG);
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut herdr = FakeHerdr::new();
        store
            .write(|tx| {
                testing::seed_active_seat(tx, "p", "review-9", SeatRole::Temp, "w9:p9", "codex", T0)
            })
            .unwrap();
        let seat_row = store.read(|tx| tx.get_seat("p:review-9")).unwrap().unwrap();
        let task = ReviewTask {
            task: "T-1".into(),
            attempt: 1,
            writer: "p:heat".into(),
            lane: "heat".into(),
            candidate: candidate.clone(),
        };
        assert!(prepare_seat_tree(
            &RealReviewGit,
            &mut store,
            &mut herdr,
            &seat_row,
            work.to_str().unwrap(),
            seat.to_str().unwrap(),
            &Origin::default(),
            "review/t1",
            &task,
            false,
            T0
        )
        .unwrap());
        assert_eq!(sh(&seat, "git rev-parse HEAD"), candidate);
        assert_eq!(sh(&seat, "git rev-parse --abbrev-ref HEAD"), "review/t1");
        let fails = store
            .read(|tx| tx.get_meta(&checkout_fails_key("p:review-9")))
            .unwrap()
            .unwrap_or_default();
        assert!(fails.is_empty(), "the seat counted {fails:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn real_git_checkout_uses_the_submitted_commit() {
        let root = crate::testtmp::temp("gear-review-clean");
        sh(
            &root,
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.join("work");
        std::fs::write(work.join("readme"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        let candidate = sh(&work, "git rev-parse HEAD");
        let mut store = world(CONFIG);
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut herdr = FakeHerdr::new();
        let task = ReviewTask {
            task: "T-1".into(),
            attempt: 1,
            writer: "p:heat".into(),
            lane: "heat".into(),
            candidate: candidate.clone(),
        };
        let path = work.to_str().unwrap();
        assert!(prepare_review_tree(
            &RealReviewGit,
            &mut store,
            &mut herdr,
            "p",
            path,
            path,
            &Origin::default(),
            "review/t1",
            &task,
            false,
            T0
        )
        .unwrap());
        assert_eq!(sh(&work, "git rev-parse HEAD"), candidate);
        assert_eq!(sh(&work, "git rev-parse --abbrev-ref HEAD"), "review/t1");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// T-483: the review of a second attempt starts with the remote's review
    /// branch at **that** attempt's candidate, so the reviewer's push of its
    /// review commit is a fast-forward. Before this, `origin/review/t<n>` held
    /// the earlier attempt's review, the new candidate did not descend from
    /// it, and the reviewer's push was refused (T-457 attempt 2). T-558: the
    /// review branch is local only — it is cut at the new candidate in the
    /// reviewer's worktree and the remote's is left exactly as it was.
    #[test]
    fn a_second_attempts_review_branch_is_cut_at_its_candidate_and_not_pushed() {
        let root = crate::testtmp::temp("gear-review-second-attempt");
        sh(
            &root,
            "git init -q --bare origin.git && git init -q -b dev work",
        );
        let work = root.join("work");
        std::fs::write(work.join("readme"), "base").unwrap();
        sh(&work, "git add -A && git -c user.name=a -c user.email=a@b commit -qm base && git remote add origin ../origin.git");
        publish(&work, "dev");
        // Attempt 1: its candidate, and its review commit on review/t1.
        let first = sh(
            &work,
            "git switch -qc heat/t1 && echo one > one.txt && git add -A \
             && git -c user.name=a -c user.email=a@b commit -qm one && git rev-parse HEAD",
        );
        publish(&work, "heat/t1");
        let earlier_review = sh(
            &work,
            "git switch -qc review/t1 && echo r1 > r1.txt && git add -A \
             && git -c user.name=a -c user.email=a@b commit -qm r1 && git rev-parse HEAD",
        );
        publish(&work, "review/t1");
        // Attempt 2 of the task: a new candidate that does not descend from
        // the earlier attempt's review.
        let second = sh(
            &work,
            "git switch -qc heat/t1-v2 dev && echo two > two.txt && git add -A \
             && git -c user.name=a -c user.email=a@b commit -qm two && git rev-parse HEAD",
        );
        publish(&work, "heat/t1-v2");
        assert_eq!(
            sh(
                &root,
                &format!("git -C origin.git merge-base --is-ancestor {second} review/t1; echo $?")
            ),
            "1",
            "the new candidate does not descend from the earlier review"
        );
        assert_ne!(first, second, "the attempt's candidate is new");
        let seat = root.join("seat");
        sh(
            &work,
            &format!("git worktree add -q -b home/seat {} dev", seat.display()),
        );
        let mut store = world(CONFIG);
        REVIEW_GIT_FAKE.with(|fake| fake.set(false));
        let mut herdr = FakeHerdr::new();
        let task = ReviewTask {
            task: "T-1".into(),
            attempt: 2,
            writer: "p:heat".into(),
            lane: "heat".into(),
            candidate: second.clone(),
        };
        assert!(prepare_review_tree(
            &RealReviewGit,
            &mut store,
            &mut herdr,
            "p",
            work.to_str().unwrap(),
            seat.to_str().unwrap(),
            &Origin::default(),
            "review/t1",
            &task,
            false,
            T0
        )
        .unwrap());
        // The reviewer's own branch is cut at the new candidate …
        assert_eq!(sh(&seat, "git rev-parse HEAD"), second);
        assert_eq!(
            sh(&seat, "git rev-parse --abbrev-ref HEAD"),
            "review/t1".to_string()
        );
        // … and the remote keeps the review branch it had: nothing is pushed
        // there any more (T-558).
        assert_eq!(
            sh(&root, "git -C origin.git rev-parse review/t1"),
            earlier_review,
            "the remote's review branch is left as it was"
        );
        // The earlier attempt's review is still in the repository: moving the
        // branch deleted nothing.
        assert_eq!(
            sh(
                &root,
                &format!("git -C origin.git cat-file -t {earlier_review}")
            ),
            "commit"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// toylocal M2: a warm start cut short (`Starting`, no task) is free for
    /// a hand-in: the job carries the start on. Before, the seat held the only
    /// slot and no job took it, so no review ever started.
    #[test]
    fn a_warm_start_cut_short_is_free_for_a_hand_in() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        store
            .write(|tx| {
                testing::seed_active_seat(
                    tx,
                    "p",
                    "review-1",
                    SeatRole::Temp,
                    "w9:p1",
                    "codex",
                    T0,
                )?;
                tx.set_seat_state("p:review-1", SeatState::Starting, None, T0)?;
                tx.clear_seat_task("p:review-1")
            })
            .unwrap();
        assert_eq!(
            free_seat(&mut store, &mut herdr, "p", "T-1", "codex")
                .unwrap()
                .map(|seat| seat.id)
                .as_deref(),
            Some("p:review-1")
        );
        assert!(store
            .read(|tx| reviewer_free_for_a_hand_in(tx, "p", 1))
            .unwrap());
    }

    #[test]
    fn reviewer_selection_prefers_the_prior_same_cli_then_standby() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        store
            .write(|tx| {
                testing::seed_active_seat(
                    tx,
                    "p",
                    "review-1",
                    SeatRole::Temp,
                    "w9:p1",
                    "codex",
                    T0,
                )?;
                testing::seed_active_seat(
                    tx,
                    "p",
                    "review-2",
                    SeatRole::Temp,
                    "w9:p2",
                    "codex",
                    T0,
                )?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0)?;
                tx.set_seat_state("p:review-2", SeatState::Released, None, T0)?;
                tx.insert_round(&gear_store::NewRound {
                    key: gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 1,
                        role: "review".into(),
                    },
                    seat: "p:review-2".into(),
                    generation: 1,
                    cli: "codex".into(),
                    model: None,
                    start_at: T0,
                })?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            free_seat(&mut store, &mut herdr, "p", "T-1", "codex")
                .unwrap()
                .unwrap()
                .id,
            "p:review-2"
        );
        assert_eq!(
            free_seat(&mut store, &mut herdr, "p", "T-1", "claude")
                .unwrap()
                .unwrap()
                .id,
            "p:review-2"
        );
        assert_eq!(
            free_seat(&mut store, &mut herdr, "p", "T-2", "codex")
                .unwrap()
                .unwrap()
                .id,
            "p:review-1"
        );
    }

    /// T-455 (F-215): a seat whose agent still works after its verdict gets no
    /// new job — the next hand-in waits or takes another seat, so the review
    /// that runs never has its worktree switched under it.
    #[test]
    fn a_reviewer_that_still_works_is_not_free_after_its_verdict() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        assert_eq!(
            start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 10
            )
            .unwrap()
            .started,
            vec!["p:review-1"]
        );
        // The verdict is recorded and the seat waits for the next review: its
        // agent is still in the turn that follows the hand-in.
        store
            .write(|tx| {
                tx.insert_review_verdict(&gear_store::ReviewVerdictRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 1,
                    passed: true,
                    findings: "ok".into(),
                    by_seat: "p:review-1".into(),
                    created: T0 + 11,
                })?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)
            })
            .unwrap();
        assert_eq!(
            standby_after_verdict(&mut store, "p", T0 + 11).unwrap(),
            vec!["p:review-1".to_string()],
            "the verdict parks the seat"
        );
        let binding = store
            .read(|tx| tx.get_binding("p:review-1", 1))
            .unwrap()
            .unwrap();
        herdr.set_status(&binding.pane_id, gear_herdr::AgentStatus::Working);
        queue_review_job(&mut store, 2, "heat");
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12,
        )
        .unwrap();
        assert!(report.started.is_empty(), "{report:?}");
        assert_eq!(
            report.waiting,
            vec!["T-2".to_string()],
            "the next job waits for the working reviewer"
        );
        assert!(
            !store
                .read(|tx| tx.ops_of_seat_kind("p:review-1", OpKind::Deliver))
                .unwrap()
                .iter()
                .any(|op| op.task.as_deref() == Some("T-2")),
            "no packet goes to a seat whose agent still works"
        );
        // The agent ends its turn: the seat is idle and takes the job (a new
        // task needs its conversation switched, which the next ticks do).
        let mut started = false;
        for tick in 0..6 {
            herdr.set_status(&binding.pane_id, gear_herdr::AgentStatus::Idle);
            let report = start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 13 + tick,
            )
            .unwrap();
            if report.started == vec!["p:review-1"] {
                started = true;
                break;
            }
        }
        assert!(started, "the idle seat takes the waiting job");
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .task_id
                .as_deref(),
            Some("T-2"),
            "the idle seat takes the waiting job"
        );
    }

    /// T-455 (T-283): a seat rebound to a new job tells the job whose binding
    /// it loses at once, so the reviewer stops instead of judging the old
    /// candidate and failing its hand-in.
    #[test]
    fn a_rebind_tells_the_old_job_to_stop() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.task_id.as_deref(), Some("T-1"));
        // The same task's next attempt takes the seat: the old job is told.
        let reserved = take_seat(&mut store, &seat, "T-1", 2, "codex", T0 + 20).unwrap();
        assert_eq!(reserved.task_id, None);
        let told = thread(&mut store, "review:T-1:1");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].recipient, "p:review-1");
        assert_eq!(told[0].kind, MsgKind::Instruction);
        assert_eq!(told[0].task.as_deref(), Some("T-1"));
        assert_eq!(told[0].attempt, Some(1));
        assert!(
            told[0].body.contains("T-1 attempt 1") && told[0].body.contains("T-1 attempt 2"),
            "the notice names the old and the new job: {}",
            told[0].body
        );
        // The seat holds no job now: taking it for the same job again says
        // nothing more.
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        take_seat(&mut store, &seat, "T-1", 2, "codex", T0 + 21).unwrap();
        assert_eq!(thread(&mut store, "review:T-1:1").len(), 1);
    }

    #[test]
    fn an_empty_review_chain_keeps_the_unmanaged_reviewer() {
        let text = CONFIG.replace(REVIEW_CHAIN, "review = []");
        let mut store = world(&text);
        let mut herdr = FakeHerdr::new();
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        assert_eq!(report.started, vec!["p:review-1"]);
        // T-76: the folder the reviewer runs in is trusted, so the args are
        // the profile's with the worktree filled in.
        let args = &starts(&herdr)[0].1;
        assert!(
            args.starts_with(&gear_herdr::render_args(
                &cfg().profiles["codex"].unattended_args,
                "/fake-worktrees/p-review-1-between-voyages"
            )),
            "{args:?}"
        );
        assert!(
            args.iter()
                .any(|s| s.starts_with("developer_instructions=")),
            "{args:?}"
        );
    }

    #[test]
    fn codex_reviewer_starts_with_review_rules() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        let mut config = cfg();
        config.db_path = dir.path().join("gear.db").to_string_lossy().into();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &config,
            &config.profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        let found = starts(&herdr);
        let args = &found[0].1;
        let value = args
            .iter()
            .find(|s| s.starts_with("developer_instructions="))
            .unwrap();
        let parsed: toml::Table = toml::from_str(value).unwrap();
        let text = parsed
            .get("developer_instructions")
            .and_then(toml::Value::as_str)
            .unwrap();
        let path = dir.path().join("rules/p/review.md");
        assert!(text.contains(path.to_str().unwrap()), "{text}");
        assert!(
            value.len() < 400,
            "the typed command must stay short: {value}"
        );
        // T-469: the rendered file is the charter's text, without the
        // stance-end marker line.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            gear_app::charter::text(None, SeatRole::Temp, "review-1", "-", "-").unwrap()
        );
    }

    #[test]
    fn a_reviewer_session_never_crosses_clis() {
        let mut store = world(CONFIG);
        store
            .write(|tx| {
                tx.set_meta(&session_key("p", "T-1"), "codex-session")?;
                tx.set_meta(&session_cli_key("p", "T-1"), "codex")
            })
            .unwrap();
        let config = gear_app::config::parse(CONFIG).unwrap();
        let entry = ModelEntry::Plain("claude-sonnet-5-5".into());
        let args = reviewer_args(
            &mut store,
            &config,
            &cfg().profiles["claude"],
            "claude",
            Some(&entry),
            "T-1",
        )
        .unwrap();
        assert!(!args.iter().any(|arg| arg == "codex-session"));
    }

    /// T-35: a reviewer never runs the writer's **current** model: the lane
    /// fell back to the review chain's first model, so the review runs the
    /// next one — on the CLI that entry names, with its arguments.
    #[test]
    fn a_review_never_runs_the_writers_current_model() {
        let text = r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"

[quota]
lanes = 1
temps = 1

[captain]
pane = "w1:p9"
kind = "claude"
profile = "claude"

[[lanes]]
name = "heat"
duty = "everything"
owns = ["src/"]
kind = "opencode"
profile = "opencode"

[temps]
kind = "codex"
profile = "codex"

[models]
lanes = ["minimax-cn/MiniMax-M3.1-Flash"]
review = [
  { model = "gpt-6.1-sol", cli = "codex", args = ["-c", "model_reasoning_effort=high"] },
  { model = "claude-sonnet-5-5", cli = "claude", args = ["--effort", "high"] },
]
"#;
        let mut store = world(text);
        // The lane fell back to the review chain's first model: that is the
        // model it wrote the hand-in on.
        store
            .write(|tx| tx.set_meta(&crate::model::model_meta_key("p:heat"), "gpt-6.1-sol"))
            .unwrap();
        let mut herdr = FakeHerdr::new();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();

        assert_eq!(report.started, vec!["p:review-1".to_string()]);
        let starts = starts(&herdr);
        assert_eq!(starts.len(), 1, "{starts:?}");
        assert_eq!(starts[0].0, "claude", "the CLI of the review's chain entry");
        assert_eq!(
            starts[0].1,
            vec![
                "--dangerously-skip-permissions".to_string(),
                "--append-system-prompt-file".to_string(),
                std::path::Path::new(&cfg().db_path)
                    .parent()
                    .unwrap()
                    .join("rules/p/review.md")
                    .to_string_lossy()
                    .into_owned(),
                "--model".to_string(),
                "claude-sonnet-5-5".to_string(),
                "--effort".to_string(),
                "high".to_string(),
            ],
            "the arguments of the review's chain entry"
        );
        // The reviewer never runs the model it reviews: not gpt-6.1-sol.
        assert!(
            !starts[0].1.contains(&"gpt-6.1-sol".to_string()),
            "{starts:?}"
        );
    }

    /// The project with two review entries: a codex one and a claude one.
    const CONFIG_TWO_REVIEWS: &str = r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"

[quota]
lanes = 1
temps = 1

[captain]
pane = "w1:p9"
kind = "claude"
profile = "claude"

[[lanes]]
name = "heat"
duty = "everything"
owns = ["src/"]
kind = "opencode"
profile = "opencode"

[temps]
kind = "codex"
profile = "codex"

[models]
lanes = ["minimax-cn/MiniMax-M3.1-Flash"]
review = [
  { model = "gpt-6.1-sol", cli = "codex", args = ["-c", "model_reasoning_effort=high"] },
  { model = "claude-sonnet-5-5", cli = "claude", args = ["--effort", "high"] },
]
"#;

    /// T-500: a task whose block carries `review-model:` is reviewed on that
    /// entry and its CLI — first review and re-review — while a task without
    /// the field takes the chain's first entry.
    #[test]
    fn a_task_review_model_runs_its_first_review_and_its_re_review() {
        let mut store = world(CONFIG_TWO_REVIEWS);
        store
            .write(|tx| tx.set_task_review_model("p", "T-1", "claude-sonnet-5-5"))
            .unwrap();
        let mut herdr = FakeHerdr::new();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();

        assert_eq!(report.started, vec!["p:review-1".to_string()]);
        let starts = starts(&herdr);
        assert_eq!(starts.len(), 1, "{starts:?}");
        assert_eq!(starts[0].0, "claude", "the CLI of the named entry");
        assert!(
            starts[0].1.contains(&"claude-sonnet-5-5".to_string()),
            "{starts:?}"
        );
        assert!(
            !starts[0].1.contains(&"gpt-6.1-sol".to_string()),
            "not the chain's first entry: {starts:?}"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&crate::model::model_meta_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("claude-sonnet-5-5")
        );

        // The review fails; the task reworks and hands in attempt 2.
        store
            .write(|tx| {
                judged(tx, "T-1", 1, "p:review-1", false)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Rejected;
                attempt.updated = T0 + 30;
                tx.update_attempt(&attempt)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Ready;
                task.rework_note = Some("F1: the parser drops the second line".into());
                task.updated = T0 + 30;
                tx.update_task(&task)
            })
            .unwrap();
        assert_eq!(
            standby_after_verdict(&mut store, "p", T0 + 30).unwrap(),
            vec!["p:review-1".to_string()]
        );
        store
            .write(|tx| {
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 31)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 31)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    2,
                    1,
                    "def5678",
                    "ops/reports/T-1.md",
                    T0 + 31,
                )
            })
            .unwrap();
        let mut round = None;
        for tick in T0 + 32..T0 + 45 {
            start_reviews(&mut store, &mut herdr, &cfg(), &cfg().profiles, "p", tick).unwrap();
            round = store
                .read(|tx| tx.open_round_of_seat("p:review-1"))
                .unwrap();
            if round
                .as_ref()
                .is_some_and(|round| round.task == "T-1" && round.attempt == 2)
            {
                break;
            }
        }
        let round = round.expect("the re-review opens on the seat");
        assert_eq!(round.cli, "claude", "the re-review runs on the same entry");
        assert_eq!(round.model.as_deref(), Some("claude-sonnet-5-5"));
    }

    /// T-500: a task without `review-model:` behaves as today: the first entry
    /// of the review chain that differs from the writer's model.
    #[test]
    fn a_task_without_a_review_model_takes_the_chains_first_entry() {
        let mut store = world(CONFIG_TWO_REVIEWS);
        let mut herdr = FakeHerdr::new();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();

        let starts = starts(&herdr);
        assert_eq!(starts.len(), 1, "{starts:?}");
        assert_eq!(starts[0].0, "codex");
        assert!(
            starts[0].1.contains(&"gpt-6.1-sol".to_string()),
            "{starts:?}"
        );
    }

    /// A `model.list` answer holding exactly one model (T-531).
    fn catalogue(provider: &str, id: &str) -> serde_json::Value {
        serde_json::json!({"data":[{"providerID":provider, "id":id, "variants":[]}]})
    }

    /// A `GET /api/session/<id>` answer naming `provider/id` (T-531).
    fn session_on(provider: &str, id: &str) -> serde_json::Value {
        serde_json::json!({"data":{"model":{"providerID":provider, "id":id}}})
    }

    /// The shell commands the engine typed into a pane.
    fn pane_runs(herdr: &FakeHerdr, pane: &str) -> Vec<String> {
        herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::PaneRun { pane: p, command } if p == pane => Some(command.clone()),
                _ => None,
            })
            .collect()
    }

    /// R1 (review): the project's profile table reaches the reviewer start — a
    /// reviewer on a profile the config defines starts with that kind.
    #[test]
    fn a_configured_reviewer_profile_starts_the_reviewer() {
        let text = CONFIG
            .replace(
                "[temps]\nkind = \"codex\"\nprofile = \"codex\"",
                "[temps]\nkind = \"grok\"\nprofile = \"grok\"",
            )
            // The plain form: the temps kind decides the CLI.
            .replace(REVIEW_CHAIN, REVIEW_CHAIN_PLAIN)
            + "\n[profiles.grok]\nkind = \"grok\"\nunattended_args = [\"--yolo\"]\ntail_lines = 16\nconfirm_rounds = 1\n";
        let mut store = world(&text);
        let mut herdr = FakeHerdr::new();
        let config = gear_app::config::parse(&text).unwrap();
        let profiles = gear_app::config::profile_table(&gear_herdr::builtins(), &config).unwrap();

        // The first tick submits the checkout; the reviewer starts once the
        // shell reports it (T-18's flow).
        let report =
            start_reviews(&mut store, &mut herdr, &cfg(), &profiles, "p", T0 + 10).unwrap();

        start_reviews(&mut store, &mut herdr, &cfg(), &profiles, "p", T0 + 20).unwrap();

        assert_eq!(
            report.started,
            vec!["p:review-1".to_string()],
            "a reviewer starts on the configured profile"
        );
        let starts: Vec<(String, Vec<String>)> = herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::AgentStart { kind, args, .. } => Some((kind.clone(), args.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(starts.len(), 1, "{starts:?}");
        assert_eq!(starts[0].0, "grok");
        assert!(
            starts[0].1.contains(&"--yolo".to_string()),
            "{:?}",
            starts[0].1
        );
    }

    /// R1 (review): an override of a built-in profile reaches the start — the
    /// custom unattended args replace the built-in's.
    #[test]
    fn a_builtin_reviewer_override_reaches_the_start() {
        let text =
            CONFIG.to_string() + "\n[profiles.codex]\nunattended_args = [\"--custom-flag\"]\n";
        let mut store = world(&text);
        let mut herdr = FakeHerdr::new();
        let config = gear_app::config::parse(&text).unwrap();
        let profiles = gear_app::config::profile_table(&gear_herdr::builtins(), &config).unwrap();

        start_reviews(&mut store, &mut herdr, &cfg(), &profiles, "p", T0 + 10).unwrap();

        start_reviews(&mut store, &mut herdr, &cfg(), &profiles, "p", T0 + 20).unwrap();

        let starts: Vec<(String, Vec<String>)> = herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::AgentStart { kind, args, .. } => Some((kind.clone(), args.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(starts.len(), 1, "{starts:?}");
        assert!(
            starts[0].1.contains(&"--custom-flag".to_string()),
            "{:?}",
            starts[0].1
        );
    }

    /// T-84: the review packet carries the project standard when the project
    /// root has `gear/standard.md`, and says nothing when it has none.
    #[test]
    fn the_review_packet_carries_the_project_standard() {
        let root = tempfile::tempdir().unwrap();
        let config_text = CONFIG.replace(
            "repo = \"/repo\"",
            &format!("repo = \"{}\"", root.path().display()),
        );
        let config = gear_app::config::parse(&config_text).unwrap();
        let mut store = world(&config_text);

        let without =
            review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).unwrap();
        assert!(!without.contains("Project standard:"), "{without}");

        std::fs::create_dir_all(root.path().join("gear")).unwrap();
        std::fs::write(root.path().join("gear/standard.md"), "# Standard\n").unwrap();
        let with = review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).unwrap();
        assert!(with.contains("Project standard: "), "{with}");
        assert!(with.contains("the reviewer judges against it"), "{with}");
        // The packet itself is unchanged around it.
        assert!(with.contains("Review T-1 attempt 1"), "{with}");
        assert!(with.contains("Diff to review"), "{with}");
    }

    /// T-300: the review packet names the commit message the project asks for
    /// — its `[conventions].review_message` — and leaves `{what}` in it, since
    /// what the commit does is the reviewer's to write.
    #[test]
    fn the_review_packet_names_the_projects_review_message() {
        // The default: `review({task}): {what}`.
        let mut store = world(CONFIG);
        let config = gear_app::config::parse(CONFIG).unwrap();
        let packet = review_packet_for(&mut store, &config, "T-1", 2, "abc1234", WORKTREE).unwrap();
        assert!(
            packet.contains("with the message `review(T-1): {what}`"),
            "{packet}"
        );

        // A team with its own form gets its own message, `{what}` still open.
        let text = format!(
            "{CONFIG}\n[conventions]\nreview_message = \"{{task}}#{{attempt}} review: {{what}}\"\n"
        );
        let config = gear_app::config::parse(&text).unwrap();
        let mut store = world(&text);
        let packet = review_packet_for(&mut store, &config, "T-1", 2, "abc1234", WORKTREE).unwrap();
        assert!(packet.contains("`T-1#2 review: {what}`"), "{packet}");
    }

    /// T-480: a rework's review packet leads with the captain's rework and the
    /// delta between the two candidates, above the goal. The packet of attempt
    /// 1 is unchanged.
    #[test]
    fn the_rework_review_packet_leads_with_the_rework_and_the_delta() {
        let mut store = world(CONFIG);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.rework_note =
                    Some("F1 [P1, blocking]: the parser drops the second line".into());
                tx.update_task(&task)?;
                tx.insert_attempt(&AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-1".into(),
                    n: 2,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Submitted,
                    candidate: Some("def5678".into()),
                    report: None,
                    safe_point: None,
                    started: T0 + 20,
                    updated: T0 + 20,
                })
            })
            .unwrap();
        let config = gear_app::config::parse(CONFIG).unwrap();
        let packet =
            review_packet_for(&mut store, &config, "T-1", 2, "def5678", "/wt/review").unwrap();
        assert!(
            packet.contains("F1 [P1, blocking]: the parser drops the second line"),
            "the captain's rework: {packet}"
        );
        assert!(
            packet.contains("git diff abc1234..def5678"),
            "the delta between the two candidates: {packet}"
        );
        let rework_at = packet.find("Rework (attempt 2").expect("a rework block");
        let goal_at = packet.find("Goal: the goal").expect("the goal");
        assert!(
            rework_at < goal_at,
            "the rework comes above the goal: {packet}"
        );
        assert!(
            packet.contains("Diff to review: `git fetch origin && git diff origin/dev...def5678`"),
            "the whole change is still named: {packet}"
        );

        // Attempt 1 is unchanged: no rework block and no delta between
        // candidates.
        let packet =
            review_packet_for(&mut store, &config, "T-1", 1, "abc1234", "/wt/review").unwrap();
        assert!(packet.starts_with("Review T-1 attempt 1"), "{packet}");
        assert!(!packet.contains("Rework ("), "{packet}");
        assert!(!packet.contains("git diff abc1234.."), "{packet}");
        assert!(packet.contains("Goal: the goal"), "{packet}");
    }

    /// T-438, T-558: the packet names the exact push of the review commit onto
    /// the project's remote — a reviewer of T-265 and of T-375 pushed to the
    /// second remote its worktree also had, and the merge could not find the
    /// review afterwards. It goes onto the TASK branch: a review leaves no
    /// branch of its own on the remote.
    #[test]
    fn the_review_packet_names_the_exact_push_of_the_task_branch() {
        let mut store = world(CONFIG);
        let config = gear_app::config::parse(CONFIG).unwrap();
        let packet = review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).unwrap();
        assert!(
            packet.contains("`git push origin HEAD:refs/heads/heat/t1`"),
            "{packet}"
        );
        assert!(
            packet.contains("GEAR refuses the verdict until `origin/heat/t1` holds your commit"),
            "{packet}"
        );
        assert!(
            packet.contains(
                "If that push is refused because the lane pushed meanwhile, `git pull --no-rebase origin heat/t1` (a merge, never a rebase), then push again."
            ),
            "{packet}"
        );
        assert!(
            !packet.contains("refs/heads/review/t1"),
            "no review branch is pushed: {packet}"
        );

        // A team's own remote and task branch are named as they are.
        let text =
            format!("{CONFIG}\n[conventions]\nremote = \"upstream\"\ntask_branch = \"b/t{{n}}\"\n");
        let config = gear_app::config::parse(&text).unwrap();
        let mut store = world(&text);
        let packet = review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).unwrap();
        assert!(
            packet.contains("`git push upstream HEAD:refs/heads/b/t1`"),
            "{packet}"
        );
        assert!(
            packet.contains("GEAR refuses the verdict until `upstream/b/t1` holds your commit"),
            "{packet}"
        );
    }

    /// T-602: the branch a task names is the branch the review commit goes on.
    /// GEAR F-2's reviewer was told `mast/t600` — a branch that never existed —
    /// and its hand-in was refused until it pushed to `gear/feature/f-2`. A
    /// task without a branch of its own keeps the packet it always had.
    #[test]
    fn the_review_packet_of_a_feature_task_names_the_feature_branch() {
        let mut store = world(CONFIG);
        let config = gear_app::config::parse(CONFIG).unwrap();
        let normal = review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).unwrap();
        assert!(
            normal.contains("`git push origin HEAD:refs/heads/heat/t1`"),
            "{normal}"
        );

        // A member of a feature, and the feature's integration task, name the
        // feature's branch: that is what merges.
        store
            .write(|tx| tx.set_task_branch_override("p", "T-1", "p/feature/f-1"))
            .unwrap();
        let packet = review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).unwrap();
        assert!(
            packet.contains("`git push origin HEAD:refs/heads/p/feature/f-1`"),
            "{packet}"
        );
        assert!(
            packet.contains(
                "GEAR refuses the verdict until `origin/p/feature/f-1` holds your commit"
            ),
            "{packet}"
        );
        assert!(
            !packet.contains("heat/t1"),
            "the template branch is not named any more: {packet}"
        );
    }

    /// T-380: the packet's diff is against the remote integration branch —
    /// fetched first, so a stale local branch cannot widen the diff.
    #[test]
    fn the_review_packet_diffs_against_the_remote_integration_branch() {
        // The default remote: `origin`.
        let mut store = world(CONFIG);
        let config = gear_app::config::parse(CONFIG).unwrap();
        let packet = review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).unwrap();
        assert!(
            packet.contains("Diff to review: `git fetch origin && git diff origin/dev...abc1234`"),
            "{packet}"
        );

        // A team whose remote is called `upstream` gets its own name.
        let text = format!("{CONFIG}\n[conventions]\nremote = \"upstream\"\n");
        let config = gear_app::config::parse(&text).unwrap();
        let mut store = world(&text);
        let packet = review_packet_for(&mut store, &config, "T-1", 1, "abc1234", WORKTREE).unwrap();
        assert!(
            packet.contains(
                "Diff to review: `git fetch upstream && git diff upstream/dev...abc1234`"
            ),
            "{packet}"
        );
    }

    #[test]
    fn a_result_in_starts_one_reviewer() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();

        // The first tick: the seat and its worktree are made and the checkout
        // is submitted. The reviewer waits — the engine has not seen the
        // checkout land on the candidate yet (F1 of the T-18 review).
        let first = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert_eq!(first.started, vec!["p:review-1"]);
        // one worktree, on the seat's own branch, cut at the integration branch
        assert_eq!(
            worktrees(&herdr),
            vec![("p/review-1/between-voyages".to_string(), "dev".to_string())]
        );

        // The shell reports the checkout: the reviewer starts.

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();

        // The second tick does not start another reviewer.
        assert!(report.started.is_empty());
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.role, SeatRole::Temp);
        assert_eq!(seat.task_id.as_deref(), Some("T-1"));
        assert_eq!(seat.state, SeatState::Active);

        // still one worktree, on the review branch, cut at the candidate
        assert_eq!(
            worktrees(&herdr),
            vec![("p/review-1/between-voyages".to_string(), "dev".to_string())]
        );

        // one agent, the reviewer's kind, on the review model
        assert_eq!(
            starts(&herdr),
            vec![(
                "codex".to_string(),
                vec![
                    "--dangerously-bypass-approvals-and-sandbox".to_string(),
                    "--dangerously-bypass-hook-trust".to_string(),
                    "-c".to_string(),
                    "check_for_update_on_startup=false".to_string(),
                    // T-76: the reviewer's worktree is the folder it runs in.
                    "-c".to_string(),
                    "projects={\"/fake-worktrees/p-review-1-between-voyages\"={trust_level=\"trusted\"}}"
                        .to_string(),
                    // T-457: a resume runs in the reviewer's own worktree.
                    "-c".to_string(),
                    "tui.resume_cwd=\"current\"".to_string(),
                    "-c".to_string(),
                    gear_herdr::profile::render_rules(
                        &[gear_herdr::profile::CODEX_RULES_ARG.to_string()],
                        &std::path::Path::new(&cfg().db_path)
                            .parent()
                            .unwrap()
                            .join("rules/p/review.md")
                            .to_string_lossy(),
                        ""
                    )[0]
                    .clone(),
                    "-m".to_string(),
                    "gpt-6.1-sol".to_string(),
                    "-c".to_string(),
                    "model_reasoning_effort=high".to_string(),
                ]
            )]
        );

        // one delivery, with the review packet
        let ops = store
            .read(|tx| tx.ops_in_state("p", OpState::Intended))
            .unwrap();
        assert_eq!(ops.len(), 1, "{ops:?}");
        let op = &ops[0];
        assert_eq!(op.kind, OpKind::Deliver);
        assert_eq!(op.seat, "p:review-1");
        assert_eq!(op.task.as_deref(), Some("T-1"));
        let text = op.payload.get("text").and_then(|t| t.as_str()).unwrap();
        assert!(text.contains("the goal"), "{text}");
        assert!(text.contains("the accept criteria"), "{text}");
        assert!(text.contains("abc1234"), "{text}");
        assert!(
            text.contains("git fetch origin && git diff origin/dev...abc1234"),
            "{text}"
        );
        // The rules come from the binary, not from a file of the gear repo
        // (T-30): the packet names `gear --skill review` and no `ops/` path.
        assert!(text.contains("--skill review`"), "{text}");
        assert!(
            !text.contains("ops/"),
            "no gear-repo path in the packet:\n{text}"
        );
        // The findings are text with ids; `--blocking` names the ones that
        // block (T-23).
        assert!(
            text.contains("gear send --kind review --task T-1 --attempt 1 --verdict <pass|fail>"),
            "{text}"
        );
        assert!(text.contains("--blocking <ids>"), "{text}");
        // The findings live in GEAR's store (T-21, shipped): the writer reads
        // the text from the rework note and the packet, not from the branch.
        assert!(text.contains("keeps the text of your findings"), "{text}");
        assert!(
            !text.contains("git show"),
            "no branch pointer in the packet:\n{text}"
        );
    }

    /// T-33 (F5): an OpenCode reviewer gets no packet until its status bar
    /// shows the review chain's model — the switch happens first, in place.
    #[test]
    fn an_opencode_reviewer_is_switched_before_the_packet() {
        let text = CONFIG
            .replace(
                "[temps]\nkind = \"codex\"\nprofile = \"codex\"",
                "[temps]\nkind = \"opencode\"\nprofile = \"opencode\"",
            )
            // The plain form: the temps kind decides the CLI. T-531: the
            // session API needs provider/id, so the model names its provider.
            .replace(REVIEW_CHAIN, r#"review = ["openai/gpt-6.1-sol"]"#)
            + "\n[models.switch.\"openai/gpt-6.1-sol\"]\npicker = \"GPT-6.1 Sol\"\nbar = \"GPT-6.1 Sol\"\n";
        let mut store = world(&text);
        let mut herdr = FakeHerdr::new();
        // The reviewer starts on another model.
        herdr.start_screen = Some("Build auto · MiniMax-M3.1-Flash MiniMax · high".to_string());
        // T-531: the reviewer's session is made before the TUI, and the gate
        // asks the service; the bar decides. No key is typed.
        herdr.api_replies.extend([
            Ok(catalogue("openai", "gpt-6.1-sol")),
            Ok(serde_json::json!({"data":{"id":"ses_review", "model":{"providerID":"openai", "id":"gpt-6.1-sol"}}})),
            Ok(catalogue("openai", "gpt-6.1-sol")),
            Ok(session_on("openai", "gpt-6.1-sol")),
        ]);

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        herdr.api_replies.extend([
            Ok(catalogue("openai", "gpt-6.1-sol")),
            Ok(session_on("openai", "gpt-6.1-sol")),
        ]);
        let first = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        assert!(
            first.started.is_empty(),
            "the packet waits for the model: {first:?}"
        );

        // The TUI renders the model: the next tick confirms and delivers.
        herdr.set_screen("wt1:p1", "Build auto · GPT-6.1 Sol OpenAI · high");
        herdr.api_replies.extend([
            Ok(catalogue("openai", "gpt-6.1-sol")),
            Ok(session_on("openai", "gpt-6.1-sol")),
        ]);
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 30,
        )
        .unwrap();
        assert!(
            !report.started.is_empty(),
            "the reviewer starts once the bar confirms: {report:?}"
        );
        // The packet is delivered once, and the reviewer was started once.
        let deliveries: Vec<_> = herdr
            .calls
            .iter()
            .filter(|call| matches!(call, Call::AgentStart { .. }))
            .collect();
        assert_eq!(deliveries.len(), 1, "{:?}", herdr.calls);
        // T-531: the switch is the API's — no `/model`, no `/models` typed.
        let commands: Vec<String> = herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::PaneType { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            !commands
                .iter()
                .any(|c| c.contains("/model") || c.contains("/models")),
            "the pane got model keys: {commands:?}"
        );
        assert!(commands.is_empty(), "no model text typed: {commands:?}");
    }

    #[test]
    fn the_environment_is_set_before_the_checkout_and_only_once() {
        // The export is submitted before the checkout, so the shell has
        // applied it long before the reviewer starts; and it is submitted
        // once per generation, so the pane's screen keeps the checkout's
        // report in sight.
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        // A second tick while the checkout is still running.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 30,
        )
        .unwrap();

        let commands = pane_runs(&herdr, "wt1:p1");
        let export = commands
            .iter()
            .position(|command| command.contains("export GEAR_CTX="))
            .expect("the export");
        assert!(
            commands.iter().all(|command| !command.contains("git ")),
            "checkout never goes through the pane: {commands:?}"
        );
        assert_eq!(
            export, 0,
            "the shell receives its environment before agent start"
        );
        assert_eq!(
            commands
                .iter()
                .filter(|command| command.contains("export GEAR_CTX="))
                .count(),
            1,
            "the export is set once: {commands:?}"
        );
    }

    /// T-420: a reviewer's temp files go in its own scratch directory, as a
    /// lane's do — the environment line it runs names it as `TMPDIR`.
    #[test]
    fn a_reviewers_environment_names_its_own_scratch_dir() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        let export = pane_runs(&herdr, "wt1:p1")
            .into_iter()
            .find(|command| command.contains("export GEAR_CTX="))
            .expect("the environment line");
        let scratch = "/fake-worktrees/p-review-1-between-voyages/.gear/tmp";
        assert!(
            export.starts_with(&format!(
                "mkdir -p '{scratch}'; export TMPDIR='{scratch}'; "
            )),
            "{export}"
        );
    }

    /// T-420 (F1 of the review of attempt 2): a reviewer's start records the
    /// checkout it runs in where release looks for the scratch directory, so a
    /// released reviewer leaves no `<worktree>/.gear/tmp` behind.
    #[test]
    fn a_released_reviewer_leaves_no_scratch_in_its_worktree() {
        // A reviewer that comes back to its checkout: the first job recorded
        // the path, the second start reopens it and names its scratch.
        let worktree = crate::testtmp::temp("gear-reviewer-scratch").join("p-review-1");
        let scratch = worktree.join(".gear").join("tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("probe"), "x").unwrap();

        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        let pane = "wt1:p1";
        herdr.add_shell(pane);
        store
            .write(|tx| {
                tx.insert_seat(&SeatRow {
                    id: "p:review-1".into(),
                    project: "p".into(),
                    role: SeatRole::Temp,
                    name: "review-1".into(),
                    profile: "codex".into(),
                    generation: 1,
                    state: SeatState::Starting,
                    state_since: T0,
                    state_reason: Some("onboarding".into()),
                    task_id: Some("T-1".into()),
                })?;
                tx.insert_binding(&BindingRow {
                    seat: "p:review-1".into(),
                    generation: 1,
                    session: "sess".into(),
                    pane_id: pane.into(),
                    kind: "codex".into(),
                    session_ref: None,
                    status: BindingStatus::Pending,
                    handover_id: None,
                    created: T0,
                })?;
                tx.set_meta(&path_key("p:review-1"), &worktree.to_string_lossy())
            })
            .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();

        // The environment line names the checkout's own scratch, and the start
        // recorded that checkout as the seat's worktree.
        let export = pane_runs(&herdr, pane)
            .into_iter()
            .find(|command| command.contains("export GEAR_CTX="))
            .expect("the environment line");
        let path = worktree.to_string_lossy().into_owned();
        assert!(
            export.starts_with(&format!(
                "mkdir -p '{path}/.gear/tmp'; export TMPDIR='{path}/.gear/tmp'; "
            )),
            "{export}"
        );
        let recorded = store
            .read(|tx| tx.get_meta(&crate::onboard::worktree_path_key("p:review-1")))
            .unwrap();
        assert_eq!(
            recorded.as_deref(),
            Some(path.as_str()),
            "release finds the reviewer's worktree"
        );

        // The reviewer leaves, then the seat is free: the scratch goes with it.
        let seat = store
            .read(|tx| tx.get_seat("p:review-1"))
            .unwrap()
            .expect("the reviewer seat");
        assert!(
            !crate::release::release_one(&mut store, &mut herdr, "p", &seat, None, T0 + 30, "test")
                .unwrap(),
            "the agent leaves first"
        );
        assert!(
            scratch.is_dir(),
            "the scratch goes with the seat, not before it"
        );
        let seat = store
            .read(|tx| tx.get_seat("p:review-1"))
            .unwrap()
            .expect("the reviewer seat");
        assert!(
            crate::release::release_one(&mut store, &mut herdr, "p", &seat, None, T0 + 40, "test")
                .unwrap(),
            "the seat is free"
        );
        assert!(
            !scratch.exists(),
            "the released reviewer's scratch directory is gone"
        );
    }

    #[test]
    fn a_failed_checkout_starts_no_reviewer() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        REVIEW_GIT_FAIL.with(|fail| fail.set(true));
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert!(report.started.is_empty());
        assert!(starts(&herdr).is_empty());
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Starting
        );
        REVIEW_GIT_FAIL.with(|fail| fail.set(false));
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        assert_eq!(report.started, vec!["p:review-1"]);
    }

    #[test]
    fn checkout_is_direct_and_not_sent_to_the_pane() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert_eq!(report.started, vec!["p:review-1"]);
        let calls = REVIEW_GIT_CALLS.with(|calls| calls.borrow().clone());
        assert!(calls
            .iter()
            .any(|(_, args)| args.first().is_some_and(|arg| arg == "checkout")));
        assert!(pane_runs(&herdr, "wt1:p1")
            .iter()
            .all(|line| !line.contains("git ")));
    }

    #[test]
    fn checkout_names_the_submitted_candidate() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let calls = REVIEW_GIT_CALLS.with(|calls| calls.borrow().clone());
        assert!(calls
            .iter()
            .any(|(_, args)| args == &["checkout", "-f", "-B", "review/t1", "abc1234"]));
    }

    #[test]
    fn the_tick_starts_the_reviewer_and_delivers_the_packet() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        // The lane and the captain are there, so the tick observes them.
        herdr.add_agent("w1:p1", "opencode", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w1:p9", "claude", gear_herdr::AgentStatus::Idle);

        // The first tick submits the checkout; the reviewer waits for its
        // report.
        let report = crate::tick(&mut store, &mut herdr, &cfg(), T0 + 10).unwrap();

        crate::tick(&mut store, &mut herdr, &cfg(), T0 + 20).unwrap();

        assert_eq!(report.reviewers, vec!["p:review-1".to_string()]);
        // The review packet reached the reviewer's pane: one delivery, sent.
        let prompts = herdr.prompts_to("wt1:p1");
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        assert!(
            prompts[0].starts_with("Review T-1 attempt 1."),
            "{}",
            prompts[0]
        );
        // … and the delivery waits for the verdict, not for a view.
        let op = store
            .read(|tx| tx.get_op("p", "O-1"))
            .unwrap()
            .expect("the review delivery");
        assert_eq!(op.state, OpState::Submitted);
    }

    #[test]
    fn the_second_tick_starts_no_second_reviewer() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 30,
        )
        .unwrap();

        assert!(report.started.is_empty(), "{:?}", report.started);
        assert_eq!(worktrees(&herdr).len(), 1);
        assert_eq!(starts(&herdr).len(), 1);
        // Still one temp seat for the task.
        let seats = store.read(|tx| tx.seats_of_project("p")).unwrap();
        let reviewers: Vec<_> = seats
            .iter()
            .filter(|seat| seat.role == SeatRole::Temp)
            .collect();
        assert_eq!(reviewers.len(), 1);
    }

    #[test]
    fn without_a_free_slot_no_reviewer_starts() {
        let mut store = world(CONFIG_NO_SLOT);
        let mut herdr = FakeHerdr::new();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        assert!(report.started.is_empty());
        assert_eq!(report.waiting, vec!["T-1".to_string()]);
        assert!(worktrees(&herdr).is_empty());
        assert!(starts(&herdr).is_empty());
        // No seat is built for a job that cannot start: the quota has no room
        // and a cold extra seat is exactly what finding 2 forbids.
        assert!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .is_none(),
            "no seat is created while the quota is full"
        );
        // The captain is told once: the news is information, not a captain
        // action item (T-370).
        let told = thread(&mut store, "T-1:1");
        assert_eq!(told.len(), 1, "the captain is told: {told:?}");
        assert_eq!(told[0].recipient, "p:captain");
        assert_eq!(told[0].kind, MsgKind::System);
        assert_eq!(told[0].state, MsgState::Info);
        assert!(told[0].body.contains("T-1"), "{}", told[0].body);
        let inbox = store
            .read(|tx| tx.actionable_for("p", "p:captain", T0 + 11))
            .unwrap();
        assert!(inbox.is_empty(), "nothing rings the captain: {inbox:?}");
        // The next tick does not tell the captain again.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        assert_eq!(thread(&mut store, "T-1:1").len(), 1, "one message per task");
    }

    /// T-370: the "the review waits: every temp seat is in use" notice is
    /// information, not a captain item: it holds no INBOX slot and rings
    /// nothing, and it stays told once per attempt.
    #[test]
    fn the_review_waits_notice_is_information_while_both_temp_seats_are_busy() {
        let mut store = world(CONFIG_TWO_SLOTS);
        let mut herdr = FakeHerdr::new();
        store
            .write(|tx| {
                testing::seed_temp_seat(tx, "p", "review-1", "T-9", "wt9:p1", "codex", T0)?;
                testing::seed_temp_seat(tx, "p", "review-2", "T-8", "wt8:p1", "codex", T0)?;
                Ok(())
            })
            .unwrap();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert_eq!(report.waiting, vec!["T-1".to_string()]);

        // One message, told as information: the captain's information list,
        // not his action items.
        let told = thread(&mut store, "T-1:1");
        assert_eq!(told.len(), 1, "the captain is told once: {told:?}");
        assert_eq!(told[0].recipient, "p:captain");
        assert_eq!(told[0].kind, MsgKind::System);
        assert_eq!(told[0].state, MsgState::Info);
        assert!(
            told[0].body.contains("waits: every temp seat is in use"),
            "{}",
            told[0].body
        );
        let inbox = store
            .read(|tx| tx.actionable_for("p", "p:captain", T0 + 11))
            .unwrap();
        assert!(inbox.is_empty(), "nothing rings the captain: {inbox:?}");

        // A second tick writes none.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        assert_eq!(
            thread(&mut store, "T-1:1").len(),
            1,
            "a second message was added"
        );
        let empty = store.read(|tx| tx.thread_messages("p", "T-1:2")).unwrap();
        assert!(empty.is_empty(), "a second message was added: {empty:?}");
    }

    /// T-514: two reviewers busy with other tasks' reviews (their packets
    /// confirmed) and a hand-in 30 minutes old: the hand-in is next in line,
    /// not stalled, so nothing rings.
    #[test]
    fn a_hand_in_queued_behind_busy_reviewers_does_not_ring_the_captain() {
        let mut store = world(CONFIG_TWO_SLOTS);
        let mut herdr = FakeHerdr::new();
        store
            .write(|tx| {
                testing::seed_temp_seat(tx, "p", "review-1", "T-9", "wt9:p1", "codex", T0)?;
                testing::seed_temp_seat(tx, "p", "review-2", "T-8", "wt8:p1", "codex", T0)?;
                for (seat, task) in [("p:review-1", "T-9"), ("p:review-2", "T-8")] {
                    let op = tx.insert_op(&gear_store::NewOp {
                        project: "p".into(),
                        seat: seat.into(),
                        generation: 1,
                        kind: OpKind::Deliver,
                        task: Some(task.into()),
                        attempt: Some(1),
                        ref_msg: None,
                        plan_version: None,
                        payload: serde_json::json!({"text": "the review packet"}),
                        created: T0 + 60,
                    })?;
                    tx.set_op_state(
                        "p",
                        &op.id,
                        OpState::Confirmed,
                        Some(&format!("view {seat}/1 @ 61")),
                        T0 + 61,
                    )?;
                }
                Ok(())
            })
            .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 30 * 60,
        )
        .unwrap();

        assert!(
            thread(&mut store, "review-stall:T-1:1").is_empty(),
            "a hand-in queued behind busy reviewers is not a stall"
        );
        assert!(store
            .read(|tx| tx.get_meta("engine.review_stall.p.T-1.1"))
            .unwrap()
            .is_none());
        assert_eq!(
            store
                .read(|tx| tx.get_meta("engine.review_free_since.p.T-1.1"))
                .unwrap()
                .as_deref(),
            Some(BUSY_SEEN),
            "no seat was free, so the count has not started"
        );
    }

    /// T-514: a seat frees at 31 minutes and the packet is still not
    /// confirmed: the count starts there and one item rings 20 minutes later,
    /// on `review-stall:<task>:<attempt>`, naming the seats.
    #[test]
    fn a_seat_that_frees_starts_the_stall_count_and_rings_twenty_minutes_later() {
        let mut store = world(CONFIG_TWO_SLOTS);
        let mut herdr = FakeHerdr::new();
        let (first, last) = store
            .write(|tx| {
                let first =
                    testing::seed_temp_seat(tx, "p", "review-1", "T-9", "wt9:p1", "codex", T0)?;
                let last =
                    testing::seed_temp_seat(tx, "p", "review-2", "T-8", "wt8:p1", "codex", T0)?;
                for (seat, task) in [("p:review-1", "T-9"), ("p:review-2", "T-8")] {
                    let op = tx.insert_op(&gear_store::NewOp {
                        project: "p".into(),
                        seat: seat.into(),
                        generation: 1,
                        kind: OpKind::Deliver,
                        task: Some(task.into()),
                        attempt: Some(1),
                        ref_msg: None,
                        plan_version: None,
                        payload: serde_json::json!({"text": "the review packet"}),
                        created: T0 + 60,
                    })?;
                    tx.set_op_state(
                        "p",
                        &op.id,
                        OpState::Confirmed,
                        Some(&format!("view {seat}/1 @ 61")),
                        T0 + 61,
                    )?;
                }
                Ok((first, last))
            })
            .unwrap();

        // Both seats busy: nothing rings, no count.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 30 * 60,
        )
        .unwrap();
        assert!(thread(&mut store, "review-stall:T-1:1").is_empty());

        // review-2 frees at 31 minutes — it is warm and idle, but its agent is
        // still working, so the packet cannot reach it this tick.
        let freed = T0 + 31 * 60;
        herdr.add_agent("wt8:p1", "codex", gear_herdr::AgentStatus::Working);
        store
            .write(|tx| {
                tx.set_seat_task(&last.id, "")?;
                tx.set_meta(&pending_review_key(&last.id), "")?;
                tx.set_seat_state(&last.id, SeatState::Standby, None, freed)
                    .map(|_| ())
            })
            .unwrap();
        start_reviews(&mut store, &mut herdr, &cfg(), &cfg().profiles, "p", freed).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_meta("engine.review_free_since.p.T-1.1"))
                .unwrap()
                .as_deref(),
            Some(freed.to_string().as_str()),
            "the count starts at the first tick a reviewer was free"
        );
        assert!(thread(&mut store, "review-stall:T-1:1").is_empty());

        // 19 minutes later: still not a stall.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            freed + 19 * 60,
        )
        .unwrap();
        assert!(
            thread(&mut store, "review-stall:T-1:1").is_empty(),
            "19 minutes with a free seat is not yet a stall"
        );

        // 21 minutes after the seat freed — 51 after the hand-in — one item.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            freed + 21 * 60,
        )
        .unwrap();
        let told = thread(&mut store, "review-stall:T-1:1");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].recipient, "p:captain");
        assert_eq!(told[0].kind, MsgKind::System);
        assert_eq!(told[0].state, MsgState::Open);
        assert!(told[0].urgent);
        assert_eq!(told[0].task.as_deref(), Some("T-1"));
        assert_eq!(told[0].attempt, Some(1));
        assert_eq!(
            told[0].body,
            "T-1 attempt 1 was handed in 52 min ago and no reviewer has its packet: the seats are \
             p:review-1: active, T-9; p:review-2: standby, ; look at the reviewer panes, or settle \
             it in # Verdicts after reading the candidate yourself"
        );

        // It rings once: a second tick adds none.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            freed + 22 * 60,
        )
        .unwrap();
        assert_eq!(
            thread(&mut store, "review-stall:T-1:1").len(),
            1,
            "a second message was added"
        );
        let _ = first;
    }

    /// T-514 as it was before: a seat free from the hand-in on and no packet
    /// 20 minutes later rings as today. 19 minutes is not yet a stall, 21 is.
    #[test]
    fn a_hand_in_with_a_seat_free_from_the_start_rings_as_before() {
        let mut store = world(CONFIG_TWO_SLOTS);
        let mut herdr = FakeHerdr::new();
        // One seat holds the project's slot and one is warm, but its agent is
        // still working: the packet cannot reach it, so the hand-in waits — a
        // reviewer was free for it from the hand-in on.
        store
            .write(|tx| {
                testing::seed_temp_seat(tx, "p", "review-1", "T-9", "wt9:p1", "codex", T0)?;
                let warm =
                    testing::seed_temp_seat(tx, "p", "review-2", "T-8", "wt8:p1", "codex", T0)?;
                tx.set_seat_task(&warm.id, "")?;
                tx.set_meta(&pending_review_key(&warm.id), "")?;
                // Another project's attempt with the same task id and number
                // started its count long ago, under the old key without a
                // project and under its own (MissHerAI T-58 attempt 2,
                // 2026-11-18, rang at 0 min on Lawrence's T-58 attempt 2 of
                // two weeks before): neither is this project's count.
                tx.set_meta("engine.review_free_since.T-1.1", "1")?;
                tx.set_meta("engine.review_free_since.q.T-1.1", "1")?;
                tx.set_seat_state(&warm.id, SeatState::Standby, None, T0)
                    .map(|_| ())
            })
            .unwrap();
        herdr.add_agent("wt8:p1", "codex", gear_herdr::AgentStatus::Working);

        // 19 minutes: the hand-in waits, and nothing rings yet.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 19 * 60,
        )
        .unwrap();
        assert!(thread(&mut store, "review-stall:T-1:1").is_empty());

        // 21 minutes: one urgent item, naming the seats and their tasks.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 21 * 60,
        )
        .unwrap();
        let told = thread(&mut store, "review-stall:T-1:1");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].recipient, "p:captain");
        assert_eq!(told[0].kind, MsgKind::System);
        assert_eq!(told[0].state, MsgState::Open);
        assert!(told[0].urgent);
        assert_eq!(told[0].task.as_deref(), Some("T-1"));
        assert_eq!(told[0].attempt, Some(1));
        assert!(
            told[0]
                .body
                .starts_with("T-1 attempt 1 was handed in 21 min ago"),
            "{}",
            told[0].body
        );
        assert!(store
            .read(|tx| tx.get_meta("engine.review_stall.p.T-1.1"))
            .unwrap()
            .is_some());
        // It rings: the item is the captain's.
        let inbox = store
            .read(|tx| tx.actionable_for("p", "p:captain", T0 + 21 * 60))
            .unwrap();
        assert_eq!(inbox.len(), 1, "{inbox:?}");

        // A second tick adds none.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 22 * 60,
        )
        .unwrap();
        assert_eq!(
            thread(&mut store, "review-stall:T-1:1").len(),
            1,
            "a second message was added"
        );
    }

    /// T-376: a packet the reviewer confirmed means the hand-in reached a
    /// reviewer: no stall is reported, however long the task waits.
    #[test]
    fn a_confirmed_review_packet_is_no_stall() {
        let mut store = world(CONFIG_TWO_SLOTS);
        let mut herdr = FakeHerdr::new();
        store
            .write(|tx| {
                testing::seed_temp_seat(tx, "p", "review-1", "T-9", "wt9:p1", "codex", T0)?;
                testing::seed_temp_seat(tx, "p", "review-2", "T-8", "wt8:p1", "codex", T0)?;
                let op = tx.insert_op(&gear_store::NewOp {
                    project: "p".into(),
                    seat: "p:review-1".into(),
                    generation: 1,
                    kind: OpKind::Deliver,
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    ref_msg: None,
                    plan_version: None,
                    payload: serde_json::json!({"text": "the review packet"}),
                    created: T0 + 60,
                })?;
                tx.set_op_state(
                    "p",
                    &op.id,
                    OpState::Confirmed,
                    Some("view p:review-1/1 @ 61"),
                    T0 + 61,
                )?;
                Ok(())
            })
            .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 21 * 60,
        )
        .unwrap();

        assert!(thread(&mut store, "review-stall:T-1:1").is_empty());
        assert!(store
            .read(|tx| tx.get_meta("engine.review_stall.p.T-1.1"))
            .unwrap()
            .is_none());
    }

    /// T-214: the "the review waits" notice is told once per attempt. A
    /// resolved item does not bring the same news back on the next tick, and
    /// the next attempt of the task is told once again.
    #[test]
    fn the_review_waits_notice_is_told_once_per_attempt() {
        let mut store = world(CONFIG_NO_SLOT);
        let mut herdr = FakeHerdr::new();

        // The first tick: the review waits, the captain is told once.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let told = thread(&mut store, "T-1:1");
        assert_eq!(told.len(), 1, "the captain is told: {told:?}");
        assert_eq!(told[0].kind, MsgKind::System);
        assert_eq!(told[0].state, MsgState::Info);
        assert!(told[0].body.contains("T-1"), "{}", told[0].body);
        let inbox = store
            .read(|tx| tx.actionable_for("p", "p:captain", T0 + 11))
            .unwrap();
        assert!(inbox.is_empty(), "nothing rings the captain: {inbox:?}");

        // The captain resolves the item.
        let id = told[0].id.clone();
        store
            .write(|tx| {
                tx.update_message_state(
                    "p",
                    &id,
                    MsgState::Resolved,
                    Some("ok"),
                    None,
                    None,
                    T0 + 12,
                )
            })
            .unwrap();

        // The later ticks add no item: the notice was already told for this
        // attempt.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 30,
        )
        .unwrap();
        let inbox = store
            .read(|tx| tx.actionable_for("p", "p:captain", T0 + 31))
            .unwrap();
        assert!(inbox.is_empty(), "the notice comes back: {inbox:?}");
        assert_eq!(
            thread(&mut store, "T-1:1").len(),
            1,
            "a second message was added"
        );
        let again = store.read(|tx| tx.thread_messages("p", "T-1:2")).unwrap();
        assert!(again.is_empty(), "a second item was added: {again:?}");

        // The next attempt of the same task is told once again.
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Ready;
                tx.update_task(&task)?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 40)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 40)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    2,
                    1,
                    "def5678",
                    "ops/reports/T-1.md",
                    T0 + 41,
                )?;
                Ok(())
            })
            .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 50,
        )
        .unwrap();
        let inbox = store
            .read(|tx| tx.actionable_for("p", "p:captain", T0 + 51))
            .unwrap();
        assert!(
            inbox.is_empty(),
            "the next attempt rings nothing: {inbox:?}"
        );
        let told = thread(&mut store, "T-1:2");
        assert_eq!(told.len(), 1, "the next attempt is told again: {told:?}");
        assert_eq!(told[0].kind, MsgKind::System);
        assert_eq!(told[0].state, MsgState::Info);
        assert!(told[0].body.contains("attempt 2"), "{}", told[0].body);
    }

    #[test]
    fn a_pane_that_is_not_ready_is_tried_again_on_the_next_tick() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        // A reviewer that got its worktree and its binding, but whose agent is
        // not up yet (the shell of a fresh worktree needs a few seconds).
        let pane = "wt1:p1";
        herdr.add_shell(pane);
        store
            .write(|tx| {
                tx.insert_seat(&SeatRow {
                    id: "p:review-1".into(),
                    project: "p".into(),
                    role: SeatRole::Temp,
                    name: "review-1".into(),
                    profile: "codex".into(),
                    generation: 1,
                    state: SeatState::Starting,
                    state_since: T0,
                    state_reason: Some("onboarding".into()),
                    task_id: Some("T-1".into()),
                })?;
                tx.insert_binding(&BindingRow {
                    seat: "p:review-1".into(),
                    generation: 1,
                    session: "sess".into(),
                    pane_id: pane.into(),
                    kind: "codex".into(),
                    session_ref: None,
                    status: BindingStatus::Pending,
                    handover_id: None,
                    created: T0,
                })?;
                // The first job recorded the seat's worktree path.
                tx.set_meta(
                    &path_key("p:review-1"),
                    "/fake-worktrees/p-review-1-between-voyages",
                )?;
                Ok(())
            })
            .unwrap();

        // The shell is still starting: the agent start is refused.
        herdr.refuse_starts = Some(("agent_pane_busy".into(), 1));
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();

        assert!(report.started.is_empty(), "the agent is not up yet");
        assert_eq!(report.waiting, vec!["T-1".to_string()]);
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Starting, "not parked: tried again");
        // The next tick starts the agent: the worktree and the environment are
        // already there.
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 30,
        )
        .unwrap();
        assert_eq!(report.started, vec!["p:review-1".to_string()]);
        // The refused call was the agent's start; the start happens once.
        assert_eq!(herdr.started_agents.len(), 1, "the agent starts once");
        assert_eq!(
            starts(&herdr).len(),
            2,
            "the refused start and the one that worked"
        );
        assert!(worktrees(&herdr).is_empty(), "no second worktree");
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active);
    }

    /// A reviewer whose CLI is not installed says so on the pane (T-286): the
    /// seat is parked with the install, not left to try again.
    #[test]
    fn a_reviewer_whose_cli_is_missing_parks_with_the_install() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        let pane = "wt1:p1";
        herdr.add_shell(pane);
        store
            .write(|tx| {
                tx.insert_seat(&SeatRow {
                    id: "p:review-1".into(),
                    project: "p".into(),
                    role: SeatRole::Temp,
                    name: "review-1".into(),
                    profile: "codex".into(),
                    generation: 1,
                    state: SeatState::Starting,
                    state_since: T0,
                    state_reason: Some("onboarding".into()),
                    task_id: Some("T-1".into()),
                })?;
                tx.insert_binding(&BindingRow {
                    seat: "p:review-1".into(),
                    generation: 1,
                    session: "sess".into(),
                    pane_id: pane.into(),
                    kind: "codex".into(),
                    session_ref: None,
                    status: BindingStatus::Pending,
                    handover_id: None,
                    created: T0,
                })?;
                tx.set_meta(
                    &path_key("p:review-1"),
                    "/fake-worktrees/p-review-1-between-voyages",
                )?;
                Ok(())
            })
            .unwrap();
        // The shell could not find the CLI when the start came.
        herdr.set_screen(pane, "zsh: command not found: codex");
        herdr.refuse_starts = Some(("agent_start_timeout".into(), 1));

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();

        assert!(report.started.is_empty(), "the reviewer is not up");
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Unknown, "parked for a human");
        let reason = seat.state_reason.unwrap_or_default();
        assert!(
            reason.contains("the codex CLI is not installed or not on PATH"),
            "{reason}"
        );
        assert!(herdr.started_agents.is_empty(), "no agent was started");
    }

    #[test]
    fn an_accepted_start_is_adopted_not_repeated() {
        // P1 #1 of the review: an engine restart can cut the start between
        // Herdr accepting it and the seat going Active. The pane then holds a
        // live reviewer with a Pending binding; the tick must adopt it, never
        // start a second one (a second start is refused and would park a live
        // reviewer without its job).
        //
        // F2 of the T-18 review: nothing is typed into that live agent — not
        // the environment, not the checkout. The export is agent input, and it
        // would go into the reviewer's conversation.
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        let pane = "wt1:p1";
        herdr.add_shell(pane);
        // Herdr accepted the start: the codex agent is in the pane.
        herdr.add_agent(pane, "codex", gear_herdr::AgentStatus::Idle);
        store
            .write(|tx| {
                tx.insert_seat(&SeatRow {
                    id: "p:review-1".into(),
                    project: "p".into(),
                    role: SeatRole::Temp,
                    name: "review-1".into(),
                    profile: "codex".into(),
                    generation: 1,
                    state: SeatState::Starting,
                    state_since: T0,
                    state_reason: Some("onboarding".into()),
                    task_id: Some("T-1".into()),
                })?;
                tx.insert_binding(&BindingRow {
                    seat: "p:review-1".into(),
                    generation: 1,
                    session: "sess".into(),
                    pane_id: pane.into(),
                    kind: "codex".into(),
                    session_ref: Some("ses_reviewer".into()),
                    status: BindingStatus::Pending,
                    handover_id: None,
                    created: T0,
                })?;
                // The engine recorded the start it asked Herdr for.
                tx.set_meta(
                    &start_key("p:review-1", 1),
                    &serde_json::json!({ "pane": pane, "kind": "codex", "label": "p-review-1" })
                        .to_string(),
                )?;
                Ok(())
            })
            .unwrap();

        store
            .write(|tx| {
                tx.set_meta(
                    &path_key("p:review-1"),
                    "/fake-worktrees/p-review-1-between-voyages",
                )?;
                tx.insert_round(&gear_store::NewRound {
                    key: gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 1,
                        role: "review".into(),
                    },
                    seat: "p:review-1".into(),
                    generation: 1,
                    cli: "codex".into(),
                    model: None,
                    start_at: T0,
                })?;
                tx.set_meta("engine.review_action.p.T-1.1", "fresh")
            })
            .unwrap();
        let report = crate::tick(&mut store, &mut herdr, &cfg(), T0 + 10).unwrap();

        assert_eq!(report.reviewers, vec!["p:review-1".to_string()]);
        // No second start: the agent that was already there is adopted.
        assert!(
            starts(&herdr).is_empty(),
            "no second agent_start: {:?}",
            starts(&herdr)
        );
        assert!(
            worktrees(&herdr).is_empty(),
            "the worktree was already made"
        );
        // Nothing was typed into the live agent (F2).
        assert!(
            pane_runs(&herdr, pane).is_empty(),
            "the live agent gets no shell text: {:?}",
            pane_runs(&herdr, pane)
        );
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active);
        // … and it got its packet (the tick executes the delivery).
        let prompts = herdr.prompts_to(pane);
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        assert!(
            prompts[0].starts_with("Review T-1 attempt 1."),
            "{}",
            prompts[0]
        );
        let in_flight = store.read(|tx| tx.slot_ops("p:review-1")).unwrap();
        assert_eq!(in_flight.len(), 1, "{in_flight:?}");
    }

    #[test]
    fn an_agent_the_engine_never_started_is_not_adopted() {
        // F5 of the T-18 review: an agent of the right kind that this engine
        // never started is not adopted — it may be another job's reviewer that
        // is still leaving. The pane is not typed into either.
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        let pane = "wt1:p1";
        herdr.add_shell(pane);
        // An agent of the reviewer's kind sits in the pane — but no start of
        // this engine is on record.
        herdr.add_agent(pane, "codex", gear_herdr::AgentStatus::Idle);
        store
            .write(|tx| {
                tx.insert_seat(&SeatRow {
                    id: "p:review-1".into(),
                    project: "p".into(),
                    role: SeatRole::Temp,
                    name: "review-1".into(),
                    profile: "codex".into(),
                    generation: 1,
                    state: SeatState::Starting,
                    state_since: T0,
                    state_reason: Some("onboarding".into()),
                    task_id: Some("T-1".into()),
                })?;
                tx.insert_binding(&BindingRow {
                    seat: "p:review-1".into(),
                    generation: 1,
                    session: "sess".into(),
                    pane_id: pane.into(),
                    kind: "codex".into(),
                    session_ref: None,
                    status: BindingStatus::Pending,
                    handover_id: None,
                    created: T0,
                })?;
                tx.set_meta(
                    &path_key("p:review-1"),
                    "/fake-worktrees/p-review-1-between-voyages",
                )?;
                Ok(())
            })
            .unwrap();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        assert!(report.started.is_empty(), "{report:?}");
        assert!(
            starts(&herdr).is_empty(),
            "no reviewer started on a foreign agent"
        );
        assert!(
            pane_runs(&herdr, pane).is_empty(),
            "the foreign agent gets no shell text: {:?}",
            pane_runs(&herdr, pane)
        );
        // The seat is parked for a human: the pane is not taken from the agent.
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Unknown);
    }

    #[test]
    fn two_jobs_on_one_seat_reuse_the_warm_worktree() {
        // T-18: a seat keeps its worktree and its build cache between jobs.
        // The second job takes the released seat, uses the same worktree (no
        // second worktree_open/create) and its agent keeps its seat's name
        // (T-482).
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();

        // Job 1: T-1's result comes in.
        let first = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 15,
        )
        .unwrap();
        assert_eq!(first.started, vec!["p:review-1".to_string()]);
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.task_id.as_deref(), Some("T-1"));
        let worktrees_after_first = worktrees(&herdr);
        assert_eq!(
            worktrees_after_first,
            vec![("p/review-1/between-voyages".to_string(), "dev".to_string())]
        );
        // The job's agent carries its seat's name (T-482).
        let names: Vec<String> = herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::AgentStart { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["p-review-1".to_string()]);

        // The job ends (T-17 releases it) and a second task is handed in.
        store
            .write(|tx| {
                tx.set_seat_state(
                    "p:review-1",
                    SeatState::Released,
                    Some("review done"),
                    T0 + 20,
                )
            })
            .unwrap();
        // The release closed the job's pane and ended its binding (L-64); the
        // worktree and cache stay.
        let _ = herdr.pane_close("wt1:p1");
        store
            .write(|tx| {
                let generation = tx.get_seat("p:review-1")?.unwrap().generation;
                tx.set_binding_status("p:review-1", generation, BindingStatus::Void)
            })
            .unwrap();
        store
            .write(|tx| {
                // The first review passed: its task is settled.
                let mut first = tx.get_task("p", "T-1")?.unwrap();
                first.state = TaskState::Done;
                tx.update_task(&first)?;
                tx.insert_task(&TaskRow {
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                    project: "p".into(),
                    id: "T-2".into(),
                    rank: 2,
                    state: TaskState::Ready,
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
                    estimate_min: None,
                    issue: None,
                    updated: T0,
                })?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-2".into(),
                    version: 1,
                    goal: "the second goal".into(),
                    accept: "the second accept".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0,
                    mechanical: None,
                })?;
                gear_app::tasks::start_attempt(tx, "p", "T-2", "p:heat", 1, T0)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-2", 1, T0)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-2",
                    1,
                    1,
                    "def5678",
                    "ops/reports/T-2.md",
                    T0,
                )?;
                Ok(())
            })
            .unwrap();

        let second = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 30,
        )
        .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 35,
        )
        .unwrap();

        assert_eq!(
            second.started,
            vec!["p:review-1".to_string()],
            "the warm seat took the job"
        );
        // No second worktree: the seat's own is reopened by its path (its
        // checkout is on the last job's review branch, not on the seat's).
        assert_eq!(
            worktrees(&herdr),
            worktrees_after_first,
            "one worktree in total"
        );
        assert!(
            herdr.calls.iter().any(|call| matches!(call, Call::WorktreeOpenPath { path, .. } if path.ends_with("p-review-1-between-voyages"))),
            "reopened by path: {:?}",
            herdr.calls
        );
        // The second job's agent is named after the second task.
        let names: Vec<String> = herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::AgentStart { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            names,
            vec!["p-review-1".to_string(), "p-review-1".to_string()]
        );
        // The checkout took the second job's branch at its candidate.
        let checkouts = REVIEW_GIT_CALLS.with(|calls| {
            calls
                .borrow()
                .iter()
                .filter(|(_, args)| args.first().is_some_and(|arg| arg == "checkout"))
                .cloned()
                .collect::<Vec<_>>()
        });
        assert_eq!(checkouts.len(), 2, "{checkouts:?}");
        assert_eq!(
            checkouts[1].1,
            ["checkout", "-f", "-B", "review/t2", "def5678"]
        );
        // A different task gets a new session (F3): the second reviewer starts
        // a fresh conversation.
        let second_args = &starts(&herdr)[1].1;
        assert!(
            !second_args.iter().any(|arg| arg == "resume"),
            "a new task is a new session: {second_args:?}"
        );
    }

    /// T-499: the re-review of a task resumes the conversation of *that*
    /// task's earlier review, not the seat's latest one. The seat reviews T-1
    /// attempt 1 in session A, then T-2 in session B; T-1 attempt 2's review
    /// must start with A.
    #[test]
    fn a_warm_seats_resume_goes_on_while_its_agent_is_away() {
        // selina T-17, 2026-11-17: a Standby seat picked for a re-review quits
        // its agent to resume the review's conversation; between the quit and
        // the restart the pane holds no idle agent, and the review start pass
        // must still drive the switch instead of waiting for the seat to be
        // released as gone.
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        // T-1 attempt 1's review runs on review-1: session A.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let seat = "p:review-1";
        let a = store
            .read(|tx| tx.get_meta(&session_key("p", "T-1")))
            .unwrap()
            .filter(|session| !session.is_empty())
            .unwrap_or_else(|| "sess-a".to_string());
        store
            .write(|tx| {
                tx.add_round_session(
                    &gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 1,
                        role: "review".into(),
                    },
                    &a,
                )?;
                tx.set_binding_session_ref(seat, 1, &a)
            })
            .unwrap();
        // The verdict fails attempt 1; the seat waits, warm.
        store
            .write(|tx| {
                judged(tx, "T-1", 1, seat, false)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Rejected;
                attempt.updated = T0 + 20;
                tx.update_attempt(&attempt)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Ready;
                task.rework_note = Some("F1: the parser drops the second line".into());
                task.updated = T0 + 20;
                tx.update_task(&task)
            })
            .unwrap();
        assert_eq!(
            standby_after_verdict(&mut store, "p", T0 + 20).unwrap(),
            vec![seat.to_string()]
        );
        // T-2 is handed in and its review runs on the same seat: session B.
        store
            .write(|tx| {
                tx.insert_task(&TaskRow {
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                    project: "p".into(),
                    id: "T-2".into(),
                    rank: 2,
                    state: TaskState::Ready,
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
                    estimate_min: None,
                    issue: None,
                    updated: T0 + 20,
                })?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-2".into(),
                    version: 1,
                    goal: "the other goal".into(),
                    accept: "the other criteria".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0 + 20,
                    mechanical: None,
                })?;
                gear_app::tasks::start_attempt(tx, "p", "T-2", "p:heat", 1, T0 + 21)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-2", 1, T0 + 21)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-2",
                    1,
                    1,
                    "def5678",
                    "reviews/T-2.md",
                    T0 + 21,
                )
            })
            .unwrap();
        let mut t2_open = None;
        for tick in T0 + 22..T0 + 30 {
            start_reviews(&mut store, &mut herdr, &cfg(), &cfg().profiles, "p", tick).unwrap();
            t2_open = store.read(|tx| tx.open_round_of_seat(seat)).unwrap();
            let active = store
                .read(|tx| tx.get_seat(seat))
                .unwrap()
                .is_some_and(|seat| seat.state == SeatState::Active);
            if active
                && t2_open
                    .as_ref()
                    .is_some_and(|round| round.task == "T-2" && round.attempt == 1)
            {
                break;
            }
        }
        t2_open.expect("the review of T-2 opens on the same seat");
        let b = "sess-b".to_string();
        store
            .write(|tx| {
                tx.add_round_session(
                    &gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-2".into(),
                        attempt: 1,
                        role: "review".into(),
                    },
                    &b,
                )?;
                tx.set_binding_session_ref(seat, 1, &b)
            })
            .unwrap();
        // T-2 is judged; the seat waits again.
        store
            .write(|tx| {
                judged(tx, "T-2", 1, seat, true)?;
                let mut attempt = tx.get_attempt("p", "T-2", 1)?.unwrap();
                attempt.state = AttemptState::Accepted;
                attempt.updated = T0 + 25;
                tx.update_attempt(&attempt)?;
                let mut task = tx.get_task("p", "T-2")?.unwrap();
                task.state = TaskState::Done;
                task.updated = T0 + 25;
                tx.update_task(&task)
            })
            .unwrap();
        assert_eq!(
            standby_after_verdict(&mut store, "p", T0 + 25).unwrap(),
            vec![seat.to_string()]
        );
        // T-1 attempt 2 is handed in: the re-review starts on the same seat.
        store
            .write(|tx| {
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 30)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 30)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    2,
                    1,
                    "def5678",
                    "reports/T-1.md",
                    T0 + 30,
                )
            })
            .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 31,
        )
        .unwrap();
        let pane = store
            .read(|tx| tx.get_binding(seat, tx.get_seat(seat)?.unwrap().generation))
            .unwrap()
            .unwrap()
            .pane_id;
        assert_ne!(
            store.read(|tx| tx.get_seat(seat)).unwrap().unwrap().state,
            SeatState::Active,
            "the switch is still on its way after the first tick"
        );
        // The agent quits for the resume: the pane holds no agent until the
        // runner starts it again.
        herdr.exit_agent(&pane);
        let mut active = false;
        for tick in T0 + 32..T0 + 40 {
            start_reviews(&mut store, &mut herdr, &cfg(), &cfg().profiles, "p", tick).unwrap();
            active = store
                .read(|tx| tx.get_seat(seat))
                .unwrap()
                .is_some_and(|seat| seat.state == SeatState::Active);
            if active {
                break;
            }
        }
        assert!(
            active,
            "the review starts on the seat once its agent is back"
        );
        let action = store
            .read(|tx| tx.get_meta("engine.review_action.p.T-1.2"))
            .unwrap();
        let action: serde_json::Value =
            serde_json::from_str(action.as_deref().expect("the action is recorded")).unwrap();
        assert_eq!(action["action"], "resume", "{action}");
    }

    #[test]
    fn a_rereview_after_another_task_resumes_the_reviews_own_session() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        // T-1 attempt 1's review runs on review-1: session A.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let seat = "p:review-1";
        let a = store
            .read(|tx| tx.get_meta(&session_key("p", "T-1")))
            .unwrap()
            .filter(|session| !session.is_empty())
            .unwrap_or_else(|| "sess-a".to_string());
        store
            .write(|tx| {
                tx.add_round_session(
                    &gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 1,
                        role: "review".into(),
                    },
                    &a,
                )?;
                tx.set_binding_session_ref(seat, 1, &a)
            })
            .unwrap();
        // The verdict fails attempt 1; the seat waits, warm.
        store
            .write(|tx| {
                judged(tx, "T-1", 1, seat, false)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Rejected;
                attempt.updated = T0 + 20;
                tx.update_attempt(&attempt)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Ready;
                task.rework_note = Some("F1: the parser drops the second line".into());
                task.updated = T0 + 20;
                tx.update_task(&task)
            })
            .unwrap();
        assert_eq!(
            standby_after_verdict(&mut store, "p", T0 + 20).unwrap(),
            vec![seat.to_string()]
        );
        // T-2 is handed in and its review runs on the same seat: session B.
        store
            .write(|tx| {
                tx.insert_task(&TaskRow {
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                    project: "p".into(),
                    id: "T-2".into(),
                    rank: 2,
                    state: TaskState::Ready,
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
                    estimate_min: None,
                    issue: None,
                    updated: T0 + 20,
                })?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-2".into(),
                    version: 1,
                    goal: "the other goal".into(),
                    accept: "the other criteria".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0 + 20,
                    mechanical: None,
                })?;
                gear_app::tasks::start_attempt(tx, "p", "T-2", "p:heat", 1, T0 + 21)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-2", 1, T0 + 21)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-2",
                    1,
                    1,
                    "def5678",
                    "reviews/T-2.md",
                    T0 + 21,
                )
            })
            .unwrap();
        let mut t2_open = None;
        for tick in T0 + 22..T0 + 30 {
            start_reviews(&mut store, &mut herdr, &cfg(), &cfg().profiles, "p", tick).unwrap();
            t2_open = store.read(|tx| tx.open_round_of_seat(seat)).unwrap();
            let active = store
                .read(|tx| tx.get_seat(seat))
                .unwrap()
                .is_some_and(|seat| seat.state == SeatState::Active);
            if active
                && t2_open
                    .as_ref()
                    .is_some_and(|round| round.task == "T-2" && round.attempt == 1)
            {
                break;
            }
        }
        t2_open.expect("the review of T-2 opens on the same seat");
        let b = "sess-b".to_string();
        store
            .write(|tx| {
                tx.add_round_session(
                    &gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-2".into(),
                        attempt: 1,
                        role: "review".into(),
                    },
                    &b,
                )?;
                tx.set_binding_session_ref(seat, 1, &b)
            })
            .unwrap();
        // T-2 is judged; the seat waits again.
        store
            .write(|tx| {
                judged(tx, "T-2", 1, seat, true)?;
                let mut attempt = tx.get_attempt("p", "T-2", 1)?.unwrap();
                attempt.state = AttemptState::Accepted;
                attempt.updated = T0 + 25;
                tx.update_attempt(&attempt)?;
                let mut task = tx.get_task("p", "T-2")?.unwrap();
                task.state = TaskState::Done;
                task.updated = T0 + 25;
                tx.update_task(&task)
            })
            .unwrap();
        assert_eq!(
            standby_after_verdict(&mut store, "p", T0 + 25).unwrap(),
            vec![seat.to_string()]
        );
        // T-1 attempt 2 is handed in: the re-review starts on the same seat.
        store
            .write(|tx| {
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 30)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 30)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    2,
                    1,
                    "def5678",
                    "reports/T-1.md",
                    T0 + 30,
                )
            })
            .unwrap();
        let mut open = None;
        for tick in T0 + 31..T0 + 40 {
            start_reviews(&mut store, &mut herdr, &cfg(), &cfg().profiles, "p", tick).unwrap();
            open = store.read(|tx| tx.open_round_of_seat(seat)).unwrap();
            if open
                .as_ref()
                .is_some_and(|round| round.task == "T-1" && round.attempt == 2)
            {
                break;
            }
        }
        open.expect("the re-review opens on the earlier seat");
        let action = store
            .read(|tx| tx.get_meta("engine.review_action.p.T-1.2"))
            .unwrap();
        let action: serde_json::Value =
            serde_json::from_str(action.as_deref().expect("the action is recorded")).unwrap();
        assert_eq!(action["action"], "resume", "{action}");
        assert_eq!(
            action["session_ref"], a,
            "the review's own session, not the seat's latest: {action}"
        );
        assert_ne!(action["session_ref"], b, "{action}");
        // Let the first resume of A complete: the runner records it and its
        // step is done, so the next preparation starts a new resume instead of
        // reusing the still-open step whose target is A (F2 of the review of
        // attempt 1: the old test never got past that).
        let pane = store
            .read(|tx| tx.get_binding(seat, 1))
            .unwrap()
            .unwrap()
            .pane_id;
        // The agent that ran T-2 exits (the resume's own exit), so the first
        // resume of A starts and completes.
        herdr.exit_agent(&pane);
        let mut resumed = false;
        for tick in T0 + 40..T0 + 55 {
            let seat_row = store.read(|tx| tx.get_seat(seat)).unwrap().unwrap();
            crate::session::prepare_review_role(
                &mut store,
                &mut herdr,
                &cfg(),
                &seat_row,
                "T-1",
                2,
                crate::session::Role::Review,
                tick,
            )
            .unwrap();
            let step = store
                .read(|tx| tx.get_meta("engine.session_step.p:review-1"))
                .unwrap();
            if step.as_deref().is_some_and(|raw| {
                serde_json::from_str::<serde_json::Value>(raw)
                    .ok()
                    .is_some_and(|state| state["step"] == "done")
            }) {
                resumed = true;
                break;
            }
        }
        assert!(resumed, "the first resume of A completes");
        // The seat still carries B when the re-review's round opens, and the
        // session bookkeeping records B on that round; the agent then goes
        // (the exit of the resume). The next preparation must resume A, the
        // session of the review it continues, never B (the T-472 case).
        herdr.set_agent_session(&pane, &b);
        store
            .write(|tx| {
                tx.add_round_session(
                    &gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 2,
                        role: "review".into(),
                    },
                    &b,
                )?;
                tx.set_binding_session_ref(seat, 1, &b)
            })
            .unwrap();
        herdr.exit_agent(&pane);
        let seat_row = store.read(|tx| tx.get_seat(seat)).unwrap().unwrap();
        crate::session::prepare_review_role(
            &mut store,
            &mut herdr,
            &cfg(),
            &seat_row,
            "T-1",
            2,
            crate::session::Role::Review,
            T0 + 60,
        )
        .unwrap();
        // The agent the engine starts again resumes A, never B.
        let started = starts(&herdr);
        let last = started.last().expect("the reviewer starts again");
        assert!(
            last.1.iter().any(|arg| arg == "resume"),
            "the start resumes: {:?}",
            last.1
        );
        assert!(
            last.1.iter().any(|arg| arg == &a),
            "the start resumes A: {:?}",
            last.1
        );
        assert!(
            !last.1.iter().any(|arg| arg == &b),
            "the start does not resume B: {:?}",
            last.1
        );
        let action = store
            .read(|tx| tx.get_meta("engine.review_action.p.T-1.2"))
            .unwrap();
        let action: serde_json::Value =
            serde_json::from_str(action.as_deref().expect("the action is recorded")).unwrap();
        assert_eq!(action["action"], "resume", "{action}");
        assert_eq!(
            action["session_ref"], a,
            "the round's own record of B does not override the review's session: {action}"
        );
    }

    /// T-499: when the session of the review a re-review continues cannot be
    /// resumed (here another pane holds it, S3), the re-review starts fresh and
    /// its packet names that session and the earlier review file, as T-481 does
    /// for a lane.
    #[test]
    fn a_review_whose_earlier_session_is_gone_starts_fresh_with_the_reference_line() {
        let mut store = world(CONFIG);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.milestone = Some("M5".into());
                tx.update_task(&task)
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let seat = "p:review-1";
        let a = store
            .read(|tx| tx.get_meta(&session_key("p", "T-1")))
            .unwrap()
            .filter(|session| !session.is_empty())
            .unwrap_or_else(|| "sess-a".to_string());
        store
            .write(|tx| {
                tx.add_round_session(
                    &gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 1,
                        role: "review".into(),
                    },
                    &a,
                )?;
                tx.set_binding_session_ref(seat, 1, &a)
            })
            .unwrap();
        // The seat's conversation moved on to B, and another pane's live agent
        // holds A: A cannot be resumed (S3).
        let pane = store
            .read(|tx| tx.get_binding(seat, 1))
            .unwrap()
            .unwrap()
            .pane_id;
        herdr.set_agent_session(&pane, "sess-b");
        store
            .write(|tx| tx.set_binding_session_ref(seat, 1, "sess-b"))
            .unwrap();
        herdr.add_agent("w9:p3", "codex", gear_herdr::AgentStatus::Idle);
        herdr.set_agent_session("w9:p3", &a);
        // The verdict fails attempt 1; the seat waits, warm.
        store
            .write(|tx| {
                judged(tx, "T-1", 1, seat, false)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Rejected;
                attempt.updated = T0 + 20;
                tx.update_attempt(&attempt)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Ready;
                task.rework_note = Some("F1: the parser drops the second line".into());
                task.updated = T0 + 20;
                tx.update_task(&task)
            })
            .unwrap();
        assert_eq!(
            standby_after_verdict(&mut store, "p", T0 + 20).unwrap(),
            vec![seat.to_string()]
        );
        store
            .write(|tx| {
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 30)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 30)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    2,
                    1,
                    "def5678",
                    "reports/T-1.md",
                    T0 + 30,
                )
            })
            .unwrap();
        let mut packet = None;
        for tick in T0 + 31..T0 + 40 {
            start_reviews(&mut store, &mut herdr, &cfg(), &cfg().profiles, "p", tick).unwrap();
            packet = store
                .read(|tx| tx.ops_of_seat_kind(seat, OpKind::Deliver))
                .unwrap()
                .into_iter()
                .rev()
                .find(|op| op.task.as_deref() == Some("T-1") && op.attempt == Some(2))
                .and_then(|op| {
                    op.payload
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                });
            if packet.is_some() {
                break;
            }
        }
        let packet = packet.expect("the re-review's packet");
        assert!(
            packet.contains(&format!(
                "The earlier review of this task ran in codex session {a}; its review file is gear/voyages/M5/reviews/T-1.md."
            )),
            "{packet}"
        );
        // It starts fresh: the session was not resumed.
        let action = store
            .read(|tx| tx.get_meta("engine.review_action.p.T-1.2"))
            .unwrap();
        let action: serde_json::Value =
            serde_json::from_str(action.as_deref().expect("the action is recorded")).unwrap();
        assert_ne!(action["action"], "resume", "{action}");
    }

    #[test]
    fn a_rereview_resumes_the_jobs_session() {
        // F3 of the T-18 review: a re-review of the same task resumes that
        // job's session — the reviewer keeps its conversation instead of
        // starting from nothing.
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();

        // Attempt 1 of T-1 is reviewed.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 15,
        )
        .unwrap();
        let first_args = starts(&herdr)[0].1.clone();
        assert!(
            !first_args.iter().any(|arg| arg == "resume"),
            "{first_args:?}"
        );
        // Herdr reported the session of the reviewer.
        let session = store
            .read(|tx| tx.get_meta(&session_key("p", "T-1")))
            .unwrap()
            .expect("the reviewer's session");
        assert!(!session.is_empty(), "the session is kept for the re-review");
        store
            .write(|tx| {
                tx.add_round_session(
                    &gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 1,
                        role: "review".into(),
                    },
                    &session,
                )
            })
            .unwrap();

        // The review fails: the reviewer is released and its agent exits.
        store
            .write(|tx| {
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Rejected;
                attempt.updated = T0 + 20;
                tx.update_attempt(&attempt)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Ready;
                task.updated = T0 + 20;
                tx.update_task(&task)?;
                tx.set_seat_state(
                    "p:review-1",
                    SeatState::Released,
                    Some("review done"),
                    T0 + 20,
                )
            })
            .unwrap();
        herdr.exit_agent("wt1:p1");

        // Attempt 2 of the same task is handed in — with a **new** candidate.
        // Not a style choice: `submit_result` refuses a candidate that already
        // failed on an earlier attempt of the task (T-118), so reusing
        // "abc1234" fails here with `candidate abc1234 already failed on
        // attempt 1` (T-124: that rule, not a race, was the one failure seen
        // — it reproduces 3 of 3 runs, alone or under load).
        // Nothing else in this test can vary: its store is in memory, its
        // Herdr is the fake, and every timestamp is given (T0 + n) — no clock,
        // no sleep, no temp path, no global.
        store
            .write(|tx| {
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 25)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 25)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-1",
                    2,
                    1,
                    "def5678",
                    "ops/reports/T-1.md",
                    T0 + 25,
                )
            })
            .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 30,
        )
        .unwrap();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 35,
        )
        .unwrap();

        // T-470: the reviewer's agent was started in the T0+30 call; at T0+35
        // it is ready, so the resume completes and the review starts in that
        // same tick (it still never starts before the resume is done).
        assert_eq!(report.started, vec!["p:review-1".to_string()]);
        let action = store
            .read(|tx| tx.get_meta("engine.review_action.p.T-1.2"))
            .unwrap();
        let action: serde_json::Value = serde_json::from_str(action.as_deref().unwrap()).unwrap();
        assert_eq!(action["action"], "resume");
        assert_eq!(action["session_ref"], session);
    }

    /// T-480: a rework's review goes to the seat that reviewed attempt 1 and
    /// waits for it while that seat is busy — never another free seat — so
    /// rule V1 resumes its conversation.
    #[test]
    fn a_rework_review_waits_for_the_seat_that_reviewed_attempt_one() {
        let mut store = world(CONFIG_TWO_SLOTS);
        let mut herdr = FakeHerdr::new();
        // Tick 1: the review of attempt 1 runs on review-1.
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert_eq!(report.started, vec!["p:review-1".to_string()]);
        let session = store
            .read(|tx| tx.get_meta(&session_key("p", "T-1")))
            .unwrap()
            .filter(|session| !session.is_empty())
            .unwrap_or_else(|| "sess-r".to_string());
        store
            .write(|tx| {
                tx.add_round_session(
                    &gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 1,
                        role: "review".into(),
                    },
                    &session,
                )
            })
            .unwrap();
        let pane = store
            .read(|tx| tx.get_binding("p:review-1", 1))
            .unwrap()
            .unwrap()
            .pane_id;
        // The review fails: the seat waits for the next review, its agent
        // still in the turn that follows the hand-in.
        store
            .write(|tx| {
                judged(tx, "T-1", 1, "p:review-1", false)?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Rejected;
                attempt.updated = T0 + 20;
                tx.update_attempt(&attempt)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Ready;
                task.rework_note = Some("F1: the parser drops the second line".into());
                task.updated = T0 + 20;
                tx.update_task(&task)
            })
            .unwrap();
        assert_eq!(
            standby_after_verdict(&mut store, "p", T0 + 20).unwrap(),
            vec!["p:review-1".to_string()]
        );
        herdr.set_status(&pane, gear_herdr::AgentStatus::Working);
        // The seat's current conversation is not the review's any more (it ran
        // another job in between): V1 resumes the review's own session.
        store
            .write(|tx| tx.set_binding_session_ref("p:review-1", 1, "sess-other"))
            .unwrap();
        // A second free review seat: the rework must not go there while the
        // seat that reviewed attempt 1 lives.
        store
            .write(|tx| {
                testing::seed_active_seat(
                    tx,
                    "p",
                    "review-2",
                    SeatRole::Temp,
                    "w9:p2",
                    "codex",
                    T0,
                )?;
                tx.set_seat_state("p:review-2", SeatState::Standby, None, T0)?;
                tx.set_meta(&path_key("p:review-2"), "/fake-review-2")?;
                tx.set_meta(&repo_key("p:review-2"), "/repo")
            })
            .unwrap();
        herdr.add_agent("w9:p2", "codex", gear_herdr::AgentStatus::Idle);
        // Attempt 2 is handed in.
        store
            .write(|tx| {
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 21)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 21)?;
                gear_app::tasks::submit_result(tx, "p", "T-1", 2, 1, "def5678", "report", T0 + 21)
            })
            .unwrap();
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 22,
        )
        .unwrap();
        assert_eq!(report.waiting, vec!["T-1".to_string()], "{report:?}");
        assert!(report.started.is_empty(), "{report:?}");
        assert!(
            !store
                .read(|tx| tx.ops_of_seat_kind("p:review-2", OpKind::Deliver))
                .unwrap()
                .iter()
                .any(|op| op.task.as_deref() == Some("T-1")),
            "the free seat took no packet while the earlier seat was busy"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-2"))
                .unwrap()
                .unwrap()
                .task_id,
            None
        );
        // The seat that reviewed attempt 1 ends its turn: the review of the
        // rework starts on it, with the resume of its conversation.
        herdr.set_status(&pane, gear_herdr::AgentStatus::Idle);
        let mut open = None;
        for tick in T0 + 23..T0 + 30 {
            start_reviews(&mut store, &mut herdr, &cfg(), &cfg().profiles, "p", tick).unwrap();
            open = store
                .read(|tx| tx.open_round_of_seat("p:review-1"))
                .unwrap();
            if open.as_ref().is_some_and(|round| round.attempt == 2) {
                break;
            }
        }
        let open = open.expect("the review of attempt 2 opens on the earlier seat");
        assert_eq!(
            (open.task.as_str(), open.attempt, open.role.as_str()),
            ("T-1", 2, "review")
        );
        let action = store
            .read(|tx| tx.get_meta("engine.review_action.p.T-1.2"))
            .unwrap();
        let action: serde_json::Value =
            serde_json::from_str(action.as_deref().expect("the action is recorded")).unwrap();
        assert_eq!(action["action"], "resume");
        assert_eq!(action["session_ref"], session);
        // The seat holds the rework and its round is brought up in the
        // earlier review's conversation; the packet follows once the resume
        // has run.
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&pending_review_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("T-1"),
            "the earlier seat is reserved for the rework"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-2"))
                .unwrap()
                .unwrap()
                .task_id,
            None,
            "the second free seat was never used"
        );
    }

    #[test]
    fn a_live_reviewer_without_its_packet_gets_it_on_the_next_tick() {
        // P1 #2 of the review: before activation and the delivery were one
        // transaction, a restart could leave an Active reviewer with no
        // packet — and an Active temp is never started again, so it would sit
        // in the slot forever. The next tick gives it the packet once.
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        let pane = "wt1:p1";
        herdr.add_agent(pane, "codex", gear_herdr::AgentStatus::Idle);
        store
            .write(|tx| {
                tx.insert_seat(&SeatRow {
                    id: "p:review-1".into(),
                    project: "p".into(),
                    role: SeatRole::Temp,
                    name: "review-1".into(),
                    profile: "codex".into(),
                    generation: 1,
                    state: SeatState::Active,
                    state_since: T0,
                    state_reason: Some("onboarded".into()),
                    task_id: Some("T-1".into()),
                })?;
                tx.insert_binding(&BindingRow {
                    seat: "p:review-1".into(),
                    generation: 1,
                    session: "sess".into(),
                    pane_id: pane.into(),
                    kind: "codex".into(),
                    session_ref: Some("ses_reviewer".into()),
                    status: BindingStatus::Active,
                    handover_id: None,
                    created: T0,
                })?;
                Ok(())
            })
            .unwrap();

        store
            .write(|tx| {
                tx.set_meta(
                    &path_key("p:review-1"),
                    "/fake-worktrees/p-review-1-between-voyages",
                )?;
                tx.insert_round(&gear_store::NewRound {
                    key: gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 1,
                        role: "review".into(),
                    },
                    seat: "p:review-1".into(),
                    generation: 1,
                    cli: "codex".into(),
                    model: None,
                    start_at: T0,
                })?;
                tx.set_meta("engine.review_action.p.T-1.1", "fresh")
            })
            .unwrap();
        let report = crate::tick(&mut store, &mut herdr, &cfg(), T0 + 10).unwrap();
        assert_eq!(report.reviewers, vec!["p:review-1".to_string()]);
        // One packet reached the live reviewer, and it was not started again.
        assert_eq!(
            herdr.prompts_to(pane).len(),
            1,
            "{:?}",
            herdr.prompts_to(pane)
        );
        assert!(starts(&herdr).is_empty());

        // The next tick adds nothing: the packet is the guard.
        let report = crate::tick(&mut store, &mut herdr, &cfg(), T0 + 20).unwrap();
        assert!(report.reviewers.is_empty(), "{:?}", report.reviewers);
        assert_eq!(herdr.prompts_to(pane).len(), 1);
    }

    /// The project with a child repo: the lane works in it (T-53).
    fn config_with_repos() -> String {
        CONFIG
            .replace(
                "[project]\nid = \"p\"\nherdr_session = \"sess\"\nrepo = \"/repo\"",
                "[project]\nid = \"p\"\nherdr_session = \"sess\"\nrepo = \"/repo\"\n\
                 \n[[repos]]\nname = \"web\"\npath = \"web\"\nintegration = \"web-dev\"",
            )
            .replace(
                "[[lanes]]\nname = \"heat\"\nduty = \"everything\"\nowns = [\"src/\"]",
                "[[lanes]]\nname = \"heat\"\nduty = \"everything\"\nowns = [\"src/\"]\nrepo = \"web\"",
            )
    }

    /// The worktree the engine created for the reviewer: (repo, branch, base,
    /// label).
    fn created_worktree(herdr: &FakeHerdr) -> (String, String, String, String) {
        herdr
            .calls
            .iter()
            .find_map(|call| match call {
                Call::WorktreeCreate {
                    repo,
                    branch,
                    base,
                    label,
                } => Some((repo.clone(), branch.clone(), base.clone(), label.clone())),
                _ => None,
            })
            .expect("the reviewer got a worktree")
    }

    /// T-53: the reviewer's worktree is in the repo of the task's lane, cut
    /// from that repo's integration branch, and the packet names that branch.
    #[test]
    fn a_review_works_in_the_repo_of_the_task() {
        let mut store = world(&config_with_repos());
        let mut herdr = FakeHerdr::new();

        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();

        assert_eq!(report.started, vec!["p:review-1".to_string()]);
        let (repo, branch, base, label) = created_worktree(&herdr);
        assert_eq!(repo, "/repo/web", "the worktree is in the task's repo");
        assert_eq!(branch, "p/review-1/between-voyages");
        assert_eq!(base, "web-dev", "the repo's own integration branch");
        assert_eq!(label, "p-review-1-web", "the label names the repo");
        // The packet asks for the diff against that repo's integration branch.
        let packet = store
            .read(|tx| packet_text(tx, "p:review-1", "T-1", 1))
            .unwrap();
        assert!(
            packet.contains("Diff to review: `git fetch origin && git diff origin/web-dev...abc1234` (three dots: the change since the merge base)"),
            "{packet}"
        );
    }

    #[test]
    fn review_after_a_rebind_uses_the_tasks_original_repo_and_base() {
        let config = config_with_repos().replace("repo = \"web\"", "");
        let mut store = world(&config);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.repo = Some("/repo/web".into());
                task.base = Some("original-base".into());
                tx.update_task(&task)
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        let (repo, _, base, _) = created_worktree(&herdr);
        assert_eq!(repo, "/repo/web");
        assert_eq!(base, "original-base");
        let packet = store
            .read(|tx| packet_text(tx, "p:review-1", "T-1", 1))
            .unwrap();
        assert!(
            packet.contains(
                "Diff to review: `git fetch origin && git diff origin/original-base...abc1234` (three dots: the change since the merge base)"
            ),
            "{packet}"
        );
    }

    #[test]
    fn a_warm_reviewer_returns_to_its_saved_repo_checkout() {
        let config = config_with_repos().replace("lanes = 1", "lanes = 2")
            + r#"
[[lanes]]
name = "root"
duty = "root work"
owns = ["root/"]
kind = "opencode"
profile = "opencode"
"#;
        let mut store = world(&config);
        // Isolated repo doors prevent the fake's branch-only map from letting
        // root's p/review-1/between-voyages stand in for web's checkout. Distinct paths and
        // panes also make a checkout in the wrong repo observable.
        let mut web = FakeHerdr::new();
        let mut root = FakeHerdr::new();
        for (door, path, pane) in [
            (&mut web, "/web-review-1", "web:p1"),
            (&mut root, "/root-review-1", "root:p1"),
        ] {
            door.add_shell(pane);
            door.add_worktree("p/review-1/between-voyages", path, pane);
        }
        for (n, lane, door, path, pane, repo, base) in [
            (
                1,
                "heat",
                &mut web,
                "/web-review-1",
                "web:p1",
                "/repo/web",
                "web-dev",
            ),
            (
                2,
                "root",
                &mut root,
                "/root-review-1",
                "root:p1",
                "/repo",
                "dev",
            ),
        ] {
            if n == 2 {
                queue_review_job(&mut store, n, lane);
            }
            let report =
                start_reviews(&mut store, door, &cfg(), &cfg().profiles, "p", T0 + n * 10).unwrap();

            assert_eq!(report.started, vec!["p:review-1"]);
            assert!(door.calls.iter().any(|call| matches!(call,
                Call::WorktreeOpen { repo: got, .. } if got == repo)));
            let packet = store
                .read(|tx| packet_text(tx, "p:review-1", &format!("T-{n}"), 1))
                .unwrap();
            assert!(
                packet.contains(&format!(
                    "Diff to review: `git fetch origin && git diff origin/{base}...abc1234` (three dots: the change since the merge base)"
                )),
                "{packet}"
            );
            release_review_job(&mut store, n);
            // The real checkout is now on the job branch. Remove the fake's
            // anchor lookup and register that branch at the unchanged path.
            assert!(matches!(
                door.worktree_remove("wt-p-review-1-between-voyages"),
                Outcome::Ok(())
            ));
            door.add_shell(pane);
            door.add_worktree(&format!("review/t{n}"), path, pane);
        }
        queue_review_job(&mut store, 3, "heat");
        let before = web.calls.len();
        start_reviews(&mut store, &mut web, &cfg(), &cfg().profiles, "p", T0 + 30).unwrap();
        let calls = &web.calls[before..];
        assert!(
            calls.iter().any(
                |call| matches!(call, Call::WorktreeOpenPath { repo, path, label }
            if repo == "/repo/web" && path == "/web-review-1" && label == "p-review-1-web")
            ),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|call| matches!(
                call,
                Call::WorktreeCreate { .. } | Call::WorktreeOpen { .. }
            )),
            "{calls:?}"
        );
        let git = REVIEW_GIT_CALLS.with(|calls| calls.borrow().clone());
        assert!(
            git.iter().any(|(path, args)| path == "/web-review-1"
                && args == &["checkout", "-f", "-B", "review/t3", "abc1234"]),
            "{git:?}"
        );

        assert!(
            start_reviews(&mut store, &mut web, &cfg(), &cfg().profiles, "p", T0 + 31)
                .unwrap()
                .started
                .is_empty()
        );
    }

    #[test]
    fn standby_reviewer_releases_before_moving_to_another_repo() {
        let config = config_with_repos().replace("lanes = 1", "lanes = 2")
            + r#"
[[lanes]]
name = "root"
duty = "root work"
owns = ["root/"]
kind = "opencode"
profile = "opencode"
"#;
        let mut store = world(&config);
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.lane = Some("root".into());
                tx.update_task(&task)
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        assert_eq!(
            start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 10
            )
            .unwrap()
            .started,
            vec!["p:review-1"]
        );
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
                judged(tx, "T-1", 1, "p:review-1", true)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 11)?;
                tx.clear_seat_task("p:review-1")
            })
            .unwrap();
        queue_review_job(&mut store, 2, "heat");
        REVIEW_GIT_CALLS.with(|calls| calls.borrow_mut().clear());
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12,
        )
        .unwrap();
        assert!(report.started.is_empty());
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Releasing
        );
        assert!(
            REVIEW_GIT_CALLS.with(|calls| calls.borrow().is_empty()),
            "no Git checkout in the old repository"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&pending_review_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("T-2")
        );
        crate::release::release_finished_reviews(&mut store, &mut herdr, "p", T0 + 13).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Released
        );
        herdr.add_shell("child:p1");
        herdr.add_worktree("p/review-1/between-voyages", "/child-review", "child:p1");
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 14,
        )
        .unwrap();
        assert_eq!(report.started, vec!["p:review-1"]);
        let calls = REVIEW_GIT_CALLS.with(|calls| calls.borrow().clone());
        assert!(
            calls
                .iter()
                .any(|(path, args)| path == "/child-review"
                    && args.iter().any(|arg| arg == "review/t2")),
            "{calls:?}"
        );
    }

    #[test]
    fn cancelled_active_reviewer_can_reuse_seat_when_next_start_is_busy() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        assert_eq!(
            start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 10
            )
            .unwrap()
            .started,
            vec!["p:review-1"]
        );
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)
            })
            .unwrap();
        crate::release::release_finished_reviews(&mut store, &mut herdr, "p", T0 + 11).unwrap();
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Releasing);
        assert!(seat.task_id.is_none());
        crate::release::release_finished_reviews(&mut store, &mut herdr, "p", T0 + 12).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Released
        );
        queue_review_job(&mut store, 2, "heat");
        herdr.refuse_starts = Some(("agent_pane_busy".into(), 1));
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 13,
        )
        .unwrap();
        assert!(report.started.is_empty(), "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Starting);
        assert!(seat.task_id.is_none());
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&pending_review_key(&seat.id)))
                .unwrap()
                .as_deref(),
            Some("T-2")
        );
        // A persisted stale binding from an older engine cannot override the reservation.
        store
            .write(|tx| tx.set_seat_task("p:review-1", "T-1"))
            .unwrap();
        crate::release::release_finished_reviews(&mut store, &mut herdr, "p", T0 + 14).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Starting
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&pending_review_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("T-2")
        );
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 15,
        )
        .unwrap();
        assert_eq!(report.started, vec!["p:review-1"], "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active);
        assert_eq!(seat.task_id.as_deref(), Some("T-2"));
    }

    #[test]
    fn pending_same_task_rereview_ignores_the_previous_delivery() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        store
            .write(|tx| {
                let mut first = tx.get_attempt("p", "T-1", 1)?.unwrap();
                first.state = AttemptState::Rejected;
                tx.update_attempt(&first)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Ready;
                tx.update_task(&task)?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 11)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 11)?;
                gear_app::tasks::submit_result(tx, "p", "T-1", 2, 1, "def5678", "report", T0 + 11)?;
                tx.set_seat_state(
                    "p:review-1",
                    SeatState::Starting,
                    Some("legacy start"),
                    T0 + 11,
                )?;
                tx.set_meta(&pending_review_key("p:review-1"), "T-1")
            })
            .unwrap();
        crate::release::release_finished_reviews(&mut store, &mut herdr, "p", T0 + 12).unwrap();
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Starting);
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&pending_review_key(&seat.id)))
                .unwrap()
                .as_deref(),
            Some("T-1")
        );
    }

    #[test]
    fn standby_reviewer_after_model_restart_restores_the_selected_model() {
        use gear_app::config::{ModelEntry, ModelSpec};
        let chain="review = [{ model = \"gpt-6.1-sol\", cli = \"codex\" }, { model = \"gpt-6-astra\", cli = \"codex\" }]";
        let mut store = world(&CONFIG.replace(REVIEW_CHAIN, chain));
        let mut herdr = FakeHerdr::new();
        let cfg = cfg();
        assert_eq!(
            start_reviews(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T0 + 10)
                .unwrap()
                .started,
            vec!["p:review-1"]
        );
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        let binding = store
            .read(|tx| tx.get_binding(&seat.id, seat.generation))
            .unwrap()
            .unwrap();
        let target = ModelEntry::Entry(ModelSpec {
            model: "gpt-6-astra".into(),
            cli: Some("codex".into()),
            args: vec![],
            context_window_k: None,
        });
        crate::restart::advance(
            &mut store,
            &mut herdr,
            &cfg,
            &cfg.profiles,
            "p",
            &seat,
            Some(&target),
            T0 + 11,
        )
        .unwrap();
        herdr.exit_agent(&binding.pane_id);
        crate::restart::advance(
            &mut store,
            &mut herdr,
            &cfg,
            &cfg.profiles,
            "p",
            &seat,
            None,
            T0 + 12,
        )
        .unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&crate::model::model_meta_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("gpt-6-astra")
        );
        store
            .write(|tx| {
                tx.add_round_session(
                    &gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 1,
                        role: "review".into(),
                    },
                    "review-session",
                )?;
                let mut a = tx.get_attempt("p", "T-1", 1)?.unwrap();
                a.state = AttemptState::Rejected;
                tx.update_attempt(&a)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Ready;
                tx.update_task(&task)?;
                judged(tx, "T-1", 1, "p:review-1", false)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 13)?;
                tx.clear_seat_task("p:review-1")?;
                tx.set_meta(&crate::model::model_meta_key("p:heat"), "gpt-6-astra")?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 14)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 14)?;
                gear_app::tasks::submit_result(tx, "p", "T-1", 2, 1, "def5678", "report", T0 + 14)
            })
            .unwrap();
        let report =
            start_reviews(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T0 + 15).unwrap();
        assert!(
            report.started.is_empty(),
            "must restart before delivery: {report:?}"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Releasing
        );
        assert!(!store
            .read(|tx| tx.ops_of_seat_kind("p:review-1", OpKind::Deliver))
            .unwrap()
            .iter()
            .any(|op| op.attempt == Some(2)));
        crate::release::release_finished_reviews(&mut store, &mut herdr, "p", T0 + 16).unwrap();
        let mut delivered = false;
        for at in 17..35 {
            start_reviews(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T0 + at).unwrap();
            let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
            let current = store
                .read(|tx| tx.get_meta(&crate::model::model_meta_key(&seat.id)))
                .unwrap();
            let ops = store
                .read(|tx| tx.ops_of_seat_kind(&seat.id, OpKind::Deliver))
                .unwrap();
            if ops.iter().any(|op| op.attempt == Some(2)) {
                assert_eq!(current.as_deref(), Some("gpt-6.1-sol"));
                delivered = true;
                break;
            }
            if let Some(binding) = store
                .read(|tx| tx.get_binding(&seat.id, seat.generation))
                .unwrap()
            {
                use gear_herdr::HerdrRead as _;
                if herdr.agent_get(&binding.pane_id).unwrap().is_some() {
                    herdr.set_agent_session(&binding.pane_id, "review-session");
                    store
                        .write(|tx| {
                            tx.set_binding_session_ref(&seat.id, seat.generation, "review-session")
                        })
                        .unwrap();
                }
            }
        }
        assert!(
            delivered,
            "the selected model must eventually receive the re-review: {:?}",
            herdr.calls
        );
    }

    #[test]
    fn standby_reviewer_changes_model_before_a_rereview() {
        let chain = "review = [{ model = \"gpt-6.1-sol\", cli = \"codex\" }, { model = \"gpt-6-astra\", cli = \"codex\" }]";
        let mut store = world(&CONFIG.replace(REVIEW_CHAIN, chain));
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&crate::model::model_meta_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("gpt-6.1-sol")
        );
        store
            .write(|tx| {
                tx.add_round_session(
                    &gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 1,
                        role: "review".into(),
                    },
                    "review-session",
                )?;
                tx.set_binding_session_ref("p:review-1", 1, "review-session")?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Rejected;
                tx.update_attempt(&attempt)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Ready;
                tx.update_task(&task)?;
                judged(tx, "T-1", 1, "p:review-1", false)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 11)?;
                tx.clear_seat_task("p:review-1")?;
                tx.set_meta(&crate::model::model_meta_key("p:heat"), "gpt-6.1-sol")?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 12)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 12)?;
                gear_app::tasks::submit_result(tx, "p", "T-1", 2, 1, "def5678", "report", T0 + 12)
            })
            .unwrap();
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 13,
        )
        .unwrap();
        assert!(
            report.started.is_empty(),
            "the new model must be ready before delivery"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Releasing
        );
        assert!(!store
            .read(|tx| tx.ops_of_seat_kind("p:review-1", OpKind::Deliver))
            .unwrap()
            .iter()
            .any(|op| op.attempt == Some(2)));
        crate::release::release_finished_reviews(&mut store, &mut herdr, "p", T0 + 14).unwrap();
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 15,
        )
        .unwrap();
        assert!(
            report.started.is_empty(),
            "resume waits for the session runner"
        );
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Starting);
        let binding = store
            .read(|tx| tx.get_binding(&seat.id, seat.generation))
            .unwrap()
            .unwrap();
        assert_eq!(binding.status, BindingStatus::Pending);
        assert!(recorded_start(
            &mut store,
            &seat.id,
            seat.generation,
            &binding.pane_id,
            "codex"
        )
        .unwrap());
        let action = store
            .read(|tx| tx.get_meta("engine.review_action.p.T-1.2"))
            .unwrap()
            .unwrap();
        let action: serde_json::Value = serde_json::from_str(&action).unwrap();
        assert_eq!(action["action"], "resume");
        assert_eq!(action["session_ref"], "review-session");
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&crate::model::model_meta_key(&seat.id)))
                .unwrap()
                .as_deref(),
            Some("gpt-6-astra")
        );
        crate::release::release_finished_reviews(&mut store, &mut herdr, "p", T0 + 16).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Starting,
            "the earlier delivery must not cancel the new attempt"
        );
    }

    /// T-429: the review chain's model changed while the reviewer sat warm
    /// (standby, its agent idle): the seat is released, not reused on the model
    /// it ran the last review on, and the next tick starts the review on the
    /// new model.
    #[test]
    fn warm_reviewer_of_a_changed_chain_is_released_and_restarted_on_the_new_model() {
        let changed = CONFIG.replace(
            REVIEW_CHAIN,
            r#"review = [{ model = "gpt-6.1-luna", cli = "codex" }]"#,
        );
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        assert_eq!(
            start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 10
            )
            .unwrap()
            .started,
            vec!["p:review-1"]
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&crate::model::model_meta_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("gpt-6.1-sol")
        );
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
                judged(tx, "T-1", 1, "p:review-1", true)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 11)?;
                tx.clear_seat_task("p:review-1")?;
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = changed.clone();
                tx.update_project(&project)
            })
            .unwrap();
        queue_review_job(&mut store, 2, "heat");
        let _ = crate::release::take_release_log();
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12,
        )
        .unwrap();
        assert!(
            report.started.is_empty(),
            "the warm seat is not reused on the old model: {report:?}"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Releasing
        );
        let log = crate::release::take_release_log();
        assert!(
            log.iter().any(|line| line.contains("p:review-1")
                && line.contains("caller=the review chain changed")),
            "{log:?}"
        );
        crate::release::release_finished_reviews(&mut store, &mut herdr, "p", T0 + 13).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Released
        );
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 14,
        )
        .unwrap();
        assert_eq!(report.started, vec!["p:review-1"], "{report:?}");
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&crate::model::model_meta_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("gpt-6.1-luna")
        );
    }

    /// T-501: a reviewer that fell back keeps the model it fell back to for
    /// its next job while the model it left has not reset; after the reset its
    /// next job runs on the first entry again.
    /// Only the review chain's arguments changed (same model, same CLI): the
    /// warm reviewer was started with the old ones, so it is released too.
    #[test]
    fn warm_reviewer_whose_chain_args_changed_is_released() {
        let changed = CONFIG.replace(
            REVIEW_CHAIN,
            r#"review = [{ model = "gpt-6.1-sol", cli = "codex", args = ["-c", "model_reasoning_effort=low"] }]"#,
        );
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        assert_eq!(
            start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 10
            )
            .unwrap()
            .started,
            vec!["p:review-1"]
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&crate::model::model_meta_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("gpt-6.1-sol")
        );
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
                judged(tx, "T-1", 1, "p:review-1", true)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 11)?;
                tx.clear_seat_task("p:review-1")?;
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = changed.clone();
                tx.update_project(&project)
            })
            .unwrap();
        queue_review_job(&mut store, 2, "heat");
        let _ = crate::release::take_release_log();
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12,
        )
        .unwrap();
        assert!(
            report.started.is_empty(),
            "the warm seat is not reused with the old arguments: {report:?}"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Releasing
        );
        let log = crate::release::take_release_log();
        assert!(
            log.iter().any(|line| line.contains("p:review-1")
                && line.contains("caller=the review chain changed")),
            "{log:?}"
        );
        crate::release::release_finished_reviews(&mut store, &mut herdr, "p", T0 + 13).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Released
        );
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 14,
        )
        .unwrap();
        assert_eq!(report.started, vec!["p:review-1"], "{report:?}");
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&crate::model::model_meta_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("gpt-6.1-sol")
        );
        let entry = store
            .read(|tx| tx.get_meta(&review_model_key("p:review-1")))
            .unwrap()
            .unwrap();
        assert!(entry.contains("model_reasoning_effort=low"), "{entry}");
    }

    /// T-501: a reviewer that fell back keeps the model it fell back to for
    /// its next job while the model it left has not reset; after the reset its
    /// next job runs on the first entry again.
    #[test]
    fn a_fallen_back_reviewer_takes_its_next_job_on_the_fallback_until_the_reset() {
        let two = CONFIG.replace(
            REVIEW_CHAIN,
            r#"review = [{ model = "gpt-6.1-sol", cli = "codex", args = ["-c", "model_reasoning_effort=high"] }, { model = "gpt-6.1-luna", cli = "codex" }]"#,
        );
        let mut store = world(&two);
        let mut herdr = FakeHerdr::new();
        assert_eq!(
            start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 10
            )
            .unwrap()
            .started,
            vec!["p:review-1"]
        );
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
                judged(tx, "T-1", 1, "p:review-1", true)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 11)?;
                tx.clear_seat_task("p:review-1")?;
                // The fallback: the seat runs the second review model, and the
                // model it left resets at T0 + 30.
                tx.set_meta(&crate::model::model_meta_key("p:review-1"), "gpt-6.1-luna")?;
                tx.set_meta(
                    &crate::quota::fallback_meta_key("p:review-1"),
                    &format!("gpt-6.1-sol|{}", T0 + 30),
                )
            })
            .unwrap();
        queue_review_job(&mut store, 2, "heat");
        let _ = crate::release::take_release_log();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12,
        )
        .unwrap();
        assert!(
            crate::release::take_release_log().is_empty(),
            "the warm seat keeps the fallback before the reset"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&pending_review_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("T-2"),
            "the warm seat takes the job"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&crate::model::model_meta_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("gpt-6.1-luna"),
            "it runs the fallback model, not the first entry"
        );

        // The next job comes after the reset: the warm seat is released and
        // starts on the first entry again.
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-2")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
                judged(tx, "T-2", 1, "p:review-1", true)?;
                tx.set_meta(&pending_review_key("p:review-1"), "")?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 31)?;
                tx.clear_seat_task("p:review-1")
            })
            .unwrap();
        queue_review_job(&mut store, 3, "heat");
        let _ = crate::release::take_release_log();
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 32,
        )
        .unwrap();
        assert!(
            report.started.is_empty(),
            "the warm seat is not reused on the fallback model: {report:?}"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Releasing
        );
        crate::release::release_finished_reviews(&mut store, &mut herdr, "p", T0 + 33).unwrap();
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 34,
        )
        .unwrap();
        assert_eq!(report.started, vec!["p:review-1"], "{report:?}");
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&crate::model::model_meta_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("gpt-6.1-sol"),
            "the next job after the reset runs on the first entry"
        );
    }

    /// T-429: a warm reviewer whose chain model is the one it already runs is
    /// adopted as before: no release, no restart.
    #[test]
    fn warm_reviewer_of_an_unchanged_chain_is_adopted() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        assert_eq!(
            start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 10
            )
            .unwrap()
            .started,
            vec!["p:review-1"]
        );
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
                judged(tx, "T-1", 1, "p:review-1", true)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 11)?;
                tx.clear_seat_task("p:review-1")
            })
            .unwrap();
        queue_review_job(&mut store, 2, "heat");
        let _ = crate::release::take_release_log();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12,
        )
        .unwrap();
        assert!(
            crate::release::take_release_log().is_empty(),
            "the warm seat is not released"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&pending_review_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("T-2"),
            "the warm seat takes the job"
        );
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert!(
            !matches!(seat.state, SeatState::Releasing | SeatState::Released),
            "{:?}",
            seat.state
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&crate::model::model_meta_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("gpt-6.1-sol")
        );
    }

    /// T-425: a reviewer worktree that cannot check out is the **seat's**
    /// failure, not the task's. The third failure retires the seat, the
    /// captain is told once to remove its worktree, the hand-in is not marked
    /// stuck, and it starts on another seat.
    #[test]
    fn a_seat_whose_checkout_fails_three_times_is_retired_not_the_task() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
                judged(tx, "T-1", 1, "p:review-1", true)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 11)?;
                tx.clear_seat_task("p:review-1")
            })
            .unwrap();
        queue_review_job(&mut store, 2, "heat");
        // The incident's shape: one worktree that fails every checkout, the
        // others fine.
        REVIEW_GIT_FAIL_ON.with(|on| *on.borrow_mut() = Some("p-review-1".into()));
        for tick in 0..3 {
            start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 12 + tick,
            )
            .unwrap();
        }
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Retired,
            "the broken worktree's seat leaves the pool"
        );
        let reason = seat.state_reason.unwrap_or_default();
        let path = store
            .read(|tx| tx.get_meta(&path_key("p:review-1")))
            .unwrap()
            .unwrap();
        assert!(path.contains("p-review-1"), "{path}");
        assert!(
            reason.contains(&path),
            "the reason names the worktree {path}: {reason}"
        );
        assert!(
            reason.contains("injected git failure"),
            "the reason names the git error: {reason}"
        );
        assert!(
            !checkout_stuck(&mut store, "p", "T-2", 1).unwrap(),
            "one seat's worktree does not make the task stuck"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&pending_review_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some("")
        );
        let messages = store
            .read(|tx| tx.thread_messages("p", "review-seat:p:review-1"))
            .unwrap();
        assert_eq!(
            messages.len(),
            1,
            "the captain is told once to remove the worktree"
        );
        assert!(messages[0].body.contains(&path), "{}", messages[0].body);
        // The same hand-in starts on another seat and is never marked stuck.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        assert!(!checkout_stuck(&mut store, "p", "T-2", 1).unwrap());
        assert!(
            store
                .read(|tx| tx.get_seat("p:review-2"))
                .unwrap()
                .is_some(),
            "another seat takes the hand-in"
        );
        let delivered = store
            .read(|tx| tx.ops_of_seat_kind("p:review-2", OpKind::Deliver))
            .unwrap();
        assert!(
            delivered.iter().any(|op| op.task.as_deref() == Some("T-2")),
            "the hand-in is delivered to the new seat"
        );
    }

    /// T-561 (1): a retired seat's agent leaves first. The incident's
    /// retirement kept the pane up, so the user saw four reviewers on a quota
    /// of three.
    #[test]
    fn a_retired_seat_closes_its_pane() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
                judged(tx, "T-1", 1, "p:review-1", true)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 11)?;
                tx.clear_seat_task("p:review-1")
            })
            .unwrap();
        queue_review_job(&mut store, 2, "heat");
        let pane = store
            .read(|tx| {
                let seat = tx.get_seat("p:review-1")?.unwrap();
                Ok(tx
                    .get_binding(&seat.id, seat.generation)?
                    .map(|binding| binding.pane_id))
            })
            .unwrap()
            .expect("the reviewer has a pane");
        REVIEW_GIT_FAIL_ON.with(|on| *on.borrow_mut() = Some("p-review-1".into()));
        for tick in 0..3 {
            start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 12 + tick,
            )
            .unwrap();
        }
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Retired
        );
        assert!(
            herdr
                .calls
                .iter()
                .any(|call| matches!(call, Call::PaneClose { pane: closed } if *closed == pane)),
            "the retired seat's pane is closed: {:?}",
            herdr.calls
        );
    }

    /// T-561 (2): at 04:36 GitHub refused the SSH key three times and the seat
    /// was retired while its worktree was sound. A remote's own words are not
    /// the worktree's failure: nothing is counted, nothing is retired, and the
    /// captain hears of it only once the outage has lasted half an hour.
    #[test]
    fn a_remote_outage_keeps_the_seat_and_is_told_after_half_an_hour() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
                judged(tx, "T-1", 1, "p:review-1", true)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 11)?;
                tx.clear_seat_task("p:review-1")
            })
            .unwrap();
        queue_review_job(&mut store, 2, "heat");
        let pane = store
            .read(|tx| {
                let seat = tx.get_seat("p:review-1")?.unwrap();
                Ok(tx
                    .get_binding(&seat.id, seat.generation)?
                    .map(|binding| binding.pane_id))
            })
            .unwrap()
            .expect("the reviewer has a pane");
        REVIEW_GIT_FAIL_ON.with(|on| *on.borrow_mut() = Some("p-review-1".into()));
        REVIEW_GIT_FAIL_TEXT.with(|text| {
            *text.borrow_mut() = Some("git@github.com: Permission denied (publickey).".into())
        });
        for tick in 0..3 {
            start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 12 + tick,
            )
            .unwrap();
        }
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_ne!(
            seat.state,
            SeatState::Retired,
            "a remote outage is not the worktree's failure"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&checkout_fails_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some(""),
            "the outage is not counted"
        );
        assert!(
            !herdr
                .calls
                .iter()
                .any(|call| matches!(call, Call::PaneClose { pane: closed } if *closed == pane)),
            "nothing closes the seat's pane: {:?}",
            herdr.calls
        );
        let told = |store: &mut Store| {
            store
                .read(|tx| tx.thread_messages("p", "review-remote:p:review-1"))
                .unwrap()
        };
        assert_eq!(told(&mut store).len(), 0, "a short outage is quiet");
        // Half an hour after the first failure the captain hears of it, once.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12 + 30 * 60,
        )
        .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12 + 60 * 60,
        )
        .unwrap();
        let told = told(&mut store);
        assert_eq!(told.len(), 1, "told once: {told:?}");
        assert!(
            told[0].body.contains("could not reach the remote"),
            "{}",
            told[0].body
        );
        assert_ne!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Retired
        );
    }

    /// T-561 (3), the sweep: whatever left a seat `Retired` or `Released`, an
    /// agent that still carries its name is closed on the next tick, and the
    /// captain is told once.
    #[test]
    fn a_live_agent_of_a_gone_seat_is_closed_and_named_once() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        herdr.add_agent_named(
            "wt1:p1",
            "codex",
            gear_herdr::AgentStatus::Idle,
            "p-review-1",
        );
        store
            .write(|tx| {
                let seat =
                    testing::seed_temp_seat(tx, "p", "review-1", "T-9", "wt1:p1", "codex", T0)?;
                tx.set_seat_state(&seat.id, SeatState::Released, Some("review done"), T0 + 5)?;
                tx.set_seat_state(&seat.id, SeatState::Retired, Some("gone"), T0 + 6)
            })
            .unwrap();
        let names = crate::names::read(&mut herdr).unwrap();
        let closed = close_gone_seats(&mut store, &mut herdr, "p", &names, T0 + 20).unwrap();
        assert_eq!(closed, vec!["wt1:p1".to_string()]);
        assert!(
            !crate::names::read(&mut herdr)
                .unwrap()
                .contains_key("wt1:p1"),
            "the pane is gone"
        );
        let told = store
            .read(|tx| tx.thread_messages("p", "seat-pane:p:review-1"))
            .unwrap();
        assert_eq!(told.len(), 1, "the captain hears of it once: {told:?}");
        assert!(told[0].body.contains("wt1:p1"), "{}", told[0].body);
        // The next tick has nothing left to close.
        let names = crate::names::read(&mut herdr).unwrap();
        assert!(
            close_gone_seats(&mut store, &mut herdr, "p", &names, T0 + 30)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .read(|tx| tx.thread_messages("p", "seat-pane:p:review-1"))
                .unwrap()
                .len(),
            1
        );
    }

    /// Prometheus, 2026-11-05: a released seat's name on a pane that another
    /// seat's active binding holds never closes that pane (the Prometheus
    /// captain's pane carried a released Lawrence captain seat's name and was
    /// closed), and a gone captain seat's pane is never closed by the sweep.
    #[test]
    fn a_gone_seats_name_on_a_pane_another_seat_holds_closes_nothing() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        herdr.add_agent_named(
            "wt1:p1",
            "codex",
            gear_herdr::AgentStatus::Idle,
            "p-review-1",
        );
        herdr.add_agent_named("w9:p9", "claude", gear_herdr::AgentStatus::Idle, "p-oldcap");
        store
            .write(|tx| {
                let seat =
                    testing::seed_temp_seat(tx, "p", "review-1", "T-9", "wt1:p1", "codex", T0)?;
                tx.set_seat_state(&seat.id, SeatState::Released, Some("review done"), T0 + 5)?;
                tx.set_seat_state(&seat.id, SeatState::Retired, Some("gone"), T0 + 6)?;
                // Another seat works in the same pane now.
                testing::seed_active_seat(
                    tx,
                    "p",
                    "keel",
                    SeatRole::Lane,
                    "wt1:p1",
                    "codex",
                    T0 + 7,
                )?;
                // A released captain seat whose name is on a pane nobody else holds.
                let cap = testing::seed_active_seat(
                    tx,
                    "p",
                    "oldcap",
                    SeatRole::Captain,
                    "w9:p9",
                    "claude",
                    T0,
                )?;
                tx.set_seat_state(&cap.id, SeatState::Released, Some("released"), T0 + 8)
            })
            .unwrap();
        let names = crate::names::read(&mut herdr).unwrap();
        let closed = close_gone_seats(&mut store, &mut herdr, "p", &names, T0 + 20).unwrap();
        assert!(closed.is_empty(), "nothing is closed: {closed:?}");
        let names = crate::names::read(&mut herdr).unwrap();
        assert!(
            names.contains_key("wt1:p1"),
            "the pane another seat holds stays"
        );
        assert!(
            names.contains_key("w9:p9"),
            "a captain's pane is never swept"
        );
    }

    /// T-561 (3), the gate: live reviewer panes equal the quota while the seats
    /// say fewer (a retired seat's agent still up) — no new reviewer starts
    /// beside them.
    #[test]
    fn live_reviewer_panes_at_the_quota_start_no_new_reviewer() {
        let config = CONFIG.replace("temps = 1", "temps = 3");
        let mut store = world(&config);
        let mut herdr = FakeHerdr::new();
        store
            .write(|tx| {
                for (n, pane) in [(1, "wt1:p1"), (2, "wt2:p1"), (3, "wt3:p1")] {
                    let seat = testing::seed_temp_seat(
                        tx,
                        "p",
                        &format!("review-{n}"),
                        "T-9",
                        pane,
                        "codex",
                        T0,
                    )?;
                    tx.set_seat_state(&seat.id, SeatState::Released, Some("review done"), T0 + 5)?;
                    tx.set_seat_state(&seat.id, SeatState::Retired, Some("gone"), T0 + 6)?;
                }
                Ok(())
            })
            .unwrap();
        for (pane, name) in [
            ("wt1:p1", "p-review-1"),
            ("wt2:p1", "p-review-2"),
            ("wt3:p1", "p-review-3"),
        ] {
            herdr.add_agent_named(pane, "codex", gear_herdr::AgentStatus::Idle, name);
        }
        // The seats say none can run (all retired); Herdr shows three agents.
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        assert!(report.started.is_empty(), "{report:?}");
        assert_eq!(report.waiting, vec!["T-1".to_string()], "{report:?}");
        let seats = store
            .read(|tx| tx.seats_of_project("p"))
            .unwrap()
            .into_iter()
            .filter(|seat| seat.role == SeatRole::Temp)
            .count();
        assert_eq!(seats, 3, "no fourth reviewer seat is created");
    }

    /// T-425: the attempt is marked stuck only when its checkout failed on two
    /// **different** seats — the candidate itself cannot be checked out — and
    /// the captain gets today's notice.
    #[test]
    fn a_hand_in_failing_on_two_different_seats_is_marked_stuck() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
                judged(tx, "T-1", 1, "p:review-1", true)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 11)?;
                tx.clear_seat_task("p:review-1")
            })
            .unwrap();
        queue_review_job(&mut store, 2, "heat");
        // Every checkout fails: the candidate itself cannot be checked out.
        REVIEW_GIT_FAIL.with(|fail| fail.set(true));
        for tick in 0..3 {
            start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 12 + tick,
            )
            .unwrap();
        }
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:review-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Retired
        );
        assert!(
            store
                .read(|tx| tx.get_seat("p:review-2"))
                .unwrap()
                .is_some(),
            "the hand-in moved to a second seat"
        );
        assert!(
            checkout_stuck(&mut store, "p", "T-2", 1).unwrap(),
            "two seats failed on the same candidate"
        );
        let stuck = store
            .read(|tx| tx.get_meta(&checkout_stuck_key("p", "T-2", 1)))
            .unwrap()
            .unwrap();
        assert!(stuck.contains("injected git failure"), "{stuck}");
        let told = thread(&mut store, "T-2:1");
        assert!(
            told.iter().any(|m| m.body.contains("checkout")),
            "the captain gets today's notice: {told:?}"
        );
        // No reviewer starts for a stuck attempt from then on.
        REVIEW_GIT_FAIL.with(|fail| fail.set(false));
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 30,
        )
        .unwrap();
        assert!(report.started.is_empty(), "{report:?}");
    }

    /// F1 of the T-425 review: when a second seat's failed checkout makes the
    /// attempt stuck, that seat must not keep its assignment — a stuck attempt
    /// is skipped on every later tick, so a warm seat would hold its
    /// reservation forever and no other hand-in could take it at quota.
    #[test]
    fn second_warm_seat_is_free_after_attempt_becomes_stuck() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        // `p:review-1` is warm: its T-1 is judged and done, and it stands by
        // for a job.
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
                judged(tx, "T-1", 1, "p:review-1", true)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 11)?;
                tx.clear_seat_task("p:review-1")
            })
            .unwrap();
        queue_review_job(&mut store, 2, "heat");
        // Another seat already failed on this attempt: this one failure makes
        // the attempt stuck.
        store
            .write(|tx| tx.set_meta(&checkout_failed_seats_key("p", "T-2", 1), "p:review-0"))
            .unwrap();
        REVIEW_GIT_FAIL_ON.with(|on| *on.borrow_mut() = Some("p-review-1".into()));
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12,
        )
        .unwrap();
        assert!(
            checkout_stuck(&mut store, "p", "T-2", 1).unwrap(),
            "two seats failed on the candidate"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&pending_review_key("p:review-1")))
                .unwrap()
                .as_deref(),
            Some(""),
            "the warm seat's reservation ends with the stuck attempt"
        );
        // The attempt is skipped from now on; the warm seat is free for the
        // next hand-in.
        REVIEW_GIT_FAIL_ON.with(|on| *on.borrow_mut() = None);
        for tick in 0..5 {
            let at = T0 + 1000 + tick;
            crate::release::release_finished_reviews(&mut store, &mut herdr, "p", at).unwrap();
            start_reviews(&mut store, &mut herdr, &cfg(), &cfg().profiles, "p", at).unwrap();
        }
        let seat = free_seat(&mut store, &mut herdr, "p", "T-3", "codex").unwrap();
        assert_eq!(
            seat.map(|seat| seat.id).as_deref(),
            Some("p:review-1"),
            "the warm second seat must be available for another hand-in"
        );
    }

    fn queue_review_job(store: &mut Store, n: i64, lane: &str) {
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.id = format!("T-{n}");
                task.rank = n;
                task.state = TaskState::Ready;
                task.lane = Some(lane.into());
                tx.insert_task(&task)?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: task.id.clone(),
                    version: 1,
                    goal: "next job".into(),
                    accept: "review it".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0,
                    mechanical: None,
                })?;
                gear_app::tasks::start_attempt(tx, "p", &task.id, "p:heat", 1, T0)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", &task.id, 1, T0)?;
                gear_app::tasks::submit_result(tx, "p", &task.id, 1, 1, "abc1234", "report.md", T0)
            })
            .unwrap();
    }

    fn release_review_job(store: &mut Store, n: i64) {
        store
            .write(|tx| {
                let mut task = tx.get_task("p", &format!("T-{n}"))?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
                tx.set_seat_state(
                    "p:review-1",
                    SeatState::Released,
                    Some("review done"),
                    T0 + n * 10 + 2,
                )?;
                tx.set_binding_status("p:review-1", n, BindingStatus::Void)
            })
            .unwrap();
    }

    #[test]
    fn legacy_review_paths_are_archived_before_switching_repos() {
        for recorded in [None, Some("/repo"), Some("/repo/web")] {
            let mut store = world(&config_with_repos());
            store
                .write(|tx| {
                    tx.set_meta(&path_key("p:review-1"), "/legacy-review")?;
                    if let Some(repo) = recorded {
                        tx.set_meta(&repo_key("p:review-1"), repo)?;
                    }
                    Ok(())
                })
                .unwrap();
            // Force the next review into the other repo.
            let config = if recorded == Some("/repo/web") {
                CONFIG
            } else {
                &config_with_repos()
            };
            store
                .write(|tx| {
                    let mut project = tx.get_project("p")?.unwrap();
                    project.config_toml = config.into();
                    tx.update_project(&project)
                })
                .unwrap();
            start_reviews(
                &mut store,
                &mut FakeHerdr::new(),
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 10,
            )
            .unwrap();
            let old_repo = gear_app::config::parse(&config_with_repos())
                .unwrap()
                .repo_of_lane(if recorded == Some("/repo/web") {
                    "heat"
                } else {
                    "root"
                });
            assert_eq!(
                worktree_in(&mut store, "p:review-1", &old_repo, "/repo")
                    .unwrap()
                    .as_deref(),
                Some("/legacy-review")
            );
        }
    }

    /// T-53: a warm reviewer whose last worktree is in another repo gets a
    /// worktree in the repo of the task it takes now.
    #[test]
    fn a_warm_reviewer_in_another_repo_gets_a_worktree_in_this_one() {
        // Two ways the seat's last worktree can be in another repo: it was
        // recorded as the project's root, or it is an old seat with no repo
        // recorded at all (its worktree is the project's root).
        for recorded in [Some("/repo".to_string()), None] {
            let mut store = world(&config_with_repos());
            store
                .write(|tx| {
                    tx.set_meta(&path_key("p:review-1"), "/root-review-1")?;
                    if let Some(repo) = &recorded {
                        tx.set_meta(&repo_key("p:review-1"), repo)?;
                    }
                    Ok(())
                })
                .unwrap();
            let mut herdr = FakeHerdr::new();

            start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 10,
            )
            .unwrap();

            let (repo, _, base, _) = created_worktree(&herdr);
            assert_eq!(repo, "/repo/web", "the worktree is in the task's repo");
            assert_eq!(base, "web-dev");
            assert!(
                !herdr
                    .calls
                    .iter()
                    .any(|call| matches!(call, Call::WorktreeOpenPath { .. })),
                "the checkout of another repo is never reopened: {:?}",
                herdr.calls
            );
        }
    }

    /// T-143 (design §3.6): the temps quota counts the seats with a live
    /// agent — a Standby reviewer holds a slot like an active one, so a
    /// review never passes the quota.
    #[test]
    fn a_standby_reviewer_holds_a_temp_slot() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        store
            .write(|tx| {
                // T-1 is judged: it waits for no review.
                tx.insert_review_verdict(&gear_store::ReviewVerdictRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 1,
                    passed: true,
                    findings: "ok".into(),
                    by_seat: "p:review-1".into(),
                    created: T0,
                })?;
                // The reviewer that judged it waits for the next review: it
                // holds the one temp slot of the project.
                let seat =
                    testing::seed_temp_seat(tx, "p", "review-1", "T-1", "w2:p2", "codex", T0)?;
                tx.set_seat_state(&seat.id, SeatState::Standby, Some("review done"), T0)?;
                tx.clear_seat_task(&seat.id)?;
                // A free seat from an earlier job: warm, but it needs a slot.
                let warm =
                    testing::seed_temp_seat(tx, "p", "review-2", "T-1", "w3:p3", "codex", T0)?;
                tx.set_seat_state(&warm.id, SeatState::Released, Some("review done"), T0)?;
                Ok(())
            })
            .unwrap();

        // The count itself: the standby reviewer holds the slot, the released
        // one holds nothing.
        assert!(
            !has_free_slot(&mut store, &mut herdr, "p", 1, None).unwrap(),
            "the standby reviewer holds the slot"
        );
        assert!(
            has_free_slot(&mut store, &mut herdr, "p", 2, None).unwrap(),
            "a second slot is free"
        );

        // A reviewer on its way out holds its slot too (the captain's decision
        // of M-2603): its agent is still leaving.
        store
            .write(|tx| {
                tx.set_seat_state("p:review-1", SeatState::Releasing, Some("released"), T0 + 1)
            })
            .unwrap();
        assert!(
            !has_free_slot(&mut store, &mut herdr, "p", 1, None).unwrap(),
            "the reviewer on its way out holds the slot"
        );
        store
            .write(|tx| {
                tx.set_seat_state("p:review-1", SeatState::Standby, Some("review done"), T0)
            })
            .unwrap();

        // A second task is handed in: the warm seat could take it, but the
        // standby reviewer holds the only slot of the project.
        queue_review_job(&mut store, 2, "heat");
        let report = start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        assert!(report.started.is_empty(), "{report:?}");
        assert_eq!(report.waiting, vec!["T-2".to_string()], "{report:?}");
    }

    /// T-375: a seat that gave the verdict of attempt 1 and now holds the
    /// rework is not parked by that earlier verdict while round 2 runs. The
    /// open review round names the job; the last packet is still attempt 1's
    /// (the round of attempt 2 is resumed before its packet exists).
    #[test]
    fn the_earlier_verdict_does_not_park_the_seat_of_the_open_round() {
        let mut store = world(CONFIG);
        let round = |attempt: i64| gear_store::RoundKey {
            project: "p".into(),
            task: "T-1".into(),
            attempt,
            role: "review".into(),
        };
        store
            .write(|tx| {
                testing::seed_temp_seat(tx, "p", "review-1", "T-1", "w9:p1", "codex", T0)?;
                // Round 1 ran on this seat: its packet names attempt 1, and the
                // verdict of attempt 1 is this seat's.
                tx.insert_op(&NewOp {
                    project: "p".into(),
                    seat: "p:review-1".into(),
                    generation: 1,
                    kind: OpKind::Deliver,
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    ref_msg: None,
                    plan_version: None,
                    payload: serde_json::json!({ "text": "the packet of attempt 1" }),
                    created: T0,
                })?;
                tx.insert_round(&gear_store::NewRound {
                    key: round(1),
                    seat: "p:review-1".into(),
                    generation: 1,
                    cli: "codex".into(),
                    model: None,
                    start_at: T0,
                })?;
                tx.insert_review_verdict(&gear_store::ReviewVerdictRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 1,
                    passed: false,
                    findings: "rework".into(),
                    by_seat: "p:review-1".into(),
                    created: T0 + 10,
                })?;
                // The lane reworked and attempt 2 is handed in. The seat holds
                // T-1 again, and the round it opened for attempt 2 is open with
                // no attempt-2 packet yet: its session is being resumed.
                tx.insert_attempt(&gear_store::AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-1".into(),
                    n: 2,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Submitted,
                    candidate: Some("def5678".into()),
                    report: None,
                    safe_point: None,
                    started: T0 + 20,
                    updated: T0 + 20,
                })?;
                tx.close_round(&round(1), T0 + 20)?;
                tx.insert_round(&gear_store::NewRound {
                    key: round(2),
                    seat: "p:review-1".into(),
                    generation: 1,
                    cli: "codex".into(),
                    model: None,
                    start_at: T0 + 20,
                })
            })
            .unwrap();

        // The job that runs now is attempt 2: the verdict of attempt 1 is not
        // its verdict, so the seat stays Active on it.
        assert!(
            standby_after_verdict(&mut store, "p", T0 + 30)
                .unwrap()
                .is_empty(),
            "the review of attempt 2 keeps the seat"
        );
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active, "the seat keeps working");
        assert_eq!(seat.task_id.as_deref(), Some("T-1"), "it keeps the job");

        // The verdict of attempt 2 is the job's: the seat waits for the next.
        store
            .write(|tx| {
                tx.insert_review_verdict(&gear_store::ReviewVerdictRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 2,
                    passed: true,
                    findings: "ok".into(),
                    by_seat: "p:review-1".into(),
                    created: T0 + 40,
                })
            })
            .unwrap();
        assert_eq!(
            standby_after_verdict(&mut store, "p", T0 + 50).unwrap(),
            vec!["p:review-1".to_string()],
            "the verdict of the job parks the seat"
        );
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Standby,
            "the reviewer waits for the next review"
        );
        assert_eq!(seat.task_id, None, "its job binding ended");
    }

    /// T-375 (engine, two ticks): the rework hand-in is reviewed by the seat
    /// that judged round 1. Its activation stands while the round's session is
    /// brought up (no attempt-2 packet yet), and the earlier verdict must not
    /// park it between the ticks.
    #[test]
    fn a_rework_hand_in_keeps_the_seat_that_judged_round_one_working() {
        let mut store = world(CONFIG);
        let mut herdr = FakeHerdr::new();
        // Tick 1: the reviewer of attempt 1 starts, Active on the job.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Active,
            "the reviewer of attempt 1 runs"
        );
        assert_eq!(seat.task_id.as_deref(), Some("T-1"));
        // The packet of attempt 1 is refused by the pane (`agent_not_ready`
        // right after a start): the seat keeps its activation, and
        // `recover_missing_packets` sends the packet again.
        let packet = store
            .read(|tx| tx.last_op("p:review-1", OpKind::Deliver))
            .unwrap()
            .unwrap();
        store
            .write(|tx| {
                tx.set_op_state(
                    "p",
                    &packet.id,
                    gear_model::OpState::Failed,
                    Some("agent_not_ready"),
                    T0 + 11,
                )?;
                // The verdict of attempt 1 (its packet is the seat's last
                // packet), and the lane's rework handed in as attempt 2.
                tx.insert_review_verdict(&gear_store::ReviewVerdictRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 1,
                    passed: false,
                    findings: "rework".into(),
                    by_seat: "p:review-1".into(),
                    created: T0 + 12,
                })?;
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Rejected;
                tx.update_attempt(&attempt)?;
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.state = TaskState::Ready;
                tx.update_task(&task)?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0 + 13)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 2, T0 + 13)?;
                gear_app::tasks::submit_result(tx, "p", "T-1", 2, 1, "def5678", "report", T0 + 13)
            })
            .unwrap();
        // Tick 2: the same seat takes the rework (round 2 opens, no attempt-2
        // packet is sent yet: the session is brought up first).
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        let open = store
            .read(|tx| tx.open_round_of_seat("p:review-1"))
            .unwrap()
            .unwrap();
        assert_eq!(
            (open.attempt, open.role.as_str()),
            (2, "review"),
            "the seat works on the rework"
        );
        assert!(
            !store
                .read(|tx| tx.ops_of_seat_kind("p:review-1", OpKind::Deliver))
                .unwrap()
                .iter()
                .any(|op| op.attempt == Some(2)),
            "no attempt-2 packet is sent while the session is brought up"
        );
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active, "the job's activation stands");
        assert_eq!(
            seat.task_id.as_deref(),
            Some("T-1"),
            "the seat holds the rework"
        );

        // Between the ticks the earlier verdict is not the verdict of the job:
        // the seat stays Active on the rework.
        assert!(
            standby_after_verdict(&mut store, "p", T0 + 21)
                .unwrap()
                .is_empty(),
            "the earlier verdict does not park the seat of the rework"
        );
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Active,
            "the seat keeps working on the rework"
        );
        assert_eq!(seat.task_id.as_deref(), Some("T-1"), "it keeps the job");

        // The verdict of attempt 2 by that seat ends the job.
        store
            .write(|tx| {
                tx.insert_review_verdict(&gear_store::ReviewVerdictRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 2,
                    passed: true,
                    findings: "ok".into(),
                    by_seat: "p:review-1".into(),
                    created: T0 + 30,
                })
            })
            .unwrap();
        assert_eq!(
            standby_after_verdict(&mut store, "p", T0 + 31).unwrap(),
            vec!["p:review-1".to_string()],
            "the verdict of the rework parks the seat"
        );
    }

    /// A second hand-in beside the fixture's `T-1` (handed in at `T0`): the
    /// task is `Verifying` with a `Submitted` attempt, handed in at `at`
    /// (`None`: the attempt has no recorded hand-in time — a legacy row).
    fn another_hand_in(store: &mut Store, task: &str, rank: i64, at: Option<Ts>) {
        store
            .write(|tx| {
                tx.insert_task(&TaskRow {
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                    project: "p".into(),
                    id: task.into(),
                    rank,
                    state: TaskState::Ready,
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
                    estimate_min: None,
                    issue: None,
                    updated: T0,
                })?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: task.into(),
                    version: 1,
                    goal: "the goal".into(),
                    accept: "the accept criteria".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0,
                    mechanical: None,
                })?;
                match at {
                    Some(at) => {
                        gear_app::tasks::start_attempt(tx, "p", task, "p:heat", 1, at)?;
                        gear_app::tasks::on_delivery_confirmed(tx, "p", task, 1, at)?;
                        gear_app::tasks::submit_result(
                            tx,
                            "p",
                            task,
                            1,
                            1,
                            "def5678",
                            "ops/reports/T-2.md",
                            at,
                        )?;
                    }
                    None => {
                        tx.insert_attempt(&AttemptRow {
                            session_ref: None,
                            session_cli: None,
                            session_action: None,
                            sent_at: None,
                            project: "p".into(),
                            task: task.into(),
                            n: 1,
                            seat: "p:heat".into(),
                            generation: 1,
                            contract_version: 1,
                            adopted_version: 1,
                            pending_update: None,
                            state: AttemptState::Submitted,
                            candidate: Some("def5678".into()),
                            report: None,
                            safe_point: None,
                            started: T0,
                            updated: T0,
                        })?;
                        let mut row = tx.get_task("p", task)?.unwrap();
                        row.state = TaskState::Verifying;
                        tx.update_task(&row)?;
                    }
                }
                Ok(())
            })
            .unwrap();
    }

    /// The task the one free reviewer seat served in a tick: the seat's job.
    fn served(store: &mut Store) -> String {
        let mut herdr = FakeHerdr::new();
        let report =
            start_reviews(store, &mut herdr, &cfg(), &cfg().profiles, "p", T0 + 100).unwrap();
        assert_eq!(
            report.started.len(),
            1,
            "one free seat, one review starts: {report:?}"
        );
        let seat = store
            .read(|tx| tx.get_seat(&report.started[0]))
            .unwrap()
            .unwrap();
        let task = seat
            .task_id
            .clone()
            .expect("the started reviewer is bound to its hand-in");
        assert_eq!(
            report.waiting,
            vec![other(&task)],
            "the other hand-in waits: {report:?}"
        );
        task
    }

    /// The task of `T-1`/`T-2` that is not `task`.
    fn other(task: &str) -> String {
        if task == "T-1" {
            "T-2".to_string()
        } else {
            "T-1".to_string()
        }
    }

    /// T-427: the seat goes to the oldest hand-in, not to the task that stands
    /// earliest in the plan — `T-2` stands later than `T-1` and was handed in
    /// first (the other project's T-169 waited behind T-166).
    #[test]
    fn the_oldest_hand_in_takes_the_free_seat() {
        let mut store = world(CONFIG);
        another_hand_in(&mut store, "T-2", 2, Some(T0 - 60));
        assert_eq!(
            served(&mut store),
            "T-2",
            "the older hand-in is served first"
        );
    }

    /// T-427: two hand-ins at the same time fall back to the plan order.
    #[test]
    fn equal_hand_in_times_fall_back_to_the_plan() {
        let mut store = world(CONFIG);
        another_hand_in(&mut store, "T-2", 2, Some(T0));
        assert_eq!(served(&mut store), "T-1", "the plan order breaks the tie");
    }

    /// T-427: an attempt without a hand-in time goes after those that have
    /// one, whatever its rank.
    #[test]
    fn an_attempt_without_a_hand_in_time_loses() {
        let mut store = world(CONFIG);
        {
            let mut row = store.read(|tx| tx.get_task("p", "T-1")).unwrap().unwrap();
            row.rank = 2;
            store.write(|tx| tx.update_task(&row)).unwrap();
        }
        another_hand_in(&mut store, "T-2", 1, None);
        assert_eq!(
            served(&mut store),
            "T-1",
            "the recorded hand-in comes first"
        );
    }
    /// A seat ran the direction check of T-1 attempt 1 and answered it; a
    /// later check of the same attempt (a new candidate) on another seat then
    /// rewrote the task's direction record. The first seat's own result still
    /// ends its job, so it comes free (another project's re-review waited on
    /// such a seat for good).
    #[test]
    fn a_direction_result_frees_its_seat_after_a_later_check_takes_the_record() {
        let mut store = world(CONFIG);
        store
            .write(|tx| {
                testing::seed_active_seat(
                    tx,
                    "p",
                    "review-1",
                    SeatRole::Temp,
                    "w2:p1",
                    "codex",
                    T0,
                )?;
                tx.insert_op(&NewOp {
                    project: "p".into(),
                    seat: "p:review-1".into(),
                    generation: 1,
                    kind: OpKind::Deliver,
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    ref_msg: None,
                    plan_version: None,
                    payload: serde_json::json!({ "text": "Direction check of T-1 attempt 1." }),
                    created: T0,
                })?;
                tx.insert_round(&gear_store::NewRound {
                    key: gear_store::RoundKey {
                        project: "p".into(),
                        task: "T-1".into(),
                        attempt: 1,
                        role: "direction".into(),
                    },
                    seat: "p:review-1".into(),
                    generation: 1,
                    cli: "codex".into(),
                    model: None,
                    start_at: T0,
                })?;
                tx.insert_message(&NewMessage {
                    project: "p".into(),
                    thread: "T-1:1".into(),
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    sender: "p:review-1".into(),
                    sender_gen: 1,
                    recipient: "p:captain".into(),
                    kind: MsgKind::Result,
                    urgent: false,
                    body: "direction ok".into(),
                    reply_to: None,
                    needs_ack: false,
                    state: MsgState::Info,
                    created: T0 + 5,
                    meta: Some(r#"{"direction":true,"sha":"aaaa"}"#.into()),
                })?;
                // A later check of the same attempt, at another candidate, on
                // another seat, rewrites the record.
                tx.set_meta(
                    &direction_key("p", "T-1", 1),
                    r#"{"seat":"p:review-2","sha":"bbbb","state":"starting"}"#,
                )?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 6)
            })
            .unwrap();
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert!(last_job_recorded(&mut store, "p", &seat).unwrap());
    }

    /// A direction check that opened no round on its seat (another project's
    /// T-407 on review-1) is still a direction job: its result frees the
    /// seat, so the rework review that waits for that seat starts.
    #[test]
    fn a_direction_job_without_a_round_is_freed_by_its_result() {
        let mut store = world(CONFIG);
        store
            .write(|tx| {
                testing::seed_active_seat(
                    tx,
                    "p",
                    "review-1",
                    SeatRole::Temp,
                    "w2:p1",
                    "codex",
                    T0,
                )?;
                tx.insert_op(&NewOp {
                    project: "p".into(),
                    seat: "p:review-1".into(),
                    generation: 1,
                    kind: OpKind::Deliver,
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    ref_msg: None,
                    plan_version: None,
                    payload: serde_json::json!({ "text": "Direction check of T-1 attempt 1." }),
                    created: T0,
                })?;
                tx.insert_message(&NewMessage {
                    project: "p".into(),
                    thread: "T-1:1".into(),
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    sender: "p:review-1".into(),
                    sender_gen: 1,
                    recipient: "p:captain".into(),
                    kind: MsgKind::Result,
                    urgent: false,
                    body: "ok".into(),
                    reply_to: None,
                    needs_ack: false,
                    state: MsgState::Info,
                    created: T0 + 5,
                    meta: Some(r#"{"direction":true,"sha":"aaaa"}"#.into()),
                })?;
                tx.set_meta(&direction_key("p", "T-1", 1), r#"{"checked_sha":"aaaa"}"#)?;
                tx.set_seat_state("p:review-1", SeatState::Standby, None, T0 + 6)
            })
            .unwrap();
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert!(last_job_recorded(&mut store, "p", &seat).unwrap());
    }

    /// T-467: a raise the plan applied lets the engine start reviewers up to
    /// the raised count while hand-ins wait.
    #[test]
    fn a_raise_starts_reviewers_up_to_the_raised_count() {
        let config = CONFIG.replace("temps = 1", "temps = 4");
        let mut store = world(&config);
        store
            .write(|tx| {
                for n in 2..=8 {
                    let id = format!("T-{n}");
                    tx.insert_task(&TaskRow {
                        repo: None,
                        base: None,
                        gate: None,
                        rework_estimate_min: None,
                        project: "p".into(),
                        id: id.clone(),
                        rank: n,
                        state: TaskState::Verifying,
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
                        estimate_min: None,
                        issue: None,
                        updated: T0,
                    })?;
                    tx.insert_contract(&ContractRow {
                        project: "p".into(),
                        task: id.clone(),
                        version: 1,
                        goal: "goal".into(),
                        accept: "accept".into(),
                        evidence_files: vec![],
                        evidence_due_min: None,
                        body: String::new(),
                        created: T0,
                        mechanical: None,
                    })?;
                    tx.insert_attempt(&AttemptRow {
                        session_ref: None,
                        session_cli: Some("codex".into()),
                        session_action: None,
                        sent_at: Some(T0),
                        project: "p".into(),
                        task: id,
                        n: 1,
                        seat: "p:heat".into(),
                        generation: 1,
                        contract_version: 1,
                        adopted_version: 1,
                        pending_update: None,
                        state: AttemptState::Submitted,
                        candidate: Some(format!("cand{n}")),
                        report: None,
                        safe_point: None,
                        started: T0,
                        updated: T0,
                    })?;
                }
                tx.set_meta(
                    "engine.review_raise.p",
                    &serde_json::json!({
                        "from": 4, "to": 8, "until": "no-hand-ins-wait",
                        "reason": "clear the review backlog", "at": T0, "plan_version": 1
                    })
                    .to_string(),
                )?;
                Ok(())
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        let mut started = 0;
        for tick in 0..40 {
            let report = start_reviews(
                &mut store,
                &mut herdr,
                &cfg(),
                &cfg().profiles,
                "p",
                T0 + 10 + tick * 10,
            )
            .unwrap();
            started += report.started.len();
            if started >= 8 {
                break;
            }
        }
        assert_eq!(started, 8, "the raised count lets eight reviewers start");
        let seats = store
            .read(|tx| tx.seats_of_project("p"))
            .unwrap()
            .into_iter()
            .filter(|seat| seat.role == SeatRole::Temp)
            .count();
        assert_eq!(seats, 8, "eight seats exist");
    }

    /// T-590: a project whose feature F-1 has two members whose attempts were
    /// accepted at hand-in (stage 2 settles them without a blocking review),
    /// and the feature's integration task T-9.
    fn feature_world() -> Store {
        feature_world_with(CONFIG)
    }

    /// T-652: the same feature world on another config.
    fn feature_world_with(config: &str) -> Store {
        let mut store = world(config);
        store
            .write(|tx| {
                // T-2: the second member, handed in.
                let mut task = tx.get_task("p", "T-1")?.unwrap();
                task.id = "T-2".into();
                task.rank = 2;
                task.state = TaskState::Ready;
                tx.insert_task(&task)?;
                let mut contract = tx.get_contract("p", "T-1", 1)?.unwrap();
                contract.task = "T-2".into();
                tx.insert_contract(&contract)?;
                gear_app::tasks::start_attempt(tx, "p", "T-2", "p:heat", 1, T0 + 1)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-2", 1, T0 + 1)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-2",
                    1,
                    1,
                    "cand2",
                    "ops/reports/T-2.md",
                    T0 + 1,
                )?;
                // T-9: the feature's integration task.
                let mut carrier = tx.get_task("p", "T-2")?.unwrap();
                carrier.id = "T-9".into();
                carrier.rank = 9;
                carrier.state = TaskState::Ready;
                carrier.deps = vec![];
                tx.insert_task(&carrier)?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-9".into(),
                    version: 1,
                    goal: "Integrate feature F-1: the members build the feature".into(),
                    accept: "the full gate passes on the feature branch merged into dev".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0,
                    mechanical: None,
                })?;
                tx.set_feature_carrier("p", "F-1", "T-9")?;
                // Both members are accepted at hand-in: no stage check ran yet.
                tx.set_task_feature("p", "T-1", "F-1")?;
                tx.set_task_feature("p", "T-2", "F-1")?;
                accept_at_hand_in(tx, "T-1", 1)?;
                accept_at_hand_in(tx, "T-2", 1)
            })
            .unwrap();
        store
    }

    /// The accepted hand-in of a member (stage 2, 1/5): the attempt is settled
    /// as a pass, as `settle_mechanical` does for a mechanical task.
    fn accept_at_hand_in(tx: &gear_store::Tx<'_>, task: &str, attempt: i64) -> GearResult<()> {
        let attempt = tx.get_attempt("p", task, attempt)?.unwrap();
        let verdict = gear_app::tasks::Verdict {
            project: "p".into(),
            task: task.into(),
            attempt: attempt.n,
            contract_version: attempt.adopted_version,
            candidate: attempt.candidate.clone().unwrap(),
            pass: true,
            evidence: Some("accepted at hand-in".into()),
            rework: None,
            integrated_by: None,
            by_seat: "engine".into(),
        };
        gear_app::tasks::settle(tx, &verdict, T0 + 2)
    }

    /// The direction job of a member's light stage check, if it has one.
    fn stage_job(store: &mut Store, task: &str) -> Option<serde_json::Value> {
        let attempt = store
            .read(|tx| tx.attempts_of_task("p", task))
            .unwrap()
            .into_iter()
            .last()
            .map(|attempt| attempt.n)
            .unwrap_or(1);
        store
            .read(|tx| tx.get_meta(&direction_key("p", task, attempt)))
            .unwrap()
            .filter(|raw| !raw.is_empty())
            .map(|raw| serde_json::from_str(&raw).unwrap())
    }

    /// The direction result a stage check hands in, as `gear send --direction`
    /// stores it.
    fn stage_result(store: &mut Store, task: &str, attempt: i64, body: &str, sha: &str) {
        let generation = store
            .read(|tx| tx.get_seat("p:review-1"))
            .unwrap()
            .unwrap()
            .generation;
        store
            .write(|tx| {
                tx.insert_message(&NewMessage {
                    meta: Some(serde_json::json!({"direction":true,"sha":sha}).to_string()),
                    project: "p".into(),
                    thread: "result:1".into(),
                    task: Some(task.into()),
                    attempt: Some(attempt),
                    sender: "p:review-1".into(),
                    sender_gen: generation,
                    recipient: "p:captain".into(),
                    kind: MsgKind::Result,
                    urgent: false,
                    body: body.into(),
                    reply_to: None,
                    needs_ack: false,
                    state: MsgState::Info,
                    created: T0 + 11,
                })
                .map(|_| ())
            })
            .unwrap();
    }

    /// T-590: two members of F-1 handed in one after the other get their light
    /// checks in the same seat, the second waiting for the first.
    #[test]
    fn two_feature_members_get_their_light_checks_in_the_same_seat() {
        let mut store = feature_world();
        let mut herdr = FakeHerdr::new();

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();

        let first = stage_job(&mut store, "T-1").expect("the first member's check starts");
        assert_eq!(first["state"], "running");
        assert_eq!(first["sha"], "abc1234");
        assert_eq!(first["seat"], "p:review-1");
        assert_eq!(
            store
                .read(|tx| tx.feature_reviewer("p", "F-1"))
                .unwrap()
                .as_deref(),
            Some("p:review-1"),
            "the feature's reviewer is recorded with its first check"
        );
        assert!(
            stage_job(&mut store, "T-2").is_none(),
            "the second member's check waits for the first"
        );

        // The first check answers ok; its seat comes free.
        stage_result(&mut store, "T-1", 1, "ok", "abc1234");
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12,
        )
        .unwrap();

        let second = stage_job(&mut store, "T-2").expect("the second check starts now");
        assert_eq!(second["state"], "running");
        assert_eq!(second["sha"], "cand2");
        assert_eq!(
            second["seat"], "p:review-1",
            "in the same seat as the first"
        );
    }

    /// T-590: the feature's integration task is reviewed in that seat, waited
    /// for while the seat checks a member.
    #[test]
    fn the_integration_tasks_review_lands_in_the_features_seat() {
        let mut store = feature_world();
        let mut herdr = FakeHerdr::new();

        // The first member's check takes the feature's seat.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert_eq!(stage_job(&mut store, "T-1").unwrap()["seat"], "p:review-1");

        // The engine hands the integration task in while the check runs.
        store
            .write(|tx| {
                let mut task = tx.get_task("p", "T-9")?.unwrap();
                task.state = TaskState::Ready;
                tx.update_task(&task)?;
                gear_app::tasks::start_attempt(tx, "p", "T-9", "p:heat", 1, T0 + 3)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-9", 1, T0 + 3)?;
                gear_app::tasks::submit_result(
                    tx,
                    "p",
                    "T-9",
                    1,
                    1,
                    "featuretip",
                    "ops/reports/T-9.md",
                    T0 + 3,
                )
                .map(|_| ())
            })
            .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12,
        )
        .unwrap();
        assert!(
            store
                .read(|tx| tx.rounds_of_task("p", "T-9"))
                .unwrap()
                .iter()
                .all(|round| round.role != "review"),
            "the review waits for the seat the check holds"
        );

        // The check answers; the review then starts in the same seat.
        stage_result(&mut store, "T-1", 1, "ok", "abc1234");
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 14,
        )
        .unwrap();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 16,
        )
        .unwrap();
        let rounds = store.read(|tx| tx.rounds_of_task("p", "T-9")).unwrap();
        let review = rounds
            .iter()
            .find(|round| round.role == "review")
            .expect("the integration task's review starts");
        assert_eq!(
            review.seat, "p:review-1",
            "the feature's one review lands in its reviewer's seat"
        );
    }

    /// T-590: a member's light check opens no item and changes no task state;
    /// its result is never a verdict.
    #[test]
    fn a_members_light_check_opens_no_item_and_is_no_verdict() {
        let mut store = feature_world();
        let mut herdr = FakeHerdr::new();
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert!(stage_job(&mut store, "T-1").is_some());

        // The check finds a misread direction.
        stage_result(
            &mut store,
            "T-1",
            1,
            "F1: the direction misreads the feature goal",
            "abc1234",
        );
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12,
        )
        .unwrap();

        // No verdict, and no attempt or task move: the member stays accepted.
        assert!(store
            .read(|tx| tx.get_review_verdict("p", "T-1", 1))
            .unwrap()
            .is_none());
        assert_eq!(
            store
                .read(|tx| tx.get_attempt("p", "T-1", 1))
                .unwrap()
                .unwrap()
                .state,
            AttemptState::Accepted
        );
        assert_eq!(
            store
                .read(|tx| tx.get_task("p", "T-1"))
                .unwrap()
                .unwrap()
                .state,
            TaskState::Done
        );
        let marker: serde_json::Value = serde_json::from_str(
            &store
                .read(|tx| tx.stage_check("p", "T-1", 1))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(marker["state"], "done");

        // The finding reaches the captain as information only: no item on the
        // lane, no actionable item for the member.
        let told = thread(&mut store, "direction:T-1:1:abc1234");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].recipient, "p:captain");
        assert_eq!(told[0].kind, MsgKind::System);
        assert_eq!(told[0].state, MsgState::Info);
        assert!(!told[0].urgent, "a light check blocks nothing");
        assert!(
            store
                .read(|tx| tx.actionable_for("p", "p:heat", T0 + 20))
                .unwrap()
                .is_empty(),
            "the lane is told nothing"
        );
        assert!(
            store
                .read(|tx| tx.actionable_for("p", "p:captain", T0 + 20))
                .unwrap()
                .iter()
                .all(|message| message.task.as_deref() != Some("T-1")),
            "no item opens for the member"
        );
    }

    /// T-592: the integration task's review is the feature's full review, so its
    /// packet lists every member with its goal and what its light check found.
    #[test]
    fn the_integration_tasks_review_packet_lists_the_members_and_their_findings() {
        let mut store = feature_world();
        let mut herdr = FakeHerdr::new();
        // The second member carries its own goal, so the packet cannot show one
        // member's goal for all of them.
        store
            .write(|tx| {
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-2".into(),
                    version: 2,
                    goal: "the second goal".into(),
                    accept: "the second criteria".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0 + 3,
                    mechanical: None,
                })?;
                let mut task = tx.get_task("p", "T-2")?.unwrap();
                task.contract_version = 2;
                tx.update_task(&task)?;
                // The engine's hand-in of the integration task at the feature
                // branch's tip.
                tx.insert_attempt(&AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-9".into(),
                    n: 1,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Submitted,
                    candidate: Some("featuretip".into()),
                    report: None,
                    safe_point: None,
                    started: T0 + 3,
                    updated: T0 + 3,
                })
            })
            .unwrap();

        // Both members are light-checked: the first finds a misread direction,
        // the second nothing.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        stage_result(
            &mut store,
            "T-1",
            1,
            "F1: the second half of the feature goal is not built yet",
            "abc1234",
        );
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 12,
        )
        .unwrap();
        stage_result(&mut store, "T-2", 1, "ok", "cand2");
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 14,
        )
        .unwrap();

        let config = gear_app::config::parse(CONFIG).unwrap();
        let packet =
            review_packet_for(&mut store, &config, "T-9", 1, "featuretip", WORKTREE).unwrap();
        assert!(
            packet.contains(
                "This is the feature's full review: judge the whole branch against the integration branch; a fail names every finding, the owner lane fixes them in one rework."
            ),
            "{packet}"
        );
        assert!(packet.contains("T-1 — the goal"), "{packet}");
        assert!(
            packet.contains(
                "T-1 — the goal\n  light check (attempt 1):\n  F1: the second half of the feature goal is not built yet"
            ),
            "the first member's finding is listed: {packet}"
        );
        assert!(
            packet.contains("T-2 — the second goal\n  light check (attempt 1):\n  ok"),
            "the second member's goal and check are listed: {packet}"
        );
        assert!(
            !packet.contains("Members without a light check"),
            "{packet}"
        );
    }

    /// T-652: the seats carry the stamp of a feature whose integration task is
    /// done: that stamp is history, so the first light check of a live feature
    /// still takes one of them.
    #[test]
    fn a_stale_feature_stamp_does_not_keep_a_seat_from_a_light_check() {
        let mut store = feature_world_with(CONFIG_TWO_SLOTS);
        let mut herdr = FakeHerdr::new();
        store
            .write(|tx| {
                for (name, pane) in [("review-1", "wt8:p1"), ("review-2", "wt7:p1")] {
                    let seat = testing::seed_temp_seat(tx, "p", name, "T-8", pane, "codex", T0)?;
                    tx.set_seat_task(&seat.id, "")?;
                    tx.set_meta(&pending_review_key(&seat.id), "")?;
                    tx.set_seat_state(&seat.id, SeatState::Standby, None, T0)?;
                    // A warm seat starts from its own checkout.
                    tx.set_meta(&path_key(&seat.id), &format!("/fake-{name}"))?;
                    tx.set_meta(&repo_key(&seat.id), "/repo")?;
                }
                // T-8: the finished integration task of the older feature F-0.
                let mut carrier = tx.get_task("p", "T-9")?.unwrap();
                carrier.id = "T-8".into();
                carrier.rank = 8;
                carrier.state = TaskState::Done;
                tx.insert_task(&carrier)?;
                tx.set_feature_carrier("p", "F-0", "T-8")?;
                tx.set_feature_seat("p", "p:review-1", "F-0")?;
                tx.set_feature_seat("p", "p:review-2", "F-0")
            })
            .unwrap();
        herdr.add_agent("wt8:p1", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("wt7:p1", "codex", gear_herdr::AgentStatus::Idle);

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        // A warm seat opens its new conversation over two ticks; the second
        // tick records the job as running.
        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 16,
        )
        .unwrap();
        let job = stage_job(&mut store, "T-1").expect("the light check started");
        assert_eq!(job["state"], "running", "{job}");
        let seat = job["seat"].as_str().unwrap().to_string();
        assert!(
            seat == "p:review-1" || seat == "p:review-2",
            "a free seat took the check: {seat}"
        );
        assert_eq!(
            store.read(|tx| tx.feature_seat("p", &seat)).unwrap(),
            Some("F-1".into()),
            "the stale stamp was overwritten"
        );
    }

    /// T-652: a stamp of a feature whose integration task still runs is live:
    /// the seat is not taken for another feature's light check.
    #[test]
    fn a_seat_stamped_by_a_live_feature_is_not_taken_for_another() {
        let mut store = feature_world_with(CONFIG_TWO_SLOTS);
        let mut herdr = FakeHerdr::new();
        store
            .write(|tx| {
                for (name, pane) in [("review-1", "wt8:p1"), ("review-2", "wt7:p1")] {
                    let seat = testing::seed_temp_seat(tx, "p", name, "T-8", pane, "codex", T0)?;
                    tx.set_seat_task(&seat.id, "")?;
                    tx.set_meta(&pending_review_key(&seat.id), "")?;
                    tx.set_seat_state(&seat.id, SeatState::Standby, None, T0)?;
                }
                let mut carrier = tx.get_task("p", "T-9")?.unwrap();
                carrier.id = "T-8".into();
                carrier.rank = 8;
                carrier.state = TaskState::Ready;
                tx.insert_task(&carrier)?;
                tx.set_feature_carrier("p", "F-0", "T-8")?;
                tx.set_feature_seat("p", "p:review-1", "F-0")?;
                tx.set_feature_seat("p", "p:review-2", "F-0")
            })
            .unwrap();
        herdr.add_agent("wt8:p1", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("wt7:p1", "codex", gear_herdr::AgentStatus::Idle);

        start_reviews(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert!(
            stage_job(&mut store, "T-1").is_none(),
            "no seat was taken from a live feature"
        );
    }

    /// T-652: the carrier's packet names the members whose light check never
    /// ran, so the reviewer judges their changes in full.
    #[test]
    fn the_carrier_packet_names_members_without_a_light_check() {
        let mut store = feature_world();
        store
            .write(|tx| {
                tx.insert_attempt(&AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-9".into(),
                    n: 1,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Submitted,
                    candidate: Some("featuretip".into()),
                    report: None,
                    safe_point: None,
                    started: T0 + 3,
                    updated: T0 + 3,
                })
            })
            .unwrap();
        let config = gear_app::config::parse(CONFIG).unwrap();
        let packet =
            review_packet_for(&mut store, &config, "T-9", 1, "featuretip", WORKTREE).unwrap();
        assert!(
            packet
                .contains("Members without a light check: T-1, T-2: review their changes in full."),
            "{packet}"
        );
    }

    /// T-630: the config with room for three reviewer seats.
    const CONFIG_THREE_SLOTS: &str = r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"

[quota]
lanes = 1
temps = 3

[captain]
pane = "w1:p9"
kind = "claude"
profile = "claude"

[[lanes]]
name = "heat"
duty = "everything"
owns = ["src/"]
kind = "opencode"
profile = "opencode"

[temps]
kind = "codex"
profile = "codex"

[models]
lanes = ["minimax-cn/MiniMax-M3.1-Flash"]
review = [{ model = "gpt-6.1-sol", cli = "codex", args = ["-c", "model_reasoning_effort=high"] }]
"#;

    /// T-630: a voyage M1 with one open task, and `up` reviewer seats in
    /// `Standby` with their agents in the fake session. `landed` resolves the
    /// voyage's landing order.
    fn warm_world(up: usize, landed: bool) -> (Store, FakeHerdr) {
        REVIEW_GIT_FAKE.with(|fake| fake.set(true));
        let mut store = Store::open_in_memory().unwrap();
        let mut herdr = FakeHerdr::new();
        store
            .write(|tx| {
                tx.insert_project(&ProjectRow {
                    id: "p".into(),
                    herdr_session: "sess".into(),
                    config_toml: CONFIG_THREE_SLOTS.into(),
                    config_version: 1,
                    quota_lanes: 1,
                    quota_temps: 3,
                    quota_includes_captain: false,
                    plan_version: 0,
                    created: T0,
                })?;
                testing::seed_active_seat(
                    tx,
                    "p",
                    "captain",
                    SeatRole::Captain,
                    "w1:p9",
                    "claude",
                    T0,
                )?;
                tx.insert_task(&TaskRow {
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                    project: "p".into(),
                    id: "T-1".into(),
                    rank: 1,
                    state: TaskState::Ready,
                    priority: "must".into(),
                    lane: Some("heat".into()),
                    milestone: Some("M1".into()),
                    required: false,
                    contract_version: 1,
                    deps: vec![],
                    followup_of: None,
                    wait_on: None,
                    wait_cond: None,
                    rework_note: None,
                    estimate_min: None,
                    issue: None,
                    updated: T0,
                })?;
                tx.set_voyage_departure("p", "M1", T0, 1, T0)?;
                for n in 1..=up {
                    let pane = format!("w2:p{n}");
                    let seat = testing::seed_active_seat(
                        tx,
                        "p",
                        &format!("review-{n}"),
                        SeatRole::Temp,
                        &pane,
                        "codex",
                        T0,
                    )?;
                    tx.set_seat_state(&seat.id, SeatState::Standby, Some("review done"), T0)?;
                    herdr.add_agent(&pane, "codex", gear_herdr::AgentStatus::Idle);
                }
                if landed {
                    let message = tx.insert_message(&NewMessage {
                        meta: None,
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
                        created: T0,
                    })?;
                    tx.set_meta("station:p:M1:land", &message.id)?;
                    tx.update_message_state(
                        "p",
                        &message.id,
                        MsgState::Resolved,
                        Some(&format!("station {}: land", message.id)),
                        None,
                        None,
                        T0,
                    )?;
                }
                Ok(())
            })
            .unwrap();
        (store, herdr)
    }

    /// T-630: a voyage with work and two of three seats up starts the third in
    /// `Standby`, one a tick; the quota is full then, so no fourth starts.
    #[test]
    fn a_voyage_with_work_keeps_its_reviewer_seats_up() {
        let (mut store, mut herdr) = warm_world(2, false);
        let started = keep_reviewer_seats(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert_eq!(started, vec!["p:review-3".to_string()]);
        let seat = store.read(|tx| tx.get_seat("p:review-3")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Standby, "the seat waits warm");
        assert!(seat.task_id.is_none(), "no job");
        // Its seat worktree on its seat branch, and one agent.
        let created = worktrees(&herdr);
        assert_eq!(created.len(), 1, "{created:?}");
        assert!(created[0].0.contains("review-3"), "{created:?}");
        assert_eq!(starts(&herdr).len(), 1);
        // The quota is full: the next tick starts none.
        let again = keep_reviewer_seats(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 20,
        )
        .unwrap();
        assert!(again.is_empty(), "{again:?}");
    }

    /// T-630: a landed voyage starts no reviewer seat, though its quota has
    /// room.
    #[test]
    fn a_landed_voyage_starts_no_reviewer_seat() {
        let (mut store, mut herdr) = warm_world(1, true);
        let started = keep_reviewer_seats(
            &mut store,
            &mut herdr,
            &cfg(),
            &cfg().profiles,
            "p",
            T0 + 10,
        )
        .unwrap();
        assert!(started.is_empty(), "{started:?}");
        assert!(worktrees(&herdr).is_empty(), "no cold worktree");
        assert!(starts(&herdr).is_empty(), "no agent");
    }
}

/// How many "continue" nudges a reviewer gets before the captain is told.
const REVIEW_NUDGE_BUDGET: i64 = 3;

/// Reviewers that stopped before handing in their verdict are told to go on
/// (L-53). The same holds for a direction check whose result is not in
/// (T-245): its attempt is Started, its job `running`, and the seat is idle.
/// The signal is Herdr's own state — the agent is idle while its job is not
/// done — whatever stopped it: a server error ("model at capacity"), a dropped
/// connection, a pause. Screen
/// text only rules out the cases a nudge cannot fix (quota, auth). After
/// [`REVIEW_NUDGE_BUDGET`] nudges the seat is returned as flagged, which opens
/// the captain's stall item.
///
/// Returns (seats nudged, seats flagged).
/// The review packet first sent to this seat for `task`/`attempt` (the
/// delivery that is not a nudge), so a nudge can carry it again.
fn packet_text(tx: &Tx<'_>, seat: &str, task: &str, attempt: i64) -> GearResult<String> {
    let first = tx
        .ops_of_seat_kind(seat, OpKind::Deliver)?
        .into_iter()
        .filter(|op| {
            op.task.as_deref() == Some(task)
                && op.attempt == Some(attempt)
                && op.payload.get("nudge").is_none()
        })
        .next_back();
    Ok(first
        .and_then(|op| {
            op.payload
                .get("text")
                .and_then(|t| t.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default())
}

/// Latest progress for this review, excluding another reviewer or attempt.
fn review_progress(
    tx: &Tx<'_>,
    project: &str,
    seat: &SeatRow,
    task: &str,
    attempt: i64,
    now: Ts,
) -> GearResult<Option<Ts>> {
    Ok(tx
        .progress_of_attempt(project, task, attempt)?
        .into_iter()
        .filter(|m| m.sender == seat.id && m.created <= now)
        .map(|m| m.created)
        .max())
}

fn review_nudges_used(ops: &[gear_store::OpRow], progress: Option<Ts>) -> i64 {
    match progress {
        Some(at) => ops
            .iter()
            .filter(|op| op.created > at && op.payload.get("nudge").is_some())
            .count() as i64,
        None => ops
            .last()
            .and_then(|op| op.payload.get("nudge"))
            .and_then(|n| n.as_i64())
            .unwrap_or(0),
    }
}

/// Revalidate only a reviewer nudge-exhaustion flag, without touching flags
/// from missing agents or delivery failures.
pub(crate) fn nudge_flag_current(
    tx: &Tx<'_>,
    project: &str,
    seat_id: &str,
    now: Ts,
) -> GearResult<bool> {
    let Some(seat) = tx.get_seat(seat_id)? else {
        return Ok(false);
    };
    let Some(task) = seat.task_id.as_deref() else {
        return Ok(false);
    };
    let Some(attempt) = tx.attempts_of_task(project, task)?.into_iter().last() else {
        return Ok(false);
    };
    // A direction seat is flagged on its own job, as a review seat is (T-245).
    if direction_seat(tx, project, task, attempt.n, &seat)? {
        let running = tx
            .get_meta(&direction_key(project, task, attempt.n))?
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .is_some_and(|job| job["state"] == "running");
        let handed_in = tx
            .direction_results_of_attempt(project, task, attempt.n)?
            .iter()
            .any(|m| m.sender == seat_id && m.sender_gen == seat.generation);
        if !running || handed_in {
            return Ok(false);
        }
    } else if attempt.state != gear_model::AttemptState::Submitted
        || tx.get_review_verdict(project, task, attempt.n)?.is_some()
    {
        return Ok(false);
    }
    let progress = review_progress(tx, project, &seat, task, attempt.n, now)?;
    let ops: Vec<_> = tx
        .ops_of_seat_kind(seat_id, OpKind::Deliver)?
        .into_iter()
        .filter(|op| op.task.as_deref() == Some(task) && op.attempt == Some(attempt.n))
        .collect();
    Ok(review_nudges_used(&ops, progress) >= REVIEW_NUDGE_BUDGET)
}

pub fn nudge_stopped_reviewers(
    store: &mut Store,
    project: &str,
    observed: &[crate::observe::SeatObs],
    cooldown_s: i64,
    now: Ts,
) -> GearResult<(Vec<String>, Vec<String>)> {
    let mut nudged = Vec::new();
    let mut flagged = Vec::new();
    for obs in observed {
        let seat = &obs.seat;
        if seat.role != SeatRole::Temp || seat.state != SeatState::Active || !obs.idle {
            continue;
        }
        if obs.flags.iter().any(|f| {
            matches!(
                f,
                gear_herdr::profile::ScreenFlag::Quota | gear_herdr::profile::ScreenFlag::Auth
            )
        }) {
            continue; // a nudge cannot fix a quota or a login
        }
        let Some(task) = seat.task_id.clone() else {
            continue;
        };
        let outcome = store.write(|tx| {
            // The attempt under review and whether its verdict is in.
            let Some(attempt) = tx.attempts_of_task(project, &task)?.into_iter().last() else {
                return Ok(None);
            };
            // A direction check is nudged on its own job (T-245): its attempt
            // is Started, not Submitted, so the review test below is not the
            // one that applies. The signal is the same — the seat is idle while
            // its job is not done: the job must still be `running`, and this
            // seat and generation must have handed no result in.
            let direction = direction_seat(tx, project, &task, attempt.n, seat)?;
            if direction {
                let running = tx.get_meta(&direction_key(project, &task, attempt.n))?
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                    .is_some_and(|job| job["state"] == "running");
                if !running {
                    return Ok(None); // starting, or done
                }
                let handed_in = tx.direction_results_of_attempt(project, &task, attempt.n)?.iter()
                    .any(|m| m.sender == seat.id && m.sender_gen == seat.generation);
                if handed_in {
                    return Ok(None);
                }
            } else if attempt.state != gear_model::AttemptState::Submitted
                || tx.get_review_verdict(project, &task, attempt.n)?.is_some()
            {
                return Ok(None);
            }
            // Only packets of the job this nudge is about count: a seat that
            // checked the direction of this attempt and now holds its review
            // has not got its review packet from the direction packet.
            let deliveries: Vec<_> = tx.ops_of_seat_kind(&seat.id, OpKind::Deliver)?.into_iter()
                .filter(|op| op.task.as_deref() == Some(task.as_str()) && op.attempt == Some(attempt.n))
                .filter(|op| {
                    let checks_direction = op.payload["text"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("Direction check of "));
                    direction || !checks_direction
                })
                .collect();
            let Some(last) = deliveries.last() else {
                return Ok(None); // the packet itself is not sent yet
            };
            let progress = review_progress(tx, project, seat, &task, attempt.n, now)?;
            if now - last.created.max(progress.unwrap_or(last.created)) < cooldown_s {
                return Ok(None);
            }
            // Never two deliveries in flight — but a review packet stays
            // "submitted" until the verdict, so a submitted delivery older than
            // the cooldown on an idle reviewer does not block: it is exactly
            // the case the nudge is for (the packet or its Enter was lost,
            // L-76). Anything not yet submitted still waits.
            //
            // T-284: an op in `Unknown` (an uncertain send, or an `Executing`
            // op recovered on engine start) never settles either — a reviewer
            // delivery is settled only by its verdict — so it must not hold the
            // nudge for good once it is older than the cooldown. Nor does an op
            // of an older generation: that agent is gone.
            let blocking = tx.slot_ops(&seat.id)?.into_iter().any(|op| {
                op.generation == seat.generation
                    && !(matches!(
                        op.state,
                        gear_model::OpState::Submitted | gear_model::OpState::Unknown
                    ) && now - op.created >= cooldown_s)
            });
            if blocking {
                return Ok(None);
            }
            let used = review_nudges_used(&deliveries, progress);
            if used >= REVIEW_NUDGE_BUDGET {
                return Ok(Some(false));
            }
            tx.insert_op(&NewOp {
                project: project.to_string(),
                seat: seat.id.clone(),
                generation: seat.generation,
                kind: OpKind::Deliver,
                task: Some(task.clone()),
                attempt: Some(attempt.n),
                ref_msg: None,
                plan_version: None,
                payload: serde_json::json!({
                    "text": if direction {
                        format!(
                            "You are idle and your direction check on {task} is not in. If you never got your packet, here it is again — start from it. If you had started, continue where you stopped (a server error such as \"model at capacity\", or a pause), then hand in with the `gear send --kind result --direction` command from the packet.\n\n{}",
                            packet_text(tx, &seat.id, &task, attempt.n)?
                        )
                    } else {
                        format!(
                            "You are idle and your verdict on {task} is not in. If you never got your review packet (it can be lost right after a start), here it is again — start from it. If you had started, continue where you stopped (a server error such as \"model at capacity\", or a pause), then hand in the verdict with the `gear send --kind review` command from the packet.\n\n{}",
                            packet_text(tx, &seat.id, &task, attempt.n)?
                        )
                    },
                    "nudge": used + 1,
                }),
                created: now,
            })?;
            Ok(Some(true))
        })?;
        match outcome {
            Some(true) => nudged.push(seat.id.clone()),
            Some(false) => flagged.push(seat.id.clone()),
            None => {}
        }
    }
    Ok((nudged, flagged))
}
