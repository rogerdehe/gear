//! Changing a lane's **CLI** (T-35): the quota fallback needs a model that
//! runs on another CLI.
//!
//! The engine waits for the agent to stop, closes it, starts the next CLI in
//! the same pane and worktree with the arguments of its chain entry, records
//! the model and delivers "Continue T-<n>". No session crosses CLIs: the new
//! agent starts from the git state of the pane, and the lane is told to carry
//! on with its task.
//!
//! The restart is a **state machine across ticks** (like the in-place switch
//! of T-33): the plan (the target model, the CLI, its arguments and the
//! phase) is durable in the seat's meta before the first key, so an engine
//! restart in the middle continues the plan instead of starting a second
//! agent.
//!
//! The seat leaves `Active` **before** its agent goes: a seat whose agent is
//! gone reaches the captain (L-56), and a planned restart is not a loss. The
//! seat comes back as `Active` when the new agent is up.

use gear_app::config::ModelEntry;
use gear_herdr::{AgentStatus, HerdrAct, Outcome, Profile};
use gear_model::state::require_transition;
use gear_model::{ErrorCode, GearError, GearResult, OpKind, OpState, SeatRole, SeatState, Ts};
use gear_store::{BindingRow, BindingStatus, SeatRow, Store};

use crate::model::{model_meta_key, model_start, start_args};
use crate::EngineCfg;

/// The phases of a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The agent must be stopped before it is closed.
    Stop,
    /// The exit keys were sent (or may have been): the agent must be gone.
    Exit,
    /// T-604: the old agent keeps its pane; a new pane is split for the next
    /// CLI.
    Split,
    /// The agent is gone (or the new pane is ready): the new CLI is started.
    Start,
    /// The new agent is up: the model, the seat and the Continue are booked.
    Finish,
    /// T-605: the seat is rebound to the new pane and the Continue is on its
    /// way; the old agent exits and its pane is closed last.
    Close,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::Stop => "stop",
            Phase::Exit => "exit",
            Phase::Split => "split",
            Phase::Start => "start",
            Phase::Finish => "finish",
            Phase::Close => "close",
        }
    }

    fn parse(text: &str) -> Option<Phase> {
        match text {
            "stop" => Some(Phase::Stop),
            "exit" => Some(Phase::Exit),
            "split" => Some(Phase::Split),
            "start" => Some(Phase::Start),
            "finish" => Some(Phase::Finish),
            "close" => Some(Phase::Close),
            _ => None,
        }
    }
}

/// The plan of a restart, durable in the seat's meta before the first key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The model the seat will run on.
    pub model: String,
    /// The CLI that runs it (the Herdr agent kind).
    pub cli: String,
    /// The arguments of the chain entry, after the model flag.
    pub args: Vec<String>,
    /// The generation the new agent gets; 0 while it is not reserved.
    pub generation: i64,
    /// T-604: the pane split for the next CLI when it differs from the current
    /// one. Stored before the split's next step, so an engine restart never
    /// splits twice.
    pub new_pane: Option<String>,
    /// T-604: the generation and profile the old agent keeps while a split
    /// start is under way; a failed start restores them.
    pub old_generation: i64,
    pub old_profile: Option<String>,
    pub phase: Phase,
    /// How many ticks the current phase has waited.
    pub waited: i64,
    /// When the current phase began, and when the restart began (T-407): the
    /// durable times its probe lines are measured from.
    pub at: Ts,
    pub started: Ts,
    /// Original CLI and same-CLI session, retained across engine restarts.
    pub old_cli: String,
    pub resume: Option<String>,
    pub resume_required: bool,
    pub profile_name: Option<String>,
    /// T-465: whether the switch happens at once instead of at the seat's next
    /// safe point. The outgoing agent is told to wrap up, and the engine exits
    /// it after `grace_s` whether or not it handed in.
    pub at_once: bool,
    /// How long the outgoing agent has to wrap up, in seconds.
    pub grace_s: i64,
    /// When the wrap-up message went out (0 = not yet).
    pub wrap_at: Ts,
    /// Whether the wrap-up message went out.
    pub wrapped: bool,
    /// The handover document written for the incoming agent.
    pub handover_doc: Option<String>,
    /// T-605: the old agent's goodbye went out (a split switch closes its pane
    /// only after the agent is gone).
    pub exit_sent: bool,
}

/// How many ticks a phase may wait before the seat needs a human. A pane
/// that never becomes a shell, or an agent that never goes, must not hang the
/// lane forever.
const MAX_WAIT: i64 = 30;

