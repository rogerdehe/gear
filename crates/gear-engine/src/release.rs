//! Releasing a review temp whose task is no longer under review (design/10,
//! plan T-17, from the T-5 review's R2-2).
//!
//! A temp reviewer holds a quota slot for as long as it lives. When the task it
//! was started for is no longer under review — cancelled, settled, or a newer
//! attempt was handed in — the reviewer is released on the next tick: its agent
//! exits (`Profile::exit_keys`), its worktree is removed through Herdr (the
//! branch is kept), and the slot is free again (`Released` does not occupy the
//! quota).
//!
//! The release is two steps so a restart cannot repeat the exit: the exit keys
//! put the seat in `Releasing`, and only a seat already in `Releasing` — or one
//! that never had an agent — is removed. One failing release is recorded and
//! the loop carries on with the next reviewer.

use gear_herdr::{HerdrAct, Outcome};
use gear_model::state::require_transition;
use gear_model::{AttemptState, GearResult, OpKind, OpState, SeatRole, SeatState, TaskState, Ts};
use gear_store::{BindingStatus, SeatRow, Store};

use crate::EngineCfg;

/// How long a reviewer just started is left alone by the "agent gone" check:
/// its agent may not be reported by Herdr yet.
const START_GRACE_S: i64 = 60;
/// A reviewer start that names no job and is older than this is cancelled.
const JOBLESS_START_S: i64 = 600;

/// The reason a release this module itself decided records: such a seat logs
/// its release where it is decided, not again when the sweep frees it (T-398).
const REVIEW_DONE: &str = "review done";
const IDLE_REVIEWER_RELEASED: &str = "idle reviewer released";

std::thread_local! {
    /// The release lines this thread has not handed to the engine log yet
    /// (T-398): the engine (gear-cli) writes them into `engine.log`, a test
    /// reads them. Thread-local, so tests running side by side never share
    /// a buffer.
    static RELEASE_LOG: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
}

/// The release lines written since the last call, oldest first: the engine
/// writes them into `engine.log` (T-398).
pub fn take_release_log() -> Vec<String> {
    RELEASE_LOG.with(|lines| std::mem::take(&mut *lines.borrow_mut()))
}

/// One release in the engine log (T-398): which seat, its generation, the
/// state it leaves, why it goes, and which step of the tick asked for it.
fn release_line(seat: &SeatRow, from: SeatState, reason: &str, caller: &str) -> String {
    format!(
        "release {} gen={} from={} reason={} caller={}",
        seat.id,
        seat.generation,
        from.as_str(),
        reason,
        caller
    )
}

/// One line in the engine log from a step that is not a release (T-607):
/// the engine's own failure bookkeeping logs a store write that failed.
pub(crate) fn log_line(line: String) {
    log_release(line);
}

fn log_release(line: String) {
    RELEASE_LOG.with(|lines| {
        let mut lines = lines.borrow_mut();
        // A caller that never drains (a library test) does not grow for ever.
        if lines.len() >= 256 {
            lines.remove(0);
        }
        lines.push(line);
    });
}

/// The step that put a `Releasing` seat on its way out, as the reason the seat
/// records says (T-398): the engine's own agent-gone sweep, or a step that
/// released it from outside this module — the captain, a lowered quota — which
/// the log names `captain`.
fn releasing_step(seat: &SeatRow) -> &'static str {
    match seat.state_reason.as_deref() {
        Some("its agent is gone mid-review") => "agent-gone",
        _ => "captain",
    }
}

/// After this many "agent gone" releases of the same task and attempt the
/// seat is parked and the captain told, instead of starting it again.
const AGENT_GONE_LIMIT: u32 = 3;

/// How long a `Standby` reviewer whose pane holds no agent is left alone
/// before it is released: a review can be handed over to it on any tick, and
/// Herdr may report its agent a moment late (as `START_GRACE_S` above).
const STANDBY_AGENT_GONE_S: i64 = 60;

/// T-432: how long the session step of a `Standby` seat is trusted on its own
/// (see `a_session_switch_is_in_flight`). No `session_runner` drives the step
/// of a `Standby` seat, so a step left unfinished would read as a switch for
/// ever and hold a temp slot for ever.
const SESSION_SWITCH_GRACE_S: i64 = 120;

/// T-426: whether the seat is in the middle of a session switch of its own
/// generation. `session_runner` types the profile's `exit_command` and starts
/// the agent again with the session (`wait_exit`, `start_resume`,
/// `fallback_exit`, `fallback_enter`, `fallback_wait_exit`, `start_fallback`),
/// so the pane holds no agent between the two while the switch is on its way
/// — not an absence to release the seat for. A step that is `done` or
/// `failed`, or one of an older generation, says nothing about this one.
///
/// T-432: a `Standby` seat's step is not driven by anything, so the skip holds
/// only while the step is fresh — `step_at` less than
/// `SESSION_SWITCH_GRACE_S` old. An older unfinished step is a switch that
/// stopped on its way (2026-10-29, the other project: review-1, review-3 and
/// review-4 sat Standby with their step at `wait_exit`, no agent in the pane,
/// and held every temp slot for over ten minutes): the seat is released as
/// T-399 did. A step without a readable `step_at` has no age to trust: it says
/// nothing about this generation either.
pub(crate) fn a_session_switch_is_in_flight(
    store: &mut Store,
    seat: &SeatRow,
    now: Ts,
) -> GearResult<bool> {
    let Some(raw) = store.read(|tx| tx.get_meta(&format!("engine.session_step.{}", seat.id)))?
    else {
        return Ok(false);
    };
    let Some(state) = serde_json::from_str::<serde_json::Value>(&raw).ok() else {
        return Ok(false);
    };
    if state["generation"].as_i64() != Some(seat.generation) {
        return Ok(false);
    }
    if matches!(state["step"].as_str(), Some("done") | Some("failed")) {
        return Ok(false);
    }
    let Some(step_at) = state["step_at"].as_i64() else {
        return Ok(false);
    };
    Ok(now - step_at < SESSION_SWITCH_GRACE_S)
}

/// How long a `Starting` reviewer whose pane holds no agent keeps its temp
/// slot before its failed start is released (T-418): a start that takes longer
/// than this — an agent that is up but not yet reported, a clone, a build —
/// still gets its chance, and no review waits longer for a slot than it must.
const START_FAILED_S: i64 = 180;

/// What the release step did in one tick.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseReport {
    /// The reviewer seats that were exited and removed.
    pub released: Vec<String>,
    /// The reviewer seats that could not be released (a human decides).
    pub failed: Vec<String>,
}

/// Release every reviewer of `project` whose task is no longer under review.
///
/// The step of the tick that owns the life cycle of a reviewer seat
/// (design §3.6):
///
/// 1. the reviewers whose verdict is in go to `Standby` — the agent stays
///    alive, the pane stays open, the job binding ends;
/// 2. a reviewer whose job is gone (the task was cancelled, a newer attempt
///    was handed in) leaves;
/// 3. a reviewer that is still starting and whose job is gone is cancelled:
///    its start op is voided, its pane is closed, the seat is free;
/// 4. the Standby reviewers that the rule of §3.6 releases are released.
pub fn release_finished_reviews(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    now: Ts,
) -> GearResult<ReleaseReport> {
    let mut report = ReleaseReport::default();

    // The verdict ends the job, not the seat: the reviewer waits for the
    // next one (the rules below apply to it right away).
    crate::review::standby_after_verdict(store, project, now)?;

    // T-264: a reviewer whose agent died in the middle of a review. Its pane
    // holds no agent, so no verdict will ever come in: the seat holds its
    // slot for ever and the task waits in `Verifying` — and a dead reviewing
    // seat could only be cleared by a captain verdict nobody reviewed. The
    // seat leaves like any other: its job ends, its binding ends, its pane
    // goes, and the `Releasing` step below frees the slot — so the normal
    // `start_reviews` pass starts the review again on a free seat. The task
    // keeps its handed-in attempt and nothing is sent to the lane.
    //
    // A pane that cannot be read is an observation failure, not an absence
    // (design/08, as in `runs_a_reviewer`): such a seat keeps its slot.
    for seat in store.read(|tx| tx.seats_of_project(project))? {
        if seat.role != SeatRole::Temp || seat.state != SeatState::Active || seat.task_id.is_none()
        {
            continue;
        }
        let binding = store.read(|tx| tx.get_binding(&seat.id, seat.generation))?;
        let Some(binding) = binding.filter(|binding| binding.status == BindingStatus::Active)
        else {
            continue;
        };
        // A reviewer started a moment ago (this very tick, often): Herdr may
        // not report its agent yet. Releasing it then started and released a
        // seat every tick for ever (another project, 2026-10-29: 383 starts).
        if now - binding.created < START_GRACE_S {
            continue;
        }
        match herdr.agent_get(&binding.pane_id) {
            Ok(None) => {}
            Ok(Some(_)) | Err(_) => continue,
        }
        let task = seat.task_id.clone().unwrap_or_default();
        let attempt = store
            .read(|tx| tx.attempts_of_task(project, &task))?
            .into_iter()
            .last()
            .map(|attempt| attempt.n)
            .unwrap_or(0);
        let gone_key = format!("engine.review_agent_gone.{project}.{task}.{attempt}");
        let gone = store
            .read(|tx| tx.get_meta(&gone_key))?
            .and_then(|n| n.parse::<u32>().ok())
            .unwrap_or(0)
            + 1;
        if gone >= AGENT_GONE_LIMIT {
            // The CLI dies at its start again and again: stop, and a human
            // looks. A loop of starts would only load the machine.
            let reason = format!(
                "the reviewer's agent was gone right after its start {gone} times for {task} attempt {attempt}"
            );
            store.write(|tx| {
                tx.set_meta(&gone_key, &gone.to_string())?;
                tx.set_binding_status(&seat.id, seat.generation, BindingStatus::Void)?;
                require_transition(
                    SeatState::can_transition(SeatRole::Temp, seat.state, SeatState::NeedsCheck),
                    "seat",
                    seat.state.as_str(),
                    SeatState::NeedsCheck.as_str(),
                )?;
                tx.set_seat_state(&seat.id, SeatState::NeedsCheck, Some(&reason), now)?;
                if let Some(captain) = tx.captain_of(project)? {
                    tx.insert_message(&gear_store::NewMessage {
                        meta: None,
                        project: project.to_string(),
                        thread: format!("review:{task}:agent-gone"),
                        task: Some(task.clone()),
                        attempt: Some(attempt),
                        sender: "engine".to_string(),
                        sender_gen: 0,
                        recipient: captain.id.clone(),
                        kind: gear_model::MsgKind::System,
                        urgent: true,
                        body: format!(
                            "{reason}: seat {} is parked (NeedsCheck). Look at its pane and its CLI; `- release {}` frees the slot.",
                            seat.id, seat.name
                        ),
                        reply_to: None,
                        needs_ack: false,
                        state: gear_model::MsgState::Open,
                        created: now,
                    })?;
                }
                Ok(())
            })?;
            continue;
        }
        store.write(|tx| {
            tx.set_meta(&gone_key, &gone.to_string())?;
            tx.set_binding_status(&seat.id, seat.generation, BindingStatus::Void)?;
            tx.clear_seat_task(&seat.id)?;
            require_transition(
                SeatState::can_transition(SeatRole::Temp, seat.state, SeatState::Releasing),
                "seat",
                seat.state.as_str(),
                SeatState::Releasing.as_str(),
            )?;
            tx.set_seat_state(
                &seat.id,
                SeatState::Releasing,
                Some("its agent is gone mid-review"),
                now,
            )
        })?;
        // Its pane holds no agent: closing it ends the shell the seat leaves
        // behind. A refused or uncertain close does not keep the seat (T-264).
        match crate::panes::close_seat_pane(store, herdr, &binding.pane_id, &seat.id)? {
            Outcome::Ok(()) | Outcome::Refused { .. } | Outcome::Uncertain { .. } => {}
        }
    }

    let seats = store.read(|tx| tx.seats_of_project(project))?;
    for seat in seats {
        if seat.role != SeatRole::Temp {
            continue;
        }
        let pending_key = format!("engine.review_pending.{}", seat.id);
        let mut pending = store
            .read(|tx| tx.get_meta(&pending_key))?
            .filter(|task| !task.is_empty());
        if seat.state != SeatState::Starting {
            if let Some(task) = pending.as_deref() {
                if !under_review(store, project, &seat, task)? {
                    store.write(|tx| {
                        tx.set_meta(&pending_key, "")?;
                        if seat.state == SeatState::Queued {
                            tx.set_seat_state(
                                &seat.id,
                                SeatState::Starting,
                                Some("cancelled reservation"),
                                now,
                            )?;
                            tx.set_seat_state(
                                &seat.id,
                                SeatState::Released,
                                Some("cancelled reservation"),
                                now,
                            )?;
                        }
                        Ok(())
                    })?;
                    pending = None;
                }
            }
        }
        match seat.state {
            // A reviewer that is on its way out (the captain released it, or
            // the rule of §3.6 did): the pane goes, the binding ends, the
            // seat is free — with a job or without one.
            SeatState::Releasing => {
                // T-398: the step that put this seat on its way out, as the
                // seat's own reason records it.
                let caller = releasing_step(&seat);
                match release_one(
                    store,
                    herdr,
                    project,
                    &seat,
                    seat.task_id.as_deref(),
                    now,
                    caller,
                ) {
                    Ok(true) => report.released.push(seat.id.clone()),
                    Ok(false) => {}
                    // One failing reviewer does not stop the others.
                    Err(_) => report.failed.push(seat.id.clone()),
                }
            }
            // A reviewer that is up and whose job is gone: it leaves.
            SeatState::Active => {
                let Some(task) = pending.clone().or_else(|| seat.task_id.clone()) else {
                    continue;
                };
                // Still doing its job: nothing to release.
                if under_review(store, project, &seat, &task)? {
                    continue;
                }
                match release_one(store, herdr, project, &seat, Some(&task), now, "job-gone") {
                    Ok(true) => report.released.push(seat.id.clone()),
                    Ok(false) => {}
                    Err(_) => report.failed.push(seat.id.clone()),
                }
            }
            // T-399: a Standby reviewer whose agent is gone holds a temp slot
            // for a review that never comes — `start_reviewer` (review.rs)
            // hands a review only to a seat whose agent is `Idle` or `Done`,
            // so such a seat keeps its slot while other reviews wait for one
            // (2026-10-29: review-11 sat Standby 21 min with no agent while
            // T-347, T-389 and T-397 waited for a seat). It leaves like the
            // surplus Standby reviewer of the sweep below, and its pending
            // review ends with it, so `start_reviews` starts that review again
            // on a free seat.
            //
            // A pane that cannot be read is an observation failure, not an
            // absence (design/08, T-264): such a seat keeps its slot.
            SeatState::Standby => {
                let pane = match binding_pane(store, &seat) {
                    Ok(Some(pane)) => pane,
                    // Without a live binding there is no pane to look at: the
                    // sweep for dead temps owns such a seat.
                    Ok(None) => continue,
                    Err(_) => {
                        report.failed.push(seat.id.clone());
                        continue;
                    }
                };
                // T-426: a seat that quit its agent to resume an earlier
                // conversation has no agent for a moment by design: its
                // session step says the switch is still in flight, so the
                // seat keeps its slot until the step is `done` or `failed`.
                // T-432: for as long as that step is fresh — nothing drives
                // the step of a `Standby` seat, so an old unfinished one is
                // released as T-399 did.
                if a_session_switch_is_in_flight(store, &seat, now)? {
                    continue;
                }
                // A seat that just got its verdict may be handed the next
                // review on the next tick: it waits for this one.
                if now - seat.state_since <= STANDBY_AGENT_GONE_S {
                    continue;
                }
                match herdr.agent_get(&pane) {
                    Ok(None) => {}
                    Ok(Some(_)) | Err(_) => continue,
                }
                // `release_one_ending_its_review` clears the reservation the
                // seat leaves behind, in the same write as its transition.
                match release_one_ending_its_review(store, herdr, project, &seat, now, "agent-gone")
                {
                    Ok(true) => report.released.push(seat.id.clone()),
                    Ok(false) => {}
                    Err(_) => report.failed.push(seat.id.clone()),
                }
            }
            // A reviewer that is still starting and whose job is gone: the
            // start is cancelled (design §3.6, B03-05). A Queued reviewer
            // waits for a slot and a seat a human has to look at is left
            // alone.
            SeatState::Starting => {
                // T-418: a reviewer whose start failed. Its pane holds no
                // agent — the CLI died at its start ("No saved session
                // found") — so no review will ever come from it, while the
                // seat keeps its temp slot and other reviews wait for one
                // (2026-10-29: review-11 sat Starting 30 min, two reviews
                // waited for a slot). It leaves as a cancelled start does
                // (`release_one`, caller `start-failed`): its review goes back
                // to `start_reviews`, which starts it again on a free seat.
                //
                // A pane that cannot be read is an observation failure, not
                // an absence (design/08, T-264): such a seat keeps its slot.
                if let Some((pane, last_line)) = failed_start(store, herdr, &seat, now)? {
                    match release_one(
                        store,
                        herdr,
                        project,
                        &seat,
                        seat.task_id.as_deref(),
                        now,
                        "start-failed",
                    ) {
                        Ok(true) => {
                            report.released.push(seat.id.clone());
                            tell_start_failed(store, project, &seat, &pane, &last_line, now)?;
                        }
                        Ok(false) => {}
                        Err(_) => report.failed.push(seat.id.clone()),
                    }
                    continue;
                }
                let Some(task) = pending.or_else(|| seat.task_id.clone()) else {
                    // A start that names no job at all and is long past any
                    // real start has nothing to finish: an engine restart can
                    // leave one so, holding a temp slot for good (another
                    // project's review-1, 2026-11-01). Its start is cancelled.
                    if now.saturating_sub(seat.state_since) >= JOBLESS_START_S {
                        match cancel_start(store, herdr, project, &seat, now) {
                            Ok(true) => report.released.push(seat.id.clone()),
                            Ok(false) => {}
                            Err(_) => report.failed.push(seat.id.clone()),
                        }
                    }
                    continue;
                };
                if under_review(store, project, &seat, &task)? {
                    continue;
                }
                match cancel_start(store, herdr, project, &seat, now) {
                    Ok(true) => report.released.push(seat.id.clone()),
                    Ok(false) => {}
                    Err(_) => report.failed.push(seat.id.clone()),
                }
            }
            _ => {}
        }
    }

    // T-467: a raise owns the sweep until its end condition holds and the
    // count is back at the configured one. Without a raise the ordinary
    // sweep of §3.6 runs, now with the role's idle time.
    match settle_review_raise(store, herdr, project, now)? {
        RaiseStep::None => {
            let idle = release_idle_standby(store, herdr, project, now)?;
            report.released.extend(idle.released);
            report.failed.extend(idle.failed);
        }
        // The raise returned the count this tick: the ordinary sweep resumes
        // on the next tick, so the count stays at the configured one now.
        RaiseStep::Active | RaiseStep::Cleared => {}
    }
    Ok(report)
}

/// The raise of the reviewer count a plan line applied (T-467): the count
/// goes up to `to` while `until` does not hold, then the engine returns it to
/// the configured count by itself and records both changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviewRaise {
    pub from: u32,
    pub to: u32,
    pub until: String,
    pub reason: String,
    pub at: Ts,
}

/// The meta key the plan apply writes the raise under (T-467).
fn raise_key(project: &str) -> String {
    format!("engine.review_raise.{project}")
}