/// The plan of a seat's restart, if one is unfinished.
pub fn pending(store: &mut Store, seat_id: &str) -> GearResult<Option<Plan>> {
    let Some(raw) = meta_get(store, &plan_key(seat_id))? else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let Ok(record) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(None);
    };
    let text = |key: &str| {
        record
            .get(key)
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let phase = record
        .get("phase")
        .and_then(|value| value.as_str())
        .and_then(Phase::parse);
    let Some(phase) = phase else { return Ok(None) };
    let model = text("model");
    let cli = text("cli");
    if cli.is_empty() {
        return Ok(None);
    }
    let args = record
        .get("args")
        .and_then(|value| value.as_array())
        .map(|args| {
            args.iter()
                .filter_map(|arg| arg.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(Some(Plan {
        model,
        cli,
        args,
        generation: record
            .get("generation")
            .and_then(|value| value.as_i64())
            .unwrap_or(0),
        new_pane: record
            .get("new_pane")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        old_generation: record
            .get("old_generation")
            .and_then(|v| v.as_i64())
            .unwrap_or(0),
        old_profile: record
            .get("old_profile")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        phase,
        old_cli: text("old_cli"),
        resume: record
            .get("resume")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        resume_required: record
            .get("resume_required")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        profile_name: record
            .get("profile_name")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        at_once: record
            .get("at_once")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        grace_s: record.get("grace_s").and_then(|v| v.as_i64()).unwrap_or(0),
        wrap_at: record.get("wrap_at").and_then(|v| v.as_i64()).unwrap_or(0),
        wrapped: record
            .get("wrapped")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        handover_doc: record
            .get("handover_doc")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        exit_sent: record
            .get("exit_sent")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        waited: record
            .get("waited")
            .and_then(|value| value.as_i64())
            .unwrap_or(0),
        at: record
            .get("at")
            .and_then(|value| value.as_i64())
            .unwrap_or(0),
        started: record
            .get("started")
            .and_then(|value| value.as_i64())
            .unwrap_or(0),
    }))
}

/// Forget a plan (after the restart finished, or when the seat was flagged).
pub fn clear_pending(store: &mut Store, seat_id: &str) -> GearResult<()> {
    meta_set(store, &plan_key(seat_id), "")
}

/// The meta key of a seat's restart plan, for callers that clear it inside
/// their own transaction.
pub fn pending_meta_key(seat_id: &str) -> String {
    plan_key(seat_id)
}

/// The CLI the seat runs on now: the kind of its live binding. `None` when
/// the seat has no binding.
pub(crate) fn current_cli(store: &mut Store, seat: &SeatRow) -> GearResult<Option<String>> {
    let binding = store.read(|tx| tx.get_binding(&seat.id, seat.generation))?;
    Ok(binding.map(|binding| binding.kind))
}

/// The pane of the seat's live binding.
pub(crate) fn pane_of(store: &mut Store, seat: &SeatRow) -> GearResult<Option<String>> {
    let binding = store.read(|tx| tx.get_binding(&seat.id, seat.generation))?;
    Ok(binding.map(|binding| binding.pane_id))
}

/// The profile that drives `kind`: the one named after it, else the first
/// with that kind. `None` when no profile drives that CLI.
pub(crate) fn profile_for_kind<'a>(
    profiles: &'a std::collections::BTreeMap<String, Profile>,
    kind: &'a str,
) -> Option<(&'a str, &'a Profile)> {
    profiles
        .get(kind)
        .filter(|profile| profile.kind == kind)
        .map(|profile| (kind, profile))
        .or_else(|| {
            profiles
                .iter()
                .find(|(_, profile)| profile.kind == kind)
                .map(|(name, profile)| (name.as_str(), profile))
        })
}

/// When an agent switch happens (T-465): at the seat's next safe point, or
/// at once — the outgoing agent is told to wrap up, and the engine exits it
/// after the configured grace period whether or not it handed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum When {
    SafePoint,
    AtOnce,
}

/// Start (or continue) the cross-CLI restart of `seat` on the CLI of
/// `entry`, at the seat's next safe point.
///
/// `entry` is the chain entry that needs another CLI. `None` when a plan is
/// already running.
pub(crate) fn advance(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, Profile>,
    project: &str,
    seat: &SeatRow,
    entry: Option<&ModelEntry>,
    now: Ts,
) -> GearResult<Option<String>> {
    advance_when(
        store,
        herdr,
        cfg,
        profiles,
        project,
        seat,
        entry,
        When::SafePoint,
        now,
    )
}

/// T-665: carry out the captain's `- restart <lane>` requests through the
/// at-once restart path, on the lane's current model. A lane that is not
/// `Active` keeps its flag for a later tick; the plan continues on later ticks
/// through the pending-plan step.
pub fn restart_lanes(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, Profile>,
    project: &str,
    now: Ts,
) -> GearResult<Vec<String>> {
    let mut restarted = Vec::new();
    for seat in store.read(|tx| tx.seats_of_project(project))? {
        if seat.role != SeatRole::Lane || seat.state != SeatState::Active {
            continue;
        }
        let flag = restart_request(store, &seat.id)?;
        if flag.is_none() {
            continue;
        }
        if pending(store, &seat.id)?.is_some() || crate::switch::pending(store, &seat.id)?.is_some()
        {
            continue;
        }
        let Some(cli) = current_cli(store, &seat)? else {
            continue;
        };
        let config = gear_app::config::latest(store, project)?;
        let chain = crate::model::role_chain(&config, &seat.name);
        let model = store
            .read(|tx| tx.get_meta(&model_meta_key(&seat.id)))?
            .filter(|value| !value.is_empty())
            .or_else(|| chain.first().map(|entry| entry.model().to_string()));
        let Some(model) = model else {
            continue;
        };
        let args = chain
            .iter()
            .find(|entry| entry.model() == model)
            .map(|entry| entry.args().to_vec())
            .unwrap_or_default();
        let target = ModelEntry::Entry(gear_app::config::ModelSpec {
            model,
            cli: Some(cli),
            args,
            context_window_k: None,
        });
        // The request has its own key (T-709): consume it before the plan is
        // written, so a pending plan is left as it is.
        store.write(|tx| tx.set_meta(&format!("engine.restart-request.{}", seat.id), ""))?;
        advance_when(
            store,
            herdr,
            cfg,
            profiles,
            project,
            &seat,
            Some(&target),
            When::AtOnce,
            now,
        )?;
        restarted.push(seat.id.clone());
    }
    Ok(restarted)
}

/// [`advance`] with the switch's timing: an at-once switch tells the outgoing
/// agent to wrap up and commit, waits `[timing].switch_grace_min` (default 10
/// minutes), then exits it whether or not it handed in (T-465).
pub(crate) fn advance_when(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, Profile>,
    project: &str,
    seat: &SeatRow,
    entry: Option<&ModelEntry>,
    when: When,
    now: Ts,
) -> GearResult<Option<String>> {
    let mut plan = match pending(store, &seat.id)? {
        Some(mut plan) => {
            // T-661: a later `[timing] switch_at_once = true` speeds up a
            // switch that is still waiting to stop. It is never downgraded: an
            // at-once plan stays at-once, and a plan past `Phase::Stop` is
            // left alone.
            if plan.phase == Phase::Stop && !plan.at_once {
                let at_once = gear_app::config::latest(store, project)
                    .ok()
                    .is_some_and(|config| config.timing.switch_at_once);
                if at_once {
                    plan.at_once = true;
                    plan.grace_s = grace_seconds(store, project, When::AtOnce);
                    set_pending(store, &seat.id, &plan)?;
                }
            }
            plan
        }
        None => {
            let entry = entry.ok_or_else(|| {
                GearError::new(
                    ErrorCode::BadFormat,
                    format!("seat {} has no restart target", seat.id),
                )
            })?;
            let cli = entry.cli().ok_or_else(|| {
                GearError::new(
                    ErrorCode::BadFormat,
                    format!("the model {} names no CLI", entry.model()),
                )
            })?;
            let old_cli = current_cli(store, seat)?.unwrap_or_default();
            let (mut resume_required, resume) = if old_cli == cli {
                store.read(|tx| {
                    let Some(round) = tx.open_round_of_seat(&seat.id)? else {
                        return Ok((false, None));
                    };
                    let session = crate::session::round_session(tx, &round)?;
                    let session = session.filter(|s| !s.is_empty()).or(tx
                        .get_binding(&seat.id, seat.generation)?
                        .and_then(|binding| binding.session_ref)
                        .filter(|s| !s.is_empty()));
                    Ok((true, session))
                })?
            } else {
                (false, None)
            };
            // T-209: a same-CLI agent that has already exited cannot report
            // its session. If its bound pane is a shell and there is no
            // recoverable round/binding session, start a fresh process in the
            // same worktree instead of parking this restart forever.
            if resume_required && resume.is_none() {
                if let Some(pane) = pane_of(store, seat)? {
                    if matches!(herdr.agent_get(&pane), Ok(None)) {
                        resume_required = false;
                    }
                }
            }
            let profile_name = gear_app::config::latest(store, project)
                .ok()
                .and_then(|config| config.lanes.into_iter().find(|lane| lane.name == seat.name))
                .and_then(|lane| {
                    profiles
                        .get(&lane.profile)
                        .filter(|p| p.kind == cli)
                        .map(|_| lane.profile)
                });
            let plan = Plan {
                old_cli,
                resume,
                resume_required,
                profile_name,
                model: entry.model().to_string(),
                cli: cli.to_string(),
                args: entry.args().to_vec(),
                generation: 0,
                new_pane: None,
                old_generation: seat.generation,
                old_profile: Some(seat.profile.clone()),
                phase: Phase::Stop,
                waited: 0,
                at: now,
                started: now,
                at_once: when == When::AtOnce,
                grace_s: grace_seconds(store, project, when),
                wrap_at: 0,
                wrapped: false,
                handover_doc: None,
                exit_sent: false,
            };
            set_pending(store, &seat.id, &plan)?;
            plan
        }
    };

    // A same-CLI restart of an open round cannot safely start fresh merely
    // because its session has not been observed yet. Keep the plan pending.
    if plan.resume_required && plan.resume.is_none() {
        let pane = pane_of(store, seat)?;
        let agent = pane
            .as_ref()
            .and_then(|pane| herdr.agent_get(pane).ok().flatten());
        let session = agent
            .as_ref()
            .filter(|info| info.agent.as_deref() == Some(plan.old_cli.as_str()))
            .and_then(|info| {
                info.agent_session
                    .as_ref()
                    .map(|session| session.value.clone())
            })
            .filter(|session| !session.is_empty());
        if let Some(session) = session {
            plan.resume = Some(session);
            set_pending(store, &seat.id, &plan)?;
        } else if pane
            .as_ref()
            .is_some_and(|pane| matches!(herdr.agent_get(pane), Ok(None)))
        {
            // The persisted plan may have been created while its agent was
            // present but unable to report a session. Once that same pane is
            // a shell, use the fresh-start fallback from plan creation.
            plan.resume_required = false;
            set_pending(store, &seat.id, &plan)?;
        } else {
            return Ok(None);
        }
    }
    loop {
        let before = plan.phase;
        let began = plan.at;
        let moves_on = match plan.phase {
            Phase::Stop => stop(store, herdr, cfg, profiles, seat, &mut plan, now)?,
            Phase::Exit => exit(store, herdr, seat, &mut plan, now)?,
            Phase::Split => split(store, herdr, seat, &mut plan, now)?,
            Phase::Start => start(store, herdr, cfg, profiles, seat, &mut plan, now)?,
            Phase::Finish => {
                match finish(store, herdr, profiles, project, seat, &mut plan, now)? {
                    FinishStep::Done(line) => {
                        // T-407: the last phase's own line, with the whole
                        // restart's time in it — once it is done, not while it
                        // waits.
                        let total = now.saturating_sub(plan.started).saturating_mul(1000);
                        crate::ops::probe(
                            "restart",
                            &seat.id,
                            Phase::Finish.as_str(),
                            now.saturating_sub(plan.at).saturating_mul(1000),
                            total,
                        );
                        // The restart's own completion line, as a session
                        // action's `done` (T-407).
                        crate::ops::probe("restart", &seat.id, "done", total, total);
                        return Ok(Some(line));
                    }
                    // T-605: the seat is rebound and the Continue is on its
                    // way; the old pane is closed in the same tick's next
                    // phase.
                    FinishStep::Close => true,
                    FinishStep::Waiting => false,
                }
            }
            Phase::Close => {
                let closed = close(store, herdr, profiles, project, seat, &mut plan, now)?;
                if let Some(line) = closed {
                    let total = now.saturating_sub(plan.started).saturating_mul(1000);
                    crate::ops::probe(
                        "restart",
                        &seat.id,
                        Phase::Close.as_str(),
                        now.saturating_sub(plan.at).saturating_mul(1000),
                        total,
                    );
                    crate::ops::probe("restart", &seat.id, "done", total, total);
                    return Ok(Some(line));
                }
                false
            }
        };
        // T-407: a phase that ended here is one line of the engine log, from
        // the durable time it began with (the phase itself moved `at` on).
        if plan.phase != before {
            let step_ms = now.saturating_sub(began).saturating_mul(1000);
            let total = now.saturating_sub(plan.started).saturating_mul(1000);
            crate::ops::probe("restart", &seat.id, before.as_str(), step_ms, total);
        }
        if !moves_on {
            return Ok(None);
        }
    }
}

/// The agent must be stopped before it is closed.
#[allow(clippy::too_many_arguments)]
fn stop(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, Profile>,
    seat: &SeatRow,
    plan: &mut Plan,
    now: Ts,
) -> GearResult<bool> {
    let Some(pane) = pane_of(store, seat)? else {
        flag(store, seat, "the seat has no pane to restart in", now)?;
        clear_pending(store, &seat.id)?;
        return Ok(false);
    };
    let expected_cli = current_cli(store, seat)?;
    // T-465: an at-once switch tells the outgoing agent once to wrap up and
    // commit, writes the handover document for it, and starts the grace
    // period. The agent's own summary and notes go into that document.
    if plan.at_once && !plan.wrapped {
        crate::names::ensure(herdr, &pane, &crate::names::desired(seat));
        let facts = collect_handover(store, herdr, cfg, seat, plan, now)?;
        if let Some(facts) = &facts {
            crate::handover::write_document(cfg, facts, false)?;
            plan.handover_doc = Some(facts.doc.clone());
        }
        // Local mode: nothing is pushed, the outgoing agent only commits.
        let local = store
            .read(|tx| Ok(crate::dispatch::conventions(tx, &seat.project)))?
            .remote
            .is_local();
        let text = wrap_up_text(plan, facts.as_ref(), local);
        if let Some(name) = crate::names::live_name(herdr, &pane) {
            let _ = herdr.prompt(&name, &text);
        }
        plan.wrapped = true;
        plan.wrap_at = now;
        set_pending(store, &seat.id, plan)?;
        return Ok(false);
    }
    // The agent's status is read again right now: a stale `idle` is not
    // trusted (the rule of the in-place switch).
    match herdr.agent_get(&pane) {
        Ok(Some(info)) => {
            if info.agent.as_deref() != expected_cli.as_deref() {
                flag(
                    store,
                    seat,
                    "another agent holds the pane — needs check",
                    now,
                )?;
                clear_pending(store, &seat.id)?;
                return Ok(false);
            }
            let idle = matches!(info.agent_status, AgentStatus::Idle | AgentStatus::Done);
            // T-465: past the grace period the switch exits the agent whether
            // or not it handed in; a model that thinks for hours must not hold
            // the switch.
            let past_grace =
                plan.at_once && plan.wrapped && now >= plan.wrap_at.saturating_add(plan.grace_s);
            if !idle && !past_grace {
                // Still working: wait for it to stop.
                // A busy agent may be legitimately retrying for an arbitrary
                // time. No timeout may turn that into a failed seat.
                if plan.waited != 0 {
                    plan.waited = 0;
                    set_pending(store, &seat.id, plan)?;
                }
                return Ok(false);
            }
        }
        Ok(None) => {
            // The agent is already gone: the handover facts are still the
            // worktree's, and the next CLI may start. T-604: a CLI change still
            // gets its own pane.
            finish_handover(store, herdr, cfg, seat, plan, now)?;
            plan.phase = if plan.old_cli != plan.cli {
                Phase::Split
            } else {
                Phase::Start
            };
            plan.waited = 0;
            plan.at = now;
            set_pending(store, &seat.id, plan)?;
            return Ok(true);
        }
        Err(error) => {
            return wait(
                store,
                herdr,
                seat,
                plan,
                now,
                &format!("the pane could not be read: {}", error.0),
            );
        }
    }

    // The handover is written from the worktree as the outgoing agent leaves
    // it (T-465): after the wrap-up grace, before the exit keys.
    finish_handover(store, herdr, cfg, seat, plan, now)?;

    // T-604: a CLI change keeps the old agent in its pane and the seat on it;
    // the next CLI gets a pane of its own. The old agent is exited only after
    // the new one is up (T-605), so no exit keys go here.
    if plan.old_cli != plan.cli {
        plan.phase = Phase::Split;
        plan.waited = 0;
        plan.at = now;
        set_pending(store, &seat.id, plan)?;
        return Ok(true);
    }

    // The seat leaves the states a doorbell may reach **before** its agent
    // goes: a seat whose agent is gone reaches the captain (L-56), and a
    // planned restart is not a loss.
    leave_reachable(store, seat, plan, now)?;

    // T-134: the exit is a prompt (or keys) to the agent in this pane; an agent
    // Herdr shows unnamed refuses a prompt, so name it first.
    crate::names::ensure(herdr, &pane, &crate::names::desired(seat));

    // The exit keys go once: a second `ctrl+c` a moment later would land in
    // the shell instead of the agent.
    let cli = current_cli(store, seat)?.unwrap_or_default();
    let profile = profiles
        .get(&seat.profile)
        .filter(|profile| profile.kind == cli)
        .or_else(|| profile_for_kind(profiles, &cli).map(|(_, profile)| profile));
    let sent = match profile {
        Some(profile) if !profile.exit_command.is_none() => {
            // The CLI takes a command, not a key (grok: `/exit`). Design
            // §10.1: the command goes to the agent's name, never to the pane
            // id — a pane whose agent is gone is a shell.
            match crate::names::live_name(herdr, &pane) {
                Some(name) => {
                    herdr.prompt(&name, profile.exit_command.as_deref().unwrap_or_default())
                }
                // Without a name there is no agent to address: the command is
                // withheld rather than typed into a shell.
                None => Outcome::Refused {
                    code: "agent_not_ready".into(),
                    message: format!("the agent of pane {pane} has no name"),
                },
            }
        }
        Some(profile) if !profile.exit_keys.is_empty() => {
            herdr.send_keys(&pane, &profile.exit_keys)
        }
        _ => {
            flag(
                store,
                seat,
                &format!("the CLI {cli:?} has no way to close its agent — needs check"),
                now,
            )?;
            clear_pending(store, &seat.id)?;
            return Ok(false);
        }
    };
    match sent {
        Outcome::Ok(()) => {}
        // The effect may have happened: the agent may be gone already. It is
        // never sent twice.
        Outcome::Uncertain { .. } => {}
        Outcome::Refused { code, message } => {
            // Nothing was executed: the next tick tries again.
            return wait(
                store,
                herdr,
                seat,
                plan,
                now,
                &format!("the exit keys were refused ({code}): {message}"),
            );
        }
    }
    plan.phase = Phase::Exit;
    plan.waited = 0;
    plan.at = now;
    set_pending(store, &seat.id, plan)?;
    Ok(false)
}

/// The handover facts of this switch (T-465): whose work the incoming agent
/// takes over, the previous conversation, and the worktree as the outgoing
/// agent leaves it.
fn collect_handover(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    seat: &SeatRow,
    plan: &Plan,
    now: Ts,
) -> GearResult<Option<crate::handover::Facts>> {
    let old_model = meta_get(store, &model_meta_key(&seat.id))?.unwrap_or_default();
    let mut facts = crate::handover::collect(
        store,
        cfg,
        herdr,
        &seat.project,
        seat,
        &plan.old_cli,
        &old_model,
        &plan.cli,
        &plan.model,
        now,
    )?;
    // The document written at the wrap-up keeps its path: the stamp is the
    // switch's, not the tick's.
    if let (Some(facts), Some(doc)) = (facts.as_mut(), plan.handover_doc.as_ref()) {
        facts.doc = doc.clone();
    }
    Ok(facts)
}

/// Write the handover document from the worktree as it is now and store the
/// block for the incoming agent's packet (T-465). The generation is the one
/// the new agent will run on.
fn finish_handover(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    seat: &SeatRow,
    plan: &mut Plan,
    now: Ts,
) -> GearResult<()> {
    let Some(facts) = collect_handover(store, herdr, cfg, seat, plan, now)? else {
        return Ok(());
    };
    crate::handover::write_document(cfg, &facts, true)?;
    plan.handover_doc = Some(facts.doc.clone());
    let generation = if plan.generation > 0 {
        plan.generation
    } else {
        seat.generation + 1
    };
    crate::handover::store_block(store, &seat.id, generation, &facts)
}

/// What an at-once switch tells the outgoing agent: wrap up, commit and push,
/// write its part of the handover, then stop (T-465).
fn wrap_up_text(plan: &Plan, facts: Option<&crate::handover::Facts>, local: bool) -> String {
    let grace = if plan.grace_s > 0 {
        format!("{} minutes", plan.grace_s / 60)
    } else {
        "at once".to_string()
    };
    let document = match facts {
        Some(facts) => format!(
            " Write your summary and any notes into {} (parts 2 and 3 of the handover template, part A of the voyage's handover.md).",
            facts.doc
        ),
        None => String::new(),
    };
    let save = if local { "Commit" } else { "Commit and push" };
    format!(
        "Wrap up and commit now: the engine switches your agent to {} ({}). {save} the work on your branch.{document} Then stop: the engine exits this agent in {grace} whether or not you handed in, and the next agent takes over your work.",
        plan.cli, plan.model
    )
}

/// The grace period of an at-once switch, from `[timing].switch_grace_min`
/// (default 10 minutes); zero for a safe-point switch.
fn grace_seconds(store: &mut Store, project: &str, when: When) -> i64 {
    if when != When::AtOnce {
        return 0;
    }
    let minutes = gear_app::config::latest(store, project)
        .ok()
        .map(|config| config.timing.switch_grace_min)
        .unwrap_or(10);
    i64::from(minutes) * 60
}

/// The exit keys were sent: the agent must be gone before the next CLI
/// starts in the same pane.
fn exit(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
    plan: &mut Plan,
    now: Ts,
) -> GearResult<bool> {
    let Some(pane) = pane_of(store, seat)? else {
        flag(store, seat, "the seat has no pane to restart in", now)?;
        clear_pending(store, &seat.id)?;
        return Ok(false);
    };
    match herdr.agent_get(&pane) {
        Ok(None) => {
            // The pane is a shell again: the next CLI may start.
            plan.phase = Phase::Start;
            plan.waited = 0;
            plan.at = now;
            set_pending(store, &seat.id, plan)?;
            Ok(true)
        }
        Ok(Some(_)) => {
            // The old agent is still there: the next tick looks again.
            wait(
                store,
                herdr,
                seat,
                plan,
                now,
                "the agent is still in the pane",
            )
        }
        Err(error) => wait(
            store,
            herdr,
            seat,
            plan,
            now,
            &format!("the pane could not be read: {}", error.0),
        ),
    }
}

/// T-604: the old agent keeps its pane; a new pane is split for the next CLI
/// in the seat's worktree. The new pane's id is stored in the plan before the
/// next step, so an engine restart never splits twice.
fn split(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
    plan: &mut Plan,
    now: Ts,
) -> GearResult<bool> {
    if plan.new_pane.is_some() {
        // Already split (an engine restart between Split and Start): the
        // stored pane is the one to start in.
        plan.phase = Phase::Start;
        plan.waited = 0;
        plan.at = now;
        set_pending(store, &seat.id, plan)?;
        return Ok(true);
    }
    let Some(pane) = pane_of(store, seat)? else {
        flag(store, seat, "the seat has no pane to split", now)?;
        clear_pending(store, &seat.id)?;
        return Ok(false);
    };
    let Some(worktree) = worktree_path(store, seat)? else {
        flag(
            store,
            seat,
            "the seat has no worktree to split its pane in — needs check",
            now,
        )?;
        clear_pending(store, &seat.id)?;
        return Ok(false);
    };
    match herdr.pane_split(&pane, "right", &worktree) {
        Outcome::Ok(new_pane) => {
            plan.new_pane = Some(new_pane);
            plan.phase = Phase::Start;
            plan.waited = 0;
            plan.at = now;
            set_pending(store, &seat.id, plan)?;
            Ok(true)
        }
        Outcome::Refused { code, message } => {
            flag(
                store,
                seat,
                &format!("the pane could not be split ({code}): {message} — needs check"),
                now,
            )?;
            clear_pending(store, &seat.id)?;
            Ok(false)
        }
        Outcome::Uncertain { reason } => wait(
            store,
            herdr,
            seat,
            plan,
            now,
            &format!("pane_split uncertain: {reason}"),
        ),
    }
}

/// T-604: undo the reservation of a split start that cannot go on. The old
/// binding is Active again, the seat runs its old generation and profile, and
/// the attempt is back on it: the old agent keeps its pane and the seat.
fn restore_old_binding(store: &mut Store, seat: &SeatRow, plan: &Plan, now: Ts) -> GearResult<()> {
    if plan.generation == 0 {
        return Ok(());
    }
    let old_generation = if plan.old_generation > 0 {
        plan.old_generation
    } else {
        plan.generation - 1
    };
    store.write(|tx| {
        tx.set_meta(&env_key(&seat.id, plan.generation), "")?;
        tx.set_binding_status(&seat.id, plan.generation, BindingStatus::Void)?;
        tx.set_binding_status(&seat.id, old_generation, BindingStatus::Active)?;
        tx.set_seat_generation(&seat.id, old_generation)?;
        if let Some(profile) = plan.old_profile.as_deref() {
            tx.set_seat_profile(&seat.id, profile)?;
        }
        tx.set_seat_state(
            &seat.id,
            SeatState::Active,
            Some("the old agent continues"),
            now,
        )?;
        gear_app::tasks::carry_attempt_generation(
            tx,
            &seat.id,
            plan.generation,
            old_generation,
            now,
        )?;
        Ok(())
    })
}

/// T-604: a start that cannot go on. A split pane is closed again and its
/// environment line forgotten; the old agent keeps its pane, its binding and
/// the seat. The seat is flagged for a human.
fn fail_start(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
    plan: &Plan,
    reason: &str,
    now: Ts,
) -> GearResult<bool> {
    if let Some(pane) = plan.new_pane.clone() {
        let _ = herdr.pane_close(&pane);
        restore_old_binding(store, seat, plan, now)?;
    }
    flag(store, seat, reason, now)?;
    clear_pending(store, &seat.id)?;
    Ok(false)
}

/// The agent is gone: the next CLI is started in the same pane.
fn start(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, Profile>,
    seat: &SeatRow,
    plan: &mut Plan,
    now: Ts,
) -> GearResult<bool> {
    // T-604: a CLI change starts in the pane split for it; the old agent keeps
    // the seat's pane and binding until the new agent is up (T-605).
    let split = plan.new_pane.is_some();
    let pane = if split {
        plan.new_pane.clone()
    } else {
        pane_of(store, seat)?
    };
    let Some(mut pane) = pane else {
        return fail_start(
            store,
            herdr,
            seat,
            plan,
            "the seat has no pane to restart in",
            now,
        );
    };
    // The lane's pane may be gone with its workspace (MissHerAI media,
    // 2026-11-18: the workspace was closed, and the environment line was typed
    // into a pane that no longer existed until the restart gave up). Before
    // the generation is reserved, the lane's own worktree is opened again and
    // its root pane takes the restart.
    if !split && plan.generation == 0 && seat.role == SeatRole::Lane {
        if let Ok(panes) = herdr.panes() {
            if !panes.iter().any(|known| known == &pane) {
                match reopen_lane_pane(store, herdr, seat)? {
                    Ok(reopened) => pane = reopened,
                    Err(reason) => {
                        return fail_start(
                            store,
                            herdr,
                            seat,
                            plan,
                            &format!("the lane's pane {pane} is gone and its worktree could not be opened again: {reason}"),
                            now,
                        );
                    }
                }
            }
        }
    }
    let selected = plan
        .profile_name
        .as_deref()
        .and_then(|name| {
            profiles
                .get(name)
                .filter(|profile| profile.kind == plan.cli)
                .map(|profile| (name, profile))
        })
        .or_else(|| profile_for_kind(profiles, &plan.cli));
    let Some((profile_name, profile)) = selected else {
        return fail_start(
            store,
            herdr,
            seat,
            plan,
            &format!("no profile drives the CLI {:?} — needs check", plan.cli),
            now,
        );
    };
    if !profile.verified {
        return fail_start(
            store,
            herdr,
            seat,
            plan,
            &format!("the profile {profile_name:?} is not verified — needs check"),
            now,
        );
    }

    // The start may have happened before the engine died: the pane already
    // hosts the target CLI's agent.
    match herdr.agent_get(&pane) {
        Ok(Some(info)) if info.agent.as_deref() == Some(plan.cli.as_str()) => {
            plan.phase = Phase::Finish;
            plan.waited = 0;
            plan.at = now;
            set_pending(store, &seat.id, plan)?;
            return Ok(true);
        }
        Ok(Some(_)) => {
            return fail_start(
                store,
                herdr,
                seat,
                plan,
                "another agent holds the pane — needs check",
                now,
            );
        }
        Ok(None) => {}
        Err(error) => {
            return wait(
                store,
                herdr,
                seat,
                plan,
                now,
                &format!("the pane could not be read: {}", error.0),
            );
        }
    }

    // 1. the generation is reserved and the seat leaves `Active`, in one
    //    transaction: the old binding is void, the new one is pending in the
    //    pane the new CLI starts in (the split pane for a CLI change, T-604).
    if plan.generation == 0 {
        let generation = reserve(store, seat, &pane, plan, profile_name, now)?;
        plan.generation = generation;
        set_pending(store, &seat.id, plan)?;
    }

    // 2. the environment of the new agent: the pane is a shell, so the export
    //    is what the agent inherits. It is sent once per generation. The seat's
    //    own scratch directory comes first (T-420), as on every start.
    let conventions = gear_app::config::conventions_or_default(store, &seat.project)?;
    let worktree = worktree_path(store, seat)?;
    let env = env_command(
        cfg,
        seat,
        plan.generation,
        &plan.model,
        &plan.cli,
        &conventions,
        worktree.as_deref(),
    );
    if !env_ready(store, herdr, &seat.id, &pane, &env, plan.generation)? {
        return wait(
            store,
            herdr,
            seat,
            plan,
            now,
            "the environment line was refused",
        );
    }

    // 3. the agent itself: the profile's unattended args, then the model's
    //    own flag and the arguments of the chain entry.
    let mut args = profile.unattended_args.clone();
    args.extend(crate::rules::arguments(
        store,
        &seat.project,
        seat.role,
        &seat.name,
        &cfg.db_path,
        profile,
        plan.resume.is_some(),
    )?);
    if !plan.model.is_empty() {
        if let Some(model_args) = start_args(&plan.cli, &plan.model, &plan.args) {
            args.extend(model_args);
        }
    }
    if let Some(session) = &plan.resume {
        // The model gate must address the resumed session even before finish.
        store.write(|tx| tx.set_binding_session_ref(&seat.id, plan.generation, session))?;
        let Some(resume_args) = profile.resume_args.as_ref() else {
            return fail_start(
                store,
                herdr,
                seat,
                plan,
                &format!("the profile {profile_name:?} cannot resume its open session"),
                now,
            );
        };
        args.extend(
            resume_args
                .iter()
                .map(|arg| arg.replace("{session}", session)),
        );
    }
    // T-604: the old agent still carries the seat's name (Herdr names are
    // unique), so the new one gets a temporary name until T-605 moves the
    // seat's name to it.
    let name = if split {
        // The generation keeps the temporary name unique across restarts: the
        // old agent keeps the seat's name until T-605 moves it.
        format!("{}-{}-new{}", seat.project, seat.name, plan.generation)
    } else {
        format!("{}-{}", seat.project, seat.name)
    };
    // A grok worktree is trusted before its agent starts: grok asks on the
    // first start, while Herdr reports the agent idle, and the prompt would
    // be lost (T-32).
    if let Some(path) = worktree_path(store, seat)? {
        if let Err(reason) = crate::trust::trust_worktree(&plan.cli, &path, now) {
            return fail_start(
                store,
                herdr,
                seat,
                plan,
                &format!("trust: {reason} — needs check"),
                now,
            );
        }
    }
    if plan.cli == "opencode" && !plan.model.is_empty() && plan.resume.is_none() {
        if let Some(path) = worktree_path(store, seat)? {
            let project = store
                .read(|tx| tx.get_project(&seat.project))?
                .expect("project exists");
            let config = gear_app::config::parse(&project.config_toml)?;
            match crate::opencode::start_args(
                store,
                herdr,
                &seat.id,
                plan.generation,
                &path,
                &config,
                &plan.model,
                cfg.model_list_wait_s,
                cfg.model_list_poll_ms,
            ) {
                Ok(session_args) => args.extend(session_args),
                Err(reason) => {
                    return fail_start(store, herdr, seat, plan, &reason, now);
                }
            }
        }
    }
    // T-76: the restart's args name the folder the agent runs in — its
    // worktree; a seat from before the worktree was recorded falls back to the
    // root of its lane's repo, which Codex trusts just the same.
    let folder = match worktree_path(store, seat)? {
        Some(path) => Some(path),
        None => store
            .read(|tx| tx.get_project(&seat.project))?
            .and_then(|row| gear_app::config::parse(&row.config_toml).ok())
            .map(|config| config.repo_of_lane(&seat.name).path),
    };
    let args = match folder {
        Some(folder) => gear_herdr::render_args(&args, &folder),
        None => args,
    };
    match herdr.agent_start(&name, &plan.cli, &pane, &args) {
        Outcome::Ok(_) => {
            plan.phase = Phase::Finish;
            plan.waited = 0;
            plan.at = now;
            set_pending(store, &seat.id, plan)?;
            Ok(true)
        }
        Outcome::Refused { code, .. } if code == "agent_pane_busy" => {
            // The shell is still busy: the next tick tries again.
            wait(store, herdr, seat, plan, now, "the pane is still busy")
        }
        Outcome::Refused { code, .. } if code == "agent_name_taken" => {
            // The old agent's name is not free yet: the next tick tries again.
            wait(
                store,
                herdr,
                seat,
                plan,
                now,
                "the agent name is still taken",
            )
        }
        Outcome::Refused { code, message } => {
            // A CLI that is not installed says so on the pane (T-286): the
            // seat stops here for the install; the chain is not walked.
            let tail = herdr.read_tail(&pane, 16).unwrap_or_default();
            let reason = match crate::start::cli_missing(&tail, &plan.cli) {
                Some(line) => crate::start::cli_missing_text(&plan.cli, &line),
                None => format!("agent_start refused ({code}): {message} — needs check"),
            };
            fail_start(store, herdr, seat, plan, &reason, now)
        }
        Outcome::Uncertain { reason } => {
            // A missing CLI is certain even when the start is not: waiting
            // would look like a switch that never ends, so the seat is flagged
            // and its plan cleared like a refusal (T-286).
            let tail = herdr.read_tail(&pane, 16).unwrap_or_default();
            if let Some(line) = crate::start::cli_missing(&tail, &plan.cli) {
                return fail_start(
                    store,
                    herdr,
                    seat,
                    plan,
                    &crate::start::cli_missing_text(&plan.cli, &line),
                    now,
                );
            }
            // The agent may be up: the next tick looks at the pane and finds
            // it (or sends the start again only if the pane is still empty).
            wait(
                store,
                herdr,
                seat,
                plan,
                now,
                &format!("agent_start uncertain: {reason}"),
            )
        }
    }
}

/// What the Finish phase did this tick.
enum FinishStep {
    /// The restart is complete: the line for the captain.
    Done(String),
    /// T-605: the seat is rebound and the Continue is on its way; the old
    /// pane is closed in the Close phase.
    Close,
    /// A step waits for the next tick.
    Waiting,
}

/// The new agent is up: the model, the seat and the Continue are booked, in
/// one transaction. An engine restart sees either none of it or all of it.
///
/// T-604/T-605: a CLI change that started in a split pane moves the seat's
/// name to the new pane and rebinds the seat there at the new generation (the
/// old bindings void, as `captain take` rebinds a captain), delivers the
/// Continue to the new pane and leaves the plan in `Close`: the old agent is
/// exited and its pane closed only after that.
fn finish(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    profiles: &std::collections::BTreeMap<String, Profile>,
    project: &str,
    seat: &SeatRow,
    plan: &mut Plan,
    now: Ts,
) -> GearResult<FinishStep> {
    if plan.cli == "opencode" && !plan.model.is_empty() {
        let config = store
            .read(|tx| tx.get_project(project))?
            .ok_or_else(|| GearError::new(ErrorCode::NoTarget, "project missing"))?;
        let config = gear_app::config::parse(&config.config_toml)?;
        let (_, profile) = plan
            .profile_name
            .as_deref()
            .and_then(|name| {
                profiles
                    .get(name)
                    .filter(|profile| profile.kind == plan.cli)
                    .map(|profile| (name, profile))
            })
            .or_else(|| profile_for_kind(profiles, &plan.cli))
            .ok_or_else(|| GearError::new(ErrorCode::NoTarget, "restart profile missing"))?;
        match crate::switch::ensure_model(store, herdr, seat, profile, &config, &plan.model, now)? {
            crate::switch::ModelGate::Ready => {}
            crate::switch::ModelGate::Waiting => return Ok(FinishStep::Waiting),
            crate::switch::ModelGate::Failed(reason) => {
                // T-60: the agent is up but not on the chain's model — the
                // lane stops here, so the captain is rung (once).
                crate::quota::flag_and_alert(store, project, seat, &reason, now)?;
                clear_pending(store, &seat.id)?;
                crate::switch::clear_pending(store, &seat.id)?;
                return Ok(FinishStep::Waiting);
            }
        }
    }
    // T-605: a CLI change moves the seat's name to the new pane before the
    // Continue goes there. Herdr names are unique, so the old pane's agent
    // loses the name first.
    let split = plan.new_pane.is_some() && plan.old_cli != plan.cli;
    if split && !move_name(store, herdr, seat, plan, now)? {
        return Ok(FinishStep::Waiting);
    }
    // What the seat carries on with: a lane its Continue line, a reviewer its
    // review packet again (T-115).
    let (text, open) = crate::quota::resume_delivery(store, project, seat)?;
    // T-604: the new agent's pane is the binding at the plan's generation —
    // the split pane for a CLI change, not the seat's old pane.
    let observed_session = store
        .read(|tx| tx.get_binding(&seat.id, plan.generation))?
        .map(|binding| binding.pane_id)
        .and_then(|pane| herdr.agent_get(&pane).ok().flatten())
        .and_then(|info| info.agent_session.map(|s| s.value));
    store.write(|tx| {
        // The new binding must be there: the seat was reserved before the
        // agent started.
        let binding = tx.get_binding(&seat.id, plan.generation)?.ok_or_else(|| {
            GearError::new(
                ErrorCode::NoTarget,
                format!(
                    "no binding of seat {} generation {}",
                    seat.id, plan.generation
                ),
            )
        })?;
        if binding.kind != plan.cli {
            return Err(GearError::new(
                ErrorCode::BadTransition,
                format!(
                    "the binding of seat {} runs {:?}, not {:?}",
                    seat.id, binding.kind, plan.cli
                ),
            ));
        }
        // T-605: the seat's old bindings are void, as `captain take` rebinds a
        // captain: the new generation is the seat's one, on the new pane.
        if split {
            for old in 1..plan.generation {
                if tx.get_binding(&seat.id, old)?.is_some() {
                    tx.set_binding_status(&seat.id, old, BindingStatus::Void)?;
                }
            }
        }
        tx.set_binding_status(&seat.id, plan.generation, BindingStatus::Active)?;
        let session = plan.resume.as_ref().or(observed_session.as_ref());
        if let Some(session) = session {
            tx.set_binding_session_ref(&seat.id, plan.generation, session)?;
        }
        if plan.resume.is_some() {
            if let Some(round) = tx.open_round_of_seat(&seat.id)? {
                if round.role != "review" {
                    tx.set_attempt_action(project, &round.task, round.attempt, "resume")?;
                }
                let identity = format!(
                    "{}:{}:{}:{}",
                    round.project, round.task, round.attempt, round.role
                );
                tx.set_meta(&format!("engine.session_step.{}", seat.id), &serde_json::json!({
                    "round":identity,"generation":plan.generation,"action":"resume","step":"done",
                    "step_at":now,"result":"resume","target":plan.resume
                }).to_string())?;
            }
        }
        if !plan.old_cli.is_empty() && plan.old_cli != plan.cli {
            if let Some(round) = tx.open_round_of_seat(&seat.id)? {
                let identity = format!(
                    "{}:{}:{}:{}",
                    round.project, round.task, round.attempt, round.role
                );
                tx.set_meta(
                    &format!("engine.session_cross_cli.{}", seat.id),
                    &serde_json::json!({"generation":plan.generation,"round":identity}).to_string(),
                )?;
                tx.set_meta(&format!("engine.session_step.{}", seat.id), &serde_json::json!({
                    "round":identity,"generation":plan.generation,"action":"fresh","step":"done",
                    "step_at":now,"result":"fresh"
                }).to_string())?;
                if round.role != "review" {
                    tx.set_attempt_action(project, &round.task, round.attempt, "fresh")?;
                }
                if let Some(session) = session {
                    let key = gear_store::RoundKey {
                        project: round.project,
                        task: round.task,
                        attempt: round.attempt,
                        role: round.role,
                    };
                    crate::rounds::add_session(tx, &key, session, &plan.cli)?;
                }
            } else {
                tx.set_meta(
                    &format!("engine.session_fresh.{}", seat.id),
                    &plan.generation.to_string(),
                )?;
            }
        }

        let row = tx
            .get_seat(&seat.id)?
            .ok_or_else(|| GearError::new(ErrorCode::NoTarget, format!("no seat {}", seat.id)))?;
        // Onboarding may already have made the restarted agent's seat Active.
        if !(row.state == SeatState::Active && row.generation == plan.generation) {
            require_transition(
                SeatState::can_transition(row.role, row.state, SeatState::Active),
                "seat",
                row.state.as_str(),
                SeatState::Active.as_str(),
            )?;
            tx.set_seat_state(
                &seat.id,
                SeatState::Active,
                Some(&format!("restarted on {} ({})", plan.cli, plan.model)),
                now,
            )?;
        }
        tx.set_meta(&model_meta_key(&seat.id), &plan.model)?;
        tx.set_meta(&crate::quota::quota_meta_key(&seat.id), "0")?;
        if let Some((task, attempt)) = open.clone() {
            tx.insert_op(&gear_store::NewOp {
                project: project.to_string(),
                seat: seat.id.clone(),
                generation: plan.generation,
                kind: OpKind::Deliver,
                task: Some(task),
                attempt: Some(attempt),
                ref_msg: None,
                plan_version: None,
                payload: serde_json::json!({ "text": text }),
                created: now,
            })?;
        }
        // T-605: the plan stays pending until the old pane is closed; the
        // phase moves in the same transaction as the Continue, so an engine
        // restart never delivers it twice.
        if !split {
            tx.set_meta(&pending_meta_key(&seat.id), "")?;
        }
        Ok(())
    })?;
    if split {
        plan.phase = Phase::Close;
        plan.waited = 0;
        plan.at = now;
        set_pending(store, &seat.id, plan)?;
        return Ok(FinishStep::Close);
    }
    let line = format!(
        "{}: restarted on {} ({}) — the model is {}",
        seat.id, plan.cli, plan.model, plan.model
    );
    crate::quota::tell_captain(store, project, seat, &line, now)?;
    Ok(FinishStep::Done(line))
}

/// T-605: the seat's name moves to the new pane. Herdr names are unique, so
/// the old pane's agent loses the name first; then the new agent takes it.
/// `false` = a step waits for the next tick.
fn move_name(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
    plan: &Plan,
    now: Ts,
) -> GearResult<bool> {
    let Some(new_pane) = plan.new_pane.as_deref() else {
        return Ok(true);
    };
    let Some(old_pane) = old_pane_of(store, seat, plan)? else {
        return Ok(true);
    };
    let name = crate::names::desired(seat);
    if old_pane != new_pane {
        let holds = herdr
            .agent_names()
            .ok()
            .and_then(|names| names.get(&old_pane).cloned().flatten())
            .is_some_and(|held| held == name);
        if holds {
            match herdr.agent_clear_name(&old_pane) {
                Outcome::Ok(()) => {}
                // The name may already be gone: the next tick reads again.
                Outcome::Refused { .. } | Outcome::Uncertain { .. } => {
                    return Ok(false);
                }
            }
        }
    }
    match gear_herdr::ensure_agent_name(herdr, new_pane, &name) {
        gear_herdr::Ensured::Named | gear_herdr::Ensured::Renamed => Ok(true),
        // The name is still held (the old pane's clear was not seen yet) or
        // the rename could not be read: the next tick tries again.
        gear_herdr::Ensured::Taken { .. } | gear_herdr::Ensured::Failed(_) => Ok(false),
        gear_herdr::Ensured::NoAgent => {
            let _ = now;
            Ok(false)
        }
    }
}

/// The pane of the seat's binding before the switch (T-605): the old agent's
/// pane, which is closed last.
fn old_pane_of(store: &mut Store, seat: &SeatRow, plan: &Plan) -> GearResult<Option<String>> {
    let generation = if plan.old_generation > 0 {
        plan.old_generation
    } else {
        plan.generation.saturating_sub(1)
    };
    Ok(store
        .read(|tx| tx.get_binding(&seat.id, generation))?
        .map(|binding| binding.pane_id))
}

/// T-605: the old agent exits and its pane is closed, last. The seat is
/// already bound to the new pane and the Continue is on its way there.
/// `Some(line)` = the restart is complete; `None` = a step waits.
fn close(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    profiles: &std::collections::BTreeMap<String, Profile>,
    project: &str,
    seat: &SeatRow,
    plan: &mut Plan,
    now: Ts,
) -> GearResult<Option<String>> {
    let Some(old_pane) = old_pane_of(store, seat, plan)? else {
        clear_pending(store, &seat.id)?;
        return Ok(Some(done_line(store, project, seat, plan, now)?));
    };
    // A same-CLI restart keeps its pane: nothing to close.
    if plan.new_pane.as_deref() == Some(old_pane.as_str()) {
        clear_pending(store, &seat.id)?;
        return Ok(Some(done_line(store, project, seat, plan, now)?));
    }
    match herdr.agent_get(&old_pane) {
        Ok(None) => {}
        Ok(Some(_)) => {
            if !plan.exit_sent {
                if !send_goodbye(herdr, profiles, seat, plan, &old_pane)? {
                    return Ok(None);
                }
                plan.exit_sent = true;
                plan.waited = 0;
                plan.at = now;
                set_pending(store, &seat.id, plan)?;
            }
            return Ok(None);
        }
        Err(_) => {
            // The pane could not be read: the next tick looks again.
            return Ok(None);
        }
    }
    // The old agent is gone: its pane is closed last.
    match herdr.pane_close(&old_pane) {
        Outcome::Ok(()) => {}
        Outcome::Refused { code, .. } if code == "pane_not_found" => {}
        Outcome::Refused { .. } | Outcome::Uncertain { .. } => {
            // A refused close does not keep the seat: the pane is a shell.
        }
    }
    clear_pending(store, &seat.id)?;
    Ok(Some(done_line(store, project, seat, plan, now)?))
}

/// T-605: the old agent's goodbye, once. The name moved to the new pane, so an
/// agent without a name gets a temporary one first — a CLI that exits on a
/// command is told by name.
fn send_goodbye(
    herdr: &mut dyn HerdrAct,
    profiles: &std::collections::BTreeMap<String, Profile>,
    seat: &SeatRow,
    plan: &Plan,
    old_pane: &str,
) -> GearResult<bool> {
    let profile = plan
        .old_profile
        .as_deref()
        .and_then(|name| profiles.get(name))
        .filter(|profile| profile.kind == plan.old_cli)
        .or_else(|| {
            profiles
                .get(&plan.old_cli)
                .filter(|profile| profile.kind == plan.old_cli)
        })
        .or_else(|| profile_for_kind(profiles, &plan.old_cli).map(|(_, profile)| profile));
    let Some(profile) = profile else {
        // No profile: the pane's close ends the agent.
        return Ok(true);
    };
    if let Some(command) = profile.exit_command.as_deref() {
        let name = match crate::names::live_name(herdr, old_pane) {
            Some(name) => name,
            None => {
                // The seat's name moved to the new pane: give the old agent a
                // temporary one so its CLI can be told to quit.
                let temporary =
                    format!("{}-{}-old{}", seat.project, seat.name, plan.old_generation);
                match herdr.agent_rename(old_pane, &temporary) {
                    Outcome::Ok(()) => temporary,
                    Outcome::Refused { code, .. } if code == "agent_name_taken" => temporary,
                    Outcome::Refused { .. } | Outcome::Uncertain { .. } => return Ok(false),
                }
            }
        };
        match herdr.prompt(&name, command) {
            Outcome::Ok(()) | Outcome::Uncertain { .. } => Ok(true),
            Outcome::Refused { .. } => Ok(false),
        }
    } else if !profile.exit_keys.is_empty() {
        match herdr.send_keys(old_pane, &profile.exit_keys) {
            Outcome::Ok(()) | Outcome::Uncertain { .. } => Ok(true),
            Outcome::Refused { .. } => Ok(false),
        }
    } else {
        // The CLI has no goodbye: the pane's close ends the agent.
        Ok(true)
    }
}

/// The line the captain gets when the switch is complete.
fn done_line(
    store: &mut Store,
    project: &str,
    seat: &SeatRow,
    plan: &Plan,
    now: Ts,
) -> GearResult<String> {
    let line = format!(
        "{}: restarted on {} ({}) — the model is {}",
        seat.id, plan.cli, plan.model, plan.model
    );
    crate::quota::tell_captain(store, project, seat, &line, now)?;
    Ok(line)
}

/// The seat leaves the states a doorbell may reach **before** its agent
/// goes: a seat whose agent is gone reaches the captain (L-56), and a planned
/// restart is not a loss.
fn leave_reachable(store: &mut Store, seat: &SeatRow, plan: &Plan, now: Ts) -> GearResult<()> {
    let reason = format!("restarting on {} ({})", plan.cli, plan.model);
    store.write(|tx| {
        let row = tx
            .get_seat(&seat.id)?
            .ok_or_else(|| GearError::new(ErrorCode::NoTarget, format!("no seat {}", seat.id)))?;
        if !matches!(
            row.state,
            SeatState::Active | SeatState::Standby | SeatState::Retiring | SeatState::Parked
        ) {
            return Ok(());
        }
        require_transition(
            SeatState::can_transition(row.role, row.state, SeatState::Missing),
            "seat",
            row.state.as_str(),
            SeatState::Missing.as_str(),
        )?;
        tx.set_seat_state(&seat.id, SeatState::Missing, Some(&reason), now)
    })
}

/// The generation of the new agent is reserved, the old binding is void and
/// the new one is pending in the same pane with the new CLI. The generation
/// it used is returned: the reservation is idempotent, so an engine restart
/// between the reservation and the plan finds it done.
fn reserve(
    store: &mut Store,
    seat: &SeatRow,
    pane: &str,
    plan: &Plan,
    profile_name: &str,
    now: Ts,
) -> GearResult<i64> {
    let reason = format!("restarting on {} ({})", plan.cli, plan.model);
    store.write(|tx| {
        let row = tx
            .get_seat(&seat.id)?
            .ok_or_else(|| GearError::new(ErrorCode::NoTarget, format!("no seat {}", seat.id)))?;
        // Already reserved: the seat is `Starting` with a pending binding for
        // the target CLI.
        if row.state == SeatState::Starting {
            if let Some(binding) = tx.get_binding(&seat.id, row.generation)? {
                if binding.kind == plan.cli && binding.status == BindingStatus::Pending {
                    return Ok(row.generation);
                }
            }
        }
        // The seat is `Missing` (its agent is gone) and becomes `Starting`
        // (a new agent is coming).
        let mut state = row.state;
        if matches!(
            state,
            SeatState::Active | SeatState::Standby | SeatState::Retiring | SeatState::Parked
        ) {
            require_transition(
                SeatState::can_transition(row.role, state, SeatState::Missing),
                "seat",
                state.as_str(),
                SeatState::Missing.as_str(),
            )?;
            tx.set_seat_state(&seat.id, SeatState::Missing, Some(&reason), now)?;
            state = SeatState::Missing;
        }
        if state == SeatState::Missing {
            require_transition(
                SeatState::can_transition(row.role, SeatState::Missing, SeatState::Starting),
                "seat",
                SeatState::Missing.as_str(),
                SeatState::Starting.as_str(),
            )?;
            tx.set_seat_state(&seat.id, SeatState::Starting, Some(&reason), now)?;
        }
        // The old binding is void: a late write from the old generation is
        // rejected (design/03).
        if let Some(binding) = tx.get_binding(&seat.id, row.generation)? {
            if binding.status != BindingStatus::Void {
                tx.set_binding_status(&seat.id, row.generation, BindingStatus::Void)?;
            }
        }
        // Deliveries to the departed generation cannot acquire new view
        // evidence. Settle them before the replacement's Continue owns the slot.
        for op in tx.slot_ops(&seat.id)? {
            if op.generation > row.generation {
                continue;
            }
            let state = match op.state {
                OpState::Intended => OpState::Void,
                OpState::Executing | OpState::Unknown => OpState::Failed,
                OpState::Submitted => OpState::Confirmed,
                _ => continue,
            };
            tx.set_op_state(
                &seat.project,
                &op.id,
                state,
                Some("superseded by cross-CLI restart"),
                now,
            )?;
        }
        let project = tx.get_project(&seat.project)?.ok_or_else(|| {
            GearError::new(ErrorCode::NoTarget, format!("no project {}", seat.project))
        })?;
        let generation = row.generation + 1;
        tx.set_seat_generation(&seat.id, generation)?;
        // T-217: the attempt the seat is working on moves to the new
        // generation with it, so the lane can still hand the attempt in after
        // the restart.
        gear_app::tasks::carry_attempt_generation(tx, &seat.id, row.generation, generation, now)?;
        tx.set_seat_profile(&seat.id, profile_name)?;
        tx.insert_binding(&BindingRow {
            seat: seat.id.clone(),
            generation,
            session: project.herdr_session.clone(),
            pane_id: pane.to_string(),
            kind: plan.cli.clone(),
            session_ref: None,
            status: BindingStatus::Pending,
            handover_id: None,
            created: now,
        })?;
        Ok(generation)
    })
}

/// The environment line of the new agent: the seat's own scratch directory as
/// `TMPDIR` (T-420), the call context (with the new generation) and the model
/// when the CLI takes one in the environment.
fn env_command(
    cfg: &EngineCfg,
    seat: &SeatRow,
    generation: i64,
    model: &str,
    cli: &str,
    conventions: &gear_app::config::Conventions,
    worktree: Option<&str>,
) -> String {
    let prefix = crate::onboard::tmpdir_prefix(conventions, &seat.project, &seat.name, worktree)
        .unwrap_or_default();
    let mut env = format!(
        "{prefix}export GEAR_CTX={}:{}:{}; export GEAR_DB={}; {}",
        seat.project,
        seat.name,
        generation,
        cfg.db_path,
        crate::onboard::EDITOR_ENV
    );
    if !model.is_empty() {
        if let Some(start) = model_start(cli, model) {
            if !start.env.is_empty() {
                env = format!("{env}; {}", start.env);
            }
        }
    }
    env
}

/// The key of the seat's environment line for this restart: it is sent once
/// per generation, so a retry does not run it again.
fn env_key(seat: &str, generation: i64) -> String {
    format!("engine.restart_env.{seat}.{generation}")
}

/// Whether the environment of the new agent is set. It is set once: the
/// export is submitted before the agent starts, so the shell has applied it
/// long before the agent comes up.
fn env_ready(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &str,
    pane: &str,
    command: &str,
    generation: i64,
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
        // The pane refused the line: the next tick tries again.
        Ok(false)
    }
}