/// The raise in effect for `project`, if one was applied and not returned.
pub(crate) fn review_raise(store: &mut Store, project: &str) -> GearResult<Option<ReviewRaise>> {
    let Some(raw) = store.read(|tx| tx.get_meta(&raise_key(project)))? else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(None);
    };
    let Some(to) = value["to"].as_u64() else {
        return Ok(None);
    };
    Ok(Some(ReviewRaise {
        from: value["from"].as_u64().unwrap_or(0) as u32,
        to: to as u32,
        until: value["until"].as_str().unwrap_or_default().to_string(),
        reason: value["reason"].as_str().unwrap_or_default().to_string(),
        at: value["at"].as_i64().unwrap_or(0),
    }))
}

/// The reviewer count in effect (T-467): the raised count while a raise is
/// active, else the configured one.
pub(crate) fn effective_temps(
    store: &mut Store,
    project: &str,
    configured: u32,
) -> GearResult<u32> {
    Ok(review_raise(store, project)?
        .map(|raise| raise.to)
        .unwrap_or(configured))
}

/// How long a seat a raise added stays idle before it goes, when the project
/// sets no reviewer idle time (T-467).
const RAISE_IDLE_MIN: u32 = 30;

/// What the raise step of this tick did (T-467).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RaiseStep {
    /// No raise in effect: the ordinary sweep runs.
    None,
    /// A raise is in effect and still owns the sweep (its condition does not
    /// hold yet, or running reviews keep the count above the configured one).
    Active,
    /// The raise ended this tick: the count is back at the configured one.
    Cleared,
}

/// The reviewer count and the reviewer idle time (T-467): from the project's
/// config, or the store's own count and no idle release when the config is
/// empty or cannot be read. `None`: an idle reviewer is kept.
fn release_timing(store: &mut Store, project: &str) -> GearResult<(u32, Option<u32>)> {
    match gear_app::config::latest(store, project) {
        Ok(config) => Ok((config.quota.temps, config.quota.reviewer_release_idle_min)),
        Err(_) => {
            let count = store
                .read(|tx| tx.get_project(project))?
                .map(|row| row.quota_temps.max(0) as u32)
                .unwrap_or(0);
            Ok((count, None))
        }
    }
}

/// Return an ended raise to the configured count (T-467): release the idle
/// extra seats, never a running review, and record the return when the count
/// is back. While a raise is in effect the ordinary sweep does not run.
fn settle_review_raise(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    now: Ts,
) -> GearResult<RaiseStep> {
    let Some(raise) = review_raise(store, project)? else {
        return Ok(RaiseStep::None);
    };
    if raise.until != "no-hand-ins-wait" {
        return Ok(RaiseStep::Active);
    }
    if hand_ins_waiting(store, project)? > 0 {
        return Ok(RaiseStep::Active);
    }
    // The seats a raise added go back once idle: the user's own count is the
    // floor, so the default idle time stands in when none is set.
    let (configured, reviewer_idle_min) = release_timing(store, project)?;
    let idle_min = i64::from(reviewer_idle_min.unwrap_or(RAISE_IDLE_MIN)) * 60;
    let _ = release_standby_above(store, herdr, project, configured as usize, idle_min, now)?;
    if temp_seats_in_use(store, herdr, project)? > configured as usize {
        return Ok(RaiseStep::Active);
    }
    store.write(|tx| {
        tx.set_meta(&raise_key(project), "")?;
        let voyage = gear_app::plan::current_voyage(tx, project)?;
        let version = tx.plan_version(project)?;
        let what = format!(
            "reviewers back to {configured}: the raise {}->{} ended (no hand-in waits)",
            raise.from, raise.to
        );
        let event = what.clone();
        let text = format!("staff|{event}|{what}|{}", raise.reason);
        tx.insert_decision_if_new(&gear_store::NewDecision {
            project: project.to_string(),
            key: gear_app::decision::key_of(&text),
            voyage,
            at: gear_app::decision::apply_time(now),
            kind: "staff".to_string(),
            what,
            why: Some(raise.reason),
            alt: None,
            changes: None,
            star: false,
            source: "gear".to_string(),
            line: None,
            plan_version: Some(version),
        })?;
        Ok(())
    })?;
    Ok(RaiseStep::Cleared)
}

/// The reviewer seats that hold or use a temp slot now: an occupying state,
/// or a parked seat whose agent still runs (the same count `has_free_slot`
/// uses in review.rs).
fn temp_seats_in_use(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
) -> GearResult<usize> {
    let seats = store.read(|tx| tx.seats_of_project(project))?;
    let mut count = 0;
    for seat in seats {
        if seat.role != SeatRole::Temp {
            continue;
        }
        if crate::review::occupies_quota(seat.state) {
            count += 1;
        } else if seat.state == SeatState::Unknown
            && crate::review::shows_an_agent(store, herdr, &seat)?
        {
            count += 1;
        }
    }
    Ok(count)
}

/// The standby reviewers with no job, oldest idle first (T-391: a seat with a
/// pending review has a job and is not idle).
fn idle_standby(store: &mut Store, project: &str) -> GearResult<Vec<SeatRow>> {
    let mut idle = Vec::new();
    for seat in store.read(|tx| tx.seats_of_project(project))? {
        if seat.role != SeatRole::Temp || seat.state != SeatState::Standby {
            continue;
        }
        let pending = store
            .read(|tx| tx.get_meta(&format!("engine.review_pending.{}", seat.id)))?
            .filter(|task| !task.is_empty());
        if pending.is_some() {
            continue;
        }
        idle.push(seat);
    }
    idle.sort_by_key(|seat| seat.state_since);
    Ok(idle)
}

/// Release the idle standby reviewers above `floor`, oldest first, never one
/// that runs a review (T-467). A seat that became idle this tick waits for
/// the next one.
fn release_standby_above(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    floor: usize,
    idle_min: i64,
    now: Ts,
) -> GearResult<ReleaseReport> {
    let mut report = ReleaseReport::default();
    let in_use = temp_seats_in_use(store, herdr, project)?;
    let excess = in_use.saturating_sub(floor);
    if excess == 0 {
        return Ok(report);
    }
    let waiting: Vec<SeatRow> = idle_standby(store, project)?
        .into_iter()
        .filter(|seat| seat.state_since < now && now - seat.state_since >= idle_min)
        .collect();
    for seat in waiting.into_iter().take(excess) {
        match release_one(store, herdr, project, &seat, None, now, "idle-standby") {
            Ok(true) => report.released.push(seat.id.clone()),
            Ok(false) => {}
            Err(_) => report.failed.push(seat.id.clone()),
        }
    }
    Ok(report)
}

/// The Standby reviewers that the rule of design §3.6 releases.
///
/// The sweep runs only when the project sets `[quota]
/// reviewer_release_idle_min`; by default an idle reviewer is kept. With W =
/// the lane seats that work on a task (an attempt in `Started`), the Standby
/// reviewers beyond W that were idle that long are released — the one idle
/// longest first: it has waited longest for a review that is not coming.
///
/// A Standby seat whose `engine.review_pending.<seat id>` is set has a job:
/// `fn start` (review.rs) started it for a review that `fn start_reviews`
/// hands over once its agent is idle, so it is not idle and the sweep leaves
/// it out — and the excess is counted over the seats that are left in (T-391:
/// releasing such a seat made the pending review start it again, every 20 s).
/// A reservation whose review is gone is ended by the `under_review` check of
/// `release_finished_reviews`, not by this sweep.
///
/// T-546: with no work left at all — no task of the project that is not done
/// or cancelled — and the voyage landed, a Standby reviewer has nothing to
/// review ever, so every one of them is released at once, whatever idle time
/// the project sets. Before the landing an idle reviewer is kept.
///
/// T-424: no Standby reviewer is surplus while a hand-in waits for a reviewer.
/// A hand-in that waits needs a seat that is up, and a released Standby
/// reviewer is cold-started again for it — so the sweep releases nothing at
/// all then (2026-10-29, another project: 22 hand-ins waited while one
/// reviewer worked, with 4 temps; its lanes were mostly "handed in, waits for
/// a reviewer", so they did not count for W, and every Standby reviewer was
/// released as surplus and cold-started for the next review). With no hand-in
/// waiting the rule above stands.
pub fn release_idle_standby(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    now: Ts,
) -> GearResult<ReleaseReport> {
    let mut report = ReleaseReport::default();
    let standby = idle_standby(store, project)?;
    if standby.is_empty() {
        return Ok(report);
    }
    // T-546: a landed voyage keeps no reviewer up: with no task of the project
    // that is not done or cancelled and its voyage landed, a Standby reviewer
    // has nothing to review ever and is released at once (2026-11-03, a landed
    // voyage left two up). Before the landing reviewers stay: the end of a
    // voyage still brings rework, late tasks and feature checks, and a
    // released reviewer is cold-started for each (Carthage M1, GEAR M6.2).
    let work_left = store
        .read(|tx| tx.tasks_live_of_project(project))?
        .into_iter()
        .any(|task| !matches!(task.state, TaskState::Done | TaskState::Cancelled));
    let landed = store.read(|tx| {
        let voyage = gear_app::plan::current_voyage(tx, project)?;
        Ok(voyage.is_empty() || crate::quiet::voyage_landed(tx, project, &voyage)?)
    })?;
    if !work_left && landed {
        for seat in standby {
            match release_one(store, herdr, project, &seat, None, now, "idle-standby") {
                Ok(true) => report.released.push(seat.id.clone()),
                Ok(false) => {}
                Err(_) => report.failed.push(seat.id.clone()),
            }
        }
        return Ok(report);
    }
    // T-424: a hand-in that waits for a reviewer keeps every Standby reviewer:
    // the next review needs a seat that is already up.
    if hand_ins_waiting(store, project)? > 0 {
        return Ok(report);
    }
    // T-467: a seat is released only after its role's idle time; a seat that
    // just got its verdict stays for the next review (M-2603). Without an
    // idle time set, an idle reviewer is kept: the user's `temps` stay up.
    let (_, Some(reviewer_idle_min)) = release_timing(store, project)? else {
        return Ok(report);
    };
    let idle_min = i64::from(reviewer_idle_min) * 60;
    let working = working_lanes(store, project)?;
    let excess = standby.len().saturating_sub(working.max(0) as usize);
    let waiting: Vec<SeatRow> = standby
        .into_iter()
        .filter(|seat| seat.state_since < now && now - seat.state_since >= idle_min)
        .collect();
    for seat in waiting.into_iter().take(excess) {
        // A standby reviewer without a pending review has no job: it is idle,
        // its agent alive.
        match release_one(store, herdr, project, &seat, None, now, "idle-standby") {
            Ok(true) => report.released.push(seat.id.clone()),
            Ok(false) => {}
            Err(_) => report.failed.push(seat.id.clone()),
        }
    }
    Ok(report)
}

/// The number of hand-ins that wait for a reviewer (T-424): a task in
/// `Verifying` whose latest attempt is handed in (`Submitted`), with no verdict
/// for that attempt yet, and no `Active` temp seat on it — nothing reviews it
/// now. A Standby seat that holds its `engine.review_pending` reservation is
/// not `Active`: the hand-in still waits for a reviewer until a seat is on it,
/// so a reviewer that is only reserved keeps the sweep off (the direction check
/// of T-424). A lane that is "handed in, waits for a reviewer" is not counted
/// by [`working_lanes`], so the sweep reads this count too.
pub(crate) fn hand_ins_waiting(store: &mut Store, project: &str) -> GearResult<usize> {
    store.read(|tx| {
        let seats = tx.seats_of_project(project)?;
        let mut waiting = 0;
        for task in tx.tasks_of_project(project)? {
            if task.state != TaskState::Verifying {
                continue;
            }
            let Some(attempt) = tx.attempts_of_task(project, &task.id)?.into_iter().last() else {
                continue;
            };
            // The lane handed its result in: the attempt is `Submitted` with a
            // candidate to review.
            if attempt.state != AttemptState::Submitted || attempt.candidate.is_none() {
                continue;
            }
            // Its verdict is in: the review is done, it waits for its
            // settlement, not for a reviewer.
            if tx
                .get_review_verdict(project, &task.id, attempt.n)?
                .is_some()
            {
                continue;
            }
            // A reviewer that works on it now is not waited for.
            let reviewing = seats.iter().any(|seat| {
                seat.role == SeatRole::Temp
                    && seat.state == SeatState::Active
                    && seat.task_id.as_deref() == Some(task.id.as_str())
            });
            if !reviewing {
                waiting += 1;
            }
        }
        Ok(waiting)
    })
}

/// The number of lane seats that work on a task now (design §3.6's W): a
/// lane with an attempt in `Started`. A lane that waits, that hands in or
/// that is idle does not count: no review of its work is coming.
fn working_lanes(store: &mut Store, project: &str) -> GearResult<i64> {
    store.read(|tx| {
        let mut working = 0;
        for seat in tx.seats_of_project(project)? {
            if seat.role != SeatRole::Lane {
                continue;
            }
            let attempts = tx.open_attempts_of_seat(&seat.id)?;
            if attempts
                .iter()
                .any(|attempt| attempt.state == AttemptState::Started)
            {
                working += 1;
            }
        }
        Ok(working)
    })
}

/// Cancel the start of a reviewer whose job is gone (design §3.6, B03-05):
/// the ops of the seat that are still live are voided, its pane is closed, its
/// binding ends and the seat is free.
///
/// The transition `Starting → Released` is not in the model's table yet (§3.6
/// is new): the captain's own `- release <reviewer>` states its transition
/// the same way (`gear-app/src/plan.rs`).
fn cancel_start(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    seat: &SeatRow,
    now: Ts,
) -> Result<bool, String> {
    // 1. nothing goes to a reviewer that has no job: the ops of the seat that
    //    are still live for that job are voided (the captain's decision of
    //    M-2603: the `Intended` and the `Submitted` ones — an op in flight
    //    ends on its own).
    let job = store
        .read(|tx| tx.get_meta(&format!("engine.review_pending.{}", seat.id)))
        .map_err(|e| e.detail)?
        .filter(|s| !s.is_empty())
        .or_else(|| seat.task_id.clone());
    let live = store
        .read(|tx| tx.slot_ops(&seat.id))
        .map_err(|e| e.detail)?;
    for op in live {
        if !matches!(op.state, OpState::Intended | OpState::Submitted) {
            continue;
        }
        if op.task.as_deref() != job.as_deref() {
            continue;
        }
        store
            .write(|tx| {
                tx.set_op_state(
                    project,
                    &op.id,
                    OpState::Void,
                    Some("the review it was started for is gone"),
                    now,
                )
            })
            .map_err(|e| e.detail)?;
    }

    // 2. the pane goes: the agent that was starting has nothing to do.
    if let Some(pane) = bound_pane(store, seat)?.as_deref() {
        match crate::panes::close_seat_pane(store, herdr, pane, &seat.id).map_err(|e| e.detail)? {
            Outcome::Ok(()) => {}
            Outcome::Refused { code, .. } if code == "pane_not_found" => {}
            Outcome::Refused { code, message } => {
                return Err(format!("pane_close: refused ({code}): {message}"))
            }
            Outcome::Uncertain { reason } => return Err(format!("pane_close: {reason}")),
        }
    }

    // 3. the seat is free: its binding ends with the start, and it waits for
    //    the next review as a free seat.
    store
        .write(|tx| {
            if let Some(binding) = tx.get_binding(&seat.id, seat.generation)? {
                if binding.status != BindingStatus::Void {
                    tx.set_binding_status(&seat.id, seat.generation, BindingStatus::Void)?;
                }
            }
            tx.set_meta(&format!("engine.review_pending.{}", seat.id), "")?;
            // Starting → Released (design §3.6, B03-05).
            require_transition(
                SeatState::can_transition(SeatRole::Temp, SeatState::Starting, SeatState::Released),
                "seat",
                SeatState::Starting.as_str(),
                SeatState::Released.as_str(),
            )?;
            tx.clear_seat_task(&seat.id)?;
            tx.set_seat_state(
                &seat.id,
                SeatState::Released,
                Some("the review it was started for is gone"),
                now,
            )
        })
        .map_err(|e| e.detail)?;
    Ok(true)
}

/// Whether the reviewer still has work: its task is `Verifying`, its attempt is
/// the one the reviewer was started for, that attempt is `Submitted`, and the
/// reviewer has not handed in its verdict yet.
fn under_review(store: &mut Store, project: &str, seat: &SeatRow, task: &str) -> GearResult<bool> {
    store.read(|tx| {
        let Some(row) = tx.get_task(project, task)? else {
            return Ok(false);
        };
        if let Some(attempt) = tx.attempts_of_task(project, task)?.into_iter().last() {
            let key = format!("engine.direction.{project}.{task}.{}", attempt.n);
            let direction = tx
                .get_meta(&key)?
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
            // T-590: a feature member's light stage check runs on the attempt
            // that was accepted without a blocking review, so its seat keeps
            // its job while the job runs — not only while the attempt is
            // Started or Submitted.
            let stage = tx.stage_check(project, task, attempt.n)?.is_some();
            if (matches!(
                attempt.state,
                AttemptState::Started | AttemptState::Submitted
            ) || stage)
                && direction.is_some_and(|job| {
                    job["seat"] == seat.id
                        && (job["state"] == "starting"
                            || (job["state"] == "running" && job["generation"] == seat.generation))
                })
            {
                return Ok(true);
            }
        }
        if row.state != TaskState::Verifying {
            return Ok(false);
        }
        let Some(latest) = tx.attempts_of_task(project, task)?.into_iter().last() else {
            return Ok(false);
        };
        if latest.state != AttemptState::Submitted {
            return Ok(false);
        }
        // A newer attempt handed in means this reviewer read an older one.
        let pending = tx
            .get_meta(&format!("engine.review_pending.{}", seat.id))?
            .filter(|value| !value.is_empty());
        if pending.as_deref() != Some(task) && seat.task_id.as_deref() == Some(task) {
            if let Some(job) = tx.last_op(&seat.id, OpKind::Deliver)? {
                if job.task.as_deref() == Some(task) && job.attempt != Some(latest.n) {
                    return Ok(false);
                }
            }
        }
        // Its verdict is in: the reviewer's job is done, whoever settles it
        // and whenever (L-58) — the slot is not held for the settlement.
        if tx.get_review_verdict(project, task, latest.n)?.is_some() {
            return Ok(false);
        }
        Ok(true)
    })
}

/// Whether a `Starting` reviewer's start has failed (T-418): its binding is
/// still `Pending` and older than [`START_FAILED_S`], and its pane holds no
/// agent — the start never took. `Some((pane, last line))` = it has, and the
/// release names the pane and its last line to the captain.
///
/// A pane that cannot be read is an observation failure, not an absence
/// (design/08, T-264): `Err` keeps the seat, and so does an agent that is
/// there (the start is slow, not failed).
fn failed_start(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
    now: Ts,
) -> GearResult<Option<(String, String)>> {
    let binding = store.read(|tx| tx.get_binding(&seat.id, seat.generation))?;
    let Some(binding) = binding.filter(|binding| binding.status == BindingStatus::Pending) else {
        return Ok(None);
    };
    if now - binding.created <= START_FAILED_S {
        return Ok(None);
    }
    match herdr.agent_get(&binding.pane_id) {
        Ok(None) => {}
        Ok(Some(_)) | Err(_) => return Ok(None),
    }
    // The pane is read before it is closed: the captain is told what its CLI
    // said. A tail that cannot be read names nothing rather than keeping the
    // seat.
    let tail = herdr.read_tail(&binding.pane_id, 16).unwrap_or_default();
    let last_line = tail
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string();
    Ok(Some((binding.pane_id, last_line)))
}