/// Open a lane's recorded worktree again in Herdr and return its root pane.
fn reopen_lane_pane(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
) -> GearResult<Result<String, String>> {
    let Some(path) = worktree_path(store, seat)?.filter(|path| !path.is_empty()) else {
        return Ok(Err("no worktree is recorded for the lane".to_string()));
    };
    let repo = store.read(|tx| {
        Ok(tx
            .get_project(&seat.project)?
            .and_then(|row| gear_app::config::parse_row(&row).ok())
            .map(|config| config.repo_of_lane(&seat.name).path))
    })?;
    let Some(repo) = repo else {
        return Ok(Err("the project's config cannot be read".to_string()));
    };
    let label = format!("{}-{}", seat.project, seat.name);
    Ok(match herdr.worktree_open_path(&repo, &path, &label) {
        Outcome::Ok(worktree) => Ok(worktree.pane_id),
        Outcome::Refused { code, message } => Err(format!("{code}: {message}")),
        other => Err(format!("{other:?}")),
    })
}

/// One step that waits: the plan is kept and the next tick continues it.
/// A phase that waits too long flags the seat for a human.
fn wait(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
    plan: &mut Plan,
    now: Ts,
    reason: &str,
) -> GearResult<bool> {
    plan.waited += 1;
    if plan.waited > MAX_WAIT {
        // T-604: a split pane that never came up is closed again; the old
        // agent keeps its pane, its binding and the seat.
        if let Some(pane) = plan.new_pane.clone() {
            let _ = herdr.pane_close(&pane);
            restore_old_binding(store, seat, plan, now)?;
        }
        flag(
            store,
            seat,
            &format!(
                "the restart on {} ({}) did not finish: {reason}",
                plan.cli, plan.model
            ),
            now,
        )?;
        clear_pending(store, &seat.id)?;
        return Ok(false);
    }
    set_pending(store, &seat.id, plan)?;
    Ok(false)
}

/// Flag the seat for a human (`NeedsCheck`): the engine must not guess.
fn flag(store: &mut Store, seat: &SeatRow, reason: &str, now: Ts) -> GearResult<()> {
    crate::quota::flag_and_alert(store, &seat.project, seat, reason, now)
}

/// The path of the seat's worktree, when the engine knows it.
fn worktree_path(store: &mut Store, seat: &SeatRow) -> GearResult<Option<String>> {
    store.read(|tx| tx.get_meta(&crate::onboard::worktree_path_key(&seat.id)))
}

/// The key of a seat's restart plan.
fn plan_key(seat_id: &str) -> String {
    format!("engine.restart.{seat_id}")
}

/// The captain's restart request for a seat (T-709): its own key, else an old
/// `engine.restart.<seat>` value that is a request (`at`, no plan fields), so
/// a request written before the upgrade is honored once and not lost.
fn restart_request(store: &mut Store, seat_id: &str) -> GearResult<Option<String>> {
    let key = format!("engine.restart-request.{seat_id}");
    if let Some(value) = store
        .read(|tx| tx.get_meta(&key))?
        .filter(|value| !value.is_empty())
    {
        return Ok(Some(value));
    }
    let old = plan_key(seat_id);
    let Some(value) = store
        .read(|tx| tx.get_meta(&old))?
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&value) else {
        return Ok(None);
    };
    if json.get("at").is_none() || json.get("phase").is_some() {
        return Ok(None);
    }
    // Consume the old key once: the next tick reads the plan there.
    store.write(|tx| tx.set_meta(&old, ""))?;
    Ok(Some(value))
}

fn set_pending(store: &mut Store, seat_id: &str, plan: &Plan) -> GearResult<()> {
    let record = serde_json::json!({
        "phase": plan.phase.as_str(),
        "model": plan.model,
        "cli": plan.cli,
        "args": plan.args,
        "generation": plan.generation,
        "new_pane": plan.new_pane,
        "old_generation": plan.old_generation,
        "old_profile": plan.old_profile,
        "waited": plan.waited,
        "at": plan.at,
        "started": plan.started,
        "old_cli": plan.old_cli,
        "resume": plan.resume,
        "resume_required": plan.resume_required,
        "profile_name": plan.profile_name,
        "at_once": plan.at_once,
        "grace_s": plan.grace_s,
        "wrap_at": plan.wrap_at,
        "wrapped": plan.wrapped,
        "handover_doc": plan.handover_doc,
        "exit_sent": plan.exit_sent,
    });
    meta_set(store, &plan_key(seat_id), &record.to_string())
}

fn meta_get(store: &mut Store, key: &str) -> GearResult<Option<String>> {
    store.read(|tx| tx.get_meta(key))
}

fn meta_set(store: &mut Store, key: &str, value: &str) -> GearResult<()> {
    store.write(|tx| tx.set_meta(key, value))
}

/// The fingerprint of the configuration a lane runs on: its chain head's cli,
/// model and args, and the chain itself. Both onboarding and reconciliation
/// record it, so a seat that onboarding started on the chain's head is not
/// taken for a config change in the same or a later tick.
pub(crate) fn desired_config(
    config: &gear_app::config::ProjectConfig,
    lane_name: &str,
    lane_kind: &str,
) -> serde_json::Value {
    let chain = crate::model::role_chain(config, lane_name);
    let first = chain.first().copied();
    let target_cli = first.and_then(|e| e.cli()).unwrap_or(lane_kind);
    let model = first.map(|e| e.model()).unwrap_or("");
    let args = first.map(|e| e.args()).unwrap_or(&[]);
    serde_json::json!({"cli":target_cli,"model":model,"args":args,
        "chain":chain.iter().map(|e|serde_json::json!([e.model(),e.cli(),e.args()])).collect::<Vec<_>>()})
}