/// Tell the captain that a reviewer was released because its start failed
/// (T-418): the seat and the last line of its pane say what to look at. One
/// message per release — the seat is `Released`, so the rule cannot fire again
/// for it.
fn tell_start_failed(
    store: &mut Store,
    project: &str,
    seat: &SeatRow,
    pane: &str,
    last_line: &str,
    now: Ts,
) -> GearResult<()> {
    let Some(captain) = store.read(|tx| tx.captain_of(project))? else {
        return Ok(());
    };
    let line = if last_line.is_empty() {
        "(nothing on its screen)"
    } else {
        last_line
    };
    let task = seat.task_id.clone();
    store.write(|tx| {
        tx.insert_message(&gear_store::NewMessage {
            meta: None,
            project: project.to_string(),
            thread: format!("review:start-failed:{}", seat.id),
            task,
            attempt: None,
            sender: "engine".to_string(),
            sender_gen: 0,
            recipient: captain.id.clone(),
            kind: gear_model::MsgKind::System,
            urgent: false,
            body: format!(
                "reviewer {} ({}) was released: its start failed. The last line of its pane {pane}: {line}",
                seat.name, seat.id
            ),
            reply_to: None,
            needs_ack: false,
            state: gear_model::MsgState::Info,
            created: now,
        })
    })?;
    Ok(())
}

/// Release one reviewer. `Ok(false)` = nothing to do (it is waiting for its
/// worktree to go), `Err` = the step failed and a human should look.
///
/// `task` is the job the seat held, if any: a standby reviewer has none.
/// `caller` is the step that asked for the release (`verdict`, `job-gone`,
/// `agent-gone`, `idle-standby`, `checkout`, `repo`, `model`, `captain`): it
/// goes into the engine-log line of every release (T-398).
pub(crate) fn release_one(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    seat: &SeatRow,
    task: Option<&str>,
    now: Ts,
    caller: &str,
) -> Result<bool, String> {
    release_seat(store, herdr, project, seat, task, now, caller, false)
}

/// The release of a `Standby` reviewer whose agent is gone (T-399): the review
/// it was started for ends with it, so the reservation is cleared in the same
/// write as the seat's transition (see `release_seat`).
fn release_one_ending_its_review(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    seat: &SeatRow,
    now: Ts,
    caller: &str,
) -> Result<bool, String> {
    release_seat(store, herdr, project, seat, None, now, caller, true)
}

/// The steps of one release, shared by `release_one` and the release that ends
/// the seat's review with it (`ending_its_review`).
fn release_seat(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    seat: &SeatRow,
    task: Option<&str>,
    now: Ts,
    caller: &str,
    ending_its_review: bool,
) -> Result<bool, String> {
    let pane = binding_pane(store, seat)?;

    // T-418: a reviewer whose start failed is released as a cancelled start is
    // (design §3.6, B03-05): its pane holds no agent, so closing it ends the
    // shell the start left behind, and its binding, its task and the review it
    // was started for end in one write — a seat left with its reservation
    // behind would be started again on itself (T-399). `release_finished_reviews`
    // decides *when* a start has failed; here it pays out.
    if seat.state == SeatState::Starting {
        if let Some(pane) = bound_pane(store, seat)?.as_deref() {
            // A pane that is already gone is fine; a refused close does not
            // keep the seat (T-264).
            match crate::panes::close_seat_pane(store, herdr, pane, &seat.id)
                .map_err(|e| e.detail)?
            {
                Outcome::Ok(()) | Outcome::Refused { .. } | Outcome::Uncertain { .. } => {}
            }
        }
        let reason = "its start failed";
        store
            .write(|tx| {
                if let Some(binding) = tx.get_binding(&seat.id, seat.generation)? {
                    if binding.status != BindingStatus::Void {
                        tx.set_binding_status(&seat.id, seat.generation, BindingStatus::Void)?;
                    }
                }
                tx.clear_seat_task(&seat.id)?;
                tx.set_meta(&format!("engine.review_pending.{}", seat.id), "")?;
                require_transition(
                    SeatState::can_transition(SeatRole::Temp, seat.state, SeatState::Released),
                    "seat",
                    seat.state.as_str(),
                    SeatState::Released.as_str(),
                )?;
                tx.set_seat_state(&seat.id, SeatState::Released, Some(reason), now)
            })
            .map_err(|e| e.detail)?;
        // T-413: the seat's scratch directory goes with it.
        remove_scratch(store, project, seat);
        log_release(release_line(seat, seat.state, reason, caller));
        return Ok(true);
    }

    // 1. the agent leaves, once: its pane is closed. Exit keys differ per
    //    agent and fail quietly (codex needs two ctrl+c, grok only `/exit`,
    //    L-63); closing the pane ends any agent. The worktree stays — the next
    //    job reopens it. A pane already gone is fine.
    //
    //    A standby reviewer is released the same way (design §3.6): it is
    //    idle, its agent alive, and the rule that releases it closes its pane
    //    like any other release.
    if matches!(seat.state, SeatState::Active | SeatState::Standby) {
        if let Some(pane) = pane.as_deref() {
            // A finished reviewer's pane is always closed (herdr `pane_close`),
            // grok included: a reviewer lives for one job, there is no session
            // to resume, and a closed pane cannot leave a stuck slot.
            match crate::panes::close_seat_pane(store, herdr, pane, &seat.id)
                .map_err(|e| e.detail)?
            {
                Outcome::Ok(()) => {}
                Outcome::Refused { code, .. } if code == "pane_not_found" => {}
                Outcome::Refused { code, message } => {
                    return Err(format!("pane_close: refused ({code}): {message}"))
                }
                Outcome::Uncertain { reason } => return Err(format!("pane_close: {reason}")),
            }
        }
        let reason = match task {
            Some(_) => REVIEW_DONE,
            None => IDLE_REVIEWER_RELEASED,
        };
        // The transition the seat makes on its way out (design §3.6): the
        // model knows it.
        require_transition(
            SeatState::can_transition(SeatRole::Temp, seat.state, SeatState::Releasing),
            "seat",
            seat.state.as_str(),
            SeatState::Releasing.as_str(),
        )
        .map_err(|e| e.detail)?;
        store
            .write(|tx| {
                tx.clear_seat_task(&seat.id)?;
                // T-399: a review that ends with its seat is cleared in the
                // same write as the transition — never in a write of its own,
                // which a refused `pane_close` above would leave behind as a
                // seat holding its slot with its reservation already gone.
                // With the key gone, `start_reviews` starts that review again
                // on a free seat. A seat released with its agent alive keeps
                // its reservation: it is released to move, and the next job on
                // it is the very review it waits for.
                if ending_its_review {
                    tx.set_meta(&format!("engine.review_pending.{}", seat.id), "")?;
                }
                tx.set_seat_state(&seat.id, SeatState::Releasing, Some(reason), now)
            })
            .map_err(|e| e.detail)?;
        // T-398: the release is in the engine log with the step that asked for
        // it and why.
        log_release(release_line(seat, seat.state, reason, caller));
        return Ok(false);
    }

    // 2. the old agent has to be *gone* before the seat is free: an exit key
    //    is accepted long before the process leaves, and a seat that is freed
    //    too early hands its pane — and its worktree — to the next job while
    //    the old reviewer is still running in it (F5 of the T-18 review).
    //    An observation failure is not an absence (design/08): the seat stays
    //    `Releasing` and the next tick looks again.
    if let Some(pane) = pane.as_deref() {
        match herdr.agent_get(pane) {
            Ok(None) => {
                // The pane is a shell again: the seat is free.
            }
            Ok(Some(_)) => {
                // The old reviewer is still there (its exit was lost, or an
                // older engine sent exit keys it ignored): close its pane
                // again; the next tick looks once more.
                if let Outcome::Refused { code, message } =
                    crate::panes::close_seat_pane(store, herdr, pane, &seat.id)
                        .map_err(|e| e.detail)?
                {
                    if code != "pane_not_found" {
                        return Err(format!("pane_close: refused ({code}): {message}"));
                    }
                }
                return Ok(false);
            }
            Err(error) => {
                // The pane could not be looked at: never call that "gone". The
                // seat stays on its way out and the next tick looks again.
                let _ = store.write(|tx| {
                    tx.set_seat_state(
                        &seat.id,
                        SeatState::Releasing,
                        Some(&format!("agent_get failed: {}", error.0)),
                        now,
                    )
                });
                return Ok(false);
            }
        }
    }

    // 3. the seat is free again. Its worktree and its build cache stay: the
    //    next job on this seat reopens them (conventions 17 §8a), so a review
    //    never builds the workspace from nothing and a release removes nothing.
    //    The closed pane's binding ends here, so the next job opens a new pane.
    let reason = match task {
        Some(task) => format!("review of {task} done"),
        // A seat that arrives Releasing keeps why it was released
        // (its agent died mid-review, the captain released it…).
        None if seat.state == SeatState::Releasing => seat
            .state_reason
            .clone()
            .unwrap_or_else(|| IDLE_REVIEWER_RELEASED.to_string()),
        None => IDLE_REVIEWER_RELEASED.to_string(),
    };
    store
        .write(|tx| {
            if let Some(binding) = tx.get_binding(&seat.id, seat.generation)? {
                if binding.status != BindingStatus::Void {
                    tx.set_binding_status(&seat.id, seat.generation, BindingStatus::Void)?;
                }
            }
            tx.clear_seat_task(&seat.id)?;
            tx.set_seat_state(&seat.id, SeatState::Released, Some(&reason), now)
        })
        .map_err(|e| e.detail)?;
    // T-398: a seat another step put on its way out (the captain, a lowered
    // quota, an agent that died mid-review) says so here, in the line of the
    // step that frees it; a seat this function released logged its release
    // where it was decided.
    if !matches!(
        seat.state_reason.as_deref(),
        Some(REVIEW_DONE) | Some(IDLE_REVIEWER_RELEASED)
    ) {
        log_release(release_line(seat, seat.state, &reason, caller));
    }
    // T-413: the seat's scratch directory goes with it; the worktree and its
    // build cache stay.
    remove_scratch(store, project, seat);
    Ok(true)
}

/// T-413: a released seat takes its scratch directory with it: the next job on
/// the seat — or the lane's next start — makes a fresh one. Only temp files go;
/// the worktree and its build cache stay (17 §8a). A directory that is not
/// there, or cannot be removed, is left as it is: a scratch directory never
/// decides whether a seat is free.
fn remove_scratch(store: &mut Store, project: &str, seat: &SeatRow) {
    let Ok(conventions) = gear_app::config::conventions_or_default(store, project) else {
        return;
    };
    let worktree = store
        .read(|tx| tx.get_meta(&crate::onboard::worktree_path_key(&seat.id)))
        .ok()
        .flatten()
        .filter(|path| !path.is_empty());
    let Some(scratch) =
        crate::onboard::scratch_dir(&conventions, project, &seat.name, worktree.as_deref())
    else {
        return;
    };
    let _ = std::fs::remove_dir_all(&scratch);
}

/// `- restart <reviewer>` (T-630): exit the reviewer's agent and start it
/// again in the same pane and worktree, its seat and generation kept — the way
/// a captain picks up a fixed account or a changed environment without losing
/// the seat.
///
/// The plan's apply writes `engine.restart-request.<seat>` (T-709); this step
/// carries it out
/// across ticks, because an agent takes a moment to leave its pane. A working
/// reviewer waits: the flag stays until its verdict put the seat back in
/// `Standby` with no job, so the review in flight is never cut off.
pub fn restart_reviewers(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, gear_herdr::Profile>,
    project: &str,
    now: Ts,
) -> GearResult<Vec<String>> {
    let mut restarted = Vec::new();
    let seats = store.read(|tx| tx.seats_of_project(project))?;
    for seat in seats {
        if seat.role != SeatRole::Temp {
            continue;
        }
        let flag = store
            .read(|tx| tx.get_meta(&restart_key(&seat.id)))?
            .filter(|value| !value.is_empty());
        if flag.is_none() {
            continue;
        }
        // A working reviewer restarts right after its verdict. One whose
        // agent is not working (stopped at a quota line, gone, waiting at a
        // prompt) gives no verdict: it is let go now, and the engine starts
        // its review again on a reviewer from the review chain (spider M1.1:
        // a quota-dead codex held a review while the restart waited).
        if seat.state == SeatState::Active && seat.task_id.is_some() {
            if stop_stuck_reviewer(store, herdr, profiles, &seat, now)? {
                restarted.push(seat.id.clone());
            }
            continue;
        }
        if seat.state != SeatState::Standby {
            continue;
        }
        let pending = store
            .read(|tx| tx.get_meta(&crate::review::pending_review_key(&seat.id)))?
            .filter(|task| !task.is_empty());
        if pending.is_some() {
            continue;
        }
        if restart_one(store, herdr, cfg, profiles, &seat, now)? {
            restarted.push(seat.id.clone());
        }
    }
    Ok(restarted)
}

/// A working reviewer the captain restarts whose agent is not working: its
/// agent exits, then the seat is let go with its review, which the engine
/// starts again. `true` once the seat is let go. A reviewer at work keeps the
/// request until its verdict.
fn stop_stuck_reviewer(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    profiles: &std::collections::BTreeMap<String, gear_herdr::Profile>,
    seat: &SeatRow,
    now: Ts,
) -> GearResult<bool> {
    let pane = binding_pane(store, seat)
        .map_err(|detail| gear_model::GearError::new(gear_model::ErrorCode::BadFormat, detail))?;
    let agent = match pane.as_deref() {
        Some(pane) => match herdr.agent_get(pane) {
            Ok(agent) => agent,
            Err(_) => return Ok(false),
        },
        None => None,
    };
    if let Some(agent) = agent {
        if agent.agent_status == gear_herdr::AgentStatus::Working {
            return Ok(false);
        }
        // The profile's own goodbye; the next tick finds the pane a shell.
        if let (Some(pane), Some(profile)) = (pane.as_deref(), profiles.get(&seat.profile)) {
            if let Some(command) = profile.exit_command.as_deref() {
                if let Some(name) = crate::names::live_name(herdr, pane) {
                    let _ = herdr.prompt(&name, command);
                }
            } else if !profile.exit_keys.is_empty() {
                let _ = herdr.send_keys(pane, &profile.exit_keys);
            }
        }
        return Ok(false);
    }
    store.write(|tx| {
        tx.clear_seat_task(&seat.id)?;
        tx.set_seat_state(
            &seat.id,
            SeatState::Releasing,
            Some("restarted by the captain mid-review: its agent was not working; the review starts again"),
            now,
        )?;
        tx.set_meta(&restart_key(&seat.id), "")?;
        tx.set_meta(&restart_phase_key(&seat.id), "")
    })?;
    Ok(true)
}

/// The key the plan's `- restart <reviewer>` writes (T-709): the seat whose
/// agent is to be exited and started again.
fn restart_key(seat: &str) -> String {
    format!("engine.restart-request.{seat}")
}

/// The phase of a restart across ticks: `exit` (the goodbye went out, the
/// agent must be gone) or `start` (the pane is a shell again).
fn restart_phase_key(seat: &str) -> String {
    format!("engine.restart_phase.{seat}")
}

/// One reviewer's restart, one tick at a time. `true` when the new agent is up.
fn restart_one(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, gear_herdr::Profile>,
    seat: &SeatRow,
    now: Ts,
) -> GearResult<bool> {
    let pane = binding_pane(store, seat)
        .map_err(|detail| gear_model::GearError::new(gear_model::ErrorCode::BadFormat, detail))?;
    let Some(pane) = pane else {
        // No pane to restart in: the request goes, the seat stays as it is.
        store.write(|tx| tx.set_meta(&restart_key(&seat.id), ""))?;
        return Ok(false);
    };
    let phase = store
        .read(|tx| tx.get_meta(&restart_phase_key(&seat.id)))?
        .unwrap_or_default();
    match phase.as_str() {
        "exit" => match herdr.agent_get(&pane) {
            Ok(None) => {
                store.write(|tx| tx.set_meta(&restart_phase_key(&seat.id), "start"))?;
                Ok(false)
            }
            Ok(Some(_)) | Err(_) => Ok(false),
        },
        "start" => start_again(store, herdr, cfg, profiles, seat, &pane, now),
        _ => {
            // The agent goes first: the profile's own goodbye, aimed at its
            // name (a pane whose agent is gone is a shell).
            match herdr.agent_get(&pane) {
                Ok(None) => {
                    store.write(|tx| tx.set_meta(&restart_phase_key(&seat.id), "start"))?;
                    Ok(false)
                }
                Ok(Some(_)) => {
                    let profile = profiles.get(&seat.profile);
                    crate::names::ensure(herdr, &pane, &crate::names::desired(seat));
                    if let Some(profile) = profile {
                        if let Some(command) = profile.exit_command.as_deref() {
                            if let Some(name) = crate::names::live_name(herdr, &pane) {
                                let _ = herdr.prompt(&name, command);
                            }
                        } else if !profile.exit_keys.is_empty() {
                            let _ = herdr.send_keys(&pane, &profile.exit_keys);
                        }
                    }
                    store.write(|tx| tx.set_meta(&restart_phase_key(&seat.id), "exit"))?;
                    Ok(false)
                }
                Err(_) => Ok(false),
            }
        }
    }
}

/// Start the reviewer's agent again in its pane, on the model and CLI it was
/// started with (T-630). The seat and its generation stay: the binding, the
/// environment and the recorded start are the same, so the next review finds
/// the seat as it was.
fn start_again(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, gear_herdr::Profile>,
    seat: &SeatRow,
    pane: &str,
    now: Ts,
) -> GearResult<bool> {
    // The CLI, the model and the chain entry's arguments the seat was started
    // with (T-35): a restart keeps them.
    let (cli, model, entry_args) = match recorded_review_entry(store, seat)? {
        Some(entry) => entry,
        None => (seat.profile.clone(), String::new(), Vec::new()),
    };
    let selected = profiles
        .get(&seat.profile)
        .filter(|profile| profile.kind == cli)
        .map(|profile| (seat.profile.as_str(), profile))
        .or_else(|| crate::restart::profile_for_kind(profiles, &cli));
    let Some((profile_name, profile)) = selected else {
        return needs_check(
            store,
            seat,
            &format!("no profile drives the CLI {cli:?}"),
            now,
        );
    };
    if !profile.verified {
        return needs_check(
            store,
            seat,
            &format!("the profile {profile_name:?} is not verified"),
            now,
        );
    }
    let Some(path) = store
        .read(|tx| tx.get_meta(&crate::onboard::worktree_path_key(&seat.id)))?
        .filter(|path| !path.is_empty())
    else {
        return needs_check(store, seat, "the seat's worktree path is unknown", now);
    };
    let mut args = profile.unattended_args.clone();
    args.extend(crate::rules::arguments(
        store,
        &seat.project,
        seat.role,
        &seat.name,
        &cfg.db_path,
        profile,
        false,
    )?);
    if !model.is_empty() {
        if let Some(model_args) = crate::model::start_args(&cli, &model, &entry_args) {
            args.extend(model_args);
        }
    }
    if let Err(reason) = crate::trust::trust_worktree(&cli, &path, now) {
        return needs_check(store, seat, &format!("trust: {reason}"), now);
    }
    let args = gear_herdr::render_args(&args, &path);
    let label = crate::names::desired(seat);
    match herdr.agent_start(&label, &cli, pane, &args) {
        Outcome::Ok(_) => {
            store.write(|tx| {
                tx.set_meta(&restart_key(&seat.id), "")?;
                tx.set_meta(&restart_phase_key(&seat.id), "")
            })?;
            Ok(true)
        }
        // The shell is still busy, or the old agent's name is not free yet:
        // the next tick tries again.
        Outcome::Refused { code, .. } if code == "agent_pane_busy" => Ok(false),
        Outcome::Refused { code, .. } if code == "agent_name_taken" => Ok(false),
        Outcome::Refused { code, message } => {
            let tail = herdr.read_tail(pane, 16).unwrap_or_default();
            let reason = match crate::start::cli_missing(&tail, &cli) {
                Some(line) => crate::start::cli_missing_text(&cli, &line),
                None => format!("agent_start refused ({code}): {message}"),
            };
            needs_check(store, seat, &reason, now)
        }
        Outcome::Uncertain { reason } => {
            // The agent may be up: the next tick's `agent_get` decides, and a
            // start is only sent again if the pane is still empty.
            let _ = reason;
            Ok(false)
        }
    }
}