/// Notice a changed lane configuration and start its in-place replacement.
/// The desired configuration is durable so quota fallbacks are not mistaken
/// for a new config change on every tick.
pub(crate) fn reconcile_config(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    profiles: &std::collections::BTreeMap<String, Profile>,
    project: &str,
    now: Ts,
) -> GearResult<()> {
    let config = match gear_app::config::latest(store, project) {
        Ok(config) => config,
        Err(_) => return Ok(()),
    };
    let version = store
        .read(|tx| tx.get_project(project))?
        .map(|p| p.config_version)
        .unwrap_or(0);
    let seats = store.read(|tx| tx.seats_of_project(project))?;
    for seat in seats {
        // A seat that is not Active or Standby (Held, Parked, Queued, …) is out
        // of reconciliation: its stored `engine.restart_config` stays as it is,
        // so a change made meanwhile is still stored as a change when the seat
        // comes back, and the comparison below runs then like for any other
        // seat (T-400).
        if seat.role != gear_model::SeatRole::Lane
            || !matches!(seat.state, SeatState::Active | SeatState::Standby)
        {
            continue;
        }
        if pending(store, &seat.id)?.is_some() || crate::switch::pending(store, &seat.id)?.is_some()
        {
            continue;
        }
        let Some(lane) = config.lanes.iter().find(|lane| lane.name == seat.name) else {
            continue;
        };
        let Some(current_cli) = current_cli(store, &seat)? else {
            continue;
        };
        let chain = crate::model::role_chain(&config, &lane.name);
        let first = chain.first().copied();
        let target_cli = first.and_then(|e| e.cli()).unwrap_or(&lane.kind);
        let model = first.map(|e| e.model()).unwrap_or("");
        let args = first.map(|e| e.args()).unwrap_or(&[]);
        let desired = desired_config(&config, &lane.name, &lane.kind);
        let key = format!("engine.restart_config.{}", seat.id);
        let previous =
            meta_get(store, &key)?.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
        let changed = previous.as_ref().is_some_and(|old| old != &desired);
        let current_model = meta_get(store, &model_meta_key(&seat.id))?;
        // A lane the quota policy moved onto a later entry of its own chain is
        // not a config change: the quota step brings it back at the reset.
        let on_later_entry = chain.iter().skip(1).any(|entry| {
            current_model.as_deref() == Some(entry.model())
                && entry.cli().unwrap_or(&lane.kind) == current_cli
        });
        let quota_fallback = previous.is_none() && on_later_entry;
        // Version one is the initial configuration, not a re-apply. Seed a
        // baseline for existing lanes without confusing a quota fallback with
        // an explicit configuration change.
        let reapply = previous.is_some() || version > 1;
        // An explicit config change of CLI restarts the seat even when its
        // old model/CLI is still a later entry of the new chain; only a seat
        // the quota policy moved down its chain is left alone (T-400 F1).
        let kind_changed = reapply
            && current_cli != target_cli
            && !quota_fallback
            && (changed || previous.is_none());
        let model_changed = reapply
            && ((changed
                && previous.as_ref().is_some_and(|old| {
                    (old["model"] != desired["model"]
                        && (model.is_empty() || current_model.as_deref() != Some(model)))
                        || old["args"] != desired["args"]
                }))
                || (previous.is_none()
                    && !model.is_empty()
                    && current_model.is_some()
                    && current_model.as_deref() != Some(model)
                    && !quota_fallback));
        // T-400: what the seat actually runs is compared with the registered
        // chain head, not only the stored key. A restart planned while the seat
        // was Active is lost when the captain holds the lane and releases it
        // before the plan finishes; the key then says "applied" and the lane
        // would keep the old model for good.
        let runs_other = current_cli != target_cli
            || match current_model.as_deref() {
                Some(running) => running != model,
                None => false,
            };
        let stale = reapply && !on_later_entry && runs_other;
        if !kind_changed && !model_changed && !stale {
            meta_set(store, &key, &desired.to_string())?;
            continue;
        }
        // T-464: a model change that runs on the seat's own CLI is switched
        // through the CLI's own model command — the agent and its conversation
        // stay, nothing is restarted and no handover is written. Only a CLI
        // GEAR drives a protocol for is switched in place (T-114, T-606):
        // OpenCode's session API, pi's and Claude's typed `/model <id>`.
        // Another CLI, a CLI without such a protocol (codex), or a change of
        // launch arguments keeps the restart path below. The durable switch
        // plan is recorded here; the tick's switch step takes the first step
        // and continues it.
        let in_place = !model.is_empty()
            && current_model.as_deref() != Some(model)
            && current_cli == target_cli
            && crate::switch::switches_in_place(&current_cli)
            && previous
                .as_ref()
                .is_some_and(|old| old["args"] == desired["args"]);
        if in_place {
            match crate::switch::begin(store, herdr, &seat.id, &config, model)? {
                Ok(()) => {}
                // No labels anywhere: the seat is flagged, never restarted (a
                // restart cannot carry a model through OpenCode's shared
                // service).
                Err(reason) => crate::quota::flag_and_alert(store, project, &seat, &reason, now)?,
            }
            meta_set(store, &key, &desired.to_string())?;
            continue;
        }
        let target = ModelEntry::Entry(gear_app::config::ModelSpec {
            model: model.into(),
            cli: Some(target_cli.into()),
            args: args.to_vec(),
            context_window_k: first.and_then(|e| e.context_window_k()),
        });
        // Persist the request before any terminal action. A crash resumes the
        // restart plan; the desired fingerprint prevents another one afterward.
        // T-465: an explicit config change is the user's request to switch the
        // agent; `[timing].switch_at_once` says whether it waits for the next
        // safe point or happens at once (wrap up, grace, exit).
        let when = if config.timing.switch_at_once {
            When::AtOnce
        } else {
            When::SafePoint
        };
        let _ = advance_when(
            store,
            herdr,
            cfg,
            profiles,
            project,
            &seat,
            Some(&target),
            when,
            now,
        )?;
        meta_set(store, &key, &desired.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod config_change_tests {
    use super::*;
    use gear_herdr::fake::{Call, FakeHerdr};
    use gear_herdr::HerdrRead;
    use gear_model::{AttemptState, SeatRole, TaskState};
    use gear_store::{testing, ContractRow, NewRound, RoundKey, TaskRow};
    const T: i64 = 1_800_000_000;
    const PANE: &str = "w1:p2";

    fn config_with_args(kind: &str, model: &str, args: &str) -> String {
        format!(
            r#"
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
duty = "work"
owns = ["src/"]
kind = "{kind}"
profile = "{kind}"
[models]
lanes = [{{model="{model}", cli="{kind}", args={args}}}]
"#
        )
    }
    fn config(kind: &str, model: &str) -> String {
        format!(
            r#"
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
duty = "work"
owns = ["src/"]
kind = "{kind}"
profile = "{kind}"
[models]
lanes = [{{model="{model}", cli="{kind}"}}]
"#
        )
    }
    fn world(worktree: &str, record_round_session: bool) -> (Store, FakeHerdr, EngineCfg) {
        let mut store = Store::open_in_memory().unwrap();
        store
            .write(|tx| {
                testing::seed_project(tx, "p", "sess", T)?;
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = config("pi", "old-model");
                tx.update_project(&project)?;
                testing::seed_active_seat(tx, "p", "heat", SeatRole::Lane, PANE, "pi", T)?;
                testing::seed_active_seat(
                    tx,
                    "p",
                    "captain",
                    SeatRole::Captain,
                    "w1:p1",
                    "codex",
                    T,
                )?;
                tx.set_binding_session_ref("p:heat", 1, "old-session")?;
                tx.set_meta(&model_meta_key("p:heat"), "old-model")?;
                tx.set_meta(&crate::onboard::worktree_path_key("p:heat"), worktree)?;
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
                    estimate_min: Some(10),
                    issue: None,
                    updated: T,
                })?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    version: 1,
                    goal: "goal".into(),
                    accept: "done".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T,
                    mechanical: None,
                })?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 1, T)?;
                let key = RoundKey {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 1,
                    role: "dev".into(),
                };
                tx.insert_round(&NewRound {
                    key: key.clone(),
                    seat: "p:heat".into(),
                    generation: 1,
                    cli: "pi".into(),
                    model: Some("old-model".into()),
                    start_at: T,
                })?;
                if record_round_session {
                    tx.add_round_session(&key, "old-session")?;
                }
                Ok(())
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent_named(PANE, "pi", AgentStatus::Idle, "p-heat");
        herdr.set_agent_session(PANE, "old-session");
        let mut cfg = EngineCfg::default();
        cfg.profiles = gear_herdr::builtins();
        (store, herdr, cfg)
    }
    fn change_to(store: &mut Store, kind: &str, model: &str, args: &str) {
        store
            .write(|tx| {
                let mut p = tx.get_project("p")?.unwrap();
                p.config_toml = config_with_args(kind, model, args);
                p.config_version += 1;
                tx.update_project(&p)
            })
            .unwrap();
    }
    fn change(store: &mut Store, kind: &str, model: &str) {
        change_to(store, kind, model, "[]")
    }
    fn advance_pending(store: &mut Store, herdr: &mut FakeHerdr, cfg: &EngineCfg, now: i64) {
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        advance(store, herdr, cfg, &cfg.profiles, "p", &seat, None, now).unwrap();
    }

    /// The `/quit` commands sent to the seat's pane (pi's exit command).
    fn quit_prompts(herdr: &FakeHerdr) -> usize {
        herdr
            .prompts_to(PANE)
            .iter()
            .filter(|text| **text == "/quit")
            .count()
    }
    #[test]
    fn config_kind_change_waits_for_busy_agent_then_starts_fresh_in_same_worktree() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join("target/keep"), "unchanged").unwrap();
        let (mut store, mut herdr, mut cfg) = world(dir.path().to_str().unwrap(), true);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        change(&mut store, "codex", "new-model");
        store.write(|tx| { let mut p=tx.get_project("p")?.unwrap();
            p.config_toml=p.config_toml.replace("profile = \"codex\"", "profile = \"custom-codex\"");
            p.config_toml.push_str("\n[profiles.custom-codex]\nkind='codex'\nunattended_args=['--custom', '{repo_root}']\n"); tx.update_project(&p)
        }).unwrap();
        let project_config = gear_app::config::latest(&mut store, "p").unwrap();
        cfg.profiles = gear_app::config::profile_table(&cfg.profiles, &project_config).unwrap();
        herdr.set_status(PANE, AgentStatus::Working);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        for n in 2..45 {
            advance_pending(&mut store, &mut herdr, &cfg, T + n);
        }
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:heat"))
                .unwrap()
                .unwrap()
                .state,
            SeatState::Active
        );
        assert!(pending(&mut store, "p:heat").unwrap().is_some());
        assert!(!herdr
            .calls
            .iter()
            .any(|c| matches!(c, Call::SendKeys { .. } | Call::AgentStart { .. })));
        herdr.set_status(PANE, AgentStatus::Idle);
        advance_pending(&mut store, &mut herdr, &cfg, T + 46);
        // T-604: the old agent is not exited; a new pane is split for codex
        // and the new agent starts there. The old agent keeps its pane.
        let start = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let Call::AgentStart {
                    name,
                    kind,
                    pane,
                    args,
                } = c
                {
                    Some((name.clone(), kind.clone(), pane.clone(), args.clone()))
                } else {
                    None
                }
            })
            .unwrap();
        let new_pane = start.2.clone();
        assert_eq!(start.1, "codex");
        assert_ne!(new_pane, PANE, "the old agent keeps its pane");
        assert!(
            herdr.agent_get(PANE).unwrap().is_some(),
            "the old agent is still there"
        );
        assert!(
            herdr
                .agent_get(&new_pane)
                .unwrap()
                .is_some_and(|info| info.agent.as_deref() == Some("codex")),
            "the new CLI is up in the split pane"
        );
        // T-605: the new agent is up, the seat's name moved to its pane and
        // the old agent is told to quit; its pane is closed once it is gone.
        assert_eq!(quit_prompts(&herdr), 1, "the old agent is told to quit");
        assert_eq!(
            herdr.agent_name(&new_pane),
            Some("p-heat"),
            "the seat's name is on the new pane"
        );
        assert_eq!(
            herdr.agent_name(PANE),
            Some("p-heat-old1"),
            "the old agent lost the seat's name"
        );
        assert!(!herdr.calls.iter().any(|c| matches!(
            c,
            Call::WorktreeCreate { .. }
                | Call::WorktreeOpen { .. }
                | Call::WorktreeOpenPath { .. }
                | Call::WorktreeRemove { .. }
                | Call::PaneClose { .. }
        )));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("target/keep")).unwrap(),
            "unchanged"
        );
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active);
        assert_eq!(seat.generation, 2);
        assert_eq!(seat.profile, "custom-codex");
        let round = store
            .read(|tx| tx.open_round_of_seat("p:heat"))
            .unwrap()
            .unwrap();
        assert_ne!(
            store
                .read(|tx| crate::session::round_session(tx, &round))
                .unwrap()
                .as_deref(),
            Some("old-session")
        );
        assert_eq!(
            store
                .read(|tx| tx.get_attempt("p", "T-1", 1))
                .unwrap()
                .unwrap()
                .session_action
                .as_deref(),
            Some("fresh")
        );
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert_eq!(plan.phase, Phase::Close, "the old pane is closed last");
        assert!(plan.exit_sent, "the goodbye went out");

        // The old agent leaves: its pane is closed and the plan is cleared.
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 47);
        assert!(
            pending(&mut store, "p:heat").unwrap().is_none(),
            "the plan is cleared"
        );
        assert!(
            herdr
                .calls
                .iter()
                .any(|c| matches!(c, Call::PaneClose { pane } if pane == PANE)),
            "the old pane is closed last: {:?}",
            herdr.calls
        );
        assert!(herdr.agent_get(PANE).is_err() || herdr.agent_get(PANE).unwrap().is_none());
    }

    /// T-604/T-605: a CLI change waits for the wrap-up, splits one pane in the
    /// seat's worktree and starts the new CLI there; the seat's name moves to
    /// the new pane, the Continue goes there, and the old agent exits and its
    /// pane is closed last.
    #[test]
    fn a_cli_change_splits_once_and_starts_the_new_cli_in_the_new_pane() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        change(&mut store, "codex", "new-model");
        herdr.set_status(PANE, AgentStatus::Working);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        // The wrap-up is waited for: no split while the agent works.
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        assert!(
            !herdr
                .calls
                .iter()
                .any(|c| matches!(c, Call::PaneSplit { .. })),
            "no split while the agent works: {:?}",
            herdr.calls
        );
        herdr.set_status(PANE, AgentStatus::Idle);
        advance_pending(&mut store, &mut herdr, &cfg, T + 3);
        let splits: Vec<_> = herdr
            .calls
            .iter()
            .filter_map(|c| {
                if let Call::PaneSplit {
                    pane,
                    direction,
                    cwd,
                } = c
                {
                    Some((pane.clone(), direction.clone(), cwd.clone()))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(splits.len(), 1, "one split: {:?}", herdr.calls);
        assert_eq!(splits[0].0, PANE);
        assert_eq!(splits[0].1, "right");
        assert_eq!(splits[0].2, dir.path().to_str().unwrap());
        let start = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let Call::AgentStart { kind, pane, .. } = c {
                    Some((kind.clone(), pane.clone()))
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(start.0, "codex");
        let new_pane = start.1.clone();
        assert_ne!(new_pane, PANE);
        // The seat is rebound to the new pane at a new generation, the model
        // is recorded and the Continue is delivered there; the old agent keeps
        // its pane (T-605 exits it).
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active);
        assert_eq!(seat.generation, 2);
        assert_eq!(seat.profile, "codex");
        let binding = store
            .read(|tx| tx.get_binding("p:heat", 2))
            .unwrap()
            .unwrap();
        assert_eq!(binding.kind, "codex");
        assert_eq!(binding.pane_id, new_pane);
        assert_eq!(binding.status, BindingStatus::Active);
        let old = store
            .read(|tx| tx.get_binding("p:heat", 1))
            .unwrap()
            .unwrap();
        assert_eq!(old.status, BindingStatus::Void);
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&model_meta_key("p:heat")))
                .unwrap()
                .as_deref(),
            Some("new-model")
        );
        // T-605: the name moved to the new pane, the Continue is aimed there
        // and the old agent is told to quit; its pane is closed last.
        assert_eq!(
            herdr.agent_name(&new_pane),
            Some("p-heat"),
            "the seat's name is on the new pane"
        );
        assert_eq!(
            herdr.agent_name(PANE),
            Some("p-heat-old1"),
            "the old agent lost the seat's name"
        );
        assert_eq!(quit_prompts(&herdr), 1, "the old agent is told to quit");
        assert!(
            herdr.agent_get(PANE).unwrap().is_some(),
            "the old agent is still there until it leaves"
        );
        assert!(
            !herdr
                .calls
                .iter()
                .any(|c| matches!(c, Call::PaneClose { .. })),
            "the old pane is not closed before the agent is gone: {:?}",
            herdr.calls
        );
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert_eq!(plan.phase, Phase::Close, "the old pane is closed last");
        let deliveries = store
            .read(|tx| tx.ops_of_seat_kind("p:heat", OpKind::Deliver))
            .unwrap();
        assert_eq!(deliveries.len(), 1, "one Continue: {deliveries:?}");
        assert_eq!(
            deliveries[0].generation, 2,
            "the Continue goes to the new pane"
        );
        assert!(
            deliveries[0].payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("Continue T-1")),
            "the Continue is delivered: {deliveries:?}"
        );

        // The old agent leaves: its pane is closed last and the plan cleared.
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 4);
        assert!(
            herdr
                .calls
                .iter()
                .any(|c| matches!(c, Call::PaneClose { pane } if pane == PANE)),
            "the old pane is closed last: {:?}",
            herdr.calls
        );
        assert!(
            pending(&mut store, "p:heat").unwrap().is_none(),
            "the plan is cleared"
        );
    }

    /// T-604: an engine restart between Split and Start finds the new pane in
    /// the plan and neither splits again nor starts a second agent.
    #[test]
    fn an_engine_restart_between_split_and_start_neither_splits_nor_starts_twice() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        change(&mut store, "codex", "new-model");
        // The start is refused once, so the plan stops between Split and Start.
        herdr.refuse_starts = Some(("agent_pane_busy".into(), 1));
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert_eq!(plan.phase, Phase::Start, "{plan:?}");
        assert!(plan.new_pane.is_some(), "{plan:?}");
        assert_eq!(
            herdr
                .calls
                .iter()
                .filter(|c| matches!(c, Call::PaneSplit { .. }))
                .count(),
            1
        );
        // The engine restarts: the durable plan resumes at Start.
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        assert_eq!(
            herdr
                .calls
                .iter()
                .filter(|c| matches!(c, Call::PaneSplit { .. }))
                .count(),
            1,
            "never splits twice: {:?}",
            herdr.calls
        );
        assert_eq!(
            herdr.started_agents.len(),
            1,
            "one agent started: {:?}",
            herdr.calls
        );
        // T-605: the plan is in Close, waiting for the old agent to leave; no
        // further tick starts another agent or delivers a second Continue.
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert_eq!(plan.phase, Phase::Close, "{plan:?}");
        let deliveries = store
            .read(|tx| tx.ops_of_seat_kind("p:heat", OpKind::Deliver))
            .unwrap();
        assert_eq!(deliveries.len(), 1, "one Continue: {deliveries:?}");
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 3);
        assert_eq!(
            herdr.started_agents.len(),
            1,
            "no second agent: {:?}",
            herdr.calls
        );
        assert_eq!(
            store
                .read(|tx| tx.ops_of_seat_kind("p:heat", OpKind::Deliver))
                .unwrap()
                .len(),
            1,
            "the Continue is not delivered twice"
        );
        assert!(pending(&mut store, "p:heat").unwrap().is_none());
    }

    /// T-605: while the plan is between Split and the old pane's close, the old
    /// pane is not counted against the lane quota and no stray sweep closes it.
    #[test]
    fn the_old_pane_is_not_counted_or_closed_during_the_switch() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        change(&mut store, "codex", "new-model");
        herdr.refuse_starts = Some(("agent_pane_busy".into(), 1));
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert_eq!(plan.phase, Phase::Start, "{plan:?}");
        assert_eq!(
            herdr.agent_name(PANE),
            Some("p-heat"),
            "the old agent still holds the seat's name"
        );
        // The quota names live agents: the old pane of the switch is not one.
        let live = crate::names::live_of_role(&mut store, &mut herdr, "p", SeatRole::Lane, None);
        assert!(!live.contains(&PANE.to_string()), "{live:?}");
        // The stray sweep leaves it alone, even if the seat is released.
        store
            .write(|tx| tx.set_seat_state("p:heat", SeatState::Released, Some("test"), T + 2))
            .unwrap();
        let names = herdr.agent_names().unwrap();
        let closed =
            crate::review::close_gone_seats(&mut store, &mut herdr, "p", &names, T + 2).unwrap();
        assert!(!closed.contains(&PANE.to_string()), "{closed:?}");
        assert!(
            herdr.agent_get(PANE).unwrap().is_some(),
            "the old agent keeps its pane"
        );
    }

    /// T-604: a start that fails closes the new pane, clears the plan and flags
    /// the seat; the old agent stays bound and working.
    #[test]
    fn a_failed_start_closes_the_new_pane_and_leaves_the_old_binding_active() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        change(&mut store, "codex", "new-model");
        herdr.refuse_starts = Some(("boom".into(), 1));
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        assert!(
            pending(&mut store, "p:heat").unwrap().is_none(),
            "the plan is cleared"
        );
        let closed: Vec<_> = herdr
            .calls
            .iter()
            .filter_map(|c| {
                if let Call::PaneClose { pane } = c {
                    Some(pane.clone())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(closed.len(), 1, "the new pane is closed: {:?}", herdr.calls);
        assert_ne!(closed[0], PANE);
        let binding = store
            .read(|tx| tx.get_binding("p:heat", 1))
            .unwrap()
            .unwrap();
        assert_eq!(binding.status, BindingStatus::Active);
        assert_eq!(binding.pane_id, PANE);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert_eq!(seat.generation, 1);
        assert_eq!(seat.state, SeatState::NeedsCheck);
        assert!(
            herdr.agent_get(PANE).unwrap().is_some(),
            "the old agent is still there"
        );
    }

    /// T-420: a restart's agent gets the seat's own scratch directory as
    /// `TMPDIR`, as a lane's first start does.
    #[test]
    fn a_restart_names_the_seats_own_scratch_dir() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        // T-606: a pi model change alone is switched in place now; a change
        // of launch arguments keeps the restart path this test drives.
        change_to(&mut store, "pi", "new-model", "[\"--effort\", \"high\"]");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        let export = herdr
            .calls
            .iter()
            .find_map(|call| match call {
                Call::PaneRun { command, .. } if command.contains("export GEAR_CTX=") => {
                    Some(command.clone())
                }
                _ => None,
            })
            .expect("the environment line");
        let scratch = dir.path().join(".gear").join("tmp");
        assert!(
            export.starts_with(&format!(
                "mkdir -p '{}'; export TMPDIR='{}'; ",
                scratch.display(),
                scratch.display()
            )),
            "{export}"
        );
    }

    /// A lane whose pane is gone with its workspace (MissHerAI media,
    /// 2026-11-18) is restarted in its own worktree opened again, not left
    /// typing the environment line into a pane that no longer exists.
    #[test]
    fn a_restart_reopens_a_lanes_worktree_whose_pane_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        change_to(&mut store, "pi", "new-model", "[\"--effort\", \"high\"]");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        // The workspace was closed: the agent and its pane are gone.
        herdr.exit_agent(PANE);
        let _ = herdr.pane_close(PANE);
        let path = "/fake-worktrees/p-heat";
        herdr.add_worktree("p/heat", path, "gone:p1");
        store
            .write(|tx| tx.set_meta(&crate::onboard::worktree_path_key("p:heat"), path))
            .unwrap();
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);

        assert!(
            herdr.calls.iter().any(|call| matches!(
                call,
                Call::WorktreeOpenPath { path: opened, .. } if opened == path
            )),
            "the lane's worktree is opened again: {:?}",
            herdr.calls
        );
        let started = herdr
            .calls
            .iter()
            .find_map(|call| match call {
                Call::AgentStart { pane, .. } => Some(pane.clone()),
                _ => None,
            })
            .expect("the agent is started");
        assert_ne!(started, PANE, "not in the pane that is gone");
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        let binding = store
            .read(|tx| tx.get_binding("p:heat", seat.generation))
            .unwrap()
            .unwrap();
        assert_eq!(binding.pane_id, started, "the new binding is the new pane");
    }

    #[test]
    fn pi_resume_injects_lane_rules_after_unattended_args() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, mut cfg) = world(dir.path().to_str().unwrap(), false);
        cfg.db_path = dir.path().join("gear.db").to_string_lossy().into();
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        // T-606: a pi model change alone is switched in place now; a change
        // of launch arguments keeps the restart path this test drives.
        change_to(&mut store, "pi", "new-model", "[\"--effort\", \"high\"]");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        let args = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let Call::AgentStart { kind, args, .. } = c {
                    assert_eq!(kind, "pi");
                    Some(args)
                } else {
                    None
                }
            })
            .unwrap();
        // T-469: a resumed session gets no charter again (its rules file is
        // refreshed, but nothing is appended), and the lane's rules file is
        // its own, under `rules/lanes`.
        let path = dir.path().join("rules/p/lanes/heat.md");
        assert!(
            !args.windows(2).any(|w| w[0] == "--append-system-prompt"),
            "a resumed session gets no charter again: {args:?}"
        );
        assert!(args.windows(2).any(|w| w == ["--session", "old-session"]));
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            gear_app::charter::text(None, SeatRole::Lane, "heat", "-", "-").unwrap()
        );
    }

    #[test]
    fn config_change_waits_for_an_existing_model_switch() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), true);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        change(&mut store, "codex", "new-model");
        store
            .write(|tx| {
                tx.set_meta(
                    &crate::switch::pending_meta_key("p:heat"),
                    "api-confirm|0|0|other-model",
                )
            })
            .unwrap();
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        assert!(pending(&mut store, "p:heat").unwrap().is_none());
        assert!(!herdr.calls.iter().any(|c| matches!(
            c,
            Call::Prompt { .. } | Call::SendKeys { .. } | Call::AgentStart { .. }
        )));
        crate::switch::clear_pending(&mut store, "p:heat").unwrap();
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 2).unwrap();
        // T-604/T-605: the seat is rebound in the tick that finds the switch
        // gone; the old pane is closed once its agent has left.
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert_eq!(seat.profile, "codex");
        assert_eq!(seat.generation, 2);
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert_eq!(plan.phase, Phase::Close, "{plan:?}");
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 3);
        assert!(pending(&mut store, "p:heat").unwrap().is_none());
    }
    /// T-447, the M5.3 departure: a lane onboarding starts on its chain's head
    /// records the fingerprint in the same write that records its model, so
    /// reconciliation sees no config change in that tick or the next. A re-init
    /// that changes the head after the onboarding still restarts the lane.
    #[test]
    fn onboarding_on_the_chain_head_is_not_a_config_change() {
        let mut store = Store::open_in_memory().unwrap();
        store.write(|tx| {
            testing::seed_project(tx,"p","sess",T)?;
            let mut project=tx.get_project("p")?.unwrap();
            project.config_toml=config_with_args("pi","new-model",r#"["--thinking","high"]"#);
            project.config_version=2;
            tx.update_project(&project)?;
            tx.insert_seat(&SeatRow{id:"p:heat".into(),project:"p".into(),role:SeatRole::Lane,name:"heat".into(),profile:"pi".into(),generation:0,state:SeatState::Queued,state_since:T,state_reason:Some("registered".into()),task_id:None})?;
            // What M5.2 left behind: another CLI and model, no args.
            tx.set_meta("engine.restart_config.p:heat",r#"{"cli":"tokenrhythm","model":"old-model","args":[],"chain":[["old-model","tokenrhythm",[]]]}"#)?;
            Ok(())
        }).unwrap();
        let mut herdr = FakeHerdr::new();
        let mut cfg = EngineCfg::default();
        cfg.profiles = gear_herdr::builtins();
        assert_eq!(
            crate::onboard::onboard_queued(&mut store, &mut herdr, &cfg, T + 1).unwrap(),
            ["p:heat"]
        );
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active, "{:?}", seat.state_reason);
        assert_eq!(seat.generation, 1);
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&model_meta_key("p:heat")))
                .unwrap()
                .as_deref(),
            Some("new-model")
        );
        let recorded = store
            .read(|tx| tx.get_meta("engine.restart_config.p:heat"))
            .unwrap()
            .unwrap();
        assert!(
            recorded.contains("new-model") && recorded.contains("--thinking"),
            "{recorded}"
        );

        // In this tick and the next, reconciliation sees no change: no restart
        // plan, the generation stays, nothing is typed into the new agent.
        herdr.calls.clear();
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 2).unwrap();
        assert!(
            pending(&mut store, "p:heat").unwrap().is_none(),
            "no restart plan"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat("p:heat"))
                .unwrap()
                .unwrap()
                .generation,
            1
        );
        assert!(
            !herdr.calls.iter().any(
                |c| matches!(c,Call::PaneRun {command,..} if command.contains("export GEAR_CTX"))
            ),
            "nothing typed: {:?}",
            herdr.calls
        );

        // A re-init that changes the head after the onboarding is a real
        // change and still starts a restart.
        change_to(&mut store, "pi", "other-model", r#"["--thinking","low"]"#);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 3).unwrap();
        assert!(
            pending(&mut store, "p:heat").unwrap().is_some(),
            "the re-init starts a restart"
        );
    }
    #[test]
    fn same_cli_restart_waits_until_the_open_session_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        store
            .write(|tx| tx.set_binding_session_ref("p:heat", 1, ""))
            .unwrap();
        herdr.set_agent_session(PANE, "");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        // T-606: a pi model change alone is switched in place now; a change
        // of launch arguments keeps the restart path this test drives.
        change_to(&mut store, "pi", "new-model", "[\"--effort\", \"high\"]");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        assert!(pending(&mut store, "p:heat").unwrap().is_some());
        assert!(!herdr.calls.iter().any(|c| matches!(
            c,
            Call::Prompt { .. } | Call::AgentStart { .. } | Call::SendKeys { .. }
        )));
        herdr.set_agent_session(PANE, "old-session");
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        assert!(herdr
            .calls
            .iter()
            .any(|c| matches!(c,Call::Prompt {text,..} if text=="/quit")));
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 3);
        let args = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let Call::AgentStart { args, .. } = c {
                    Some(args)
                } else {
                    None
                }
            })
            .unwrap();
        assert!(
            args.windows(2).any(|w| w == ["--session", "old-session"]),
            "{args:?}"
        );
    }
    #[test]
    fn persisted_same_cli_restart_falls_back_when_agent_exits_without_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        store
            .write(|tx| tx.set_binding_session_ref("p:heat", 1, ""))
            .unwrap();
        herdr.set_agent_session(PANE, "");
        // T-606: a pi model change alone is switched in place now; a change
        // of launch arguments keeps the restart path this test drives.
        change_to(&mut store, "pi", "new-model", "[\"--effort\", \"high\"]");

        // The agent is still present when config reconciliation persists the
        // plan, so GEAR cannot yet know that a fresh session will be needed.
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert!(plan.resume_required);
        assert!(plan.resume.is_none());
        assert!(!herdr
            .calls
            .iter()
            .any(|call| matches!(call, Call::AgentStart { .. })));

        // Once the agent has exited, the persisted plan must clear its resume
        // requirement and start once with the new model in the same pane.
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        let starts: Vec<_> = herdr
            .calls
            .iter()
            .filter_map(|call| {
                if let Call::AgentStart {
                    kind, pane, args, ..
                } = call
                {
                    Some((kind, pane, args))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(starts.len(), 1, "{starts:?}");
        assert_eq!((starts[0].0.as_str(), starts[0].1.as_str()), ("pi", PANE));
        assert!(
            starts[0]
                .2
                .windows(2)
                .any(|args| args == ["--model", "new-model"]),
            "{:?}",
            starts[0].2
        );
        assert!(
            !starts[0].2.iter().any(|arg| arg == "--session"),
            "{:?}",
            starts[0].2
        );
        assert!(pending(&mut store, "p:heat").unwrap().is_none());
        let ops = store
            .read(|tx| tx.ops_of_seat_kind("p:heat", OpKind::Deliver))
            .unwrap();
        assert!(
            ops.iter().any(|op| op.payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("Continue T-1"))),
            "{ops:?}"
        );
    }
    #[test]
    fn re_init_to_another_cli_with_an_open_attempt_starts_the_new_cli_in_a_new_pane() {
        // T-400, T-604: a re-init that changes the lane's model and its CLI
        // while its attempt is Started splits a pane and starts the new CLI
        // there, on the new model; the old agent keeps the seat until the next
        // task's Finish (T-605) delivers the Continue.
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_attempt("p", "T-1", 1))
                .unwrap()
                .unwrap()
                .state,
            AttemptState::Started
        );
        change(&mut store, "codex", "new-model");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        assert_eq!(
            quit_prompts(&herdr),
            1,
            "the old agent is told to quit after the new one is up"
        );
        assert!(
            herdr.agent_get(PANE).unwrap().is_some(),
            "the old agent is still there until it leaves"
        );
        let (kind, pane, args) = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let Call::AgentStart {
                    kind, pane, args, ..
                } = c
                {
                    Some((kind.clone(), pane.clone(), args.clone()))
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(kind, "codex");
        assert_ne!(pane, PANE);
        assert!(
            args.windows(2).any(|w| w == ["-m", "new-model"]),
            "{args:?}"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&model_meta_key("p:heat")))
                .unwrap()
                .as_deref(),
            Some("new-model")
        );
        // The seat is rebound to the new pane at a new generation and the
        // Continue is delivered there; the old agent keeps its pane (T-605
        // exits it).
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::Active);
        assert_eq!(seat.generation, 2);
        assert_eq!(seat.profile, "codex");
        let binding = store
            .read(|tx| tx.get_binding("p:heat", 2))
            .unwrap()
            .unwrap();
        assert_eq!(binding.pane_id, pane);
        assert_eq!(binding.status, BindingStatus::Active);
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert_eq!(plan.phase, Phase::Close, "{plan:?}");
        let ops = store
            .read(|tx| tx.ops_of_seat_kind("p:heat", OpKind::Deliver))
            .unwrap();
        assert!(
            ops.iter().any(|op| op.payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("Continue T-1"))),
            "{ops:?}"
        );
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        assert!(pending(&mut store, "p:heat").unwrap().is_none());
    }
    #[test]
    fn a_lane_that_came_back_on_its_old_model_is_restarted_again() {
        // T-400, the incident: a restart planned while the seat was Active is
        // lost when the captain holds the lane and releases it before the plan
        // finishes. The stored key already says the new chain was applied, so
        // only what the seat actually runs can still trigger the restart.
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        // T-606: a pi model change alone is switched in place now; a CLI
        // change keeps the restart path this test drives.
        change(&mut store, "codex", "new-model");
        // A working agent holds the plan in Stop, so the hold below finds it
        // unfinished (T-604: an idle one would split and start in one tick).
        herdr.set_status(PANE, AgentStatus::Working);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        assert!(pending(&mut store, "p:heat").unwrap().is_some());
        assert!(store
            .read(|tx| tx.get_meta("engine.restart_config.p:heat"))
            .unwrap()
            .unwrap()
            .contains("new-model"));
        // Held, the plan gone, released with its agent alive: the lane runs the
        // old model again.
        store
            .write(|tx| {
                tx.set_seat_state(
                    "p:heat",
                    SeatState::Held,
                    Some("hold: the user asked"),
                    T + 2,
                )
            })
            .unwrap();
        clear_pending(&mut store, "p:heat").unwrap();
        store
            .write(|tx| {
                tx.set_seat_state(
                    "p:heat",
                    SeatState::Active,
                    Some("released by the captain: its agent continues"),
                    T + 3,
                )
            })
            .unwrap();
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&model_meta_key("p:heat")))
                .unwrap()
                .as_deref(),
            Some("old-model")
        );
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 3).unwrap();
        assert!(
            pending(&mut store, "p:heat").unwrap().is_some(),
            "the seat still runs the old model, so the change is applied again"
        );
        advance_pending(&mut store, &mut herdr, &cfg, T + 4);
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 5);
        let args = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let Call::AgentStart { args, .. } = c {
                    Some(args)
                } else {
                    None
                }
            })
            .unwrap();
        assert!(
            args.windows(2).any(|w| w == ["-m", "new-model"]),
            "{args:?}"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&model_meta_key("p:heat")))
                .unwrap()
                .as_deref(),
            Some("new-model")
        );
    }
    #[test]
    fn review_reinit_cli_change_retaining_old_cli_as_fallback() {
        // F1 of the T-400 review: the old CLI staying a later entry of the new
        // chain must not swallow an explicit CLI change.
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        // Same model, new preferred CLI; the old CLI remains a fallback.
        change(&mut store, "codex", "old-model");
        store.write(|tx| {
            let mut p = tx.get_project("p")?.unwrap();
            p.config_toml = p.config_toml.replace(
                "lanes = [{model=\"old-model\", cli=\"codex\"}]",
                "lanes = [{model=\"old-model\", cli=\"codex\"}, {model=\"old-model\", cli=\"pi\"}]");
            tx.update_project(&p)
        }).unwrap();
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        // T-604: the explicit pi-to-codex change is applied, even when pi
        // remains a fallback.
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert_eq!(seat.profile, "codex");
        assert_eq!(seat.generation, 2);
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert_eq!(plan.phase, Phase::Close, "{plan:?}");
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        assert!(pending(&mut store, "p:heat").unwrap().is_none());
    }
    #[test]
    fn a_lane_on_a_later_chain_entry_is_left_to_the_quota_step() {
        // The comparison with what the seat runs must not fight a quota
        // fallback: a lane on a later entry of its own chain waits for the
        // quota step, as before (T-400).
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        store.write(|tx| {let mut p=tx.get_project("p")?.unwrap();
            p.config_toml=p.config_toml.replace("lanes = [{model=\"old-model\", cli=\"pi\"}]","lanes = [{model=\"old-model\", cli=\"pi\"}, {model=\"new-model\", cli=\"pi\"}]");
            tx.update_project(&p)}).unwrap();
        store
            .write(|tx| tx.set_meta(&model_meta_key("p:heat"), "new-model"))
            .unwrap();
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        store
            .write(|tx| {
                let mut p = tx.get_project("p")?.unwrap();
                p.config_version += 1;
                tx.update_project(&p)
            })
            .unwrap();
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        assert!(pending(&mut store, "p:heat").unwrap().is_none());
        assert!(!herdr.calls.iter().any(|c| matches!(
            c,
            Call::Prompt { .. } | Call::AgentStart { .. } | Call::SendKeys { .. }
        )));
    }
    #[test]
    fn model_change_made_while_the_lane_was_held_is_applied_on_release() {
        // T-400: a hold takes the lane out of reconciliation, so the change
        // waits; the release puts the seat back in and the comparison with the
        // registered chain runs as for any other seat.
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        let seeded = store
            .read(|tx| tx.get_meta("engine.restart_config.p:heat"))
            .unwrap();
        assert!(seeded.is_some());
        store
            .write(|tx| {
                tx.set_seat_state("p:heat", SeatState::Held, Some("hold: the user asked"), T)
            })
            .unwrap();
        // T-606: a pi model change alone is switched in place now; a change
        // of launch arguments keeps the restart path this test drives.
        change_to(&mut store, "pi", "new-model", "[\"--effort\", \"high\"]");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        assert!(
            pending(&mut store, "p:heat").unwrap().is_none(),
            "a held lane is not restarted"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta("engine.restart_config.p:heat"))
                .unwrap(),
            seeded,
            "the hold keeps the stored configuration untouched"
        );
        assert!(!herdr.calls.iter().any(|c| matches!(
            c,
            Call::Prompt { .. } | Call::AgentStart { .. } | Call::SendKeys { .. }
        )));
        // Released with its agent still alive: the seat is Active again.
        store
            .write(|tx| {
                tx.set_seat_state(
                    "p:heat",
                    SeatState::Active,
                    Some("released by the captain: its agent continues"),
                    T + 2,
                )
            })
            .unwrap();
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 2).unwrap();
        assert!(
            pending(&mut store, "p:heat").unwrap().is_some(),
            "the change made while held is applied on release"
        );
        advance_pending(&mut store, &mut herdr, &cfg, T + 3);
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 4);
        let args = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let Call::AgentStart { args, .. } = c {
                    Some(args)
                } else {
                    None
                }
            })
            .unwrap();
        assert!(
            args.windows(2).any(|w| w == ["--model", "new-model"]),
            "{args:?}"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&model_meta_key("p:heat")))
                .unwrap()
                .as_deref(),
            Some("new-model")
        );
    }
    /// T-407: every phase of a restart onto another model is one line of the
    /// engine log, from the durable time the phase began with.
    #[test]
    fn a_restart_logs_one_probe_line_per_phase() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        // Its own seat, so no other test's restart lines mix in (T-407).
        store
            .write(|tx| {
                testing::seed_active_seat(tx, "p", "probe", SeatRole::Lane, PANE, "pi", T)?;
                tx.set_binding_session_ref("p:probe", 1, "old-session")
            })
            .unwrap();
        let seat = store.read(|tx| tx.get_seat("p:probe")).unwrap().unwrap();
        let target = ModelEntry::Entry(gear_app::config::ModelSpec {
            model: "new-model".into(),
            cli: Some("pi".into()),
            args: vec![],
            context_window_k: None,
        });
        // The stop: an idle agent gets its exit keys, the phase moves on.
        assert!(advance(
            &mut store,
            &mut herdr,
            &cfg,
            &cfg.profiles,
            "p",
            &seat,
            Some(&target),
            T + 1
        )
        .unwrap()
        .is_none());
        herdr.exit_agent(PANE);
        let mut finished = None;
        for n in 2..10 {
            let seat = store.read(|tx| tx.get_seat("p:probe")).unwrap().unwrap();
            finished = advance(
                &mut store,
                &mut herdr,
                &cfg,
                &cfg.profiles,
                "p",
                &seat,
                None,
                T + n,
            )
            .unwrap();
            if finished.is_some() {
                break;
            }
        }
        assert!(
            finished.is_some(),
            "the restart finished: {:?}",
            herdr.calls
        );
        let log: Vec<String> = crate::ops::probe_log()
            .into_iter()
            .filter(|line| line.starts_with("probe restart p:probe "))
            .collect();
        let steps: Vec<&str> = log
            .iter()
            .map(|line| line.split_whitespace().nth(3).unwrap())
            .collect();
        assert_eq!(
            steps,
            ["stop", "exit", "start", "finish", "done"],
            "{log:?}"
        );
        // The phase that waited a tick shows it (the exit waits for the agent
        // to go); the last line's total is the whole restart's duration, from
        // the tick it began in to the tick it finished in.
        assert_eq!(
            log[1], "probe restart p:probe exit 1000 total=1000",
            "{log:?}"
        );
        assert_eq!(
            log.last().unwrap(),
            "probe restart p:probe done 1000 total=1000",
            "{log:?}"
        );
    }

    #[test]
    fn removing_the_model_chain_restarts_without_a_model_flag() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), true);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        store
            .write(|tx| {
                let mut p = tx.get_project("p")?.unwrap();
                p.config_toml = p
                    .config_toml
                    .replace("lanes = [{model=\"old-model\", cli=\"pi\"}]", "lanes = []");
                p.config_version += 1;
                tx.update_project(&p)
            })
            .unwrap();
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        assert!(pending(&mut store, "p:heat").unwrap().is_some());
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        let args = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let Call::AgentStart { args, .. } = c {
                    Some(args)
                } else {
                    None
                }
            })
            .unwrap();
        assert!(!args.iter().any(|s| s == "--model"), "{args:?}");
        assert!(
            args.windows(2).any(|w| w == ["--session", "old-session"]),
            "{args:?}"
        );
    }
    #[test]
    fn config_model_change_resumes_open_session_on_the_same_cli() {
        // The binding is authoritative even before rounds bookkeeping has
        // recorded the session in the open round.
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        // T-606: a pi model change alone is switched in place now; a change
        // of launch arguments keeps the restart path this test drives.
        change_to(&mut store, "pi", "new-model", "[\"--effort\", \"high\"]");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        let args = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let Call::AgentStart {
                    kind, pane, args, ..
                } = c
                {
                    assert_eq!((kind.as_str(), pane.as_str()), ("pi", PANE));
                    Some(args)
                } else {
                    None
                }
            })
            .unwrap();
        assert!(
            args.windows(2).any(|w| w == ["--session", "old-session"]),
            "{args:?}"
        );
        assert!(
            args.windows(2).any(|w| w == ["--model", "new-model"]),
            "{args:?}"
        );
        let binding = store
            .read(|tx| tx.get_binding("p:heat", 2))
            .unwrap()
            .unwrap();
        assert_eq!(binding.pane_id, PANE);
        assert_eq!(binding.session_ref.as_deref(), Some("old-session"));
        assert_eq!(
            store
                .read(|tx| tx.get_attempt("p", "T-1", 1))
                .unwrap()
                .unwrap()
                .session_action
                .as_deref(),
            Some("resume")
        );
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        let before = herdr.calls.len();
        assert_eq!(
            crate::session::prepare_lane(&mut store, &mut herdr, &cfg, &seat, "T-1", 1, T + 3)
                .unwrap(),
            crate::session::Prep::Ready
        );
        assert!(
            !herdr.calls[before..].iter().any(|c| matches!(
                c,
                Call::Prompt { .. }
                    | Call::SendKeys { .. }
                    | Call::AgentStart { .. }
                    | Call::PaneType { .. }
            )),
            "the completed resume is not repeated"
        );
    }
    #[test]
    fn a_restart_carries_the_attempt_to_the_new_generation() {
        // T-217: the lane's attempt moves to the generation the restart
        // reserves, so the lane can still hand it in.
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        // T-606: a pi model change alone is switched in place now; a change
        // of launch arguments keeps the restart path this test drives.
        change_to(&mut store, "pi", "new-model", "[\"--effort\", \"high\"]");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert_eq!(seat.generation, 2);
        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.generation, 2, "the attempt moves with the seat");
    }
    #[test]
    fn opencode_resume_reuses_session_and_switches_its_model() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), true);
        change(&mut store, "opencode", "provider/new");
        store.write(|tx| {
            let mut p = tx.get_project("p")?.unwrap();
            p.config_toml.push_str("\n[models.switch.\"provider/new\"]\npicker='New Provider'\nbar='New Provider'\n");
            tx.update_project(&p)
        }).unwrap();
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        let mut plan = Plan {
            model: "provider/new".into(),
            cli: "opencode".into(),
            args: vec![],
            generation: 0,
            new_pane: None,
            old_generation: 1,
            old_profile: Some("opencode".into()),
            phase: Phase::Start,
            waited: 0,
            old_cli: "opencode".into(),
            resume: Some("old-session".into()),
            resume_required: true,
            profile_name: Some("opencode".into()),
            at: T,
            started: T,
            at_once: false,
            grace_s: 0,
            wrap_at: 0,
            wrapped: false,
            handover_doc: None,
            exit_sent: false,
        };
        herdr.exit_agent(PANE);
        assert!(start(
            &mut store,
            &mut herdr,
            &cfg,
            &cfg.profiles,
            &seat,
            &mut plan,
            T + 1
        )
        .unwrap());
        let args = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let Call::AgentStart { args, .. } = c {
                    Some(args)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(
            args.iter().filter(|s| s.as_str() == "old-session").count(),
            1,
            "{args:?}"
        );
        assert!(!herdr
            .calls
            .iter()
            .any(|c| matches!(c, Call::OpenCodeApi { args } if args[0] == "session.create")));
        assert_eq!(
            store
                .read(|tx| tx.get_binding("p:heat", plan.generation))
                .unwrap()
                .unwrap()
                .session_ref
                .as_deref(),
            Some("old-session")
        );
        let catalog = serde_json::json!({"data":[{"providerID":"provider","id":"new"}]});
        herdr.api_replies.extend([
            Ok(catalog.clone()),
            Ok(serde_json::json!({"data":{"model":{"providerID":"provider","id":"old"}}})),
            Ok(serde_json::json!({})),
        ]);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert!(matches!(
            finish(
                &mut store,
                &mut herdr,
                &cfg.profiles,
                "p",
                &seat,
                &mut plan,
                T + 2
            )
            .unwrap(),
            FinishStep::Waiting
        ));
        assert!(herdr.calls.iter().any(|c| matches!(c, Call::OpenCodeApi { args } if args[0] == "session.switchModel" && args[2] == "sessionID=old-session")));
        herdr.api_replies.extend([
            Ok(catalog),
            Ok(serde_json::json!({"data":{"model":{"providerID":"provider","id":"new"}}})),
        ]);
        herdr.set_screen(PANE, "Build auto · New Provider");
        assert!(matches!(
            finish(
                &mut store,
                &mut herdr,
                &cfg.profiles,
                "p",
                &seat,
                &mut plan,
                T + 3
            )
            .unwrap(),
            FinishStep::Done(_)
        ));
        let before = herdr.calls.len();
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert_eq!(
            crate::session::prepare_lane(&mut store, &mut herdr, &cfg, &seat, "T-1", 1, T + 4)
                .unwrap(),
            crate::session::Prep::Ready
        );
        assert!(!herdr.calls[before..]
            .iter()
            .any(|c| matches!(c, Call::AgentStart { .. } | Call::Prompt { .. })));
    }

    #[test]
    fn cross_cli_round_counts_each_sessions_own_log_and_missing_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let pi = dir.path().join("pi.jsonl");
        let codex = dir.path().join("codex.jsonl");
        let pi_record = serde_json::json!({"type":"message","timestamp":T+1,"message":{"role":"assistant","usage":{"input":10,"cost":{"total":0.25}}}});
        let codex_record = serde_json::json!({"type":"event_msg","timestamp":T+2,"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":20,"cached_input_tokens":0,"output_tokens":0}}}});
        std::fs::write(&pi, format!("{pi_record}\n")).unwrap();
        let context = serde_json::json!({"type":"turn_context","timestamp":T+1,"payload":{"model":"new-model"}});
        std::fs::write(&codex, format!("{context}\n{codex_record}\n")).unwrap();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap(), false);
        let key = RoundKey {
            project: "p".into(),
            task: "T-1".into(),
            attempt: 1,
            role: "dev".into(),
        };
        store
            .write(|tx| {
                tx.set_binding_session_ref("p:heat", 1, pi.to_str().unwrap())?;
                tx.add_round_session(&key, pi.to_str().unwrap())?;
                let mut p = tx.get_project("p")?.unwrap();
                p.config_toml.push_str(
                    "\n[prices.\"new-model\"]\ninput=2\noutput=0\ncache_read=0\ncache_write=0\n",
                );
                tx.update_project(&p)
            })
            .unwrap();
        herdr.exit_agent(PANE);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        let mut plan = Plan {
            model: "new-model".into(),
            cli: "codex".into(),
            args: vec![],
            generation: 0,
            new_pane: None,
            old_generation: 1,
            old_profile: Some("pi".into()),
            phase: Phase::Start,
            waited: 0,
            old_cli: "pi".into(),
            resume: None,
            resume_required: false,
            profile_name: Some("codex".into()),
            at: T,
            started: T,
            at_once: false,
            grace_s: 0,
            wrap_at: 0,
            wrapped: false,
            handover_doc: None,
            exit_sent: false,
        };
        assert!(start(
            &mut store,
            &mut herdr,
            &cfg,
            &cfg.profiles,
            &seat,
            &mut plan,
            T + 3
        )
        .unwrap());
        herdr.set_agent_session(PANE, codex.to_str().unwrap());
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert!(matches!(
            finish(
                &mut store,
                &mut herdr,
                &cfg.profiles,
                "p",
                &seat,
                &mut plan,
                T + 4
            )
            .unwrap(),
            FinishStep::Done(_)
        ));
        store.write(|tx| tx.close_round(&key, T + 10)).unwrap();
        let round = store
            .read(|tx| tx.rounds_of_project("p"))
            .unwrap()
            .remove(0);
        let tokens = crate::rounds::count_round(&mut store, &cfg, &round, T + 20).unwrap();
        assert_eq!(tokens.input, Some(30));
        assert!((tokens.cost_usd.unwrap() - 0.25004).abs() < 1e-10);
        assert_eq!(tokens.cost_source, "prices");
        std::fs::remove_file(codex).unwrap();
        assert_eq!(
            crate::rounds::count_round(&mut store, &cfg, &round, T + 20)
                .unwrap()
                .input,
            None
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gear_app::config::{ModelEntry, ModelSpec};
    use gear_herdr::fake::{Call, FakeHerdr};
    use gear_herdr::HerdrRead;
    use gear_model::{SeatRole, TaskState};
    use gear_store::{testing, ContractRow, TaskRow};

    const T: i64 = 1_800_000_000;
    const PANE: &str = "w1:p3";

    fn config() -> String {
        r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"

[quota]
lanes = 1
temps = 0

[captain]
pane = "w1:p1"
kind = "claude"
profile = "claude"

[[lanes]]
name = "heat"
duty = "work"
owns = ["src/"]
kind = "opencode"
profile = "opencode"

[models]
lanes = ["minimax-cn/MiniMax-M3.1-Flash", {model="gpt-6.1-sol", cli="claude"}]
"#
        .to_string()
    }

    /// A project with the lane's task T-1 started (a Continue can be
    /// delivered) and its seat active on opencode in `PANE`.
    fn world() -> (Store, FakeHerdr, EngineCfg) {
        let mut store = Store::open_in_memory().unwrap();
        store
            .write(|tx| {
                testing::seed_project(tx, "p", "sess", T)?;
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = config();
                tx.update_project(&project)?;
                testing::seed_active_seat(tx, "p", "heat", SeatRole::Lane, PANE, "opencode", T)?;
                testing::seed_active_seat(
                    tx,
                    "p",
                    "captain",
                    SeatRole::Captain,
                    "w1:p1",
                    "claude",
                    T,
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
                    estimate_min: Some(10),
                    issue: None,
                    updated: T,
                })?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    version: 1,
                    goal: "goal".into(),
                    accept: "done".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T,
                    mechanical: None,
                })?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 1, T)?;
                Ok(())
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent(PANE, "opencode", AgentStatus::Idle);
        let mut cfg = EngineCfg::default();
        cfg.db_path = crate::testtmp::temp("gear-engine-restart-tests")
            .join("gear.db")
            .to_string_lossy()
            .into_owned();
        cfg.profiles = gear_herdr::builtins();
        (store, herdr, cfg)
    }

    fn lane_seat(store: &mut Store) -> SeatRow {
        store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap()
    }

    fn step(
        store: &mut Store,
        herdr: &mut FakeHerdr,
        cfg: &EngineCfg,
        target: Option<&ModelEntry>,
        now: Ts,
    ) -> GearResult<Option<String>> {
        let seat = lane_seat(store);
        advance(store, herdr, cfg, &cfg.profiles, "p", &seat, target, now)
    }

    /// T-604: a CLI change splits a pane for the new CLI and starts it there;
    /// the seat is rebound to that pane at a new generation, the model is
    /// recorded and the Continue is delivered there. The old agent keeps its
    /// pane (T-605 exits it).
    #[test]
    fn a_cli_change_starts_the_new_cli_in_a_split_pane() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, cfg) = world();
        store
            .write(|tx| {
                tx.set_meta(
                    &crate::onboard::worktree_path_key("p:heat"),
                    dir.path().to_str().unwrap(),
                )
            })
            .unwrap();
        let target = ModelEntry::Entry(ModelSpec {
            model: "gpt-6.1-sol".into(),
            cli: Some("claude".into()),
            args: vec![],
            context_window_k: None,
        });
        // The old agent is idle: the stop writes the handover, splits a pane
        // and starts the new CLI there. T-605: the seat is rebound and the old
        // agent told to quit; the restart completes once it has left.
        assert!(
            step(&mut store, &mut herdr, &cfg, Some(&target), T + 10)
                .unwrap()
                .is_none(),
            "the old pane is closed last"
        );
        let start = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let Call::AgentStart { kind, pane, .. } = c {
                    Some((kind.clone(), pane.clone()))
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(start.0, "claude");
        let new_pane = start.1;
        assert_ne!(new_pane, PANE);
        assert_eq!(
            herdr
                .agent_get(&new_pane)
                .unwrap()
                .and_then(|info| info.agent),
            Some("claude".into()),
            "the new CLI is up in the split pane"
        );
        assert!(
            herdr.agent_get(PANE).unwrap().is_some(),
            "the old agent is still there"
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&model_meta_key("p:heat")))
                .unwrap()
                .as_deref(),
            Some("gpt-6.1-sol"),
            "the model meta is the plan's model"
        );
        let seat = lane_seat(&mut store);
        assert_eq!(seat.state, SeatState::Active);
        assert_eq!(seat.generation, 2);
        let binding = store
            .read(|tx| tx.get_binding("p:heat", 2))
            .unwrap()
            .unwrap();
        assert_eq!(binding.pane_id, new_pane);
        assert_eq!(binding.status, BindingStatus::Active);
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert_eq!(plan.phase, Phase::Close, "{plan:?}");
        let ops = store
            .read(|tx| tx.ops_of_seat_kind("p:heat", OpKind::Deliver))
            .unwrap();
        assert!(
            ops.iter().any(|op| op.payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("Continue T-1"))),
            "the Continue is delivered: {ops:?}"
        );
        // The old agent leaves: its pane is closed last and the restart ends.
        herdr.exit_agent(PANE);
        let line = step(&mut store, &mut herdr, &cfg, Some(&target), T + 11)
            .unwrap()
            .expect("the restart finishes");
        assert!(line.contains("restarted on claude (gpt-6.1-sol)"), "{line}");
        assert!(
            herdr
                .calls
                .iter()
                .any(|c| matches!(c, Call::PaneClose { pane } if pane == PANE)),
            "the old pane is closed last: {:?}",
            herdr.calls
        );
        assert!(pending(&mut store, "p:heat").unwrap().is_none());
    }
}

#[cfg(test)]
mod handover_tests {
    //! T-465: switching a seat's agent carries a handover. An at-once switch
    //! tells the outgoing agent to wrap up, waits the configured grace period
    //! and then exits it whether or not it handed in; the incoming agent's
    //! packet starts with the handover and the worktree's state, a dirty tree
    //! included.
    use super::*;
    use gear_herdr::fake::FakeHerdr;
    use gear_herdr::HerdrRead;
    use gear_model::{SeatRole, TaskState};
    use gear_store::{testing, ContractRow, NewRound, RoundKey, TaskRow};

    const T: i64 = 1_800_000_000;
    const PANE: &str = "w1:p6";
    const GRACE: i64 = 600;

    fn config(kind: &str, model: &str) -> String {
        format!(
            r#"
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
duty = "work"
owns = ["src/"]
kind = "{kind}"
profile = "{kind}"
[models]
lanes = [{{model="{model}", cli="{kind}"}}]
[timing]
switch_at_once = true
switch_grace_min = 10
"#
        )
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

    /// A worktree with one committed file, then a dirty tracked file and an
    /// untracked one: what the handover must name.
    fn dirty_worktree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn a() {}\n").unwrap();
        sh(
            dir.path(),
            "git init -q -b work && git add -A && \
             git -c user.email=gear@example.invalid -c user.name=gear commit -qm init",
        );
        std::fs::write(dir.path().join("src/a.rs"), "fn a() { let _ = 1; }\n").unwrap();
        std::fs::write(dir.path().join("new.txt"), "untracked\n").unwrap();
        dir
    }