/// The CLI, model and chain arguments recorded for the seat's last start
/// (`engine.review_model_entry.<seat>`).
fn recorded_review_entry(
    store: &mut Store,
    seat: &SeatRow,
) -> GearResult<Option<(String, String, Vec<String>)>> {
    let Some(raw) = store.read(|tx| tx.get_meta(&crate::review::review_model_key(&seat.id)))?
    else {
        return Ok(None);
    };
    let Ok(record) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(None);
    };
    let Some(cli) = record.get("cli").and_then(|value| value.as_str()) else {
        return Ok(None);
    };
    let model = record
        .get("model")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    let args = record
        .get("args")
        .and_then(|value| value.as_array())
        .map(|args| {
            args.iter()
                .filter_map(|arg| arg.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(Some((cli.to_string(), model, args)))
}

/// Park the seat for a human: the restart could not go on, and the flag goes
/// so the engine does not try again every tick.
fn needs_check(store: &mut Store, seat: &SeatRow, reason: &str, now: Ts) -> GearResult<bool> {
    store.write(|tx| {
        tx.set_meta(&restart_key(&seat.id), "")?;
        tx.set_meta(&restart_phase_key(&seat.id), "")?;
        require_transition(
            SeatState::can_transition(SeatRole::Temp, seat.state, SeatState::NeedsCheck),
            "seat",
            seat.state.as_str(),
            SeatState::NeedsCheck.as_str(),
        )?;
        tx.set_seat_state(&seat.id, SeatState::NeedsCheck, Some(reason), now)
    })?;
    Ok(false)
}

/// Release the reviewer seats that run **no reviewer** (B02-04).
///
/// A temp seat that is parked (`Unknown`) and holds no live agent — its
/// binding ended, or its pane is empty — runs nothing, but it holds a temp
/// slot for ever: a parked seat is never retried (design/10), so no review
/// can start and the count of temps in use grows past the quota (the trial
/// saw `temps 4/2` with no reviewer running). Such a seat is released here:
/// the slot is free and the next job takes it.
///
/// A seat whose agent still runs is left alone: that is a reviewer a human has
/// to look at, not a dead seat. A pane that cannot be read is not an absence
/// (design/08): such a seat keeps its slot.
pub fn release_dead_temps(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    now: Ts,
) -> GearResult<Vec<String>> {
    let mut released = Vec::new();
    let seats = store.read(|tx| tx.seats_of_project(project))?;
    for seat in seats {
        // Only a parked reviewer, or one parked in NeedsCheck with no job
        // (T-259): a seat that is up, starting or on its way out runs (or is
        // about to run) a review. A NeedsCheck seat is a human's to look at,
        // but one that holds no task and whose agent is gone has no reviewer
        // for a human to find — it keeps a temp slot for ever.
        if seat.role != SeatRole::Temp {
            continue;
        }
        let dead = match seat.state {
            SeatState::Unknown => true,
            SeatState::NeedsCheck => seat.task_id.is_none(),
            _ => false,
        };
        if !dead {
            continue;
        }
        if runs_a_reviewer(store, herdr, &seat)? {
            continue;
        }
        release_dead(store, herdr, &seat, now)?;
        released.push(seat.id.clone());
    }
    Ok(released)
}

/// Whether the seat's reviewer is still there: its binding ended (nothing runs
/// in it), or its pane still holds an agent. A pane that cannot be read is an
/// observation failure, not an absence: the seat keeps its slot.
pub(crate) fn runs_a_reviewer(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
) -> GearResult<bool> {
    let binding = store.read(|tx| tx.get_binding(&seat.id, seat.generation))?;
    let Some(binding) = binding else {
        return Ok(false);
    };
    if binding.status == BindingStatus::Void {
        return Ok(false);
    }
    match herdr.agent_get(&binding.pane_id) {
        Ok(None) => Ok(false),
        Ok(Some(_)) => Ok(true),
        Err(_) => Ok(true),
    }
}

/// Free a dead reviewer: its binding ends, its pane is closed and the seat is
/// `Released` — the state that holds no temp slot (design/10). Its worktree
/// stays: the next job on this seat reopens it (17 §8a).
fn release_dead(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
    now: Ts,
) -> GearResult<()> {
    let pane = store
        .read(|tx| tx.get_binding(&seat.id, seat.generation))?
        .map(|binding| binding.pane_id);
    if let Some(pane) = pane.as_deref() {
        // The pane holds no agent (that is why the seat is dead): closing it
        // ends the shell the seat leaves behind. A pane that is already gone
        // is fine; a refused close does not keep the seat alive.
        match crate::panes::close_seat_pane(store, herdr, pane, &seat.id)? {
            Outcome::Ok(()) => {}
            Outcome::Refused { .. } | Outcome::Uncertain { .. } => {}
        }
    }
    store.write(|tx| {
        if let Some(binding) = tx.get_binding(&seat.id, seat.generation)? {
            if binding.status != BindingStatus::Void {
                tx.set_binding_status(&seat.id, seat.generation, BindingStatus::Void)?;
            }
        }
        require_transition(
            SeatState::can_transition(SeatRole::Temp, seat.state, SeatState::Released),
            "seat",
            seat.state.as_str(),
            SeatState::Released.as_str(),
        )?;
        tx.set_seat_state(
            &seat.id,
            SeatState::Released,
            Some("no reviewer runs in it"),
            now,
        )
    })
}

/// Finish the retirement of a lane (design/10, plan T-65).
///
/// A `Retiring` lane whose work is at a safe point — every open attempt handed
/// in, nothing in progress, its agent idle or already gone — says goodbye to
/// its agent (the profile's `exit_command`, else its `exit_keys`), closes its
/// pane and becomes `Retired`, in that order and once. A lane still working
/// (an attempt that is not handed in, or an agent mid-turn) is finished after
/// its current hand-in.
///
/// The worktree is kept: its build cache is the lane's, and the design removes
/// it only when the lane's results are all merged (design/10), which is not
/// this step.
pub fn retire_finished_lanes(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    observed: &[crate::observe::SeatObs],
    profiles: &std::collections::BTreeMap<String, gear_herdr::Profile>,
    now: Ts,
) -> GearResult<Vec<String>> {
    let mut retired = Vec::new();
    let seats = store.read(|tx| tx.seats_of_project(project))?;
    for seat in seats {
        if seat.role != SeatRole::Lane || seat.state != SeatState::Retiring {
            continue;
        }
        // Busy: an attempt that is not handed in finishes first; a hand-in is
        // the lane's safe point (design/10: submitted ones continue through
        // acceptance without the lane).
        let open = store.read(|tx| tx.open_attempts_of_seat(&seat.id))?;
        if !open
            .iter()
            .all(|attempt| attempt.state == AttemptState::Submitted)
        {
            continue;
        }
        // A lane mid-turn is not cut off; one whose agent is already gone has
        // nothing left to say goodbye to.
        let settled = observed
            .iter()
            .find(|obs| obs.seat.id == seat.id)
            .map(|obs| obs.idle || matches!(obs.presence, crate::observe::Presence::Missing))
            .unwrap_or(false);
        if !settled {
            continue;
        }
        if let Err(_reason) = retire_one(store, herdr, &seat, profiles, now) {
            continue;
        }
        retired.push(seat.id.clone());
    }
    Ok(retired)
}

/// Take one lane out: exit, close its pane, Retired.
fn retire_one(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
    profiles: &std::collections::BTreeMap<String, gear_herdr::Profile>,
    now: Ts,
) -> Result<(), String> {
    let pane = binding_pane(store, seat)?;

    // 1. the agent leaves: the profile's own goodbye (a command for the CLIs
    //    whose exit is a slash command, keys for the others). A pane that is
    //    already gone is fine. T-134: an unnamed agent refuses a prompt, so it
    //    carries its seat name first.
    if let Some(pane) = pane.as_deref() {
        crate::names::ensure(herdr, pane, &crate::names::desired(seat));
        if let Some(profile) = profiles.get(&seat.profile) {
            if let Some(command) = profile.exit_command.as_deref() {
                // Design §10.1: the command goes to the agent's name, never to
                // the pane id — a pane whose agent is gone is a shell.
                if let Some(name) = crate::names::live_name(herdr, pane) {
                    let _ = herdr.prompt(&name, command);
                }
            } else if !profile.exit_keys.is_empty() {
                let _ = herdr.send_keys(pane, &profile.exit_keys);
            }
        }

        // 2. the pane goes: a closed pane ends any agent that ignored its exit.
        match crate::panes::close_seat_pane(store, herdr, pane, &seat.id).map_err(|e| e.detail)? {
            Outcome::Ok(()) => {}
            Outcome::Refused { code, .. } if code == "pane_not_found" => {}
            Outcome::Refused { code, message } => {
                return Err(format!("pane_close: refused ({code}): {message}"))
            }
            Outcome::Uncertain { reason } => return Err(format!("pane_close: {reason}")),
        }
    }

    // 3. the seat is stayed: its binding ends with it, so a later re-register
    //    opens a fresh pane (the seat's worktree and cache stay on disk).
    store
        .write(|tx| {
            if let Some(binding) = tx.get_binding(&seat.id, seat.generation)? {
                if binding.status != BindingStatus::Void {
                    tx.set_binding_status(&seat.id, seat.generation, BindingStatus::Void)?;
                }
            }
            tx.set_seat_state(&seat.id, SeatState::Retired, Some("retired"), now)
        })
        .map_err(|e| e.detail)?;
    // T-413: the lane's scratch directory goes with it, like a released
    // seat's; its worktree and build cache stay.
    remove_scratch(store, &seat.project, seat);
    Ok(())
}

/// The pane of the reviewer's active binding.
fn binding_pane(store: &mut Store, seat: &SeatRow) -> Result<Option<String>, String> {
    let (id, generation) = (seat.id.clone(), seat.generation);
    store
        .read(|tx| {
            Ok(tx
                .get_binding(&id, generation)?
                .filter(|binding| binding.status == BindingStatus::Active)
                .map(|binding| binding.pane_id))
        })
        .map_err(|e| e.detail)
}

/// The pane of the seat's binding, whatever its status: a seat that is still
/// starting has a pending binding, and its pane is the one that has to go.
fn bound_pane(store: &mut Store, seat: &SeatRow) -> Result<Option<String>, String> {
    let (id, generation) = (seat.id.clone(), seat.generation);
    store
        .read(|tx| {
            Ok(tx
                .get_binding(&id, generation)?
                .map(|binding| binding.pane_id))
        })
        .map_err(|e| e.detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gear_herdr::fake::{Call, FakeHerdr};
    use gear_store::{testing, NewOp, ProjectRow, TaskRow};

    const T0: i64 = 1_800_000_000;

    const CONFIG: &str = r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"

[quota]
lanes = 1
temps = 2
# The release tests below use the old immediate release; the idle-time test
# sets its own value.
reviewer_release_idle_min = 0

[captain]
pane = "w9:p1"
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
"#;

    /// A project with one task in `state` and a reviewer bound to it on `pane`.
    fn world(state: TaskState, pane: &str, profile: &str) -> Store {
        let mut store = Store::open_in_memory().unwrap();
        store
            .write(|tx| {
                tx.insert_project(&ProjectRow {
                    id: "p".into(),
                    herdr_session: "sess".into(),
                    config_toml: CONFIG.into(),
                    config_version: 1,
                    quota_lanes: 1,
                    quota_temps: 2,
                    quota_includes_captain: false,
                    plan_version: 0,
                    created: T0,
                })?;
                tx.insert_task(&TaskRow {
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                    project: "p".into(),
                    id: "T-1".into(),
                    rank: 1,
                    state,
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
                testing::seed_temp_seat(tx, "p", "r-1", "T-1", pane, profile, T0)?;
                Ok(())
            })
            .unwrap();
        store
    }

    /// A project with a lane that works on `T-2` (its attempt is `Started`,
    /// so the lane counts for W — design §3.6) and a reviewer seat on `T-1`,
    /// a task that is under review.
    fn world_with_a_working_lane() -> (Store, SeatRow) {
        let mut store = Store::open_in_memory().unwrap();
        let seat = store
            .write(|tx| {
                tx.insert_project(&ProjectRow {
                    id: "p".into(),
                    herdr_session: "sess".into(),
                    config_toml: CONFIG.into(),
                    config_version: 1,
                    quota_lanes: 1,
                    quota_temps: 2,
                    quota_includes_captain: false,
                    plan_version: 0,
                    created: T0,
                })?;
                tx.insert_task(&TaskRow {
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                    project: "p".into(),
                    id: "T-1".into(),
                    rank: 1,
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
                let lane = testing::seed_active_seat(
                    tx,
                    "p",
                    "heat",
                    SeatRole::Lane,
                    "w1:p1",
                    "opencode",
                    T0,
                )?;
                // The lane works: its attempt is `Started` (W = 1).
                gear_app::tasks::start_attempt(tx, "p", "T-2", &lane.id, 1, T0)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-2", 1, T0)?;
                let seat = testing::seed_temp_seat(tx, "p", "r-1", "T-1", "w2:p2", "codex", T0)?;
                Ok(seat)
            })
            .unwrap();
        (store, seat)
    }

    /// The attempt of `T-1` is handed in and judged by `seat`: the reviewer
    /// handed in its verdict.
    fn judge(store: &mut Store, seat: &str) {
        store
            .write(|tx| {
                tx.insert_attempt(&gear_store::AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-1".into(),
                    n: 1,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Submitted,
                    candidate: Some("abc1234".into()),
                    report: None,
                    safe_point: None,
                    started: T0,
                    updated: T0,
                })?;
                tx.insert_review_verdict(&gear_store::ReviewVerdictRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 1,
                    passed: true,
                    findings: "ok".into(),
                    by_seat: seat.into(),
                    created: T0 + 5,
                })
            })
            .unwrap();
    }

    /// Attempt 1 of `task` is handed in and no verdict is in: the task is
    /// under review.
    fn handed_in(store: &mut Store, task: &str) {
        store
            .write(|tx| {
                tx.insert_attempt(&gear_store::AttemptRow {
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
                    candidate: Some("abc1234".into()),
                    report: None,
                    safe_point: None,
                    started: T0,
                    updated: T0,
                })
            })
            .unwrap();
    }

    /// The reviewer works on attempt 2 of `T-1`, and the verdict of attempt 1
    /// is already in: the seat judged the first attempt, the lane reworked,
    /// and the seat reviews the second attempt now.
    fn reviewer_of_the_second_attempt(store: &mut Store, seat: &SeatRow) {
        store
            .write(|tx| {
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
                    started: T0 + 10,
                    updated: T0 + 10,
                })?;
                // The packet of the seat names the attempt it judges now.
                tx.insert_op(&NewOp {
                    project: "p".into(),
                    seat: seat.id.clone(),
                    generation: seat.generation,
                    kind: OpKind::Deliver,
                    task: Some("T-1".into()),
                    attempt: Some(2),
                    ref_msg: None,
                    plan_version: None,
                    payload: serde_json::json!({ "text": "the packet of attempt 2" }),
                    created: T0 + 10,
                })?;
                Ok(())
            })
            .unwrap();
    }

    /// The verdict of attempt 2 of `T-1`, handed in by `seat`.
    fn judge_attempt_two(store: &mut Store, seat: &str) {
        store
            .write(|tx| {
                tx.insert_review_verdict(&gear_store::ReviewVerdictRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 2,
                    passed: true,
                    findings: "ok".into(),
                    by_seat: seat.into(),
                    created: T0 + 20,
                })
            })
            .unwrap();
    }

    /// A project with the lane `heat` on `pane`, the seat in `state`, and one
    /// task `T-1` the lane may work on.
    fn lane_world(pane: &str, state: SeatState) -> (Store, SeatRow) {
        let mut store = Store::open_in_memory().unwrap();
        let seat = store
            .write(|tx| {
                tx.insert_project(&ProjectRow {
                    id: "p".into(),
                    herdr_session: "sess".into(),
                    config_toml: CONFIG.into(),
                    config_version: 1,
                    quota_lanes: 1,
                    quota_temps: 2,
                    quota_includes_captain: false,
                    plan_version: 0,
                    created: T0,
                })?;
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
                let seat = testing::seed_active_seat(
                    tx,
                    "p",
                    "heat",
                    SeatRole::Lane,
                    pane,
                    "opencode",
                    T0,
                )?;
                if state != SeatState::Active {
                    tx.set_seat_state(&seat.id, state, Some("retiring for the test"), T0)?;
                }
                Ok(seat)
            })
            .unwrap();
        (store, seat)
    }

    /// The lane as this tick observed it: up and idle.
    fn idle_obs(seat: &SeatRow) -> Vec<crate::observe::SeatObs> {
        vec![crate::observe::SeatObs {
            seat: seat.clone(),
            presence: crate::observe::Presence::Present,
            status: Some(gear_herdr::AgentStatus::Idle),
            flags: std::collections::BTreeSet::new(),
            idle: true,
            screen: None,
            session: None,
        }]
    }

    fn profiles() -> std::collections::BTreeMap<String, gear_herdr::Profile> {
        let mut profiles = std::collections::BTreeMap::new();
        profiles.insert("opencode".into(), gear_herdr::builtin("opencode").unwrap());
        profiles
    }

    /// T-65: a Retiring lane idle at a safe point says goodbye, its pane is
    /// closed and it becomes Retired — in that order, once.
    #[test]
    fn a_retiring_lane_is_exited_closed_and_retired_in_order() {
        let (mut store, seat) = lane_world("w1:p1", SeatState::Retiring);
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "opencode", gear_herdr::AgentStatus::Idle);

        let retired = retire_finished_lanes(
            &mut store,
            &mut herdr,
            "p",
            &idle_obs(&seat),
            &profiles(),
            T0 + 10,
        )
        .unwrap();

        assert_eq!(retired, vec![seat.id.clone()], "the lane is retired");
        let calls: Vec<&str> = herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::SendKeys { .. } | Call::Prompt { .. } => Some("exit"),
                Call::PaneClose { .. } => Some("close"),
                _ => None,
            })
            .collect();
        assert_eq!(calls, vec!["exit", "close"], "exit, then the closed pane");
        assert_eq!(
            store
                .read(|tx| tx.get_seat(&seat.id))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Retired
        );
        // Once: the next tick has nothing left to do.
        let before = herdr.calls.len();
        assert!(retire_finished_lanes(
            &mut store,
            &mut herdr,
            "p",
            &idle_obs(&seat),
            &profiles(),
            T0 + 20
        )
        .unwrap()
        .is_empty());
        assert_eq!(herdr.calls.len(), before, "no second exit or close");
    }

    /// T-65: a lane still working is finished after its current hand-in.
    #[test]
    fn a_retiring_lane_with_an_open_attempt_is_not_closed() {
        let (mut store, seat) = lane_world("w1:p1", SeatState::Active);
        // The lane is working when the captain retires it: the attempt goes on
        // and the lane is finished after its hand-in.
        store
            .write(|tx| {
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 1, T0)?;
                tx.set_seat_state(
                    &seat.id,
                    SeatState::Retiring,
                    Some("retired by the plan"),
                    T0 + 1,
                )
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "opencode", gear_herdr::AgentStatus::Working);

        assert!(
            retire_finished_lanes(
                &mut store,
                &mut herdr,
                "p",
                &idle_obs(&seat),
                &profiles(),
                T0 + 10
            )
            .unwrap()
            .is_empty(),
            "a working attempt keeps the lane"
        );
        assert!(herdr.calls.is_empty(), "{:?}", herdr.calls);
        assert_eq!(
            store
                .read(|tx| tx.get_seat(&seat.id))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Retiring
        );

        // Handed in: the lane is at its safe point and goes.
        store
            .write(|tx| {
                gear_app::tasks::submit_result(tx, "p", "T-1", 1, 1, "abc1234", "report", T0 + 5)
            })
            .unwrap();
        assert_eq!(
            retire_finished_lanes(
                &mut store,
                &mut herdr,
                "p",
                &idle_obs(&seat),
                &profiles(),
                T0 + 20
            )
            .unwrap(),
            vec![seat.id.clone()]
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat(&seat.id))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Retired
        );
    }

    fn exits(herdr: &FakeHerdr) -> usize {
        herdr
            .calls
            .iter()
            .filter(|call| matches!(call, Call::PaneClose { .. }))
            .count()
    }

    fn removes(herdr: &FakeHerdr) -> Vec<String> {
        herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::WorktreeRemove { workspace } => Some(workspace.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_cancelled_task_releases_its_reviewer() {
        // The review worktree the fake makes: pane wt1:p1, workspace wt1.
        let mut herdr = FakeHerdr::new();
        let worktree = match herdr.worktree_create("/repo", "review/t1", "abc1234", "p-t1") {
            Outcome::Ok(worktree) => worktree,
            other => panic!("{other:?}"),
        };
        herdr.add_agent(&worktree.pane_id, "codex", gear_herdr::AgentStatus::Idle);
        let mut store = world(TaskState::Cancelled, &worktree.pane_id, "codex");

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        // Nothing is released on the tick that closes the pane: the next tick
        // frees the seat, so a restart never closes it twice.
        assert!(report.released.is_empty(), "{report:?}");
        assert_eq!(exits(&herdr), 1, "the pane is closed once");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Releasing);

        // The pane is gone: the seat is free, its binding ends (the next job
        // opens a new pane on the same worktree).
        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 30).unwrap();

        assert_eq!(report.released, vec!["p:r-1".to_string()]);
        assert!(
            removes(&herdr).is_empty(),
            "the seat's worktree is kept (T-18)"
        );
        assert_eq!(exits(&herdr), 1, "the close is not repeated");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Released, "the slot is free");
        let binding = store
            .read(|tx| tx.get_binding("p:r-1", seat.generation))
            .unwrap()
            .unwrap();
        assert_eq!(
            binding.status,
            BindingStatus::Void,
            "the closed pane is not reused"
        );
        // A further tick does nothing.
        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 40).unwrap();
        assert!(report.released.is_empty());
    }

    /// T-413: a released seat takes its scratch directory with it — only after
    /// its agent is gone, so nothing writes there any more.
    #[test]
    fn a_released_seat_takes_its_scratch_directory_with_it() {
        let worktree = crate::testtmp::temp("gear-release-scratch").join("wt");
        let scratch = worktree.join(".gear").join("tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("probe"), "x").unwrap();

        let mut store = world(TaskState::Cancelled, "w1:p1", "codex");
        store
            .write(|tx| {
                tx.set_meta(
                    &crate::onboard::worktree_path_key("p:r-1"),
                    &worktree.to_string_lossy(),
                )
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();

        // The agent leaves first: the scratch is still there.
        assert!(!release_one(&mut store, &mut herdr, "p", &seat, None, T0 + 10, "test").unwrap());
        assert!(
            scratch.is_dir(),
            "the scratch goes with the seat, not before it"
        );

        // The seat is free: its scratch directory is gone.
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert!(release_one(&mut store, &mut herdr, "p", &seat, None, T0 + 20, "test").unwrap());
        assert!(
            !scratch.exists(),
            "the released seat's scratch directory is gone"
        );
    }

    #[test]
    fn a_restart_between_exit_and_release_finishes_without_a_second_exit() {
        let mut herdr = FakeHerdr::new();
        let worktree = match herdr.worktree_create("/repo", "review/t1", "abc1234", "p-t1") {
            Outcome::Ok(worktree) => worktree,
            other => panic!("{other:?}"),
        };
        herdr.add_agent(&worktree.pane_id, "codex", gear_herdr::AgentStatus::Idle);
        let mut store = world(TaskState::Cancelled, &worktree.pane_id, "codex");
        // The engine died right after the exit keys were sent.
        store
            .write(|tx| {
                tx.set_seat_state("p:r-1", SeatState::Releasing, Some("review done"), T0 + 5)
            })
            .unwrap();

        // The agent is still there (an older engine's exit keys were
        // ignored): its pane is closed, the seat waits for the next look.
        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        assert!(report.released.is_empty(), "{report:?}");
        assert_eq!(exits(&herdr), 1, "the pane is closed");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Releasing);

        // The pane is gone: the seat is free.
        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();

        assert_eq!(report.released, vec!["p:r-1".to_string()]);
        assert_eq!(exits(&herdr), 1, "no second close");
        assert!(
            removes(&herdr).is_empty(),
            "the seat's worktree is kept (T-18)"
        );
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Released);
    }

    #[test]
    fn an_observation_failure_is_not_an_absence() {
        // design/08: a pane that cannot be read is not a pane without an
        // agent. The seat stays on its way out and the next tick looks again.
        let mut herdr = FakeHerdr::new();
        let worktree = match herdr.worktree_create("/repo", "review/t1", "abc1234", "p-t1") {
            Outcome::Ok(worktree) => worktree,
            other => panic!("{other:?}"),
        };
        herdr.add_agent(&worktree.pane_id, "codex", gear_herdr::AgentStatus::Idle);
        let mut store = world(TaskState::Cancelled, &worktree.pane_id, "codex");
        store
            .write(|tx| {
                tx.set_seat_state("p:r-1", SeatState::Releasing, Some("review done"), T0 + 5)
            })
            .unwrap();
        herdr.observe_fails = true;

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        assert!(report.released.is_empty(), "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Releasing, "not released on a guess");
    }

    #[test]
    fn two_reviewers_are_released_one_by_one() {
        let mut herdr = FakeHerdr::new();
        let first = match herdr.worktree_create("/repo", "review/t1", "abc1234", "p-t1") {
            Outcome::Ok(worktree) => worktree,
            other => panic!("{other:?}"),
        };
        let second = match herdr.worktree_create("/repo", "review/t2", "abc1234", "p-t2") {
            Outcome::Ok(worktree) => worktree,
            other => panic!("{other:?}"),
        };
        herdr.add_agent(&first.pane_id, "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent(&second.pane_id, "codex", gear_herdr::AgentStatus::Idle);
        let mut store = world(TaskState::Cancelled, &first.pane_id, "codex");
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
                    state: TaskState::Cancelled,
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
                testing::seed_temp_seat(tx, "p", "r-2", "T-2", &second.pane_id, "codex", T0)?;
                // Both already sent their exit keys.
                tx.set_seat_state("p:r-1", SeatState::Releasing, Some("review done"), T0 + 5)?;
                tx.set_seat_state("p:r-2", SeatState::Releasing, Some("review done"), T0 + 5)
            })
            .unwrap();

        // Only the first reviewer's agent has left: the other seat waits.
        herdr.exit_agent(&first.pane_id);
        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        assert_eq!(report.released, vec!["p:r-1".to_string()], "{report:?}");
        assert!(report.failed.is_empty(), "{report:?}");
        assert!(
            removes(&herdr).is_empty(),
            "no seat's worktree is removed (T-18)"
        );
        let first_seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(first_seat.state, SeatState::Released);
        let second_seat = store.read(|tx| tx.get_seat("p:r-2")).unwrap().unwrap();
        assert_eq!(
            second_seat.state,
            SeatState::Releasing,
            "its agent was still there"
        );
        assert_eq!(exits(&herdr), 1, "its pane is closed");

        // Its pane is gone: it is released too.
        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();
        assert_eq!(report.released, vec!["p:r-2".to_string()], "{report:?}");
        let second_seat = store.read(|tx| tx.get_seat("p:r-2")).unwrap().unwrap();
        assert_eq!(second_seat.state, SeatState::Released);
    }

    #[test]
    fn a_grok_reviewers_pane_is_closed() {
        // T-32 rework: a finished reviewer's pane is closed whatever its CLI
        // is — grok included. A reviewer lives for one job, there is no session
        // to resume, and a closed pane cannot leave a stuck slot.
        let mut herdr = FakeHerdr::new();
        let worktree = match herdr.worktree_create("/repo", "review/t1", "abc1234", "p-t1") {
            Outcome::Ok(worktree) => worktree,
            other => panic!("{other:?}"),
        };
        herdr.add_agent(&worktree.pane_id, "grok", gear_herdr::AgentStatus::Idle);
        let mut store = world(TaskState::Cancelled, &worktree.pane_id, "grok");

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        assert!(report.released.is_empty(), "{report:?}");
        assert!(
            herdr
                .calls
                .iter()
                .any(|call| matches!(call, Call::PaneClose { pane } if pane == &worktree.pane_id)),
            "the pane is closed: {:?}",
            herdr.calls
        );
        assert!(
            herdr.prompts_to(&worktree.pane_id).is_empty(),
            "no exit command is sent"
        );
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Releasing);
    }

    #[test]
    fn a_queued_reviewer_is_never_released() {
        // R1 of the review: a reviewer waiting for a slot (Queued) holds no
        // worktree, and releasing it would throw away the review it is waiting
        // to do — even when its task is already cancelled. A reviewer that is
        // *starting* is cancelled instead (design §3.6, B03-05).
        let mut herdr = FakeHerdr::new();
        let mut store = world(TaskState::Cancelled, "w1:p1", "codex");
        store
            .write(|tx| tx.set_seat_state("p:r-1", SeatState::Queued, Some("waiting"), T0))
            .unwrap();

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        assert!(report.released.is_empty(), "{report:?}");
        assert!(report.failed.is_empty(), "{report:?}");
        assert_eq!(exits(&herdr), 0, "no exit");
        assert!(removes(&herdr).is_empty(), "no removal");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Queued, "left exactly as it was");
    }

    /// T-143 (design §3.6, B03-05): a reviewer that is still starting and
    /// whose job is gone is cancelled: its start op is voided, its pane is
    /// closed, the seat is free.
    #[test]
    fn a_starting_reviewer_whose_job_is_gone_is_cancelled() {
        let mut herdr = FakeHerdr::new();
        let mut store = world(TaskState::Ready, "w2:p2", "codex");
        // The reviewer is starting its review, and the packet is on its way.
        store
            .write(|tx| {
                tx.set_seat_state("p:r-1", SeatState::Starting, Some("starting"), T0)?;
                tx.insert_op(&NewOp {
                    project: "p".into(),
                    seat: "p:r-1".into(),
                    generation: 1,
                    kind: OpKind::Deliver,
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    ref_msg: None,
                    plan_version: None,
                    payload: serde_json::json!({ "text": "the packet" }),
                    created: T0,
                })?;
                // The packet of this job was sent: it must not confirm
                // anything either.
                tx.insert_op(&NewOp {
                    project: "p".into(),
                    seat: "p:r-1".into(),
                    generation: 1,
                    kind: OpKind::Doorbell,
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    ref_msg: None,
                    plan_version: None,
                    payload: serde_json::json!({}),
                    created: T0,
                })?;
                Ok(())
            })
            .unwrap();
        // The doorbell op is sent, the deliver op is not.
        let deliver = store
            .read(|tx| tx.last_op("p:r-1", OpKind::Deliver))
            .unwrap()
            .unwrap();
        let doorbell = store
            .read(|tx| tx.last_op("p:r-1", OpKind::Doorbell))
            .unwrap()
            .unwrap();
        store
            .write(|tx| tx.set_op_state("p", &doorbell.id, OpState::Submitted, None, T0))
            .unwrap();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        assert_eq!(report.released, vec!["p:r-1".to_string()], "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Released, "the seat is free");
        assert_eq!(exits(&herdr), 1, "its pane is closed");
        assert!(removes(&herdr).is_empty(), "its worktree is kept");
        let op = store
            .read(|tx| tx.get_op("p", &deliver.id))
            .unwrap()
            .unwrap();
        assert_eq!(op.state, OpState::Void, "its start op is voided");
        let op = store
            .read(|tx| tx.get_op("p", &doorbell.id))
            .unwrap()
            .unwrap();
        assert_eq!(op.state, OpState::Void, "the op it sent is voided too");
        let binding = store
            .read(|tx| tx.get_binding("p:r-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(binding.status, BindingStatus::Void, "its binding ends");
    }

    /// A reviewer that is still starting, whose binding is `Pending` and old
    /// and whose pane holds no agent (T-418): its start failed.
    fn failed_start_world(pane: &str) -> (Store, FakeHerdr) {
        let mut herdr = FakeHerdr::new();
        herdr.add_shell(pane);
        herdr.set_screen(pane, "$ codex resume\nNo saved session found");
        let mut store = world(TaskState::Verifying, pane, "codex");
        store
            .write(|tx| {
                tx.insert_seat(&SeatRow {
                    id: "p:captain".into(),
                    project: "p".into(),
                    role: SeatRole::Captain,
                    name: "captain".into(),
                    profile: "claude".into(),
                    generation: 1,
                    state: SeatState::Active,
                    state_since: T0,
                    state_reason: None,
                    task_id: None,
                })?;
                tx.set_seat_state("p:r-1", SeatState::Starting, Some("starting"), T0)?;
                // The start in flight opened a pending binding on the pane.
                tx.set_binding_status("p:r-1", 1, BindingStatus::Pending)?;
                tx.set_meta("engine.review_pending.p:r-1", "T-1")
            })
            .unwrap();
        // The review it was started for is still under review: nothing but
        // the failed start may release the seat.
        handed_in(&mut store, "T-1");
        (store, herdr)
    }

    /// T-418: a reviewer whose start failed never holds a temp slot: its
    /// pending binding is 200 s old and its pane holds no agent, so it is
    /// released — binding void, task cleared, the review it was started for
    /// cleared in the same write — so the review starts again on a free seat,
    /// and the captain is told the seat and its pane's last line.
    #[test]
    fn a_reviewer_whose_start_failed_is_released() {
        let (mut store, mut herdr) = failed_start_world("w2:p2");

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 200).unwrap();

        assert_eq!(report.released, vec!["p:r-1".to_string()], "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Released, "the seat is free");
        assert_eq!(seat.task_id, None, "its task is cleared");
        assert_eq!(exits(&herdr), 1, "its pane is closed");
        let binding = store
            .read(|tx| tx.get_binding("p:r-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(binding.status, BindingStatus::Void, "its binding ends");
        assert_eq!(
            store
                .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
                .unwrap()
                .as_deref(),
            Some(""),
            "the review goes back to start_reviews"
        );
        let told = store
            .read(|tx| tx.thread_messages("p", "review:start-failed:p:r-1"))
            .unwrap();
        assert_eq!(told.len(), 1, "one message for the captain");
        assert_eq!(told[0].state, gear_model::MsgState::Info);
        assert!(told[0].body.contains("r-1"), "{}", told[0].body);
        assert!(
            told[0].body.contains("No saved session found"),
            "the pane's last line is named: {}",
            told[0].body
        );
    }

    /// The same seat inside the grace is left alone: its start still has its
    /// chance.
    #[test]
    fn a_starting_reviewer_inside_the_grace_is_left_starting() {
        let (mut store, mut herdr) = failed_start_world("w2:p2");

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 100).unwrap();

        assert!(report.released.is_empty(), "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Starting, "it goes on");
        assert_eq!(exits(&herdr), 0, "its pane stays open");
        assert!(store
            .read(|tx| tx.thread_messages("p", "review:start-failed:p:r-1"))
            .unwrap()
            .is_empty());
    }

    /// The same seat with an agent in its pane is left alone: a slow start is
    /// not a failed one.
    #[test]
    fn a_starting_reviewer_with_an_agent_is_left_starting() {
        let (mut store, mut herdr) = failed_start_world("w2:p2");
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 200).unwrap();

        assert!(report.released.is_empty(), "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Starting, "it goes on");
        assert_eq!(exits(&herdr), 0, "its pane stays open");
    }

    /// Another project's review-1 (2026-11-01): an engine restart left a
    /// reviewer Starting with an idle agent in its pane and no job at all; it
    /// held a temp slot for an hour. Past the jobless limit its start is
    /// cancelled; before it the seat is left alone.
    #[test]
    fn a_jobless_starting_reviewer_is_cancelled_after_the_limit() {
        let (mut store, mut herdr) = failed_start_world("w2:p2");
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        store
            .write(|tx| {
                tx.set_meta("engine.review_pending.p:r-1", "")?;
                tx.clear_seat_task("p:r-1")
            })
            .unwrap();

        let report =
            release_finished_reviews(&mut store, &mut herdr, "p", T0 + JOBLESS_START_S - 1)
                .unwrap();
        assert!(report.released.is_empty(), "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Starting,
            "inside the limit it goes on"
        );

        let report =
            release_finished_reviews(&mut store, &mut herdr, "p", T0 + JOBLESS_START_S).unwrap();
        assert_eq!(report.released, vec!["p:r-1".to_string()], "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Released, "the slot is free");
    }

    /// A pane that cannot be read is an observation failure, not an absence
    /// (design/08, T-264): the seat keeps its slot.
    #[test]
    fn a_starting_reviewer_whose_pane_cannot_be_read_is_left_starting() {
        let (mut store, mut herdr) = failed_start_world("w2:p2");
        herdr.observe_fails = true;

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 200).unwrap();

        assert!(report.released.is_empty(), "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Starting, "it goes on");
        assert_eq!(exits(&herdr), 0, "its pane stays open");
    }

    #[test]
    fn a_cancelled_pending_review_releases_its_starting_seat() {
        let mut herdr = FakeHerdr::new();
        let mut store = world(TaskState::Ready, "w2:p2", "codex");
        store
            .write(|tx| {
                tx.set_seat_state("p:r-1", SeatState::Starting, Some("starting"), T0)?;
                tx.clear_seat_task("p:r-1")?;
                tx.set_meta("engine.review_pending.p:r-1", "T-1")
            })
            .unwrap();
        herdr.add_shell("w2:p2");
        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        assert_eq!(report.released, vec!["p:r-1"]);
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:r-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Released
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
                .unwrap()
                .as_deref(),
            Some("")
        );
    }

    #[test]
    fn cancelled_reservation_is_cleared_before_onboarding() {
        let mut herdr = FakeHerdr::new();
        let mut store = world(TaskState::Ready, "w2:p2", "codex");
        store
            .write(|tx| {
                tx.set_seat_state("p:r-1", SeatState::Released, None, T0)?;
                tx.clear_seat_task("p:r-1")?;
                tx.set_meta("engine.review_pending.p:r-1", "T-1")
            })
            .unwrap();
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
                .unwrap()
                .as_deref(),
            Some("")
        );

        store
            .write(|tx| {
                tx.set_seat_state("p:r-1", SeatState::Queued, None, T0)?;
                tx.set_meta("engine.review_pending.p:r-1", "T-1")
            })
            .unwrap();
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 11).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
                .unwrap()
                .as_deref(),
            Some("")
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:r-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Released
        );
    }

    #[test]
    fn invalid_pending_reservation_does_not_release_the_live_active_job() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        store
            .write(|tx| {
                tx.insert_attempt(&gear_store::AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-1".into(),
                    n: 1,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Submitted,
                    candidate: Some("abc1234".into()),
                    report: None,
                    safe_point: None,
                    started: T0,
                    updated: T0,
                })?;
                tx.set_meta("engine.review_pending.p:r-1", "T-absent")
            })
            .unwrap();
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active);
        assert_eq!(seat.task_id.as_deref(), Some("T-1"));
        assert_eq!(
            store
                .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
                .unwrap()
                .as_deref(),
            Some("")
        );
    }

    /// T-143 (design §3.6): a reviewer that is still starting and whose job
    /// is alive goes on starting.
    #[test]
    fn a_starting_reviewer_whose_job_is_alive_keeps_starting() {
        let mut herdr = FakeHerdr::new();
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        store
            .write(|tx| {
                tx.set_seat_state("p:r-1", SeatState::Starting, Some("starting"), T0)?;
                tx.insert_attempt(&gear_store::AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-1".into(),
                    n: 1,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Submitted,
                    candidate: Some("abc1234".into()),
                    report: None,
                    safe_point: None,
                    started: T0,
                    updated: T0,
                })
            })
            .unwrap();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        assert!(report.released.is_empty(), "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Starting, "it goes on");
        assert_eq!(exits(&herdr), 0, "its pane stays open");
    }

    #[test]
    fn a_reviewer_whose_task_is_still_under_review_is_left_alone() {
        let mut herdr = FakeHerdr::new();
        let worktree = match herdr.worktree_create("/repo", "review/t1", "abc1234", "p-t1") {
            Outcome::Ok(worktree) => worktree,
            other => panic!("{other:?}"),
        };
        herdr.add_agent(&worktree.pane_id, "codex", gear_herdr::AgentStatus::Idle);
        // The task is Verifying with a submitted attempt: the reviewer works.
        let mut store = world(TaskState::Verifying, &worktree.pane_id, "codex");
        store
            .write(|tx| {
                let mut attempt =
                    tx.get_attempt("p", "T-1", 1)?
                        .unwrap_or(gear_store::AttemptRow {
                            session_ref: None,
                            session_cli: None,
                            session_action: None,
                            sent_at: None,
                            project: "p".into(),
                            task: "T-1".into(),
                            n: 1,
                            seat: "p:heat".into(),
                            generation: 1,
                            contract_version: 1,
                            adopted_version: 1,
                            pending_update: None,
                            state: AttemptState::Submitted,
                            candidate: Some("abc1234".into()),
                            report: None,
                            safe_point: None,
                            started: T0,
                            updated: T0,
                        });
                attempt.state = AttemptState::Submitted;
                attempt.candidate = Some("abc1234".into());
                tx.insert_attempt(&attempt)?;
                Ok(())
            })
            .unwrap();

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        assert!(report.released.is_empty());
        assert_eq!(exits(&herdr), 0);
        assert!(removes(&herdr).is_empty());
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active);

        // Its verdict comes in while the task still waits for settlement: the
        // reviewer's job is done (L-58). It does not leave: it waits for the
        // next review, its agent alive and its pane open (design §3.6).
        store
            .write(|tx| {
                tx.insert_review_verdict(&gear_store::ReviewVerdictRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 1,
                    passed: true,
                    findings: "ok".into(),
                    by_seat: "p:r-1".into(),
                    created: T0 + 20,
                })
            })
            .unwrap();
        // Its verdict ends its job (L-58): the reviewer waits for the next
        // one, its agent alive and its pane open (design §3.6).
        let parked = crate::review::standby_after_verdict(&mut store, "p", T0 + 30).unwrap();
        assert_eq!(
            parked,
            vec!["p:r-1".to_string()],
            "the reviewer waits for the next review"
        );
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Standby,
            "the reviewer waits for the next review"
        );
        assert_eq!(seat.task_id, None, "its job binding ended");
        assert_eq!(exits(&herdr), 0, "its pane stays open");

        // No lane works (W = 0), so the idle reviewer is released at once.
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 40).unwrap();
        assert_eq!(exits(&herdr), 1, "the idle reviewer is released");
    }

    /// T-143 (design §3.6): after its verdict a reviewer seat goes to
    /// `Standby`: the agent stays alive, the pane stays open, and the job
    /// binding ends.
    #[test]
    fn a_verdict_puts_the_reviewer_on_standby_with_its_pane_open() {
        let (mut store, seat) = world_with_a_working_lane();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        judge(&mut store, &seat.id);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        let row = store.read(|tx| tx.get_seat(&seat.id)).unwrap().unwrap();
        assert_eq!(
            row.state,
            SeatState::Standby,
            "the reviewer waits for the next review"
        );
        assert_eq!(row.task_id, None, "its job binding ended");
        assert_eq!(exits(&herdr), 0, "its pane stays open");
        assert!(removes(&herdr).is_empty(), "its worktree is kept");
        let binding = store
            .read(|tx| tx.get_binding(&seat.id, 1))
            .unwrap()
            .unwrap();
        assert_eq!(
            binding.status,
            BindingStatus::Active,
            "its agent is still there"
        );
    }

    /// F1 of the T-143 review: the verdict of an earlier attempt does not
    /// end the review that runs now. A reviewer that works on attempt 2 of a
    /// task whose attempt 1 was judged stays bound, Active and its pane open
    /// until the verdict of attempt 2 is in.
    #[test]
    fn an_earlier_verdict_does_not_end_the_review_that_runs_now() {
        let (mut store, seat) = world_with_a_working_lane();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        // The first attempt was judged (it failed), the lane reworked, and the
        // seat reviews the second attempt now.
        judge(&mut store, &seat.id);
        reviewer_of_the_second_attempt(&mut store, &seat);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 30).unwrap();

        let row = store.read(|tx| tx.get_seat(&seat.id)).unwrap().unwrap();
        assert_eq!(
            row.state,
            SeatState::Active,
            "the review of attempt 2 goes on"
        );
        assert_eq!(
            row.task_id.as_deref(),
            Some("T-1"),
            "the seat keeps its job"
        );
        assert_eq!(exits(&herdr), 0, "its pane stays open");

        // The verdict of attempt 2 ends the job: the reviewer waits for the
        // next one.
        judge_attempt_two(&mut store, &seat.id);
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 40).unwrap();

        let row = store.read(|tx| tx.get_seat(&seat.id)).unwrap().unwrap();
        assert_eq!(
            row.state,
            SeatState::Standby,
            "the reviewer waits for the next review"
        );
        assert_eq!(row.task_id, None, "its job binding ended");
        assert_eq!(exits(&herdr), 0, "its pane stays open");
    }

    /// F1 of the T-143 review: a reviewer that judged attempt 1 and whose
    /// lane has already started attempt 2 is done — the verdict of attempt 1
    /// is the verdict of its job, even though a newer attempt exists.
    #[test]
    fn the_verdict_of_the_job_ends_it_even_when_a_newer_attempt_exists() {
        let (mut store, seat) = world_with_a_working_lane();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        // The seat judged attempt 1 (its packet names attempt 1) and the
        // writer has already started attempt 2.
        judge(&mut store, &seat.id);
        store
            .write(|tx| {
                tx.insert_op(&NewOp {
                    project: "p".into(),
                    seat: seat.id.clone(),
                    generation: seat.generation,
                    kind: OpKind::Deliver,
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    ref_msg: None,
                    plan_version: None,
                    payload: serde_json::json!({ "text": "the packet of attempt 1" }),
                    created: T0,
                })?;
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
                    state: AttemptState::Started,
                    candidate: None,
                    report: None,
                    safe_point: None,
                    started: T0 + 10,
                    updated: T0 + 10,
                })
            })
            .unwrap();

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 30).unwrap();

        let row = store.read(|tx| tx.get_seat(&seat.id)).unwrap().unwrap();
        assert_eq!(row.state, SeatState::Standby, "its job is done");
        assert_eq!(row.task_id, None, "its job binding ended");
        assert_eq!(exits(&herdr), 0, "its pane stays open");
    }

    /// The captain's decision of M-2603: the release sweep touches only the
    /// seats that were already Standby before this tick. A reviewer that just
    /// got its verdict stays Standby with its pane open until the next tick.
    #[test]
    fn a_reviewer_that_just_got_its_verdict_waits_for_the_next_tick() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        // The attempt is judged: the reviewer goes to Standby in this tick.
        store
            .write(|tx| {
                tx.insert_attempt(&gear_store::AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-1".into(),
                    n: 1,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Submitted,
                    candidate: Some("abc1234".into()),
                    report: None,
                    safe_point: None,
                    started: T0,
                    updated: T0,
                })?;
                tx.insert_review_verdict(&gear_store::ReviewVerdictRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 1,
                    passed: true,
                    findings: "ok".into(),
                    by_seat: "p:r-1".into(),
                    created: T0 + 5,
                })
            })
            .unwrap();

        // No lane works (W = 0), and the reviewer got its verdict in this
        // very tick: it waits.
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Standby,
            "it waits for the next review"
        );
        assert_eq!(seat.task_id, None, "its job binding ended");
        assert_eq!(exits(&herdr), 0, "its pane stays open");

        // The next tick releases it: it has been waiting since the last one.
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Releasing, "the idle reviewer goes");
        assert_eq!(exits(&herdr), 1, "its pane is closed");
    }

    /// T-143 (design §3.6): with one lane working (W = 1) and two Standby
    /// reviewers, the one that waits longest is released; the other stays.
    #[test]
    fn with_one_lane_working_the_longest_waiting_standby_reviewer_is_released() {
        let (mut store, seat) = world_with_a_working_lane();
        store
            .write(|tx| {
                let second = testing::seed_temp_seat(tx, "p", "r-2", "T-1", "w3:p3", "codex", T0)?;
                tx.set_seat_state(&second.id, SeatState::Standby, Some("review done"), T0 + 1)?;
                tx.set_seat_state(&seat.id, SeatState::Standby, Some("review done"), T0)?;
                Ok(())
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w3:p3", "codex", gear_herdr::AgentStatus::Idle);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        // The one that waits longest goes first: its pane is closed and it is
        // on its way out.
        let first = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(
            first.state,
            SeatState::Releasing,
            "the longest waiting reviewer goes"
        );
        assert_eq!(exits(&herdr), 1, "its pane is closed");
        let second = store.read(|tx| tx.get_seat("p:r-2")).unwrap().unwrap();
        assert_eq!(second.state, SeatState::Standby, "the other one waits");

        // The next tick frees the seat.
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();
        let first = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(first.state, SeatState::Released, "the seat is free");
        assert_eq!(exits(&herdr), 1, "the close is not repeated");
        assert!(removes(&herdr).is_empty(), "the worktree is kept");
    }

    /// T-143 (design §3.6): with no lane working (W = 0) every Standby
    /// reviewer is released at once.
    #[test]
    fn with_no_lane_working_every_standby_reviewer_is_released() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        store
            .write(|tx| {
                let second = testing::seed_temp_seat(tx, "p", "r-2", "T-1", "w3:p3", "codex", T0)?;
                tx.set_seat_state(&second.id, SeatState::Standby, Some("review done"), T0)?;
                tx.set_seat_state("p:r-1", SeatState::Standby, Some("review done"), T0)?;
                Ok(())
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w3:p3", "codex", gear_herdr::AgentStatus::Idle);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();

        for name in ["p:r-1", "p:r-2"] {
            let seat = store.read(|tx| tx.get_seat(name)).unwrap().unwrap();
            assert_eq!(seat.state, SeatState::Released, "{name} is free");
        }
        assert_eq!(exits(&herdr), 2, "both panes are closed");
    }

    /// T-424: a hand-in waits for a reviewer (its lane is "handed in, waits for
    /// a reviewer", so no lane works and W = 0), and no temp seat is `Active`
    /// on it: the two Standby reviewers are not surplus, neither is released.
    #[test]
    fn a_standby_reviewer_is_kept_while_a_hand_in_waits() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        handed_in(&mut store, "T-1");
        store
            .write(|tx| {
                let second = testing::seed_temp_seat(tx, "p", "r-2", "T-1", "w3:p3", "codex", T0)?;
                tx.set_seat_state(&second.id, SeatState::Standby, Some("review done"), T0)?;
                tx.set_seat_state("p:r-1", SeatState::Standby, Some("review done"), T0)?;
                Ok(())
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w3:p3", "codex", gear_herdr::AgentStatus::Idle);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();

        for name in ["p:r-1", "p:r-2"] {
            let seat = store.read(|tx| tx.get_seat(name)).unwrap().unwrap();
            assert_eq!(
                seat.state,
                SeatState::Standby,
                "{name} waits for the waiting review"
            );
        }
        assert_eq!(
            exits(&herdr),
            0,
            "no pane is closed: the hand-in needs a seat that is up"
        );
        let task = store.read(|tx| tx.get_task("p", "T-1")).unwrap().unwrap();
        assert_eq!(
            task.state,
            TaskState::Verifying,
            "the hand-in still waits for a review"
        );
    }

    /// T-424: the same two Standby reviewers with no hand-in waiting (the
    /// verdict of `T-1` is in): both are released as today.
    #[test]
    fn a_standby_reviewer_goes_when_no_hand_in_waits() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        judge(&mut store, "p:r-1");
        store
            .write(|tx| {
                let second = testing::seed_temp_seat(tx, "p", "r-2", "T-1", "w3:p3", "codex", T0)?;
                tx.set_seat_state(&second.id, SeatState::Standby, Some("review done"), T0)?;
                tx.set_seat_state("p:r-1", SeatState::Standby, Some("review done"), T0)?;
                Ok(())
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w3:p3", "codex", gear_herdr::AgentStatus::Idle);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();

        for name in ["p:r-1", "p:r-2"] {
            let seat = store.read(|tx| tx.get_seat(name)).unwrap().unwrap();
            assert_eq!(seat.state, SeatState::Released, "{name} is free");
        }
        assert_eq!(exits(&herdr), 2, "both panes are closed");
    }

    /// A config with no `reviewer_release_idle_min` (T-546): the idle-time
    /// rule keeps every Standby reviewer.
    const CONFIG_WITHOUT_IDLE_TIME: &str = r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"

[quota]
lanes = 1
temps = 2

[captain]
pane = "w9:p1"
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
"#;

    /// T-546: a project with one task per state in `states`, no
    /// `reviewer_release_idle_min`, and two Standby reviewers whose agents are
    /// up.
    fn world_without_idle_time(states: &[TaskState]) -> (Store, FakeHerdr) {
        let mut store = Store::open_in_memory().unwrap();
        store
            .write(|tx| {
                tx.insert_project(&ProjectRow {
                    id: "p".into(),
                    herdr_session: "sess".into(),
                    config_toml: CONFIG_WITHOUT_IDLE_TIME.into(),
                    config_version: 1,
                    quota_lanes: 1,
                    quota_temps: 2,
                    quota_includes_captain: false,
                    plan_version: 0,
                    created: T0,
                })?;
                for (i, state) in states.iter().enumerate() {
                    tx.insert_task(&TaskRow {
                        repo: None,
                        base: None,
                        gate: None,
                        rework_estimate_min: None,
                        project: "p".into(),
                        id: format!("T-{}", i + 1),
                        rank: i as i64 + 1,
                        state: *state,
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
                }
                for (name, pane) in [("r-1", "w2:p2"), ("r-2", "w3:p3")] {
                    let seat = testing::seed_temp_seat(tx, "p", name, "T-1", pane, "codex", T0)?;
                    tx.set_seat_state(&seat.id, SeatState::Standby, Some("review done"), T0)?;
                }
                Ok(())
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w3:p3", "codex", gear_herdr::AgentStatus::Idle);
        (store, herdr)
    }

    /// T-546: a project whose tasks are all done or cancelled has no work left
    /// for a reviewer: both Standby reviewers go at once, though the project
    /// sets no idle time (2026-11-03: a landed voyage kept two up for good).
    #[test]
    fn no_unfinished_task_releases_every_standby_reviewer_at_once() {
        let (mut store, mut herdr) =
            world_without_idle_time(&[TaskState::Done, TaskState::Cancelled]);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        // Both were put on their way out on the first tick, with no idle time
        // to wait for.
        assert_eq!(exits(&herdr), 2, "both panes are closed at once");

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();
        for name in ["p:r-1", "p:r-2"] {
            let seat = store.read(|tx| tx.get_seat(name)).unwrap().unwrap();
            assert_eq!(seat.state, SeatState::Released, "{name} is free");
        }
    }

    /// T-546: every task done but the voyage not landed keeps the reviewers:
    /// the end of a voyage still brings rework, late tasks and feature checks
    /// (Carthage M1 added T-60 after its last task, GEAR M6.2 cold-started
    /// reviewers for its feature checks). The landing releases them.
    #[test]
    fn every_task_done_keeps_the_reviewers_until_the_landing() {
        let (mut store, mut herdr) =
            world_without_idle_time(&[TaskState::Done, TaskState::Cancelled]);
        let order = store
            .write(|tx| {
                for id in ["T-1", "T-2"] {
                    let mut task = tx.get_task("p", id)?.unwrap();
                    task.milestone = Some("M1".into());
                    tx.update_task(&task)?;
                }
                tx.set_voyage_departure("p", "M1", T0, 2, T0)?;
                let message = tx.insert_message(&gear_store::NewMessage {
                    meta: None,
                    project: "p".into(),
                    thread: "station:M1".into(),
                    task: None,
                    attempt: None,
                    sender: "engine".into(),
                    sender_gen: 0,
                    recipient: "p:captain".into(),
                    kind: gear_model::MsgKind::System,
                    urgent: true,
                    body: "Voyage M1 is ready to land".into(),
                    reply_to: None,
                    needs_ack: false,
                    state: gear_model::MsgState::Open,
                    created: T0,
                })?;
                tx.set_meta("station:p:M1:land", &message.id)?;
                Ok(message.id)
            })
            .unwrap();

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        assert_eq!(exits(&herdr), 0, "no reviewer goes before the landing");

        store
            .write(|tx| {
                tx.update_message_state(
                    "p",
                    &order,
                    gear_model::MsgState::Resolved,
                    Some(&format!("station {order}: land")),
                    None,
                    None,
                    T0 + 15,
                )
            })
            .unwrap();
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();
        assert_eq!(exits(&herdr), 2, "the landing releases both");
    }

    /// T-546: one task that is not done or cancelled is work left, so the
    /// idle-time rule stands: with no idle time set, no reviewer is released.
    #[test]
    fn one_ready_task_keeps_the_standby_reviewers() {
        let (mut store, mut herdr) = world_without_idle_time(&[TaskState::Done, TaskState::Ready]);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();

        for name in ["p:r-1", "p:r-2"] {
            let seat = store.read(|tx| tx.get_seat(name)).unwrap().unwrap();
            assert_eq!(seat.state, SeatState::Standby, "{name} waits for work");
        }
        assert_eq!(
            exits(&herdr),
            0,
            "no pane is closed: the task needs a reviewer"
        );
    }

    /// T-391: a reviewer started for a pending review sits in `Standby` until
    /// its agent is idle and `fn start` (review.rs) hands it the review. It has
    /// a job, so the idle sweep leaves it alone — released, the pending review
    /// starts it again, and again (844 starts in one voyage).
    ///
    /// `r-3` works on `T-1` (T-424): the hand-in is not waiting for a reviewer,
    /// so the sweep runs at all — a hand-in that only waits keeps every
    /// Standby reviewer (see `a_hand_in_reserved_for_a_standby_reviewer_still_waits`).
    #[test]
    fn a_standby_reviewer_with_a_pending_review_is_not_released() {
        // No lane works (W = 0): every jobless Standby reviewer goes.
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        handed_in(&mut store, "T-1");
        store
            .write(|tx| {
                let second = testing::seed_temp_seat(tx, "p", "r-2", "T-1", "w3:p3", "codex", T0)?;
                tx.set_seat_state(&second.id, SeatState::Standby, Some("review done"), T0)?;
                tx.set_seat_state(
                    "p:r-1",
                    SeatState::Standby,
                    Some("waiting for its review"),
                    T0,
                )?;
                // Its review is on its way: the seat has a job.
                tx.set_meta("engine.review_pending.p:r-1", "T-1")?;
                // A reviewer is on `T-1`: the hand-in does not wait for one.
                testing::seed_temp_seat(tx, "p", "r-3", "T-1", "w4:p4", "codex", T0)?;
                Ok(())
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w3:p3", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w4:p4", "codex", gear_herdr::AgentStatus::Idle);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();

        let kept = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(kept.state, SeatState::Standby, "it waits for its review");
        let pending = store
            .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
            .unwrap();
        assert_eq!(
            pending.as_deref(),
            Some("T-1"),
            "its review is still its job"
        );
        let idle = store.read(|tx| tx.get_seat("p:r-2")).unwrap().unwrap();
        assert_eq!(idle.state, SeatState::Released, "the jobless one goes");
        assert_eq!(exits(&herdr), 1, "only the idle reviewer's pane is closed");
    }

    /// T-424 (the direction check): a hand-in whose review is reserved for a
    /// `Standby` seat still waits for a reviewer — the reservation is not an
    /// `Active` seat on the task — so the sweep releases nothing while it
    /// waits, the jobless Standby reviewer included.
    #[test]
    fn a_hand_in_reserved_for_a_standby_reviewer_still_waits() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        standby_for_a_pending_review(&mut store, T0);
        store
            .write(|tx| {
                let second = testing::seed_temp_seat(tx, "p", "r-2", "T-1", "w3:p3", "codex", T0)?;
                tx.set_seat_state(&second.id, SeatState::Standby, Some("review done"), T0)
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w3:p3", "codex", gear_herdr::AgentStatus::Idle);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();

        for name in ["p:r-1", "p:r-2"] {
            let seat = store.read(|tx| tx.get_seat(name)).unwrap().unwrap();
            assert_eq!(
                seat.state,
                SeatState::Standby,
                "{name} waits while the hand-in waits"
            );
        }
        let pending = store
            .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
            .unwrap();
        assert_eq!(
            pending.as_deref(),
            Some("T-1"),
            "its review is still its job"
        );
        assert_eq!(exits(&herdr), 0, "no pane is closed while a hand-in waits");
    }

    /// T-391: the excess is counted over the seats the sweep leaves in. With
    /// one lane working (W = 1) and two Standby reviewers of which one waits
    /// for its pending review, nothing is released (1 - 1 = 0) — and the one
    /// without a pending review stays.
    #[test]
    fn a_pending_review_is_not_counted_in_the_idle_excess() {
        let (mut store, seat) = world_with_a_working_lane();
        handed_in(&mut store, "T-1");
        store
            .write(|tx| {
                let second = testing::seed_temp_seat(tx, "p", "r-2", "T-1", "w3:p3", "codex", T0)?;
                tx.set_seat_state(&second.id, SeatState::Standby, Some("review done"), T0)?;
                tx.set_seat_state(
                    &seat.id,
                    SeatState::Standby,
                    Some("waiting for its review"),
                    T0,
                )?;
                // Its review is on its way: the seat has a job.
                tx.set_meta(&format!("engine.review_pending.{}", seat.id), "T-1")
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w3:p3", "codex", gear_herdr::AgentStatus::Idle);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        assert_eq!(exits(&herdr), 0, "the one left in is not beyond W");
        let kept = store.read(|tx| tx.get_seat(&seat.id)).unwrap().unwrap();
        assert_eq!(kept.state, SeatState::Standby, "it waits for its review");
        let pending = store
            .read(|tx| tx.get_meta(&format!("engine.review_pending.{}", seat.id)))
            .unwrap();
        assert_eq!(
            pending.as_deref(),
            Some("T-1"),
            "its review is still its job"
        );
        let other = store.read(|tx| tx.get_seat("p:r-2")).unwrap().unwrap();
        assert_eq!(
            other.state,
            SeatState::Standby,
            "it waits for the next review"
        );
    }

    /// A `Standby` reviewer that waits for a review that is on its way: its
    /// agent is idle in `w2:p2` and `engine.review_pending.p:r-1` names `T-1`,
    /// which is handed in and unjudged (so the review is still its job).
    fn standby_for_a_pending_review(store: &mut Store, since: Ts) {
        handed_in(store, "T-1");
        store
            .write(|tx| {
                tx.set_seat_state(
                    "p:r-1",
                    SeatState::Standby,
                    Some("waiting for its review"),
                    since,
                )?;
                tx.set_meta("engine.review_pending.p:r-1", "T-1")
            })
            .unwrap();
    }

    /// T-399: a `Standby` reviewer whose pane holds no agent keeps a temp slot
    /// for a review that is never handed to it (`start_reviewer` takes only a
    /// seat whose agent is `Idle` or `Done`), while reviews wait for a seat.
    /// It is released and its pending review ends with it, so the review
    /// starts again on a free seat.
    #[test]
    fn a_standby_reviewer_whose_agent_is_gone_is_released_with_its_review() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        standby_for_a_pending_review(&mut store, T0);
        let mut herdr = FakeHerdr::new();
        // The pane is a bare shell: the agent of the seat is gone.
        herdr.add_shell("w2:p2");

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 120).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Releasing,
            "the dead seat is on its way out"
        );
        assert_eq!(exits(&herdr), 1, "its pane is closed");
        let pending = store
            .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
            .unwrap();
        assert_eq!(
            pending.as_deref(),
            Some(""),
            "its pending review ends with it"
        );

        // The next tick frees the seat: the review starts again on a free one.
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 140).unwrap();
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Released, "the slot is free");
        assert_eq!(exits(&herdr), 1, "the close is not repeated");
    }

    /// T-399: a `Standby` reviewer whose agent is alive waits for the next
    /// review — its seat is the one the review is handed to.
    #[test]
    fn a_standby_reviewer_with_its_agent_keeps_its_slot() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        standby_for_a_pending_review(&mut store, T0);
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 120).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Standby, "it waits for its review");
        let pending = store
            .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
            .unwrap();
        assert_eq!(
            pending.as_deref(),
            Some("T-1"),
            "its review is still its job"
        );
        assert_eq!(exits(&herdr), 0, "its pane stays open");
    }

    /// T-399: a pane that cannot be read is an observation failure, not an
    /// absence (design/08, T-264): the seat keeps its slot and its review.
    #[test]
    fn a_standby_reviewer_whose_pane_cannot_be_read_keeps_its_slot() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        standby_for_a_pending_review(&mut store, T0);
        let mut herdr = FakeHerdr::new();
        herdr.observe_fails = true;

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 120).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Standby, "not released on a guess");
        let pending = store
            .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
            .unwrap();
        assert_eq!(pending.as_deref(), Some("T-1"), "its review is kept");
        assert_eq!(exits(&herdr), 0, "its pane stays open");
    }

    /// T-426: a `Standby` reviewer that quit its agent to resume an earlier
    /// conversation has no agent in its pane for a moment by design
    /// (`session_runner`: `wait_exit`, `start_resume`, the fallback steps).
    /// Its session step says the switch is still in flight, so the seat keeps
    /// its slot and its review instead of being released as `agent-gone` and
    /// started cold again.
    #[test]
    fn a_standby_reviewer_switching_its_session_is_not_released() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        standby_for_a_pending_review(&mut store, T0);
        store
            .write(|tx| {
                tx.set_meta(
                    "engine.session_step.p:r-1",
                    &serde_json::json!({"round":"p:T-1:1:review", "generation":1, "action":"resume", "step":"wait_exit", "step_at":T0, "target":"wanted"}).to_string(),
                )
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        // The agent is gone while the switch is under way: the pane is a shell.
        herdr.add_shell("w2:p2");

        // T-432: the step is still fresh (100 s), so the switch is in flight.
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 100).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Standby,
            "the switch is not an absence"
        );
        let pending = store
            .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
            .unwrap();
        assert_eq!(pending.as_deref(), Some("T-1"), "its review is kept");
        assert_eq!(exits(&herdr), 0, "its pane stays open");
    }

    /// T-432: a `Standby` reviewer that way past its grace has no agent in its
    /// pane and its session step is fresh (30 s): the switch is on its way, so
    /// the seat keeps its slot and its review.
    #[test]
    fn a_standby_reviewer_with_a_fresh_session_step_is_not_released() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        standby_for_a_pending_review(&mut store, T0 - 300);
        store
            .write(|tx| {
                tx.set_meta(
                    "engine.session_step.p:r-1",
                    &serde_json::json!({"round":"p:T-1:1:review", "generation":1, "action":"resume", "step":"wait_exit", "step_at":T0 - 30, "target":"wanted"}).to_string(),
                )
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_shell("w2:p2");

        release_finished_reviews(&mut store, &mut herdr, "p", T0).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Standby,
            "the fresh switch is no absence"
        );
        let pending = store
            .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
            .unwrap();
        assert_eq!(pending.as_deref(), Some("T-1"), "its review is kept");
        assert_eq!(exits(&herdr), 0, "its pane stays open");
    }

    /// T-432: nothing drives the session step of a `Standby` seat, so a step
    /// left at `wait_exit` 300 s ago is a switch that stopped on its way: the
    /// seat has no agent, holds a temp slot, and is released as T-399 did.
    #[test]
    fn a_standby_reviewer_stuck_in_a_session_step_is_released() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        standby_for_a_pending_review(&mut store, T0 - 400);
        store
            .write(|tx| {
                tx.set_meta(
                    "engine.session_step.p:r-1",
                    &serde_json::json!({"round":"p:T-1:1:review", "generation":1, "action":"resume", "step":"wait_exit", "step_at":T0 - 300, "target":"wanted"}).to_string(),
                )
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_shell("w2:p2");

        release_finished_reviews(&mut store, &mut herdr, "p", T0).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Releasing,
            "a stale switch does not hold the slot"
        );
        assert_eq!(exits(&herdr), 1, "its pane is closed");
        let pending = store
            .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
            .unwrap();
        assert_eq!(
            pending.as_deref(),
            Some(""),
            "its pending review ends with it"
        );
    }

    /// T-426: a session step that is `done` says the switch is over: the seat
    /// with no agent is released as before.
    #[test]
    fn a_standby_reviewer_whose_session_step_is_done_is_released() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        standby_for_a_pending_review(&mut store, T0);
        store
            .write(|tx| {
                tx.set_meta(
                    "engine.session_step.p:r-1",
                    &serde_json::json!({"round":"p:T-1:1:review", "generation":1, "action":"resume", "step":"done", "step_at":T0, "target":"wanted"}).to_string(),
                )
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_shell("w2:p2");

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 120).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Releasing,
            "the dead seat is on its way out"
        );
        assert_eq!(exits(&herdr), 1, "its pane is closed");
    }

    /// T-426: a session step of an older generation says nothing about this
    /// one: the seat with no agent is released as before.
    #[test]
    fn a_standby_reviewer_whose_session_step_is_of_an_older_generation_is_released() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        standby_for_a_pending_review(&mut store, T0);
        store
            .write(|tx| {
                tx.set_meta(
                    "engine.session_step.p:r-1",
                    &serde_json::json!({"round":"p:T-1:1:review", "generation":0, "action":"resume", "step":"wait_exit", "step_at":T0, "target":"wanted"}).to_string(),
                )
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_shell("w2:p2");

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 120).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Releasing,
            "a step of another generation is no switch"
        );
        assert_eq!(exits(&herdr), 1, "its pane is closed");
    }

    /// T-399: a reviewer that has been in `Standby` for less than a minute is
    /// left alone: a review can be handed over to it on any tick, and its
    /// agent may be reported a moment late.
    #[test]
    fn a_standby_reviewer_of_a_moment_is_not_released() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        standby_for_a_pending_review(&mut store, T0);
        let mut herdr = FakeHerdr::new();
        herdr.add_shell("w2:p2");

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 30).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Standby, "it keeps its slot");
        let pending = store
            .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
            .unwrap();
        assert_eq!(pending.as_deref(), Some("T-1"), "its review is kept");
        assert_eq!(exits(&herdr), 0, "its pane stays open");
    }

    /// T-399 (review F1): the reservation of a seat on its way out is cleared
    /// in the same write as its transition. A refused pane close keeps the
    /// seat, and its review, whole: it is not left holding a slot with the
    /// review already taken from it.
    #[test]
    fn a_refused_close_keeps_a_standby_reservation_until_the_release_commits() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        standby_for_a_pending_review(&mut store, T0);
        let mut herdr = FakeHerdr::new();
        herdr.add_shell("w2:p2");
        herdr.inject_next = Some(gear_herdr::fake::Inject::Refuse {
            code: "busy".into(),
        });

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 120).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(
            seat.state,
            SeatState::Standby,
            "the seat stays while its close is refused"
        );
        let pending = store
            .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
            .unwrap();
        assert_eq!(
            pending.as_deref(),
            Some("T-1"),
            "its review is not taken from it yet"
        );

        // The close works on the next tick: the transition and the clearing of
        // the reservation land together.
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 140).unwrap();
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Releasing, "the seat leaves");
        let pending = store
            .read(|tx| tx.get_meta("engine.review_pending.p:r-1"))
            .unwrap();
        assert_eq!(pending.as_deref(), Some(""), "its review leaves with it");
    }

    /// T-259: a reviewer parked in NeedsCheck with no task and no agent in its
    /// pane is released by the engine — the captain is not asked to check an
    /// agent that no longer exists. A NeedsCheck seat that still holds a task,
    /// or whose pane holds an agent, is left as it was.
    #[test]
    fn a_needs_check_reviewer_without_a_task_and_an_agent_is_released() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        let mut herdr = FakeHerdr::new();
        // The seat is parked in NeedsCheck with no job (its session resume ran
        // out); its pane is an empty shell.
        store
            .write(|tx| {
                tx.clear_seat_task("p:r-1")?;
                tx.set_seat_state("p:r-1", SeatState::NeedsCheck, Some("resume timed out"), T0)?;
                Ok(())
            })
            .unwrap();
        herdr.add_shell("w2:p2");

        let released = release_dead_temps(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        assert_eq!(released, vec!["p:r-1".to_string()]);
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Released);
        let binding = store
            .read(|tx| tx.get_binding("p:r-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(
            binding.status,
            BindingStatus::Void,
            "its binding ends with it"
        );
        assert_eq!(exits(&herdr), 1, "its pane is closed");

        // A NeedsCheck reviewer that still holds a task waits for the captain
        // (T-259: only one with no task is released).
        store
            .write(|tx| {
                tx.set_seat_state("p:r-1", SeatState::NeedsCheck, Some("resume timed out"), T0)?;
                tx.set_seat_task("p:r-1", "T-1")?;
                tx.set_binding_status("p:r-1", 1, BindingStatus::Active)?;
                Ok(())
            })
            .unwrap();
        assert!(release_dead_temps(&mut store, &mut herdr, "p", T0 + 20)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:r-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::NeedsCheck
        );

        // A NeedsCheck reviewer with no task whose pane holds an agent is a
        // reviewer a human has to look at: it keeps its slot.
        store
            .write(|tx| {
                tx.clear_seat_task("p:r-1")?;
                tx.set_seat_state("p:r-1", SeatState::NeedsCheck, Some("resume timed out"), T0)?;
                Ok(())
            })
            .unwrap();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        assert!(release_dead_temps(&mut store, &mut herdr, "p", T0 + 30)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:r-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::NeedsCheck
        );
    }

    /// B02-04: a parked reviewer that runs no reviewer is released — the slot
    /// is free — while a parked one whose agent still runs (and a pane that
    /// cannot be read) keeps its slot.
    #[test]
    fn a_parked_reviewer_without_an_agent_is_released_and_a_live_one_is_not() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        let mut herdr = FakeHerdr::new();
        // The seat is parked; its pane is an empty shell.
        store
            .write(|tx| {
                tx.set_seat_state("p:r-1", SeatState::Unknown, Some("worktree_open"), T0)?;
                Ok(())
            })
            .unwrap();
        herdr.add_shell("w2:p2");

        let released = release_dead_temps(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        assert_eq!(released, vec!["p:r-1".to_string()]);
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Released);
        let binding = store
            .read(|tx| tx.get_binding("p:r-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(
            binding.status,
            BindingStatus::Void,
            "its binding ends with it"
        );

        // The same seat with an agent in its pane and a live binding: it is a
        // reviewer, not a dead seat — it keeps its slot.
        store
            .write(|tx| {
                tx.set_binding_status("p:r-1", 1, BindingStatus::Active)?;
                tx.set_seat_state("p:r-1", SeatState::Unknown, Some("worktree_open"), T0)?;
                Ok(())
            })
            .unwrap();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        assert!(release_dead_temps(&mut store, &mut herdr, "p", T0 + 20)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:r-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Unknown
        );

        // A pane that cannot be read is an observation failure, not an
        // absence: the seat keeps its slot (design/08).
        herdr.observe_fails = true;
        assert!(release_dead_temps(&mut store, &mut herdr, "p", T0 + 30)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:r-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Unknown
        );
    }

    /// T-1 was handed in: its task is `Verifying` and its attempt is
    /// `Submitted` with a candidate — what a reviewer works on.
    fn hand_in(store: &mut Store) {
        store
            .write(|tx| {
                tx.insert_attempt(&gear_store::AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-1".into(),
                    n: 1,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Submitted,
                    candidate: Some("abc1234".into()),
                    report: None,
                    safe_point: None,
                    started: T0,
                    updated: T0,
                })
            })
            .unwrap();
    }

    /// The Git a review start records: the fixture has no real repository.
    #[derive(Debug)]
    struct NoGit;
    impl crate::review::ReviewGit for NoGit {
        fn run(&self, _path: &str, _args: &[&str]) -> Result<String, String> {
            Ok(String::new())
        }
    }

    fn review_cfg() -> crate::EngineCfg {
        let mut cfg = crate::EngineCfg {
            review_git: std::sync::Arc::new(NoGit),
            ..Default::default()
        };
        for kind in ["codex", "opencode", "claude"] {
            cfg.profiles
                .insert(kind.to_string(), gear_herdr::builtin(kind).unwrap());
        }
        cfg
    }

    /// T-264: a reviewer whose agent died in the middle of a review holds no
    /// reviewer at all — the seat leaves, its pane goes, and the task keeps
    /// waiting in `Verifying` for a reviewer that comes from the next tick.
    #[test]
    fn an_active_reviewer_whose_agent_is_gone_is_released() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        hand_in(&mut store);
        let mut herdr = FakeHerdr::new();
        // An empty shell: the pane holds no agent.
        herdr.add_shell("w2:p2");

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 120).unwrap();

        assert_eq!(report.released, vec!["p:r-1".to_string()], "{report:?}");
        assert!(report.failed.is_empty(), "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Released, "the slot is free");
        assert_eq!(seat.task_id, None, "its job binding ended");
        let binding = store
            .read(|tx| tx.get_binding("p:r-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(
            binding.status,
            BindingStatus::Void,
            "the dead pane is not reused"
        );
        assert!(removes(&herdr).is_empty(), "its worktree is kept");
        assert!(
            herdr
                .calls
                .iter()
                .any(|call| matches!(call, Call::PaneClose { pane } if pane == "w2:p2")),
            "its pane is closed: {:?}",
            herdr.calls
        );
        // Nothing is sent to the lane, and the task keeps its hand-in.
        let task = store.read(|tx| tx.get_task("p", "T-1")).unwrap().unwrap();
        assert_eq!(
            task.state,
            TaskState::Verifying,
            "the hand-in still waits for a review"
        );
        assert!(!herdr
            .calls
            .iter()
            .any(|call| matches!(call, Call::Prompt { pane, .. } if pane == "w2:p2")));
    }

    /// T-264: with the dead seat free, the normal `start_reviews` pass starts
    /// the review of the same task again.
    #[test]
    fn the_review_starts_again_on_a_free_seat() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        hand_in(&mut store);
        let mut herdr = FakeHerdr::new();
        herdr.add_shell("w2:p2");

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 120).unwrap();
        assert_eq!(report.released, vec!["p:r-1".to_string()], "{report:?}");

        let cfg = review_cfg();
        let report = crate::review::start_reviews(
            &mut store,
            &mut herdr,
            &cfg,
            &cfg.profiles,
            "p",
            T0 + 130,
        )
        .unwrap();

        assert_eq!(
            report.started.len(),
            1,
            "the review of T-1 starts again: {report:?}"
        );
        let seat = store
            .read(|tx| tx.get_seat(&report.started[0]))
            .unwrap()
            .unwrap();
        assert_eq!(seat.state, SeatState::Active, "the review runs again");
        assert_eq!(seat.task_id.as_deref(), Some("T-1"));
        assert_eq!(
            store
                .read(|tx| tx.get_task("p", "T-1"))
                .unwrap()
                .unwrap()
                .state,
            TaskState::Verifying
        );
    }

    /// T-264: a pane that cannot be read is an observation failure, not an
    /// absence (design/08): the seat keeps its task and its state.
    #[test]
    fn an_agent_read_failure_keeps_the_reviewer() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        hand_in(&mut store);
        let mut herdr = FakeHerdr::new();
        herdr.observe_fails = true;

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 120).unwrap();

        assert!(report.released.is_empty(), "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active, "not released on a guess");
        assert_eq!(seat.task_id.as_deref(), Some("T-1"), "its job is kept");
        let binding = store
            .read(|tx| tx.get_binding("p:r-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(binding.status, BindingStatus::Active, "its binding is kept");
        assert!(!herdr
            .calls
            .iter()
            .any(|call| matches!(call, Call::PaneClose { .. })));
    }

    /// T-264: a reviewer whose pane holds its agent is a working reviewer: it
    /// is left alone.
    #[test]
    fn an_active_reviewer_with_its_agent_is_untouched() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        hand_in(&mut store);
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 120).unwrap();

        assert!(report.released.is_empty(), "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active);
        assert_eq!(seat.task_id.as_deref(), Some("T-1"));
        let binding = store
            .read(|tx| tx.get_binding("p:r-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(binding.status, BindingStatus::Active);
        assert_eq!(exits(&herdr), 0, "its pane stays open");
    }

    /// A reviewer started a moment ago is not "gone": Herdr may not report
    /// its agent yet (another project's loop of 383 starts, 2026-10-29).
    #[test]
    fn a_reviewer_just_started_is_not_released_as_gone() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        hand_in(&mut store);
        let mut herdr = FakeHerdr::new();
        herdr.add_shell("w2:p2");

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        assert!(report.released.is_empty(), "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active, "it keeps its slot");
        assert_eq!(seat.task_id.as_deref(), Some("T-1"), "and its job");
        assert!(!herdr
            .calls
            .iter()
            .any(|call| matches!(call, Call::PaneClose { .. })));
    }

    /// The third "agent gone" of the same task and attempt parks the seat and
    /// tells the captain: no loop of starts.
    #[test]
    fn a_reviewer_gone_three_times_is_parked_and_the_captain_told() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        hand_in(&mut store);
        store
            .write(|tx| {
                tx.insert_seat(&SeatRow {
                    id: "p:captain".into(),
                    project: "p".into(),
                    role: SeatRole::Captain,
                    name: "captain".into(),
                    profile: "claude".into(),
                    generation: 1,
                    state: SeatState::Active,
                    state_since: T0,
                    state_reason: None,
                    task_id: None,
                })?;
                tx.set_meta("engine.review_agent_gone.p.T-1.1", "2")
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_shell("w2:p2");

        let report = release_finished_reviews(&mut store, &mut herdr, "p", T0 + 120).unwrap();

        assert!(report.released.is_empty(), "{report:?}");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::NeedsCheck, "{seat:?}");
        assert!(
            seat.state_reason
                .as_deref()
                .unwrap_or_default()
                .contains("3 times for T-1 attempt 1"),
            "{seat:?}"
        );
        let items = store
            .read(|tx| tx.thread_messages("p", "review:T-1:agent-gone"))
            .unwrap();
        assert_eq!(items.len(), 1, "one captain item");
    }

    /// A seat that arrives Releasing keeps the reason it was released for.
    #[test]
    fn a_gone_reviewer_keeps_its_reason_when_released() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        hand_in(&mut store);
        let mut herdr = FakeHerdr::new();
        herdr.add_shell("w2:p2");

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 120).unwrap();

        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Released);
        assert_eq!(
            seat.state_reason.as_deref(),
            Some("its agent is gone mid-review")
        );
    }

    /// T-398: every release writes one line in the engine log — which seat,
    /// which generation, the state it left, why it goes, and which step of the
    /// tick asked for it.
    #[test]
    fn a_release_logs_its_reason_and_its_caller() {
        // This thread may have logged for an earlier test.
        let _ = take_release_log();
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        // An idle reviewer: no lane works (W = 0), so §3.6 releases it.
        store
            .write(|tx| tx.set_seat_state("p:r-1", SeatState::Standby, Some("review done"), T0))
            .unwrap();

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        let log = take_release_log();
        assert_eq!(
            log,
            vec!["release p:r-1 gen=1 from=standby reason=idle reviewer released caller=idle-standby"
                .to_string()],
            "{log:?}"
        );

        // The next tick frees the seat: that release was decided above, so it
        // is in the log once, not twice.
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 20).unwrap();
        assert!(take_release_log().is_empty(), "one line per release");
        let seat = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Released);
    }

    /// T-398: a seat another step released — the captain let it go — says so
    /// in the log of the sweep that frees it.
    #[test]
    fn a_seat_the_captain_released_names_its_caller_in_the_log() {
        let _ = take_release_log();
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        // `gear admin seat release` (gear-app/plan.rs): the task binding ends
        // and the seat waits for the engine to close its pane.
        store
            .write(|tx| {
                tx.clear_seat_task("p:r-1")?;
                tx.set_seat_state(
                    "p:r-1",
                    SeatState::Releasing,
                    Some("released by the captain: it was idle"),
                    T0,
                )
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_shell("w2:p2");

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        let log = take_release_log();
        assert_eq!(
            log,
            vec![
                "release p:r-1 gen=1 from=releasing reason=released by the captain: it was idle caller=captain"
                    .to_string()
            ],
            "{log:?}"
        );
    }

    /// T-398: a reviewer that leaves because its job is gone logs the step that
    /// found it (`job-gone`) and the job it did.
    #[test]
    fn a_reviewer_whose_job_is_gone_logs_the_step_and_the_job() {
        let _ = take_release_log();
        // The task it works on is cancelled: the review it waited for is gone.
        let mut store = world(TaskState::Cancelled, "w2:p2", "codex");
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();

        let log = take_release_log();
        assert_eq!(
            log,
            vec!["release p:r-1 gen=1 from=active reason=review done caller=job-gone".to_string()],
            "{log:?}"
        );
    }

    /// T-467: a seat stays warm for its role's idle time; the sweep does not
    /// release it at the moment the lanes stop working.
    #[test]
    fn an_idle_reviewer_waits_its_release_idle_min() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        store
            .write(|tx| {
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = project.config_toml.replace(
                    "reviewer_release_idle_min = 0",
                    "reviewer_release_idle_min = 30",
                );
                tx.update_project(&project)
            })
            .unwrap();
        store
            .write(|tx| tx.set_seat_state("p:r-1", SeatState::Standby, Some("review done"), T0))
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 10).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:r-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Standby,
            "inside the idle time the seat stays warm"
        );

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 30 * 60 + 1).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:r-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Releasing,
            "after its idle time the seat goes"
        );
    }

    /// By default an idle reviewer is kept: with no idle time set, a Standby
    /// reviewer stays up for hours with no lane working while the project still
    /// has work (T-546: a project with no unfinished task releases it at once).
    #[test]
    fn an_idle_reviewer_is_kept_by_default() {
        let mut store = world(TaskState::Ready, "w2:p2", "codex");
        store
            .write(|tx| {
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = project
                    .config_toml
                    .replace("reviewer_release_idle_min = 0\n", "");
                tx.update_project(&project)
            })
            .unwrap();
        store
            .write(|tx| tx.set_seat_state("p:r-1", SeatState::Standby, Some("review done"), T0))
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 6 * 3600).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:r-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Standby,
            "an idle reviewer stays up"
        );
    }

    /// T-467: a raise the user confirmed returns to the configured count by
    /// itself when no hand-in waits; only idle extra seats go, and a running
    /// review is not interrupted.
    #[test]
    fn a_raise_returns_to_the_configured_count_without_interrupting_a_review() {
        let mut store = world(TaskState::Verifying, "w2:p2", "codex");
        store
            .write(|tx| {
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = project
                    .config_toml
                    .replace("temps = 2", "temps = 4")
                    .replace(
                        "reviewer_release_idle_min = 0",
                        "reviewer_release_idle_min = 1",
                    );
                tx.update_project(&project)?;
                // The running review r-1 holds: T-1 has a handed-in attempt
                // and no verdict.
                tx.insert_attempt(&gear_store::AttemptRow {
                    session_ref: None,
                    session_cli: Some("codex".into()),
                    session_action: None,
                    sent_at: Some(T0),
                    project: "p".into(),
                    task: "T-1".into(),
                    n: 1,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Submitted,
                    candidate: Some("abc1234".into()),
                    report: None,
                    safe_point: None,
                    started: T0,
                    updated: T0,
                })?;
                // Seven more seats: r-2..r-8, all idle standby.
                for i in 2..=8 {
                    let name = format!("r-{i}");
                    let pane = format!("w2:p{}", i + 1);
                    testing::seed_active_seat(tx, "p", &name, SeatRole::Temp, &pane, "codex", T0)?;
                    tx.set_seat_state(
                        &format!("p:{name}"),
                        SeatState::Standby,
                        Some("review done"),
                        T0,
                    )?;
                }
                // The raise the plan applied: 4 -> 8 until no hand-in waits.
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
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        for i in 2..=8 {
            herdr.add_agent(
                &format!("w2:p{}", i + 1),
                "codex",
                gear_herdr::AgentStatus::Idle,
            );
        }

        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 61).unwrap();

        let seats = store.read(|tx| tx.seats_of_project("p")).unwrap();
        let released = seats
            .iter()
            .filter(|seat| seat.role == SeatRole::Temp && seat.state == SeatState::Releasing)
            .count();
        let standby = seats
            .iter()
            .filter(|seat| seat.role == SeatRole::Temp && seat.state == SeatState::Standby)
            .count();
        assert_eq!(released, 4, "the four extra seats go: {seats:?}");
        assert_eq!(standby, 3, "three idle seats stay with the running one");
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:r-1"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Active,
            "the running review is not interrupted"
        );
        // The four seats are on their way out; the next tick frees their
        // slots, and only then is the count back at the configured one.
        release_finished_reviews(&mut store, &mut herdr, "p", T0 + 62).unwrap();
        let seats = store.read(|tx| tx.seats_of_project("p")).unwrap();
        eprintln!(
            "after second tick: {:?}",
            seats
                .iter()
                .map(|s| (
                    s.name.clone(),
                    s.state.as_str(),
                    s.state_reason.clone(),
                    s.task_id.clone()
                ))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta("engine.review_raise.p"))
                .unwrap()
                .as_deref(),
            Some(""),
            "the raise ended"
        );
        let decisions = store.read(|tx| tx.decisions_of("p", "")).unwrap();
        assert!(
            decisions
                .iter()
                .any(|decision| decision.what.contains("reviewers back to 4")),
            "the return is recorded: {decisions:?}"
        );
    }

    /// T-630: an idle reviewer's `- restart` exits its agent and starts it
    /// again in the same pane and worktree, its seat and generation kept.
    #[test]
    fn restart_of_an_idle_reviewer_keeps_its_seat_and_pane() {
        let mut store = Store::open_in_memory().unwrap();
        let mut herdr = FakeHerdr::new();
        let seat = store
            .write(|tx| {
                tx.insert_project(&ProjectRow {
                    id: "p".into(),
                    herdr_session: "sess".into(),
                    config_toml: CONFIG.into(),
                    config_version: 1,
                    quota_lanes: 1,
                    quota_temps: 2,
                    quota_includes_captain: false,
                    plan_version: 0,
                    created: T0,
                })?;
                let seat = testing::seed_active_seat(
                    tx,
                    "p",
                    "review-1",
                    SeatRole::Temp,
                    "w2:p1",
                    "codex",
                    T0,
                )?;
                tx.set_seat_state(&seat.id, SeatState::Standby, Some("review done"), T0)?;
                tx.set_meta(
                    &crate::onboard::worktree_path_key("p:review-1"),
                    "/fake-worktrees/p-review-1",
                )?;
                tx.set_meta(
                    "engine.restart-request.p:review-1",
                    &serde_json::json!({ "at": T0 }).to_string(),
                )?;
                Ok(seat)
            })
            .unwrap();
        herdr.add_agent_named(
            "w2:p1",
            "codex",
            gear_herdr::AgentStatus::Idle,
            "p-review-1",
        );
        let cfg = review_cfg();

        // Tick 1: the goodbye goes out, the agent is still there.
        let first =
            restart_reviewers(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T0 + 10).unwrap();
        assert!(first.is_empty(), "{first:?}");
        assert!(
            herdr.calls.iter().any(|call| matches!(
                call,
                Call::Prompt { pane, text, .. } if pane == "w2:p1" && text == "/quit"
            )),
            "the goodbye went to the seat's pane"
        );

        // The agent leaves its pane.
        herdr.add_shell("w2:p1");
        let second =
            restart_reviewers(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T0 + 20).unwrap();
        assert!(second.is_empty(), "{second:?}");

        // Tick 3: the agent starts again in the same pane.
        let third =
            restart_reviewers(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T0 + 30).unwrap();
        assert_eq!(third, vec!["p:review-1".to_string()]);
        let after = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        assert_eq!(after.state, SeatState::Standby, "the seat stays warm");
        assert_eq!(after.generation, seat.generation, "the generation is kept");
        assert!(after.task_id.is_none(), "no job");
        let start = herdr
            .calls
            .iter()
            .find_map(|call| match call {
                Call::AgentStart { pane, kind, .. } => Some((pane.clone(), kind.clone())),
                _ => None,
            })
            .expect("the agent was started again");
        assert_eq!(start, ("w2:p1".to_string(), "codex".to_string()));
        assert_eq!(
            store
                .read(|tx| tx.get_meta("engine.restart-request.p:review-1"))
                .unwrap()
                .as_deref(),
            Some(""),
            "the request is done"
        );
    }

    /// T-630: a working reviewer is not cut off: its restart waits for the
    /// verdict, then runs.
    #[test]
    fn restart_of_a_working_reviewer_waits_for_its_verdict() {
        let mut store = world(TaskState::Verifying, "w2:p1", "codex");
        let mut herdr = FakeHerdr::new();
        herdr.add_agent_named("w2:p1", "codex", gear_herdr::AgentStatus::Working, "p-r-1");
        store
            .write(|tx| {
                tx.set_meta(
                    &crate::onboard::worktree_path_key("p:r-1"),
                    "/fake-worktrees/p-r-1",
                )?;
                tx.set_meta(
                    "engine.restart-request.p:r-1",
                    &serde_json::json!({ "at": T0 }).to_string(),
                )
            })
            .unwrap();
        let cfg = review_cfg();

        // The review is in flight: nothing happens.
        let first =
            restart_reviewers(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T0 + 10).unwrap();
        assert!(first.is_empty(), "{first:?}");
        assert!(herdr.calls.is_empty(), "nothing was sent to the seat");

        // The verdict puts the seat back in Standby with no job.
        store
            .write(|tx| {
                tx.clear_seat_task("p:r-1")?;
                tx.set_seat_state("p:r-1", SeatState::Standby, Some("review done"), T0 + 20)
            })
            .unwrap();
        let second =
            restart_reviewers(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T0 + 30).unwrap();
        assert!(second.is_empty(), "{second:?}");
        assert!(
            herdr.calls.iter().any(|call| matches!(
                call,
                Call::Prompt { pane, text, .. } if pane == "w2:p1" && text == "/quit"
            )),
            "the goodbye went out after the verdict"
        );

        herdr.add_shell("w2:p1");
        restart_reviewers(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T0 + 40).unwrap();
        let restarted =
            restart_reviewers(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T0 + 50).unwrap();
        assert_eq!(restarted, vec!["p:r-1".to_string()]);
        let after = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(after.state, SeatState::Standby);
        assert!(after.task_id.is_none());
    }

    /// spider M1.1: a working reviewer whose agent stopped (a quota line)
    /// never gives the verdict its restart waits for: its agent is told to
    /// quit, and once it is gone the seat is let go and its review starts
    /// again.
    #[test]
    fn restart_of_a_stuck_working_reviewer_lets_it_go_with_its_review() {
        let mut store = world(TaskState::Verifying, "w2:p1", "codex");
        let mut herdr = FakeHerdr::new();
        herdr.add_agent_named("w2:p1", "codex", gear_herdr::AgentStatus::Idle, "p-r-1");
        store
            .write(|tx| {
                tx.set_meta(
                    "engine.restart-request.p:r-1",
                    &serde_json::json!({ "at": T0 }).to_string(),
                )
            })
            .unwrap();
        let cfg = review_cfg();

        let first =
            restart_reviewers(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T0 + 10).unwrap();
        assert!(first.is_empty(), "{first:?}");
        assert!(
            herdr.calls.iter().any(|call| matches!(
                call,
                Call::Prompt { pane, text, .. } if pane == "w2:p1" && text == "/quit"
            )),
            "the stopped agent is told to quit"
        );

        herdr.add_shell("w2:p1");
        let second =
            restart_reviewers(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T0 + 20).unwrap();
        assert_eq!(second, vec!["p:r-1".to_string()]);
        let after = store.read(|tx| tx.get_seat("p:r-1")).unwrap().unwrap();
        assert_eq!(after.state, SeatState::Releasing, "the seat is let go");
        assert!(after.task_id.is_none(), "its review goes back to the queue");
    }
}