    fn world(worktree: &str) -> (Store, FakeHerdr, EngineCfg) {
        let mut store = Store::open_in_memory().unwrap();
        store
            .write(|tx| {
                testing::seed_project(tx, "p", "sess", T)?;
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = config("pi", "old-model");
                tx.update_project(&project)?;
                testing::seed_active_seat(tx, "p", "heat", SeatRole::Lane, PANE, "pi", T)?;
                testing::seed_active_seat(
                    tx,
                    "p",
                    "captain",
                    SeatRole::Captain,
                    "w1:p1",
                    "codex",
                    T,
                )?;
                tx.set_binding_session_ref("p:heat", 1, "old-session")?;
                tx.set_meta(&model_meta_key("p:heat"), "old-model")?;
                tx.set_meta(&crate::onboard::worktree_path_key("p:heat"), worktree)?;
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
                    milestone: Some("M6".into()),
                    required: false,
                    contract_version: 1,
                    deps: vec![],
                    followup_of: None,
                    wait_on: None,
                    wait_cond: None,
                    rework_note: None,
                    estimate_min: Some(10),
                    issue: None,
                    updated: T,
                })?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    version: 1,
                    goal: "goal".into(),
                    accept: "cargo test".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T,
                    mechanical: None,
                })?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 1, T)?;
                let key = RoundKey {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 1,
                    role: "dev".into(),
                };
                tx.insert_round(&NewRound {
                    key: key.clone(),
                    seat: "p:heat".into(),
                    generation: 1,
                    cli: "pi".into(),
                    model: Some("old-model".into()),
                    start_at: T,
                })?;
                tx.add_round_session(&key, "old-session")?;
                Ok(())
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent_named(PANE, "pi", AgentStatus::Idle, "p-heat");
        herdr.set_agent_session(PANE, "old-session");
        let mut cfg = EngineCfg::default();
        cfg.profiles = gear_herdr::builtins();
        (store, herdr, cfg)
    }

    fn change_to_codex(store: &mut Store) {
        store
            .write(|tx| {
                let mut p = tx.get_project("p")?.unwrap();
                p.config_toml = config("codex", "new-model");
                p.config_version += 1;
                tx.update_project(&p)
            })
            .unwrap();
    }

    fn advance_pending(store: &mut Store, herdr: &mut FakeHerdr, cfg: &EngineCfg, now: i64) {
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        advance(store, herdr, cfg, &cfg.profiles, "p", &seat, None, now).unwrap();
    }

    /// The `/quit` commands sent to the seat's pane (pi's exit command).
    fn quit_prompts(herdr: &FakeHerdr) -> usize {
        herdr
            .prompts_to(PANE)
            .iter()
            .filter(|text| **text == "/quit")
            .count()
    }

    #[test]
    fn an_at_once_switch_waits_the_grace_period_then_splits_even_while_working() {
        let dir = dirty_worktree();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap());
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        change_to_codex(&mut store);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();

        // The outgoing agent was told once to wrap up and commit, and the
        // handover document is there for it to write its part into.
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert!(plan.at_once, "{plan:?}");
        assert_eq!(plan.grace_s, GRACE, "{plan:?}");
        let wrap = herdr
            .prompts_to(PANE)
            .iter()
            .find(|text| text.starts_with("Wrap up and commit now"))
            .cloned()
            .unwrap_or_else(|| panic!("no wrap-up prompt: {:?}", herdr.calls));
        let doc = plan.handover_doc.clone().expect("the handover document");
        assert!(wrap.contains(&doc), "{wrap}");
        assert!(std::path::Path::new(&doc).exists(), "{doc}");
        assert_eq!(quit_prompts(&herdr), 0, "no exit during the wrap-up");

        // A model that thinks for hours must not hold the switch: while the
        // grace runs the agent is left alone, at its end the switch goes on.
        // T-604: the old agent is not exited; a pane is split for the new CLI.
        herdr.set_status(PANE, AgentStatus::Working);
        let wrap_at = plan.wrap_at;
        advance_pending(&mut store, &mut herdr, &cfg, wrap_at + 1);
        assert_eq!(quit_prompts(&herdr), 0, "still inside the grace period");
        advance_pending(&mut store, &mut herdr, &cfg, wrap_at + GRACE - 1);
        assert_eq!(quit_prompts(&herdr), 0, "still inside the grace period");
        advance_pending(&mut store, &mut herdr, &cfg, wrap_at + GRACE);
        // T-605: the new agent is up and the old one is told to quit; its pane
        // is closed once it has left.
        assert_eq!(quit_prompts(&herdr), 1, "the old agent is told to quit");
        assert_eq!(herdr.started_agents.len(), 1, "{:?}", herdr.calls);
        assert!(
            herdr.agent_get(PANE).unwrap().is_some(),
            "the old agent is still there until it leaves"
        );
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert_eq!(plan.phase, Phase::Close, "{plan:?}");
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, wrap_at + GRACE + 1);
        assert!(
            pending(&mut store, "p:heat").unwrap().is_none(),
            "the restart finished"
        );
    }

    /// T-661: a later `[timing] switch_at_once = true` speeds up a switch that
    /// is still waiting to stop.
    #[test]
    fn a_pending_switch_becomes_at_once_when_the_config_asks_for_it() {
        let dir = dirty_worktree();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap());
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        herdr.set_status(PANE, AgentStatus::Working);
        // The switch is made with `switch_at_once = false`: it waits for the
        // next safe point.
        store
            .write(|tx| {
                let mut p = tx.get_project("p")?.unwrap();
                p.config_toml = config("codex", "new-model")
                    .replace("switch_at_once = true", "switch_at_once = false");
                p.config_version += 1;
                tx.update_project(&p)
            })
            .unwrap();
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert!(!plan.at_once, "{plan:?}");
        assert_eq!(plan.phase, Phase::Stop, "{plan:?}");
        assert!(
            !herdr
                .prompts_to(PANE)
                .iter()
                .any(|text| text.starts_with("Wrap up and commit now")),
            "no wrap-up yet: {:?}",
            herdr.calls
        );

        // The config asks for at-once now: the pending switch speeds up.
        store
            .write(|tx| {
                let mut p = tx.get_project("p")?.unwrap();
                p.config_toml = config("codex", "new-model");
                p.config_version += 1;
                tx.update_project(&p)
            })
            .unwrap();
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert!(plan.at_once, "{plan:?}");
        assert_eq!(plan.grace_s, GRACE, "{plan:?}");
        assert_eq!(
            herdr
                .prompts_to(PANE)
                .iter()
                .filter(|text| text.starts_with("Wrap up and commit now"))
                .count(),
            1,
            "the wrap-up is sent once: {:?}",
            herdr.calls
        );
    }

    /// T-665: a lane the captain asked to restart wraps up at once, then
    /// resumes on the same model.
    #[test]
    fn a_requested_lane_restart_wraps_up_then_resumes_the_same_model() {
        let dir = dirty_worktree();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap());
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        store
            .write(|tx| tx.set_meta("engine.restart-request.p:heat", "{\"at\":1800000000}"))
            .unwrap();

        let restarted =
            restart_lanes(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        assert_eq!(restarted, vec!["p:heat".to_string()]);
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert!(plan.at_once, "{plan:?}");
        assert_eq!(plan.cli, "pi", "{plan:?}");
        assert_eq!(plan.model, "old-model", "{plan:?}");
        assert_eq!(plan.grace_s, GRACE, "{plan:?}");
        assert!(
            herdr
                .prompts_to(PANE)
                .iter()
                .any(|text| text.starts_with("Wrap up and commit now")),
            "the wrap-up is sent: {:?}",
            herdr.calls
        );
        // The request was consumed; the plan is in its own key.
        assert!(
            store
                .read(|tx| tx.get_meta("engine.restart-request.p:heat"))
                .unwrap()
                .is_none_or(|raw| raw.is_empty()),
            "the request is consumed"
        );
        assert!(
            store
                .read(|tx| tx.get_meta("engine.restart.p:heat"))
                .unwrap()
                .is_some_and(|raw| !raw.is_empty()),
            "the plan is in its key"
        );

        let restarted =
            restart_lanes(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 2).unwrap();
        assert!(restarted.is_empty(), "{restarted:?}");

        let wrap_at = plan.wrap_at;
        advance_pending(&mut store, &mut herdr, &cfg, wrap_at + GRACE);
        assert_eq!(quit_prompts(&herdr), 1, "the old agent is told to quit");
    }

    /// T-709: a request applied while a restart plan is pending leaves the
    /// plan as it was and runs after it.
    #[test]
    fn a_request_while_a_plan_is_pending_leaves_the_plan_and_runs_after_it() {
        let dir = dirty_worktree();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap());
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        store
            .write(|tx| tx.set_meta("engine.restart-request.p:heat", "{\"at\":1800000000}"))
            .unwrap();
        let restarted =
            restart_lanes(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        assert_eq!(restarted, vec!["p:heat".to_string()]);
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        store
            .write(|tx| tx.set_meta("engine.restart-request.p:heat", "{\"at\":1800000000}"))
            .unwrap();

        let restarted =
            restart_lanes(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 2).unwrap();
        assert!(restarted.is_empty(), "{restarted:?}");
        assert_eq!(
            pending(&mut store, "p:heat").unwrap().unwrap(),
            plan,
            "the pending plan is untouched"
        );
        assert!(
            store
                .read(|tx| tx.get_meta("engine.restart-request.p:heat"))
                .unwrap()
                .is_some_and(|raw| !raw.is_empty()),
            "the request waits"
        );

        // The plan finishes: the request is carried out then.
        store
            .write(|tx| tx.set_meta("engine.restart.p:heat", ""))
            .unwrap();
        let restarted =
            restart_lanes(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 3).unwrap();
        assert_eq!(restarted, vec!["p:heat".to_string()]);
        assert!(pending(&mut store, "p:heat").unwrap().is_some());
    }

    /// T-709: a request written before the upgrade under the old key is read
    /// once as a request, not lost.
    #[test]
    fn an_old_key_request_is_honored_once() {
        let dir = dirty_worktree();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap());
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        store
            .write(|tx| tx.set_meta("engine.restart.p:heat", "{\"at\":1800000000}"))
            .unwrap();

        let restarted =
            restart_lanes(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        assert_eq!(restarted, vec!["p:heat".to_string()]);
        assert!(
            store
                .read(|tx| tx.get_meta("engine.restart.p:heat"))
                .unwrap()
                .is_some_and(|raw| !raw.is_empty()),
            "the plan is in the old key now"
        );
        let restarted =
            restart_lanes(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 2).unwrap();
        assert!(restarted.is_empty(), "read once: {restarted:?}");
    }

    /// T-661: an at-once switch is never downgraded by a later config.
    #[test]
    fn a_pending_at_once_switch_is_never_downgraded() {
        let dir = dirty_worktree();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap());
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        change_to_codex(&mut store);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        store
            .write(|tx| {
                let mut p = tx.get_project("p")?.unwrap();
                p.config_toml = config("codex", "new-model")
                    .replace("switch_at_once = true", "switch_at_once = false");
                p.config_version += 1;
                tx.update_project(&p)
            })
            .unwrap();
        herdr.set_status(PANE, AgentStatus::Working);
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert!(plan.at_once, "{plan:?}");
    }

    #[test]
    fn the_handover_block_of_a_dirty_tree_is_stored_for_the_incoming_generation() {
        let dir = dirty_worktree();
        let (mut store, mut herdr, cfg) = world(dir.path().to_str().unwrap());
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        change_to_codex(&mut store);
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        herdr.set_status(PANE, AgentStatus::Working);
        // Idle after the wrap-up: the pane is split, the new agent starts there
        // and the packet is rendered for it. T-604: the old agent stays.
        herdr.set_status(PANE, AgentStatus::Idle);
        advance_pending(&mut store, &mut herdr, &cfg, T + 2);
        // T-605: the seat is rebound and the old agent told to quit; the plan
        // stays in Close until its pane is closed.
        let plan = pending(&mut store, "p:heat").unwrap().unwrap();
        assert_eq!(plan.phase, Phase::Close, "{plan:?}");
        assert!(
            herdr.agent_get(PANE).unwrap().is_some(),
            "the old agent is still there until it leaves"
        );
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert_eq!(seat.generation, 2, "the seat is rebound to the new pane");
        herdr.exit_agent(PANE);
        advance_pending(&mut store, &mut herdr, &cfg, T + 3);
        assert!(
            pending(&mut store, "p:heat").unwrap().is_none(),
            "the restart finished"
        );

        // T-604: the block is stored for the generation the new agent will run
        // on; the packet that carries it is the next task's Finish (T-605).
        let block = crate::handover::stored_block(&mut store, "p:heat", 2, "T-1", 1)
            .unwrap()
            .expect("the handover block for the incoming generation");
        assert!(
            block.starts_with("## Handover — you take over another agent's work"),
            "{block}"
        );
        assert!(block.contains("old-session"), "{block}");
        // T-513: the handover names the branch of the task the lane holds, and
        // says which branch the worktree is on when the two differ.
        assert!(block.contains("Branch: heat/t1"), "{block}");
        assert!(
            block.contains(
                "The worktree is on work; this task's branch is heat/t1: switch to it before you go on."
            ),
            "{block}"
        );
        assert!(block.contains("Uncommitted changes: src/a.rs"), "{block}");
        assert!(block.contains("Untracked files: new.txt"), "{block}");
        assert!(block.contains("handovers/heat-"), "{block}");
        assert!(block.contains("Then the task packet:"), "{block}");
        // The document holds part 1 and leaves parts 2 and 3 to the agent.
        let doc = pending_doc(&mut store);
        let text = std::fs::read_to_string(&doc).unwrap();
        assert!(text.contains("## 1. Facts"), "{text}");
        assert!(text.contains("## 2. Summary"), "{text}");
        assert!(text.contains("## 3. Free notes"), "{text}");
        assert!(text.contains("Uncommitted changes: src/a.rs"), "{text}");
        // The worktree is on `work`, not the task's branch: a commit there
        // would be lost when the lane switches to heat/t1 (Lawrence F-85,
        // F-100), so the document stays untracked and survives the switch.
        assert!(
            !sh(dir.path(), "git log -1 --format=%s").contains("gear: handover of p:heat"),
            "no handover commit on another task's branch"
        );
        sh(dir.path(), "git stash -q && git checkout -q -b heat/t1");
        assert!(
            std::path::Path::new(&doc).exists(),
            "the document survives the switch to the task's branch"
        );
    }

    fn pending_doc(store: &mut Store) -> String {
        let raw = store
            .read(|tx| tx.get_meta(&crate::handover::meta_key("p:heat")))
            .unwrap()
            .expect("the handover block");
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()["doc"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

#[cfg(test)]
mod in_place_config_tests {
    //! T-464: a chain-head model change that runs on the seat's own CLI is
    //! switched in place through the CLI's own model command. The agent and
    //! its conversation stay: no exit, no start, no handover.
    use super::*;
    use crate::observe::{Presence, SeatObs};
    use gear_herdr::fake::{Call, FakeHerdr};
    use gear_model::{SeatRole, TaskState};
    use gear_store::{testing, ContractRow, TaskRow};
    use std::collections::BTreeSet;

    const T: i64 = 1_800_000_000;
    const PANE: &str = "w1:p5";
    const SESSION: &str = "ses_lane";

    fn config(kind: &str, head: &str) -> String {
        format!(
            r#"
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
duty = "work"
owns = ["src/"]
kind = "{kind}"
profile = "{kind}"
[models]
lanes = ["{head}"]
[models.switch."provider/old"]
picker = "Old Provider"
bar = "Old Provider"
[models.switch."provider/new"]
picker = "New Provider"
bar = "New Provider"
"#
        )
    }

    /// An opencode lane on `provider/old`, its conversation `ses_lane`, and a
    /// task in flight so a Continue can be delivered.
    fn world(kind: &str) -> (Store, FakeHerdr, EngineCfg) {
        let mut store = Store::open_in_memory().unwrap();
        store
            .write(|tx| {
                testing::seed_project(tx, "p", "sess", T)?;
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = config(kind, "provider/old");
                tx.update_project(&project)?;
                testing::seed_active_seat(tx, "p", "heat", SeatRole::Lane, PANE, kind, T)?;
                testing::seed_active_seat(
                    tx,
                    "p",
                    "captain",
                    SeatRole::Captain,
                    "w1:p1",
                    "codex",
                    T,
                )?;
                tx.set_binding_session_ref("p:heat", 1, SESSION)?;
                tx.set_meta(&model_meta_key("p:heat"), "provider/old")?;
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
                    estimate_min: Some(10),
                    issue: None,
                    updated: T,
                })?;
                tx.insert_contract(&ContractRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    version: 1,
                    goal: "goal".into(),
                    accept: "done".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T,
                    mechanical: None,
                })?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T)?;
                gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 1, T)?;
                Ok(())
            })
            .unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent_named(PANE, kind, AgentStatus::Idle, "p-heat");
        herdr.set_agent_session(PANE, SESSION);
        herdr.set_screen(PANE, "Build auto · Old Provider");
        // esc clears the screen, /model opens the picker, the filter selects
        // the row and the status bar shows the new model.
        herdr.screen_after = vec![
            ("esc".into(), "  Ask anything…".into()),
            (
                "/model".into(),
                "  Search\n  Recent\n  New Provider  OpenCode Go".into(),
            ),
            ("New Provider".into(), "Build auto · New Provider".into()),
        ];
        let mut cfg = EngineCfg::default();
        cfg.profiles = gear_herdr::builtins();
        (store, herdr, cfg)
    }

    fn change_head(store: &mut Store, kind: &str, head: &str) {
        store
            .write(|tx| {
                let mut p = tx.get_project("p")?.unwrap();
                p.config_toml = config(kind, head);
                p.config_version += 1;
                tx.update_project(&p)
            })
            .unwrap();
    }

    fn observed(seat: &SeatRow, idle: bool) -> Vec<SeatObs> {
        vec![SeatObs {
            seat: seat.clone(),
            presence: Presence::Present,
            status: Some(if idle {
                AgentStatus::Idle
            } else {
                AgentStatus::Working
            }),
            flags: BTreeSet::new(),
            idle,
            screen: None,
            session: None,
        }]
    }

    /// One engine tick in the engine's order: config reconciliation, then the
    /// quota step that resumes a pending switch.
    fn tick(store: &mut Store, herdr: &mut FakeHerdr, cfg: &EngineCfg, idle: bool, now: Ts) {
        reconcile_config(store, herdr, cfg, &cfg.profiles, "p", now).unwrap();
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        crate::quota::apply_quota_policy(
            store,
            herdr,
            cfg,
            &cfg.profiles,
            "p",
            &observed(&seat, idle),
            now,
        )
        .unwrap();
    }

    fn texts(herdr: &FakeHerdr) -> Vec<String> {
        herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::PaneType { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn keys(herdr: &FakeHerdr) -> Vec<String> {
        herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::SendKeys { keys, .. } => keys.first().cloned(),
                _ => None,
            })
            .collect()
    }

    /// T-531: no `/model`/`/models` text reaches the pane.
    fn assert_no_model_text(herdr: &FakeHerdr) {
        let sent = texts(herdr);
        assert!(
            !sent
                .iter()
                .any(|text| text.contains("/model") || text.contains("/models")),
            "the pane got model keys: {sent:?}"
        );
    }

    /// A `model.list` answer holding exactly one model.
    fn catalogue(provider: &str, id: &str) -> serde_json::Value {
        serde_json::json!({"data":[{"providerID":provider, "id":id, "variants":[]}]})
    }

    /// A `GET /api/session/<id>` answer naming `provider/id`.
    fn session_on(provider: &str, id: &str) -> serde_json::Value {
        serde_json::json!({"data":{"model":{"providerID":provider, "id":id}}})
    }

    fn switch_requests(herdr: &FakeHerdr) -> Vec<Vec<String>> {
        herdr
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::OpenCodeApi { args } if args[0] == "session.switchModel" => {
                    Some(args.clone())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_chain_head_model_change_on_the_same_cli_switches_in_place() {
        let (mut store, mut herdr, cfg) = world("opencode");
        // The baseline fingerprint of the lane as it runs now.
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        herdr.calls.clear();
        change_head(&mut store, "opencode", "provider/new");

        // A working agent is waited for: nothing is asked of it.
        herdr.set_status(PANE, AgentStatus::Working);
        for n in 1..4 {
            tick(&mut store, &mut herdr, &cfg, false, T + n);
        }
        assert!(
            herdr.calls.is_empty(),
            "nothing asked of a working agent: {:?}",
            herdr.calls
        );
        assert!(
            crate::switch::pending(&mut store, "p:heat")
                .unwrap()
                .is_some(),
            "the switch waits as a durable plan"
        );

        // At the next idle moment the session API puts the seat on the chain
        // head (T-531); the switch confirms on the status bar.
        herdr.set_status(PANE, AgentStatus::Idle);
        herdr.api_replies.extend([
            Ok(catalogue("provider", "new")),
            Ok(session_on("elsewhere", "another-model")),
            Ok(serde_json::json!({})),
        ]);
        tick(&mut store, &mut herdr, &cfg, true, T + 4);
        assert_eq!(switch_requests(&herdr).len(), 1, "{:?}", herdr.calls);
        herdr.set_screen(PANE, "Build auto · New Provider");
        herdr.api_replies.extend([
            Ok(catalogue("provider", "new")),
            Ok(session_on("provider", "new")),
        ]);
        tick(&mut store, &mut herdr, &cfg, true, T + 5);
        assert!(
            crate::switch::pending(&mut store, "p:heat")
                .unwrap()
                .is_none(),
            "the switch plan is cleared"
        );

        // T-531: the switch is the API's — no key, no `/model`, no restart.
        assert_no_model_text(&herdr);
        assert!(
            texts(&herdr).is_empty() && keys(&herdr).is_empty(),
            "the pane got no key: {:?}",
            herdr.calls
        );
        assert!(
            !keys(&herdr).iter().any(|key| key == "ctrl+c"),
            "the agent was not closed: {:?}",
            keys(&herdr)
        );
        assert!(
            !herdr
                .calls
                .iter()
                .any(|call| matches!(call, Call::AgentStart { .. })),
            "no restart: {:?}",
            herdr.calls
        );
        assert!(
            !herdr
                .calls
                .iter()
                .any(|call| matches!(call, Call::Prompt { text, .. } if text == "/quit")),
            "no exit command: {:?}",
            herdr.calls
        );
        assert!(
            pending(&mut store, "p:heat").unwrap().is_none(),
            "no restart plan"
        );
        assert!(
            crate::switch::pending(&mut store, "p:heat")
                .unwrap()
                .is_none(),
            "the switch plan is cleared"
        );

        // The session and the generation are the ones the lane had.
        let binding = store
            .read(|tx| tx.get_binding("p:heat", 1))
            .unwrap()
            .unwrap();
        assert_eq!(binding.session_ref.as_deref(), Some(SESSION));
        assert_eq!(binding.pane_id, PANE);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        assert_eq!(seat.generation, 1, "the seat was not restarted");
        assert_eq!(seat.state, SeatState::Active);
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&model_meta_key("p:heat")))
                .unwrap()
                .as_deref(),
            Some("provider/new"),
            "the new model is recorded"
        );

        // The change is applied: a later tick types nothing more.
        herdr.calls.clear();
        tick(&mut store, &mut herdr, &cfg, true, T + 20);
        assert!(
            texts(&herdr).is_empty() && keys(&herdr).is_empty(),
            "settled: {:?}",
            herdr.calls
        );
    }

    /// T-114, T-606: a CLI GEAR drives no protocol for (codex) is still
    /// restarted on the next model — the model is given at the start.
    #[test]
    fn a_chain_head_model_change_on_codex_restarts() {
        let (mut store, mut herdr, cfg) = world("codex");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        herdr.calls.clear();
        change_head(&mut store, "codex", "provider/new");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T + 1).unwrap();
        assert!(
            pending(&mut store, "p:heat").unwrap().is_some(),
            "codex is restarted, not switched in place"
        );
        assert!(crate::switch::pending(&mut store, "p:heat")
            .unwrap()
            .is_none());
        assert!(
            !herdr
                .calls
                .iter()
                .any(|call| matches!(call, Call::PaneType { .. })),
            "no model command is typed: {:?}",
            herdr.calls
        );
    }

    /// T-606: a pi seat on the same CLI is switched in place by typing
    /// `/model <id>` once; the footer showing the model's bar label confirms
    /// it, and nothing is restarted.
    #[test]
    fn a_chain_head_model_change_on_pi_switches_in_place_by_command() {
        let (mut store, mut herdr, cfg) = world("pi");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        herdr.calls.clear();
        change_head(&mut store, "pi", "provider/new");
        herdr.set_screen(PANE, "── pi ──\nmodel: Old Provider");
        herdr.screen_after = vec![(
            "/model provider/new".into(),
            "── pi ──\nmodel: New Provider".into(),
        )];

        tick(&mut store, &mut herdr, &cfg, true, T + 1);
        assert_eq!(texts(&herdr), vec!["/model provider/new".to_string()]);
        assert_eq!(keys(&herdr), vec!["enter".to_string()]);
        assert!(
            crate::switch::pending(&mut store, "p:heat")
                .unwrap()
                .is_some(),
            "the switch waits for the footer"
        );

        tick(&mut store, &mut herdr, &cfg, true, T + 2);
        assert!(
            crate::switch::pending(&mut store, "p:heat")
                .unwrap()
                .is_none(),
            "the footer confirmed the switch"
        );
        assert!(
            pending(&mut store, "p:heat").unwrap().is_none(),
            "no restart: {:?}",
            herdr.calls
        );
        assert!(
            !herdr
                .calls
                .iter()
                .any(|call| matches!(call, Call::AgentStart { .. })),
            "no restart: {:?}",
            herdr.calls
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&model_meta_key("p:heat")))
                .unwrap()
                .as_deref(),
            Some("provider/new"),
            "the new model is recorded"
        );
    }

    /// T-606: a Claude seat is switched the same way, by `/model <id>`.
    #[test]
    fn a_chain_head_model_change_on_claude_switches_in_place_by_command() {
        let (mut store, mut herdr, cfg) = world("claude");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        herdr.calls.clear();
        change_head(&mut store, "claude", "provider/new");
        herdr.set_screen(PANE, "model: Old Provider");
        herdr.screen_after = vec![("/model provider/new".into(), "model: New Provider".into())];

        tick(&mut store, &mut herdr, &cfg, true, T + 1);
        assert_eq!(texts(&herdr), vec!["/model provider/new".to_string()]);
        assert_eq!(keys(&herdr), vec!["enter".to_string()]);
        tick(&mut store, &mut herdr, &cfg, true, T + 2);
        assert!(
            crate::switch::pending(&mut store, "p:heat")
                .unwrap()
                .is_none(),
            "the footer confirmed the switch"
        );
        assert!(
            pending(&mut store, "p:heat").unwrap().is_none(),
            "no restart: {:?}",
            herdr.calls
        );
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&model_meta_key("p:heat")))
                .unwrap()
                .as_deref(),
            Some("provider/new")
        );
    }

    /// T-606: a footer that never shows the model fails the typed command
    /// after two tries, and the restart takes over.
    #[test]
    fn a_pi_command_that_never_shows_falls_back_to_the_restart() {
        let (mut store, mut herdr, cfg) = world("pi");
        reconcile_config(&mut store, &mut herdr, &cfg, &cfg.profiles, "p", T).unwrap();
        herdr.calls.clear();
        change_head(&mut store, "pi", "provider/new");
        // The footer never names the new model: the Enter changes nothing.
        herdr.set_screen(PANE, "── pi ──\nmodel: Old Provider");
        herdr.screen_after = vec![];

        for n in 1..=40 {
            tick(&mut store, &mut herdr, &cfg, true, T + n);
            if pending(&mut store, "p:heat").unwrap().is_some() {
                break;
            }
        }
        assert!(
            pending(&mut store, "p:heat").unwrap().is_some(),
            "the restart takes over: {:?}",
            herdr.calls
        );
        assert!(
            crate::switch::pending(&mut store, "p:heat")
                .unwrap()
                .is_none(),
            "the failed switch plan is cleared"
        );
        let commands = texts(&herdr)
            .iter()
            .filter(|text| *text == "/model provider/new")
            .count();
        assert_eq!(commands, 2, "two tries: {:?}", herdr.calls);
    }
}
