//! The session of a round: the conversation the round runs in (design §3.2-§3.4).
//!
//! A round is the work of one attempt on one seat. Before its packet goes
//! out, the engine picks the **session** the round runs in: the conversation
//! it continues, the one it starts, or the one it resumes (design §3.3).
//!
//! This module is part 1 of two:
//!
//! - the rules of §3.3 as a pure function of the facts ([`choose`]): the
//!   same facts always give the same action;
//! - the round row of §4.1 ([`prepare_lane`], [`prepare_review`]): it is
//!   created once and kept over the ticks, and the action it chose is
//!   recorded;
//! - the two actions that need nothing from Herdr — `keep` and `fresh` — are
//!   run here. The other three (`new`, `compact`, `resume`) are chosen here
//!   and run in part 2: until then they wait, one tick at a time.

use gear_herdr::HerdrAct;
use gear_model::{AttemptState, GearResult, SeatState, Ts};
use gear_store::{NewRound, RoundKey, RoundRow, SeatRow, Store};

use crate::EngineCfg;

/// What the session step of a round did (design §13.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prep {
    /// The round's session is the one it needs: the packet can go.
    Ready,
    /// Not yet: the step runs one step per tick; try again next tick.
    Wait,
}

/// The kind of round — the role of its row (design §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Role {
    /// A lane's first attempt at a task.
    #[default]
    Dev,
    /// A lane's rework (attempt n ≥ 2).
    Rework,
    /// A reviewer's round.
    Review,
    /// An early direction check on a lane's attempt.
    Direction,
}

impl Role {
    /// The name of the role in the store (`dev`, `rework`, `review`).
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Dev => "dev",
            Role::Rework => "rework",
            Role::Review => "review",
            Role::Direction => "direction",
        }
    }
}

/// What a round does with its session (design §3.3-§3.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Nothing: the round goes on in the session the seat has.
    Keep,
    /// The agent was just started: its session is new already.
    Fresh,
    /// A new conversation (`new_session`), then the packet.
    New,
    /// A compaction, then the packet.
    Compact,
    /// Start the agent again on that session.
    Resume(String),
}

impl Action {
    /// The name the attempt records (design §13.1: `attempts.session_action`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Action::Keep => "keep",
            Action::Fresh => "fresh",
            Action::New => "new",
            Action::Compact => "compact",
            Action::Resume(_) => "resume",
        }
    }

    /// Whether the action is done: `keep` and `fresh` need nothing from
    /// Herdr — the packet may go.
    pub fn is_ready(&self) -> bool {
        matches!(self, Action::Keep | Action::Fresh)
    }
}

/// The facts the session rules read (design §3.3).
///
/// The rules are a pure function of them: the same facts always give the
/// same action. Every field is a fact of the store or of Herdr — never a
/// guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    /// The seat the round runs on.
    pub seat: String,
    /// The state of that seat: a reviewer that waits is `Standby`, a free one
    /// is `Released` (V1).
    pub seat_state: SeatState,
    /// The kind of round: a lane round or a review round.
    pub role: Role,
    /// The attempt of the round: n ≥ 2 is a rework (L2-L4).
    pub attempt: i64,
    /// The task the round follows (`followup-of: F`), if any (L5-L6).
    pub followup_of: Option<String>,
    /// Whether the task's block carries `fresh: <why>` (T-481): the captain's
    /// mark that its work is unrelated to what the lane did before, so the
    /// round starts a new conversation.
    pub fresh: bool,
    /// The CLI the seat's last round ran on (T-481): the conversation the seat
    /// holds now was made by it. None when the seat never ran a round.
    pub last_round_cli: Option<String>,
    /// The seat that ran the earlier work: the rework's attempt n−1, the
    /// follow-up's F, or the seat of the earlier review round of this task.
    pub earlier_seat: Option<String>,
    /// The CLI that earlier work ran on.
    pub earlier_cli: Option<String>,
    /// The session of that earlier work.
    pub earlier_session: Option<String>,
    /// The session the seat runs on now.
    pub current_session: Option<String>,
    /// The CLI the seat runs on now.
    pub current_cli: Option<String>,
    /// Whether the seat has a live agent (L1: a seat without one has its
    /// agent started plainly, and the action becomes `fresh`).
    pub agent_live: bool,
    /// The session of the round that is already open on this seat (S1: the
    /// agent died or was restarted while its round was open).
    pub open_round_session: Option<String>,
    /// The sessions other panes' live agents run (S3): a conversation one of
    /// them holds is never resumed here.
    pub sessions_elsewhere: Vec<String>,
}

impl Facts {
    /// Whether the earlier work ran on this seat with the same CLI (L2, L3,
    /// L5, L6, V1).
    fn ran_here_with_the_same_cli(&self) -> bool {
        self.earlier_seat.as_deref() == Some(self.seat.as_str())
            && self.earlier_cli.is_some()
            && self.earlier_cli == self.current_cli
    }

    /// Whether the session of the earlier work is the session the seat runs
    /// on now (L2, L5, V1).
    fn same_session(&self) -> bool {
        self.earlier_session.is_some() && self.earlier_session == self.current_session
    }
}

/// The action the round takes on its session (design §3.3): a pure function
/// of the facts.
///
/// The rules are read top to bottom, and the first match wins:
///
/// - **S1** — the round is open and its agent died or was restarted: the
///   round resumes its session, in the same round;
/// - **L2-L7** — a lane round: a rework (n ≥ 2), else a follow-up, else a
///   task that keeps the lane's conversation (L7, T-481) — a new one only
///   when the captain marked it unrelated (`fresh:`), the CLI changed, or the
///   seat holds no conversation yet;
/// - **V1-V2** — a review round: the earlier review of this task on this
///   seat, else a new session.
///
/// **S3** sits on top of all of them: whichever rule picked a `resume` of a
/// session another pane's live agent runs, the round starts a new
/// conversation instead.
///
/// **L1** is not a rule of its own: it says what happens when the seat has
/// no live agent — the agent is started plainly (with the resume args when
/// the rule says `resume`) and the action becomes `fresh`.
pub fn choose(facts: &Facts) -> Action {
    // S1: the round is open and the agent died or was restarted.
    let action = match s1(facts) {
        Some(action) => action,
        None => match facts.role {
            Role::Review | Role::Direction => review_action(facts),
            Role::Dev | Role::Rework => lane_action(facts),
        },
    };
    // S3: a conversation another pane's live agent runs is not resumed — that
    // agent answers "This conversation is open in another app" and the seat
    // sits locked. The seat starts a new conversation instead; nothing else is
    // touched, no pane is closed.
    let action = without_a_held_resume(facts, action);
    // L1: a seat without a live agent has its agent started plainly, and the
    // session it starts with is a fresh one.
    if !facts.agent_live && !matches!(action, Action::Resume(_)) {
        return Action::Fresh;
    }
    action
}

/// S3 (design §3.3, T-423): a conversation another pane's live agent holds is
/// never resumed. Every path that picks an action passes through here — the
/// rules of `choose`, and the S1 recovery of an open round that calls `s1`
/// directly (`prepare_lane`, `prepare_review`).
fn without_a_held_resume(facts: &Facts, action: Action) -> Action {
    match action {
        Action::Resume(session) if facts.sessions_elsewhere.contains(&session) => Action::Fresh,
        action => action,
    }
}

/// S1 (design §3.3): the agent died or was restarted while its round was
/// open → the round resumes its session, in the same round (no new round
/// row).
fn s1(facts: &Facts) -> Option<Action> {
    let session = facts.open_round_session.as_deref()?;
    // The agent is alive and runs on the session of the round: the round goes
    // on as it is.
    if facts.agent_live && facts.current_session.as_deref() == Some(session) {
        return None;
    }
    Some(Action::Resume(session.to_string()))
}

/// The lane rules L2-L7 (design §3.3).
fn lane_action(facts: &Facts) -> Action {
    // L2-L4: a rework (n ≥ 2) continues the session of attempt n−1.
    if facts.attempt >= 2 {
        return if facts.ran_here_with_the_same_cli() {
            if facts.same_session() {
                Action::Keep
            } else {
                resume(facts)
            }
        } else {
            Action::New
        };
    }
    // L5-L6: a follow-up continues the session of the task it follows.
    if facts.followup_of.is_some() && facts.ran_here_with_the_same_cli() {
        return if facts.same_session() {
            Action::Keep
        } else {
            resume(facts)
        };
    }
    // L7 (T-481, the user's decision): a lane keeps its conversation from one
    // task to the next. A new conversation only when the captain marked the
    // task unrelated (`fresh:`), when the CLI that made the seat's
    // conversation changed, or when the seat holds no conversation yet.
    if facts.fresh {
        return Action::New;
    }
    if let Some(last_cli) = facts.last_round_cli.as_deref() {
        if facts.current_cli.as_deref() != Some(last_cli) {
            return Action::New;
        }
    }
    if facts.current_session.is_none() {
        return Action::New;
    }
    Action::Keep
}

/// The review rules V1-V2 (design §3.3).
fn review_action(facts: &Facts) -> Action {
    // V1: an earlier review round of this task ran on this seat with the same
    // CLI, and the seat waits (`Standby`) or is free (`Released`).
    let v1 = matches!(facts.seat_state, SeatState::Standby | SeatState::Released)
        && facts.ran_here_with_the_same_cli();
    if v1 {
        return match facts.earlier_session.as_deref() {
            Some(session)
                if facts.agent_live && facts.current_session.as_deref() == Some(session) =>
            {
                Action::Keep
            }
            Some(session) => Action::Resume(session.to_string()),
            // The earlier round has no session to continue.
            None => Action::New,
        };
    }
    // V2: any other case: a new conversation.
    Action::New
}

/// The action of a rule that says `resume`: the agent starts again on the
/// session of the earlier work. Without a recorded session, start a new one;
/// L1 converts this to fresh when the agent is absent.
fn resume(facts: &Facts) -> Action {
    match facts.earlier_session.as_deref() {
        Some(session) => Action::Resume(session.to_string()),
        None => Action::New,
    }
}

/// The session restored by S1 remains authoritative: the round's session
/// history can also contain the transient session observed before recovery.
pub(crate) fn round_session(
    tx: &gear_store::Tx<'_>,
    round: &gear_store::RoundRow,
) -> GearResult<Option<String>> {
    let identity = format!(
        "{}:{}:{}:{}",
        round.project, round.task, round.attempt, round.role
    );
    let generation = tx.get_seat(&round.seat)?.map(|seat| seat.generation);
    let cross_cli = tx
        .get_meta(&format!("engine.session_cross_cli.{}", round.seat))?
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .is_some_and(|s| s["round"] == identity && s["generation"].as_i64() == generation);
    if cross_cli {
        return match generation {
            Some(generation) => Ok(tx
                .get_binding(&round.seat, generation)?
                .and_then(|b| b.session_ref)),
            None => Ok(None),
        };
    }
    let resumed = tx
        .get_meta(&format!("engine.session_step.{}", round.seat))?
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .filter(|s| {
            s["round"] == identity
                && s["generation"].as_i64() == generation
                && s["action"] == "resume"
                && s["step"] == "done"
                && s["result"] == "resume"
        })
        .and_then(|s| s["target"].as_str().map(str::to_string));
    if resumed.is_some() {
        return Ok(resumed);
    }
    // The round's last session the seat's current CLI ran: a session of
    // another CLI is no conversation of this one (spider M1.1: Claude Code
    // was asked to resume a Codex session after the seat moved CLIs; the
    // re-review rule of T-499 already said so, this is the open round's).
    let current = generation
        .map(|generation| tx.get_binding(&round.seat, generation))
        .transpose()?
        .flatten()
        .map(|binding| binding.kind);
    let key = crate::rounds::key_of(round);
    for session in round.sessions.iter().rev() {
        let owner = tx
            .get_meta(&crate::rounds::session_cli_key(&key, session))?
            .filter(|cli| !cli.is_empty())
            .unwrap_or_else(|| round.cli.clone());
        if current.as_deref().map_or(true, |cli| cli == owner) {
            return Ok(Some(session.clone()));
        }
    }
    Ok(None)
}

/// The session step of a **lane** round (design §3.2 steps 2-3, §13.4).
///
/// The round row is created on the first call and kept over the ticks
/// (§4.1: a seat never has two open rounds), the action of §3.3 is chosen
/// and recorded on the attempt (`attempts.session_action`), and the action
/// that needs nothing from Herdr is run: `keep` and `fresh` are done, so the
/// packet may go ([`Prep::Ready`]). The other three wait for part 2.
pub fn prepare_lane(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    seat: &SeatRow,
    task: &str,
    attempt: i64,
    now: Ts,
) -> GearResult<Prep> {
    let project = seat.project.clone();
    let role = if attempt >= 2 {
        Role::Rework
    } else {
        Role::Dev
    };
    let key = round_key(&project, task, attempt, role);

    let mut facts = lane_facts(store, herdr, &project, seat, task, attempt)?;
    let round = round_of(store, &key)?;
    let fresh_key = format!("engine.session_fresh.{}", seat.id);
    let fresh_generation =
        store.read(|tx| tx.get_meta(&fresh_key))?.as_deref() == Some(&seat.generation.to_string());
    let fresh = round.is_none() && fresh_generation;
    if fresh {
        // Onboarding has already started this agent, but its first unrelated
        // round is fresh; a related recorded session still resumes.
        facts.agent_live = false;
        facts.current_session = None;
    }
    facts.open_round_session = match &round {
        Some(round) => store.read(|tx| round_session(tx, round))?,
        None => None,
    };

    let rebind_fresh = round.is_none()
        && store
            .read(|tx| tx.get_meta(&crate::rebind::fresh_key(&seat.id)))?
            .as_deref()
            == Some(&seat.generation.to_string());
    let mut action = match &round {
        // A new round: the rules of §3.3 decide.
        None => choose(&facts),
        // The round is open: S1 decides, else the round goes on with the
        // action it has. S3 holds for S1 too (T-423, F1 of the review).
        Some(_) => without_a_held_resume(
            &facts,
            match s1(&facts) {
                Some(action) => action,
                None => recorded_action(store, &project, task, attempt)?.unwrap_or(Action::Keep),
            },
        ),
    };
    if rebind_fresh {
        action = Action::Fresh;
    }
    if round.is_none()
        && attempt == 1
        && facts.last_round_cli.is_some()
        && matches!(action, Action::Keep)
        && context_large(store, cfg, seat, facts.current_session.as_deref())?
    {
        action = Action::Compact;
    }

    // A round that cannot use the earlier session because the CLI changed
    // (T-481, design/10 §resume rules): it is marked a new-session recovery,
    // and its packet names the CLI and session the earlier work ran in, so the
    // lane can read it if its CLI can.
    let recovery = match (
        facts.earlier_cli.as_deref(),
        facts.earlier_session.as_deref(),
    ) {
        (Some(cli), Some(session))
            if round.is_none()
                && matches!(action, Action::New | Action::Fresh)
                && facts.current_cli.as_deref() != Some(cli) =>
        {
            Some((cli.to_string(), session.to_string()))
        }
        _ => None,
    };

    store.write(|tx| {
        if round.is_none() {
            create_round(tx, &key, seat, &facts, now)?;
        }
        // Resuming an existing round also uses this generation's fresh
        // process; it must not be reused for a later unrelated round.
        if fresh_generation {
            tx.set_meta(&fresh_key, "")?;
        }
        if rebind_fresh {
            tx.set_meta(&crate::rebind::fresh_key(&seat.id), "")?;
        }
        if round.is_none() {
            tx.set_attempt_action(&project, task, attempt, action.as_str())?;
            if let Some((cli, session)) = &recovery {
                tx.set_session_recovery(&project, task, attempt, cli, session)?;
            }
        }
        Ok(())
    })?;

    let compact_after = facts.followup_of.is_some()
        && attempt == 1
        && matches!(action, Action::Resume(_))
        && context_large(store, cfg, seat, facts.earlier_session.as_deref())?;
    let compact_key = crate::quiet::compact_key(&seat.id);
    let pending = store
        .read(|tx| tx.get_meta(&compact_key))?
        .unwrap_or_default();
    if pending != "running" {
        let prep = crate::session_runner::run(
            store,
            herdr,
            cfg,
            seat,
            task,
            attempt,
            role,
            &action,
            compact_after,
            now,
        )?;
        if prep != Prep::Ready || pending != "pending" {
            return Ok(prep);
        }
        // The previous round action is complete. Start a separate durable
        // compaction before allowing this delivery, including across restarts.
        store.write(|tx| {
            tx.set_meta(&format!("engine.session_step.{}", seat.id), "")?;
            tx.set_meta(&compact_key, "running")
        })?;
    }
    let prep = crate::session_runner::run(
        store,
        herdr,
        cfg,
        seat,
        task,
        attempt,
        role,
        &Action::Compact,
        false,
        now,
    )?;
    if prep == Prep::Ready {
        store.write(|tx| tx.set_meta(&compact_key, ""))?;
    }
    Ok(prep)
}

/// The session step of a **review** round (design §3.2 steps 2-3, §13.4):
/// the same as [`prepare_lane`], with the rules of V1-V2 and the round row
/// of the review.
///
/// The reviewer has no attempt of its own: its action is recorded in the
/// meta store, under a key of its own (the attempt row of a task belongs to
/// the lane that wrote it).
pub fn prepare_review(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    seat: &SeatRow,
    task: &str,
    attempt: i64,
    now: Ts,
) -> GearResult<Prep> {
    prepare_review_role(store, herdr, cfg, seat, task, attempt, Role::Review, now)
}

pub(crate) fn prepare_review_role(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    cfg: &EngineCfg,
    seat: &SeatRow,
    task: &str,
    attempt: i64,
    role: Role,
    now: Ts,
) -> GearResult<Prep> {
    let project = seat.project.clone();
    let key = round_key(&project, task, attempt, role);

    let mut facts = review_facts(store, herdr, &project, seat, task, attempt)?;
    facts.role = role;
    let round = round_of(store, &key)?;
    facts.open_round_session = round
        .as_ref()
        .and_then(|round| round.sessions.last().cloned());
    // T-499: a re-review's own round may already carry the session the seat
    // held from its previous job (the session bookkeeping records the session
    // a seat carries on its open round, and the seat still carries that one
    // until the resume runs). The round this one continues is attempt n-1's
    // review: S1 must resume that session, not the previous job's.
    // Only a session of the same CLI can be resumed: after a reviewer model
    // switch to another CLI, the earlier Codex session is no Claude
    // conversation (another project's review-3, 2026-11-01).
    if round.is_some() {
        if let Some(session) = continued_review_session(&facts, attempt) {
            facts.open_round_session = Some(session);
        }
    }

    let action = match &round {
        None => choose(&facts),
        // The round is open: S1 decides, else the recorded action. S3 holds for
        // S1 too (T-423, F1 of the review).
        Some(_) => without_a_held_resume(
            &facts,
            match s1(&facts) {
                Some(action) => action,
                None => {
                    recorded_review_action(store, &project, task, attempt)?.unwrap_or(Action::Keep)
                }
            },
        ),
    };

    store.write(|tx| {
        if round.is_none() {
            create_round(tx, &key, seat, &facts, now)?;
            tx.set_meta(
                &review_action_key(&project, task, attempt),
                &review_action_json(&action),
            )?;
        }
        Ok(())
    })?;

    crate::session_runner::run(
        store, herdr, cfg, seat, task, attempt, role, &action, false, now,
    )
}

/// The session an open re-review round continues (T-499): attempt n-1's
/// review session on this seat, and only when it ran on the CLI the seat runs
/// now. A session of another CLI is no conversation of this one (another
/// project's review-3, 2026-11-01: `claude --resume <a Codex session>`).
fn continued_review_session(facts: &Facts, attempt: i64) -> Option<String> {
    if facts.role != Role::Review || attempt < 2 || !facts.ran_here_with_the_same_cli() {
        return None;
    }
    facts.earlier_session.clone()
}

fn context_large(
    store: &mut Store,
    cfg: &EngineCfg,
    seat: &SeatRow,
    session: Option<&str>,
) -> GearResult<bool> {
    let (project, model, binding) = store.read(|tx| {
        Ok((
            tx.get_project(&seat.project)?,
            tx.get_meta(&crate::model::model_meta_key(&seat.id))?,
            tx.get_binding(&seat.id, seat.generation)?,
        ))
    })?;
    // Nothing unknown is large (the user, 2026-11-06: Lawrence's lanes were
    // compacted at 9 % of a 1M window because the model named no window). A
    // lane continuing related work keeps its session; only a measured context
    // at half a known window compacts.
    let Some(config) = project.and_then(|p| gear_app::config::parse(&p.config_toml).ok()) else {
        return Ok(false);
    };
    let entries = match seat.role {
        gear_model::SeatRole::Lane => config
            .lanes
            .iter()
            .find(|lane| lane.name == seat.name)
            .map(|lane| gear_app::config::lane_chain(&config, lane))
            .unwrap_or(&config.models.lanes),
        gear_model::SeatRole::Temp => config.models.review.as_slice(),
        gear_model::SeatRole::Captain => config.models.captain.as_slice(),
    };
    let entry = match model.as_deref() {
        Some(model) => entries.iter().find(|entry| entry.model() == model),
        None => entries.first(),
    };
    let profiles = gear_app::config::profile_table(&cfg.profiles, &config)?;
    let log = binding
        .as_ref()
        .and_then(|binding| {
            profiles
                .get(&seat.profile)
                .or_else(|| profiles.values().find(|p| p.kind == binding.kind))
        })
        .and_then(|p| p.usage_log.as_deref())
        .and_then(gear_usage::UsageLog::from_name);
    // The window: the config's, else the one the CLI itself knows (pi's
    // models.json, Codex's rollout, OpenCode's config, Claude's model name).
    let window = entry
        .and_then(|e| e.context_window_k())
        .filter(|k| *k > 0)
        .map(|k| (k as i64) * 1000)
        .or_else(|| {
            let id = entry
                .map(|e| e.model().to_string())
                .or_else(|| model.clone())?;
            gear_usage::context_window(log?, session, &id)
        });
    let Some(window) = window else {
        return Ok(false);
    };
    let usage =
        log.and_then(|log| session.and_then(|session| gear_usage::last_context(log, session)));
    Ok(usage.is_some_and(|tokens| (tokens as i128) * 2 >= window as i128))
}

/// The facts of a lane round (design §3.3).
fn lane_facts(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    seat: &SeatRow,
    task: &str,
    attempt: i64,
) -> GearResult<Facts> {
    // The earlier work: the attempt before this one (a rework), or the last
    // accepted attempt of the task it follows (a follow-up).
    let (followup_of, fresh, last_round_cli, earlier_seat, earlier_cli, earlier_session) = store
        .read(|tx| {
            let followup_of = tx
                .get_task(project, task)?
                .and_then(|row| row.followup_of.clone());
            let fresh = tx.task_fresh(project, task)?.is_some();
            let last_round_cli = tx
                .last_round_of_seat(&seat.id)?
                .map(|round| round.cli)
                .filter(|cli| !cli.is_empty());
            let earlier = if attempt >= 2 {
                tx.get_attempt(project, task, attempt - 1)?
            } else if let Some(followup) = followup_of.as_deref() {
                tx.attempts_of_task(project, followup)?
                    .into_iter()
                    .rfind(|row| row.state == AttemptState::Accepted)
            } else {
                None
            };
            Ok((
                followup_of,
                fresh,
                last_round_cli,
                earlier.as_ref().map(|row| row.seat.clone()),
                earlier.as_ref().and_then(|row| row.session_cli.clone()),
                earlier.as_ref().and_then(|row| row.session_ref.clone()),
            ))
        })?;

    let (current_session, current_cli, agent_live) = seat_session(store, herdr, seat)?;
    Ok(Facts {
        seat: seat.id.clone(),
        seat_state: seat.state,
        role: if attempt >= 2 {
            Role::Rework
        } else {
            Role::Dev
        },
        attempt,
        followup_of,
        fresh,
        last_round_cli,
        earlier_seat,
        earlier_cli,
        earlier_session,
        current_session,
        current_cli,
        agent_live,
        open_round_session: None,
        sessions_elsewhere: sessions_elsewhere(store, herdr, seat),
    })
}

/// The facts of a review round (design §3.3, V1-V2).
fn review_facts(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    project: &str,
    seat: &SeatRow,
    task: &str,
    attempt: i64,
) -> GearResult<Facts> {
    // The earlier review round this round continues (V1): for a re-review
    // (attempt n >= 2) that is the seat's round of attempt n-1, never the
    // seat's latest review round. A seat that reviewed another task in
    // between holds that task's conversation now, and — once the re-review's
    // own round exists — its own new round is the latest one, so the latest
    // round would name the wrong session (T-499: T-472 attempt 2 resumed
    // T-495's review session). For attempt 1 the latest review round of the
    // task on this seat is the one it continues (a retried first review).
    let (earlier_seat, earlier_cli, earlier_session) = store.read(|tx| {
        let rounds = tx.rounds_of_task(project, task)?;
        let round = rounds.iter().rev().find(|round| {
            round.role == Role::Review.as_str()
                && round.seat == seat.id
                && (attempt < 2 || round.attempt == attempt - 1)
        });
        Ok(match round {
            Some(round) => (
                Some(seat.id.clone()),
                Some(round.cli.clone()),
                round.sessions.last().cloned(),
            ),
            None => (None, None, None),
        })
    })?;

    let (current_session, current_cli, agent_live) = seat_session(store, herdr, seat)?;
    // T-590: a feature's reviewer seat keeps its conversation from one light
    // stage check to the next, and into the feature's one full review. Its
    // own session is the earlier work, so V1 keeps it (or resumes it) instead
    // of starting a fresh conversation for each member's check.
    let mut earlier_seat = earlier_seat;
    let mut earlier_cli = earlier_cli;
    let mut earlier_session = earlier_session;
    if matches!(seat.state, SeatState::Standby | SeatState::Released) && agent_live {
        if store
            .read(|tx| tx.feature_seat(&seat.project, &seat.id))?
            .is_some()
        {
            if let Some(session) = current_session.clone() {
                earlier_seat = Some(seat.id.clone());
                earlier_cli = current_cli.clone();
                earlier_session = Some(session);
            }
        }
    }
    Ok(Facts {
        seat: seat.id.clone(),
        seat_state: seat.state,
        role: Role::Review,
        attempt,
        followup_of: None,
        fresh: false,
        last_round_cli: None,
        earlier_seat,
        earlier_cli,
        earlier_session,
        current_session,
        current_cli,
        agent_live,
        open_round_session: None,
        sessions_elsewhere: sessions_elsewhere(store, herdr, seat),
    })
}

/// The sessions the live agents of the **other** panes run (S3).
///
/// A conversation another pane's live agent holds is refused on resume
/// ("This conversation is open in another app") and the seat sits locked, so
/// the seat starts a new conversation instead. A read that fails is not
/// evidence of another pane: the facts then carry no such session, and the
/// rules resume as they did before.
fn sessions_elsewhere(store: &mut Store, herdr: &mut dyn HerdrAct, seat: &SeatRow) -> Vec<String> {
    let own = store
        .read(|tx| tx.get_binding(&seat.id, seat.generation))
        .ok()
        .flatten()
        .map(|binding| binding.pane_id);
    let Ok(agents) = herdr.agents() else {
        return Vec::new();
    };
    agents
        .iter()
        .filter(|agent| Some(agent.pane_id.as_str()) != own.as_deref())
        .filter_map(|agent| agent.agent_session.as_ref())
        .map(|session| session.value.clone())
        .filter(|session| !session.is_empty())
        .collect()
}

/// The session the seat runs on now, the CLI it runs on, and whether its
/// agent is alive.
///
/// A pane that cannot be read is not an absence: the agent counts as alive
/// (design/08).
fn seat_session(
    store: &mut Store,
    herdr: &mut dyn HerdrAct,
    seat: &SeatRow,
) -> GearResult<(Option<String>, Option<String>, bool)> {
    let binding = store.read(|tx| tx.get_binding(&seat.id, seat.generation))?;
    let Some(binding) = binding else {
        return Ok((None, None, false));
    };
    let session = binding
        .session_ref
        .clone()
        .filter(|session| !session.is_empty());
    let cli = if binding.kind.is_empty() {
        None
    } else {
        Some(binding.kind.clone())
    };
    let alive = match herdr.agent_get(&binding.pane_id) {
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(_) => true,
    };
    Ok((session, cli, alive))
}

/// The key of a round (the store's identity of one round).
fn round_key(project: &str, task: &str, attempt: i64, role: Role) -> RoundKey {
    RoundKey {
        project: project.to_string(),
        task: task.to_string(),
        attempt,
        role: role.as_str().to_string(),
    }
}

/// The round of that key, if it exists.
fn round_of(store: &mut Store, key: &RoundKey) -> GearResult<Option<RoundRow>> {
    store.read(|tx| {
        Ok(tx
            .rounds_of_task(&key.project, &key.task)?
            .into_iter()
            .find(|round| round.attempt == key.attempt && round.role == key.role))
    })
}

/// Create the round row of a round (design §4.1, §13.4).
///
/// The seat's own open round ends when this one starts: a seat never has
/// two open rounds.
fn create_round(
    tx: &gear_store::Tx<'_>,
    key: &RoundKey,
    seat: &SeatRow,
    facts: &Facts,
    now: Ts,
) -> GearResult<()> {
    if let Some(open) = tx.open_round_of_seat(&seat.id)? {
        let same = open.attempt == key.attempt && open.role == key.role && open.task == key.task;
        if !same {
            // T-458: the seat's round ends at this one's start, with its clock
            // reaching that moment (the overrun pass would otherwise only
            // account it up to the last tick).
            crate::rounds::close_with_clock(tx, &open, now)?;
        }
    }
    tx.insert_round(&NewRound {
        key: key.clone(),
        seat: seat.id.clone(),
        generation: seat.generation,
        cli: facts.current_cli.clone().unwrap_or_default(),
        model: tx.get_meta(&crate::model::model_meta_key(&seat.id))?,
        start_at: now,
    })
}

/// The action the attempt recorded (`attempts.session_action`).
fn recorded_action(
    store: &mut Store,
    project: &str,
    task: &str,
    attempt: i64,
) -> GearResult<Option<Action>> {
    let action = store.read(|tx| {
        Ok(tx
            .get_attempt(project, task, attempt)?
            .and_then(|row| row.session_action))
    })?;
    Ok(action.as_deref().and_then(parse_action))
}

/// The action a review round recorded (the meta store: a reviewer has no
/// attempt of its own).
fn recorded_review_action(
    store: &mut Store,
    project: &str,
    task: &str,
    attempt: i64,
) -> GearResult<Option<Action>> {
    let action = store.read(|tx| tx.get_meta(&review_action_key(project, task, attempt)))?;
    Ok(action.as_deref().and_then(|value| {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(value) {
            let name = json.get("action")?.as_str()?;
            if name == "resume" {
                return Some(Action::Resume(
                    json.get("session_ref")?.as_str()?.to_string(),
                ));
            }
            parse_action(name)
        } else {
            parse_action(value)
        }
    }))
}

fn review_action_json(action: &Action) -> String {
    let session = match action {
        Action::Resume(session) => Some(session.as_str()),
        _ => None,
    };
    serde_json::json!({ "action": action.as_str(), "session_ref": session }).to_string()
}

/// The key of a review round's action.
pub(crate) fn review_action_key(project: &str, task: &str, attempt: i64) -> String {
    format!("engine.review_action.{project}.{task}.{attempt}")
}

/// The action of a name (`keep`, `fresh`, `new`, `compact`, `resume`).
fn parse_action(name: &str) -> Option<Action> {
    match name {
        "keep" => Some(Action::Keep),
        "fresh" => Some(Action::Fresh),
        "new" => Some(Action::New),
        "compact" => Some(Action::Compact),
        "resume" => Some(Action::Resume(String::new())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gear_herdr::fake::FakeHerdr;
    use gear_store::testing;

    const T0: i64 = 1_800_000_000;

    #[test]
    fn loop_guard_compacts_before_the_next_delivery_is_ready() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        herdr.set_agent_session("w1:p1", "round-session");
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        store
            .write(|tx| {
                tx.set_binding_session_ref(&seat.id, 1, "round-session")?;
                let key = gear_store::RoundKey {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 1,
                    role: "dev".into(),
                };
                tx.insert_round(&gear_store::NewRound {
                    key: key.clone(),
                    seat: seat.id.clone(),
                    generation: 1,
                    cli: "codex".into(),
                    model: None,
                    start_at: T0,
                })?;
                tx.add_round_session(&key, "round-session")?;
                tx.set_attempt_action("p", "T-1", 1, "keep")?;
                tx.set_meta(&crate::quiet::compact_key(&seat.id), "pending")?;
                tx.insert_op(&gear_store::NewOp {
                    project: "p".into(),
                    seat: seat.id.clone(),
                    generation: 1,
                    kind: gear_model::OpKind::Deliver,
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    ref_msg: None,
                    plan_version: None,
                    payload: serde_json::json!({"text":"packet"}),
                    created: T0,
                })?;
                Ok(())
            })
            .unwrap();
        let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
            prepare_lane(store, herdr, &cfg(), &seat, "T-1", 1, now).unwrap()
        };
        assert_eq!(run(&mut store, &mut herdr, T0 + 1), Prep::Wait);
        assert!(herdr.calls.iter().any(
            |c| matches!(c, gear_herdr::fake::Call::PaneType {text,..} if text == "/compact")
        ));
        assert!(
            crate::ops::execute_intended(&mut store, &mut herdr, "p", T0 + 1)
                .unwrap()
                .is_empty(),
            "the already-intended packet must wait"
        );
        assert_eq!(
            store
                .read(|tx| tx.ops_in_state("p", gear_model::OpState::Intended))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(run(&mut store, &mut herdr, T0 + 2), Prep::Wait);
        assert!(herdr.calls.iter().any(
            |c| matches!(c, gear_herdr::fake::Call::SendKeys {keys,..} if keys == &["enter"])
        ));
        herdr.set_status("w1:p1", gear_herdr::AgentStatus::Done);
        assert_eq!(run(&mut store, &mut herdr, T0 + 3), Prep::Ready);
        assert_eq!(
            store
                .read(|tx| tx.get_meta(&crate::quiet::compact_key(&seat.id)))
                .unwrap()
                .as_deref(),
            Some("")
        );
    }

    /// Another project's T-417 packet waited forever behind a pending
    /// compaction because the same lane held T-435 in a declared wait.
    #[test]
    fn a_wait_on_another_task_does_not_hold_the_delivery_compaction() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        store
            .write(|tx| {
                let mut waiting = tx.get_task("p", "T-1")?.unwrap();
                waiting.id = "T-2".into();
                waiting.rank = 2;
                waiting.state = gear_model::TaskState::Running;
                waiting.wait_on = Some("T-9".into());
                tx.insert_task(&waiting)?;
                tx.insert_attempt(&gear_store::AttemptRow {
                    project: "p".into(),
                    task: "T-2".into(),
                    n: 1,
                    seat: seat.id.clone(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: gear_model::AttemptState::Started,
                    candidate: None,
                    report: None,
                    safe_point: None,
                    started: T0,
                    updated: T0,
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                })?;
                assert!(crate::waits::waiting_seat(tx, &seat.id)?);
                tx.set_meta(&crate::quiet::compact_key(&seat.id), "pending")?;
                tx.insert_op(&gear_store::NewOp {
                    project: "p".into(),
                    seat: seat.id.clone(),
                    generation: 1,
                    kind: gear_model::OpKind::Deliver,
                    task: Some("T-1".into()),
                    attempt: Some(1),
                    ref_msg: None,
                    plan_version: None,
                    payload: serde_json::json!({"text":"packet"}),
                    created: T0,
                })?;
                Ok(())
            })
            .unwrap();
        // T-1's own wait holds its packet: nothing is typed.
        store
            .write(|tx| {
                let mut own = tx.get_task("p", "T-1")?.unwrap();
                own.wait_on = Some("T-9".into());
                tx.update_task(&own)
            })
            .unwrap();
        crate::quiet::prepare_pending_deliveries(&mut store, &mut herdr, &cfg(), "p", T0 + 1)
            .unwrap();
        assert!(herdr.calls.is_empty(), "{:?}", herdr.calls);
        // T-2's wait does not: T-1's session step and compaction go ahead.
        store
            .write(|tx| {
                let mut own = tx.get_task("p", "T-1")?.unwrap();
                own.wait_on = None;
                tx.update_task(&own)
            })
            .unwrap();
        crate::quiet::prepare_pending_deliveries(&mut store, &mut herdr, &cfg(), "p", T0 + 2)
            .unwrap();
        assert!(
            !herdr.calls.is_empty(),
            "the packet of T-1 is not held by T-2's wait"
        );
    }

    /// Another project's review-3 (2026-11-01): the reviewers moved from
    /// Codex to Claude, and T-421's re-review reopened on the seat that
    /// reviewed attempt 1 under Codex; the engine typed `claude --resume <the
    /// Codex session>`. A session of another CLI is never continued.
    #[test]
    fn a_rereview_continues_only_a_session_of_the_same_cli() {
        let mut facts = review_facts_for_test();
        facts.earlier_seat = Some("p:review-1".into());
        facts.earlier_session = Some("earlier".into());
        facts.earlier_cli = Some("codex".into());
        facts.current_cli = Some("codex".into());
        assert_eq!(
            continued_review_session(&facts, 2).as_deref(),
            Some("earlier"),
            "same CLI: the earlier review goes on"
        );
        facts.current_cli = Some("claude".into());
        assert_eq!(
            continued_review_session(&facts, 2),
            None,
            "another CLI: a new conversation"
        );
        facts.current_cli = Some("codex".into());
        assert_eq!(
            continued_review_session(&facts, 1),
            None,
            "a first review continues nothing"
        );
    }

    fn review_facts_for_test() -> Facts {
        Facts {
            seat: "p:review-1".into(),
            seat_state: SeatState::Active,
            role: Role::Review,
            attempt: 2,
            followup_of: None,
            fresh: false,
            last_round_cli: None,
            earlier_seat: None,
            earlier_cli: None,
            earlier_session: None,
            current_session: None,
            current_cli: None,
            agent_live: true,
            open_round_session: None,
            sessions_elsewhere: Default::default(),
        }
    }

    #[test]
    fn completed_step_resumes_the_round_after_an_idle_replacement() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        let key = gear_store::RoundKey {
            project: "p".into(),
            task: "T-1".into(),
            attempt: 1,
            role: "dev".into(),
        };
        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0).unwrap(),
            Prep::Wait
        );
        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 1).unwrap(),
            Prep::Wait
        );
        store
            .write(|tx| {
                tx.set_binding_session_ref(&seat.id, 1, "round-session")?;
                tx.add_round_session(&key, "round-session")
            })
            .unwrap();
        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 6).unwrap(),
            Prep::Ready
        );
        store
            .write(|tx| tx.set_binding_session_ref(&seat.id, 1, "replacement"))
            .unwrap();
        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 10).unwrap(),
            Prep::Wait
        );
        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 11).unwrap(),
            Prep::Wait
        );
        herdr.exit_agent("w1:p1");
        // T-470: the shell is already known this tick, so the resume starts in
        // the same call; the agent is ready on the next one.
        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 12).unwrap(),
            Prep::Wait
        );
        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 13).unwrap(),
            Prep::Ready
        );
        assert!(herdr.calls.iter().any(|call| matches!(call, gear_herdr::fake::Call::AgentStart { args, .. } if args.contains(&"round-session".to_string()))));
        store
            .write(|tx| tx.set_binding_session_ref(&seat.id, 1, "round-session"))
            .unwrap();
        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 14).unwrap(),
            Prep::Ready
        );
        let calls = herdr.calls.len();
        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 15).unwrap(),
            Prep::Ready
        );
        assert_eq!(herdr.calls.len(), calls);
    }

    /// The persisted session step of a seat; the T-434 tests read the step
    /// the runner wrote.
    fn session_state(store: &mut Store, seat: &str) -> serde_json::Value {
        let key = format!("engine.session_step.{seat}");
        let raw = store.read(|tx| tx.get_meta(&key)).unwrap().unwrap();
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()
    }

    #[test]
    fn new_session_is_typed_and_entered_in_one_step() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        let action = Action::New;
        let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
            crate::session_runner::run(
                store,
                herdr,
                &cfg(),
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                now,
            )
            .unwrap()
        };
        assert_eq!(run(&mut store, &mut herdr, T0), Prep::Wait);
        // T-434: the text and its Enter leave in the same call, so the `enter`
        // step is never visited and nothing stays typed in the box.
        assert_eq!(session_state(&mut store, "p:heat")["step"], "wait_action");
        let typed = herdr.calls.iter().position(|call| matches!(call, gear_herdr::fake::Call::PaneType { text, .. } if text == "/new")).expect("the new session is typed");
        let entered = herdr.calls.iter().position(|call| matches!(call, gear_herdr::fake::Call::SendKeys { keys, .. } if keys == &["enter"])).expect("the Enter is sent at once");
        assert!(typed < entered);
        // The agent looks busy right after the text: the Enter already went.
        herdr.set_status("w1:p1", gear_herdr::AgentStatus::Working);
        assert_eq!(run(&mut store, &mut herdr, T0 + 1), Prep::Wait);
        assert_eq!(herdr.calls.iter().filter(|call| matches!(call, gear_herdr::fake::Call::PaneType { text, .. } if text == "/new")).count(), 1, "the command is not typed twice");
        herdr.set_status("w1:p1", gear_herdr::AgentStatus::Idle);
        assert_eq!(run(&mut store, &mut herdr, T0 + 4), Prep::Wait);
        assert_eq!(run(&mut store, &mut herdr, T0 + 5), Prep::Ready);
        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.session_action.as_deref(), Some("new-unconfirmed"));
    }

    #[test]
    fn a_codex_new_conversation_answers_the_worktree_dialog_first() {
        // T-457: Codex 0.165's `/new` opens "Where should the new
        // conversation run?" and Herdr still reports the agent idle. The
        // answer (Enter, the preselected current worktree) goes before the
        // step records the new session, so no delivery lands in the dialog.
        const CODEX_NEW_SCREEN: &str = "\
  Where should the new conversation run?
  1. Use current Git worktree
     Keep using the current working directory
  2. Create new Git worktree
     Create a separate checkout of this repository in another directory
";
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        let action = Action::New;
        let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
            crate::session_runner::run(
                store,
                herdr,
                &cfg(),
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                now,
            )
            .unwrap()
        };
        assert_eq!(run(&mut store, &mut herdr, T0), Prep::Wait);
        assert_eq!(session_state(&mut store, "p:heat")["step"], "wait_action");
        let enters = |herdr: &FakeHerdr| {
            herdr
                .calls
                .iter()
                .filter(|call| {
                    matches!(call, gear_herdr::fake::Call::SendKeys { keys, .. } if keys == &["enter"])
                })
                .count()
        };
        let submitted = enters(&herdr);
        // The dialog opens with the agent still idle: the answer goes, and
        // the step records nothing yet.
        herdr.set_screen("w1:p1", CODEX_NEW_SCREEN);
        assert_eq!(run(&mut store, &mut herdr, T0 + 1), Prep::Wait);
        assert_eq!(enters(&herdr), submitted + 1, "the dialog is answered");
        assert_eq!(session_state(&mut store, "p:heat")["step"], "wait_action");
        // The dialog is gone and the conversation is idle: the new session is
        // recorded on the usual codex timing.
        herdr.set_screen(
            "w1:p1",
            "  > \n  gpt-6.1-sol high · Context 0% used · weekly 94% left",
        );
        assert_eq!(run(&mut store, &mut herdr, T0 + 2), Prep::Wait);
        assert_eq!(run(&mut store, &mut herdr, T0 + 6), Prep::Ready);
        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-1", 1))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.session_action.as_deref(), Some("new-unconfirmed"));
    }

    #[test]
    fn a_refused_enter_stays_at_enter_and_goes_on_a_later_call_while_working() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        store
            .write(|tx| {
                tx.set_meta("engine.session_step.p:heat", &serde_json::json!({
            "round":"p:T-1:1:dev", "generation":1, "action":"new", "step":"enter", "started":T0,
            "t0":T0, "step_at":T0, "old_session_ref":"old-session", "target":null, "offset":0,
            "saw_working":false, "compact_after":false, "initial_done":false
        }).to_string())
            })
            .unwrap();
        let action = Action::New;
        let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
            crate::session_runner::run(
                store,
                herdr,
                &cfg(),
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                now,
            )
            .unwrap()
        };
        herdr.inject_next = Some(gear_herdr::fake::Inject::Refuse {
            code: "refused".into(),
        });
        assert_eq!(run(&mut store, &mut herdr, T0 + 1), Prep::Wait);
        assert_eq!(
            session_state(&mut store, "p:heat")["step"],
            "enter",
            "a refused Enter waits for a later call"
        );
        // The text is in the box already: a busy agent does not hold the Enter.
        herdr.set_status("w1:p1", gear_herdr::AgentStatus::Working);
        assert_eq!(run(&mut store, &mut herdr, T0 + 2), Prep::Wait);
        let state = session_state(&mut store, "p:heat");
        assert_eq!(state["step"], "wait_action");
        assert_eq!(state["t0"], T0 + 2);
        assert!(herdr.calls.iter().any(|call| matches!(call, gear_herdr::fake::Call::SendKeys { keys, .. } if keys == &["enter"])));
    }

    /// T-470: the steps of a session action that need no new observation run
    /// in the same call, so a whole tick no longer separates them.
    #[test]
    fn a_resume_of_a_shell_starts_the_agent_in_the_same_tick() {
        let mut store = world();
        store
            .write(|tx| {
                testing::seed_active_seat(
                    tx,
                    "p",
                    "t470",
                    gear_model::SeatRole::Lane,
                    "pi:p9",
                    "pi",
                    T0,
                )?;
                tx.set_binding_session_ref("p:t470", 1, "old-session")
            })
            .unwrap();
        let seat = store.read(|tx| tx.get_seat("p:t470")).unwrap().unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_shell("pi:p9");
        let mut config = cfg();
        config
            .profiles
            .insert("pi".into(), gear_herdr::builtin("pi").unwrap());
        let action = Action::Resume("wanted-session".into());
        assert_eq!(
            crate::session_runner::run(
                &mut store,
                &mut herdr,
                &config,
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                T0,
            )
            .unwrap(),
            Prep::Wait
        );
        // The pane is a shell this tick already: the agent starts in the same
        // call, with the session the resume asked for.
        assert!(
            herdr.calls.iter().any(|call| matches!(
                call,
                gear_herdr::fake::Call::AgentStart { args, .. }
                    if args.contains(&"wanted-session".to_string())
            )),
            "{:?}",
            herdr.calls
        );
        assert_eq!(
            session_state(&mut store, "p:t470")["step"],
            "wait_resume",
            "the next step waits for the agent, not for a tick"
        );
        // The probe lines say the same: `initial` and `start_resume` left in
        // the same second, so the start step is 0 ms instead of a tick.
        let log: Vec<String> = crate::ops::probe_log()
            .into_iter()
            .filter(|line| line.starts_with("probe resume p:t470 "))
            .collect();
        assert!(
            log.contains(&"probe resume p:t470 start_resume 0 total=0".to_string()),
            "{log:?}"
        );
        assert_eq!(
            crate::session_runner::run(
                &mut store,
                &mut herdr,
                &config,
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                T0 + 1,
            )
            .unwrap(),
            Prep::Ready,
            "the agent is ready on the next tick"
        );
    }

    /// T-470: an agent that left idle/done took the command, so a command
    /// still shown in the transcript does not hold the step for ticks.
    #[test]
    fn an_enter_the_agent_left_idle_is_confirmed_in_the_same_call() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Working);
        herdr.set_screen("w1:p1", "> /new\n  gpt-6.1-sol high · Context 0% used");
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        store
            .write(|tx| {
                tx.set_meta(
                    "engine.session_step.p:heat",
                    &serde_json::json!({
                        "round":"p:T-1:1:dev", "generation":1, "action":"new", "step":"enter",
                        "started":T0, "t0":T0, "step_at":T0, "old_session_ref":"old-session",
                        "target":null, "offset":0, "saw_working":false, "compact_after":false,
                        "initial_done":false
                    })
                    .to_string(),
                )
            })
            .unwrap();
        let action = Action::New;
        assert_eq!(
            crate::session_runner::run(
                &mut store,
                &mut herdr,
                &cfg(),
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                T0 + 1,
            )
            .unwrap(),
            Prep::Wait
        );
        assert_eq!(
            session_state(&mut store, "p:heat")["step"],
            "wait_action",
            "the working agent proves the Enter took"
        );
        assert!(
            !herdr.calls.iter().any(|call| matches!(
                call,
                gear_herdr::fake::Call::SendKeys { keys, .. } if keys == &["enter"]
            )),
            "nothing is typed again into the working agent: {:?}",
            herdr.calls
        );
    }

    /// T-470: while the agent is still idle and the screen still shows the
    /// command, the step waits — but one call later the agent's state decides,
    /// not a screen that scrolls at its own pace.
    #[test]
    fn an_enter_with_the_screen_still_showing_the_command_waits_one_call() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        herdr.set_screen("w1:p1", "> /new\n  gpt-6.1-sol high · Context 0% used");
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        store
            .write(|tx| {
                tx.set_meta(
                    "engine.session_step.p:heat",
                    &serde_json::json!({
                        "round":"p:T-1:1:dev", "generation":1, "action":"new", "step":"enter",
                        "started":T0, "t0":T0, "step_at":T0, "old_session_ref":"old-session",
                        "target":null, "offset":0, "saw_working":false, "compact_after":false,
                        "initial_done":false
                    })
                    .to_string(),
                )
            })
            .unwrap();
        let action = Action::New;
        let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
            crate::session_runner::run(
                store,
                herdr,
                &cfg(),
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                now,
            )
            .unwrap()
        };
        assert_eq!(run(&mut store, &mut herdr, T0 + 1), Prep::Wait);
        assert_eq!(
            session_state(&mut store, "p:heat")["step"],
            "enter",
            "an idle agent and a screen that still shows the command: wait"
        );
        assert!(herdr.calls.iter().any(|call| matches!(
            call,
            gear_herdr::fake::Call::SendKeys { keys, .. } if keys == &["enter"]
        )));
        herdr.set_status("w1:p1", gear_herdr::AgentStatus::Working);
        assert_eq!(run(&mut store, &mut herdr, T0 + 2), Prep::Wait);
        assert_eq!(
            session_state(&mut store, "p:heat")["step"],
            "wait_action",
            "the agent works: the command took"
        );
    }

    #[test]
    fn working_and_unknown_agents_receive_no_session_commands() {
        for status in [
            gear_herdr::AgentStatus::Working,
            gear_herdr::AgentStatus::Unknown,
        ] {
            let mut store = world();
            let mut herdr = FakeHerdr::new();
            herdr.add_agent("w1:p1", "codex", status);
            let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
            let prep = crate::session_runner::run(
                &mut store,
                &mut herdr,
                &cfg(),
                &seat,
                "T-1",
                1,
                Role::Dev,
                &Action::New,
                false,
                T0,
            )
            .unwrap();
            assert_eq!(prep, Prep::Wait);
            assert!(!herdr.calls.iter().any(|call| matches!(
                call,
                gear_herdr::fake::Call::PaneType { .. } | gear_herdr::fake::Call::SendKeys { .. }
            )));
        }
    }

    fn pi_world() -> (Store, FakeHerdr, SeatRow, EngineCfg) {
        let mut store = world();
        store
            .write(|tx| {
                testing::seed_active_seat(
                    tx,
                    "p",
                    "pi-lane",
                    gear_model::SeatRole::Lane,
                    "pi:p1",
                    "pi",
                    T0,
                )?;
                tx.set_binding_session_ref("p:pi-lane", 1, "old-session")
            })
            .unwrap();
        let seat = store.read(|tx| tx.get_seat("p:pi-lane")).unwrap().unwrap();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("pi:p1", "pi", gear_herdr::AgentStatus::Idle);
        let mut config = cfg();
        config
            .profiles
            .insert("pi".into(), gear_herdr::builtin("pi").unwrap());
        (store, herdr, seat, config)
    }

    #[test]
    fn pi_new_waits_for_changed_session_or_thirty_second_fallback() {
        for changed in [false, true] {
            let (mut store, mut herdr, seat, config) = pi_world();
            store
                .write(|tx| {
                    testing::seed_active_seat(
                        tx,
                        "p",
                        "captain",
                        gear_model::SeatRole::Captain,
                        "cap:p1",
                        "codex",
                        T0,
                    )?;
                    Ok(())
                })
                .unwrap();
            let action = Action::New;
            let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
                crate::session_runner::run(
                    store,
                    herdr,
                    &config,
                    &seat,
                    "T-1",
                    1,
                    Role::Dev,
                    &action,
                    false,
                    now,
                )
                .unwrap()
            };
            assert_eq!(run(&mut store, &mut herdr, T0), Prep::Wait);
            assert_eq!(run(&mut store, &mut herdr, T0 + 1), Prep::Wait);
            if changed {
                store
                    .write(|tx| tx.set_binding_session_ref(&seat.id, 1, "new-session"))
                    .unwrap();
            }
            assert_eq!(run(&mut store, &mut herdr, T0 + 4), Prep::Wait);
            assert_eq!(
                run(&mut store, &mut herdr, T0 + if changed { 5 } else { 31 }),
                Prep::Ready
            );
            let action = store
                .read(|tx| tx.get_attempt("p", "T-1", 1))
                .unwrap()
                .unwrap()
                .session_action
                .unwrap();
            assert_eq!(action, if changed { "new" } else { "new-unconfirmed" });
            let messages = store
                .read(|tx| tx.thread_messages("p", "session:p:pi-lane"))
                .unwrap();
            assert_eq!(messages.len(), if changed { 0 } else { 1 });
        }
    }

    /// OpenCode opens the session of a `/new` only with the first prompt
    /// (Lawrence T-34): the `/new` is done without a new id and no alarm, and
    /// the session is adopted once it appears; one that never appears tells
    /// the captain.
    #[test]
    fn an_opencode_new_is_done_at_once_and_adopts_its_session_when_it_appears() {
        for appears in [true, false] {
            let mut store = world();
            store
                .write(|tx| {
                    testing::seed_active_seat(
                        tx,
                        "p",
                        "oc",
                        gear_model::SeatRole::Lane,
                        "oc:p1",
                        "opencode",
                        T0,
                    )?;
                    testing::seed_active_seat(
                        tx,
                        "p",
                        "captain",
                        gear_model::SeatRole::Captain,
                        "cap:p1",
                        "codex",
                        T0,
                    )?;
                    tx.set_binding_session_ref("p:oc", 1, "ses_old")?;
                    tx.set_meta(&crate::onboard::worktree_path_key("p:oc"), "/w/oc")
                })
                .unwrap();
            let seat = store.read(|tx| tx.get_seat("p:oc")).unwrap().unwrap();
            let mut herdr = FakeHerdr::new();
            herdr.add_agent("oc:p1", "opencode", gear_herdr::AgentStatus::Idle);
            let mut config = cfg();
            config
                .profiles
                .insert("opencode".into(), gear_herdr::builtin("opencode").unwrap());
            let action = Action::New;
            let mut ready = false;
            for now in [T0, T0 + 1, T0 + 4, T0 + 5] {
                let prep = crate::session_runner::run(
                    &mut store,
                    &mut herdr,
                    &config,
                    &seat,
                    "T-1",
                    1,
                    Role::Dev,
                    &action,
                    false,
                    now,
                )
                .unwrap();
                ready = prep == Prep::Ready;
            }
            assert!(ready, "the /new is done once the composer is back");
            let attempt = store
                .read(|tx| tx.get_attempt("p", "T-1", 1))
                .unwrap()
                .unwrap();
            assert_eq!(attempt.session_action.as_deref(), Some("new"));
            let alarms = |store: &mut Store| {
                store
                    .read(|tx| tx.thread_messages("p", "session:p:oc"))
                    .unwrap()
                    .len()
            };
            assert_eq!(alarms(&mut store), 0);

            let at = if appears { T0 + 6 } else { T0 + 700 };
            herdr.api_replies.push_back(Ok(serde_json::json!({"data": if appears {
                serde_json::json!([
                    {"id": "ses_old", "location": {"directory": "/w/oc"}, "time": {"created": (T0 - 100) * 1000}},
                    {"id": "ses_new", "location": {"directory": "/w/oc"}, "time": {"created": (T0 + 6) * 1000}},
                ])
            } else {
                serde_json::json!([])
            }})));
            crate::session_runner::adopt_opencode_sessions(
                &mut store,
                &mut herdr,
                &[seat.clone()],
                at,
            )
            .unwrap();
            let session = store
                .read(|tx| tx.get_binding("p:oc", 1))
                .unwrap()
                .unwrap()
                .session_ref;
            if appears {
                assert_eq!(session.as_deref(), Some("ses_new"));
                assert_eq!(alarms(&mut store), 0);
            } else {
                assert_eq!(session.as_deref(), Some("ses_old"));
                assert_eq!(alarms(&mut store), 1, "the captain checks the profile");
            }
        }
    }

    #[test]
    fn pi_session_resume_starts_without_role_rules() {
        // T-469: a resumed conversation already holds the charter it started
        // with, so it is given none again; a new session is (see
        // `a_new_session_starts_with_role_rules`).
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, seat, mut config) = pi_world();
        config.db_path = dir.path().join("gear.db").to_string_lossy().into();
        herdr.exit_agent("pi:p1");
        store
            .write(|tx| {
                tx.set_meta(&format!("engine.session_step.{}", seat.id), &serde_json::json!({
            "round":"p:T-1:1:dev", "generation":1, "action":"resume", "step":"start_resume",
            "step_at":T0, "target":"old-session"
        }).to_string())
            })
            .unwrap();
        let action = Action::Resume("old-session".into());
        assert_eq!(
            crate::session_runner::run(
                &mut store,
                &mut herdr,
                &config,
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                T0 + 1
            )
            .unwrap(),
            Prep::Wait
        );
        let args = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let gear_herdr::fake::Call::AgentStart { args, .. } = c {
                    Some(args)
                } else {
                    None
                }
            })
            .unwrap();
        let path = dir.path().join("rules/p/lanes/pi-lane.md");
        assert!(
            !args
                .windows(2)
                .any(|w| w[0] == "--append-system-prompt" && w[1] == path.to_string_lossy()),
            "a resumed session is given no charter again: {args:?}"
        );
        assert!(args.windows(2).any(|w| w == ["--session", "old-session"]));
    }

    #[test]
    fn pi_new_session_starts_with_role_rules() {
        // T-469: a new conversation is given its charter, written for the
        // lane's model (the fallback start of a session that could not be
        // resumed).
        let dir = tempfile::tempdir().unwrap();
        let (mut store, mut herdr, seat, mut config) = pi_world();
        config.db_path = dir.path().join("gear.db").to_string_lossy().into();
        herdr.exit_agent("pi:p1");
        store
            .write(|tx| {
                tx.set_meta(
                    &format!("engine.session_step.{}", seat.id),
                    &serde_json::json!({
            "round":"p:T-1:1:dev", "generation":1, "action":"new", "step":"start_fallback",
            "step_at":T0, "target":""
        })
                    .to_string(),
                )
            })
            .unwrap();
        let action = Action::New;
        assert_eq!(
            crate::session_runner::run(
                &mut store,
                &mut herdr,
                &config,
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                T0 + 1
            )
            .unwrap(),
            Prep::Wait
        );
        let args = herdr
            .calls
            .iter()
            .find_map(|c| {
                if let gear_herdr::fake::Call::AgentStart { args, .. } = c {
                    Some(args)
                } else {
                    None
                }
            })
            .unwrap();
        let path = dir.path().join("rules/p/lanes/pi-lane.md");
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--append-system-prompt" && w[1] == path.to_string_lossy()),
            "a new session is given its charter: {args:?}"
        );
    }

    #[test]
    fn compact_uses_log_or_done_and_falls_back_after_timeout() {
        for mode in ["log", "assistant", "done", "timeout"] {
            let (mut store, mut herdr, seat, config) = pi_world();
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("session.jsonl");
            std::fs::write(&file, "").unwrap();
            store
                .write(|tx| tx.set_binding_session_ref(&seat.id, 1, file.to_str().unwrap()))
                .unwrap();
            let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
                crate::session_runner::run(
                    store,
                    herdr,
                    &config,
                    &seat,
                    "T-1",
                    1,
                    Role::Dev,
                    &Action::Compact,
                    false,
                    now,
                )
                .unwrap()
            };
            assert_eq!(run(&mut store, &mut herdr, T0), Prep::Wait);
            assert_eq!(run(&mut store, &mut herdr, T0 + 1), Prep::Wait);
            herdr.set_status("pi:p1", gear_herdr::AgentStatus::Working);
            assert_eq!(run(&mut store, &mut herdr, T0 + 2), Prep::Wait);
            if mode == "log" {
                std::fs::write(&file, "{\"type\":\"compaction\"}\n").unwrap();
            }
            if mode == "assistant" {
                std::fs::write(&file, format!("{{\"type\":\"message\",\"timestamp\":{},\"message\":{{\"role\":\"assistant\",\"usage\":{{\"input\":1}}}}}}\n", T0 + 2)).unwrap();
            }
            herdr.set_status(
                "pi:p1",
                if mode == "done" {
                    gear_herdr::AgentStatus::Done
                } else {
                    gear_herdr::AgentStatus::Idle
                },
            );
            assert_eq!(
                run(
                    &mut store,
                    &mut herdr,
                    T0 + if mode == "timeout" { 301 } else { 3 }
                ),
                Prep::Ready
            );
            let action = store
                .read(|tx| tx.get_attempt("p", "T-1", 1))
                .unwrap()
                .unwrap()
                .session_action
                .unwrap();
            assert_eq!(
                action,
                if mode == "timeout" {
                    "compact-fallback"
                } else {
                    "compact"
                }
            );
        }
    }

    #[test]
    fn pi_compact_without_work_finishes_as_keep_after_fifteen_seconds() {
        let (mut store, mut herdr, seat, config) = pi_world();
        let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
            crate::session_runner::run(
                store,
                herdr,
                &config,
                &seat,
                "T-1",
                1,
                Role::Dev,
                &Action::Compact,
                false,
                now,
            )
            .unwrap()
        };
        assert_eq!(run(&mut store, &mut herdr, T0), Prep::Wait);
        assert_eq!(run(&mut store, &mut herdr, T0 + 1), Prep::Wait);
        assert_eq!(run(&mut store, &mut herdr, T0 + 14), Prep::Wait);
        assert_eq!(run(&mut store, &mut herdr, T0 + 15), Prep::Ready);
        assert_eq!(
            store
                .read(|tx| tx.get_attempt("p", "T-1", 1))
                .unwrap()
                .unwrap()
                .session_action
                .as_deref(),
            Some("keep")
        );
    }

    #[test]
    fn context_size_uses_the_configured_window_and_last_usage() {
        let (mut store, _herdr, seat, config) = pi_world();
        let text = r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"
[quota]
lanes = 1
temps = 1
[captain]
pane = "p:captain"
kind = "pi"
profile = "pi"
[[lanes]]
name = "pi-lane"
duty = "test"
owns = []
kind = "pi"
profile = "pi"
models = [{ model = "test-model", context_window_k = 100 }]
[models]
lanes = [{ model = "test-model", context_window_k = 10 }]
"#;
        store
            .write(|tx| {
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = text.into();
                tx.update_project(&project)?;
                tx.set_meta(&crate::model::model_meta_key(&seat.id), "test-model")
            })
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let write = |input| {
            std::fs::write(&path, format!("{{\"type\":\"message\",\"message\":{{\"role\":\"assistant\",\"usage\":{{\"input\":{input},\"cacheRead\":10000,\"cacheWrite\":5000}}}}}}\n")).unwrap()
        };
        write(34999);
        assert!(!context_large(&mut store, &config, &seat, path.to_str()).unwrap());
        write(35000);
        assert!(context_large(&mut store, &config, &seat, path.to_str()).unwrap());
        // A context that cannot be read is not large: the session is kept.
        assert!(!context_large(&mut store, &config, &seat, None).unwrap());
        // A model that names no window is not large either, however long
        // its session (Lawrence M2: compacted at 9 % of 1M).
        store
            .write(|tx| {
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = project.config_toml.replace(", context_window_k = 100", "");
                tx.update_project(&project)
            })
            .unwrap();
        write(900000);
        assert!(!context_large(&mut store, &config, &seat, path.to_str()).unwrap());
    }

    #[test]
    fn resume_restarts_with_session_and_falls_back_if_refused() {
        for fallback in [false, true] {
            let (mut store, mut herdr, seat, config) = pi_world();
            let action = Action::Resume("wanted-session".into());
            let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
                crate::session_runner::run(
                    store,
                    herdr,
                    &config,
                    &seat,
                    "T-1",
                    1,
                    Role::Dev,
                    &action,
                    false,
                    now,
                )
                .unwrap()
            };
            assert_eq!(run(&mut store, &mut herdr, T0), Prep::Wait);
            assert_eq!(run(&mut store, &mut herdr, T0 + 1), Prep::Wait);
            herdr.exit_agent("pi:p1");
            if fallback {
                herdr.refuse_starts = Some(("failed".into(), 1));
            }
            // T-470: the shell is seen and the agent started in the same call,
            // so the resume is ready on the next tick.
            assert_eq!(run(&mut store, &mut herdr, T0 + 2), Prep::Wait);
            assert_eq!(run(&mut store, &mut herdr, T0 + 3), Prep::Ready);
            let args: Vec<Vec<String>> = herdr
                .calls
                .iter()
                .filter_map(|call| match call {
                    gear_herdr::fake::Call::AgentStart { args, .. } => Some(args.clone()),
                    _ => None,
                })
                .collect();
            assert!(args[0].contains(&"wanted-session".to_string()));
            if fallback {
                assert!(!args[1].contains(&"wanted-session".to_string()));
            }
            let actual = store
                .read(|tx| tx.get_attempt("p", "T-1", 1))
                .unwrap()
                .unwrap()
                .session_action
                .unwrap();
            assert_eq!(
                actual,
                if fallback {
                    "resume-fallback"
                } else {
                    "resume"
                }
            );
            if fallback {
                let starts_before = herdr
                    .calls
                    .iter()
                    .filter(|call| matches!(call, gear_herdr::fake::Call::AgentStart { .. }))
                    .count();
                assert_eq!(run(&mut store, &mut herdr, T0 + 6), Prep::Ready);
                assert_eq!(
                    herdr
                        .calls
                        .iter()
                        .filter(|call| matches!(call, gear_herdr::fake::Call::AgentStart { .. }))
                        .count(),
                    starts_before
                );
            }
        }
    }

    #[test]
    fn resume_fallback_types_the_exit_command_and_enter_in_one_step() {
        let (mut store, mut herdr, seat, config) = pi_world();
        let action = Action::Resume("wanted".into());
        let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
            crate::session_runner::run(
                store,
                herdr,
                &config,
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                now,
            )
            .unwrap()
        };
        let types = |herdr: &FakeHerdr| {
            herdr.calls.iter().filter(|call| matches!(call, gear_herdr::fake::Call::PaneType { text, .. } if text == "/quit")).count()
        };
        assert_eq!(run(&mut store, &mut herdr, T0), Prep::Wait);
        assert_eq!(
            session_state(&mut store, "p:pi-lane")["step"],
            "wait_exit",
            "the initial step submits the exit command too"
        );
        assert_eq!(types(&herdr), 1);
        // The agent does not exit: the fallback types `/quit` and submits it in
        // the same call (T-470: the fallback step runs in the tick the timeout
        // is seen), so it cannot sit unsent while the agent looks busy.
        assert_eq!(run(&mut store, &mut herdr, T0 + 31), Prep::Wait);
        assert_eq!(
            session_state(&mut store, "p:pi-lane")["step"],
            "fallback_wait_exit"
        );
        assert_eq!(run(&mut store, &mut herdr, T0 + 32), Prep::Wait);
        assert_eq!(types(&herdr), 2);
        let n = herdr.calls.len();
        assert!(
            matches!(&herdr.calls[n - 2], gear_herdr::fake::Call::PaneType { text, .. } if text == "/quit"),
            "{:?}",
            &herdr.calls[n - 2..]
        );
        assert!(
            matches!(&herdr.calls[n - 1], gear_herdr::fake::Call::SendKeys { keys, .. } if keys == &["enter"]),
            "{:?}",
            &herdr.calls[n - 2..]
        );
    }

    #[test]
    fn ineffective_exit_is_bounded_and_visible() {
        let (mut store, mut herdr, seat, config) = pi_world();
        store
            .write(|tx| {
                testing::seed_active_seat(
                    tx,
                    "p",
                    "captain",
                    gear_model::SeatRole::Captain,
                    "cap:p1",
                    "codex",
                    T0,
                )?;
                Ok(())
            })
            .unwrap();
        let action = Action::Resume("wanted".into());
        let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
            crate::session_runner::run(
                store,
                herdr,
                &config,
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                now,
            )
            .unwrap()
        };
        for n in [0, 1, 31, 32, 33, 63] {
            assert_eq!(run(&mut store, &mut herdr, T0 + n), Prep::Wait);
        }
        let seat = store.read(|tx| tx.get_seat(&seat.id)).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::NeedsCheck);
        assert!(seat
            .state_reason
            .as_deref()
            .unwrap()
            .contains("fallback_wait_exit"));
    }

    #[test]
    fn retry_restarts_failed_session_step_for_the_new_generation() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        let key = gear_store::RoundKey {
            project: "p".into(),
            task: "T-1".into(),
            attempt: 1,
            role: "dev".into(),
        };
        store
            .write(|tx| {
                tx.insert_round(&gear_store::NewRound {
                    key: key.clone(),
                    seat: seat.id.clone(),
                    generation: 1,
                    cli: "codex".into(),
                    model: None,
                    start_at: T0 - 1,
                })?;
                tx.add_round_session(&key, "wanted")
            })
            .unwrap();
        for n in [0, 1, 31, 32, 33, 63] {
            assert_eq!(
                prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + n).unwrap(),
                Prep::Wait
            );
        }
        assert_eq!(
            store
                .read(|tx| tx.get_seat(&seat.id))
                .unwrap()
                .unwrap()
                .state,
            SeatState::NeedsCheck
        );
        let calls = herdr.calls.len();
        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 64).unwrap(),
            Prep::Wait
        );
        assert_eq!(
            herdr.calls.len(),
            calls,
            "failure remains sticky in its generation"
        );
        store
            .write(|tx| {
                tx.set_seat_state(
                    &seat.id,
                    SeatState::Queued,
                    Some("retried by the captain"),
                    T0 + 65,
                )?;
                let generation =
                    gear_app::seats::begin_onboard(tx, &seat.id, "w1:p2", "codex", T0 + 66)?;
                gear_app::seats::finish_onboard(tx, &seat.id, generation, Some("wanted"), T0 + 67)
            })
            .unwrap();
        herdr.exit_agent("w1:p1");
        herdr.add_agent("w1:p2", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat(&seat.id)).unwrap().unwrap();
        assert_eq!(seat.generation, 2);
        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 68).unwrap(),
            Prep::Ready
        );
        let state = store
            .read(|tx| tx.get_meta("engine.session_step.p:heat"))
            .unwrap()
            .unwrap();
        let state: serde_json::Value = serde_json::from_str(&state).unwrap();
        assert_eq!(state["generation"], 2);
        assert_eq!(state["step"], "done");
    }

    #[test]
    fn fallback_starts_plain_if_the_agent_exits_before_deadline() {
        let (mut store, mut herdr, seat, config) = pi_world();
        let action = Action::Resume("wanted".into());
        let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
            crate::session_runner::run(
                store,
                herdr,
                &config,
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                now,
            )
            .unwrap()
        };
        for n in [0, 1, 31, 32, 33] {
            assert_eq!(run(&mut store, &mut herdr, T0 + n), Prep::Wait);
        }
        herdr.exit_agent("pi:p1");
        // T-470: the fallback agent starts in the tick the shell is seen, so it
        // is ready on the next one.
        assert_eq!(run(&mut store, &mut herdr, T0 + 63), Prep::Wait);
        assert_eq!(run(&mut store, &mut herdr, T0 + 64), Prep::Ready);
        assert!(herdr.calls.iter().any(|call| matches!(call, gear_herdr::fake::Call::AgentStart { args, .. } if !args.contains(&"wanted".to_string()))));
    }

    #[test]
    fn fallback_agent_that_never_becomes_ready_is_bounded_without_typing() {
        let (mut store, mut herdr, seat, config) = pi_world();
        store
            .write(|tx| {
                testing::seed_active_seat(
                    tx,
                    "p",
                    "captain",
                    gear_model::SeatRole::Captain,
                    "cap:p1",
                    "codex",
                    T0,
                )?;
                Ok(())
            })
            .unwrap();
        herdr.exit_agent("pi:p1");
        herdr.refuse_starts = Some(("resume rejected".into(), 1));
        let action = Action::Resume("wanted".into());
        let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
            crate::session_runner::run(
                store,
                herdr,
                &config,
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                false,
                now,
            )
            .unwrap()
        };
        // T-470: the refused resume and the plain fallback both start in the
        // first call. The fallback agent never becomes ready (the test makes it
        // work), so the bound is what keeps the step from waiting for ever.
        assert_eq!(run(&mut store, &mut herdr, T0), Prep::Wait);
        herdr.set_status("pi:p1", gear_herdr::AgentStatus::Working);
        for n in [1, 2] {
            assert_eq!(run(&mut store, &mut herdr, T0 + n), Prep::Wait);
        }
        let before = herdr.calls.len();
        assert_eq!(run(&mut store, &mut herdr, T0 + 62), Prep::Wait);
        let seat = store.read(|tx| tx.get_seat(&seat.id)).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::NeedsCheck);
        assert!(seat
            .state_reason
            .as_deref()
            .unwrap()
            .contains("wait_fallback"));
        assert!(!herdr.calls[before..].iter().any(|c| matches!(
            c,
            gear_herdr::fake::Call::PaneType { .. }
                | gear_herdr::fake::Call::SendKeys { .. }
                | gear_herdr::fake::Call::AgentStart { .. }
        )));
    }

    #[test]
    fn exhausted_temp_review_recovery_reaches_needs_check_without_touching_agent() {
        let (mut store, mut herdr, _, config) = pi_world();
        store.write(|tx| {
            testing::seed_active_seat(tx, "p", "review-9", gear_model::SeatRole::Temp, "pi:review", "pi", T0)?;
            tx.set_seat_state("p:review-9", SeatState::Starting, None, T0)?;
            tx.set_meta("engine.session_step.p:review-9", &serde_json::json!({"round":"p:T-1:1:review", "generation":1, "action":"resume", "step":"fallback_wait_exit", "step_at":T0, "target":"wanted"}).to_string())
        }).unwrap();
        herdr.add_agent("pi:review", "pi", gear_herdr::AgentStatus::Working);
        let seat = store.read(|tx| tx.get_seat("p:review-9")).unwrap().unwrap();
        assert_eq!(
            crate::session_runner::run(
                &mut store,
                &mut herdr,
                &config,
                &seat,
                "T-1",
                1,
                Role::Review,
                &Action::Resume("wanted".into()),
                false,
                T0 + 30
            )
            .unwrap(),
            Prep::Wait
        );
        assert_eq!(
            store
                .read(|tx| tx.get_seat(&seat.id))
                .unwrap()
                .unwrap()
                .state,
            SeatState::NeedsCheck
        );
        assert!(!herdr.calls.iter().any(|c| matches!(
            c,
            gear_herdr::fake::Call::PaneType { .. } | gear_herdr::fake::Call::SendKeys { .. }
        )));
    }

    #[test]
    fn unobservable_fallback_is_still_bounded() {
        let (mut store, mut herdr, seat, config) = pi_world();
        store.write(|tx| tx.set_meta("engine.session_step.p:pi-lane", &serde_json::json!({"round":"p:T-1:1:dev", "generation":1, "action":"resume", "step":"wait_fallback", "step_at":T0, "target":"wanted"}).to_string())).unwrap();
        herdr.observe_fails = true;
        assert_eq!(
            crate::session_runner::run(
                &mut store,
                &mut herdr,
                &config,
                &seat,
                "T-1",
                1,
                Role::Dev,
                &Action::Resume("wanted".into()),
                false,
                T0 + 60
            )
            .unwrap(),
            Prep::Wait
        );
        let seat = store.read(|tx| tx.get_seat(&seat.id)).unwrap().unwrap();
        assert_eq!(seat.state, SeatState::NeedsCheck);
        assert!(seat
            .state_reason
            .as_deref()
            .unwrap()
            .contains("wait_fallback"));
    }

    #[test]
    fn a_large_followup_compacts_after_resuming() {
        let (mut store, mut herdr, seat, config) = pi_world();
        let action = Action::Resume("wanted-session".into());
        let run = |store: &mut Store, herdr: &mut FakeHerdr, now| {
            crate::session_runner::run(
                store,
                herdr,
                &config,
                &seat,
                "T-1",
                1,
                Role::Dev,
                &action,
                true,
                now,
            )
            .unwrap()
        };
        run(&mut store, &mut herdr, T0);
        run(&mut store, &mut herdr, T0 + 1);
        herdr.exit_agent("pi:p1");
        run(&mut store, &mut herdr, T0 + 2);
        run(&mut store, &mut herdr, T0 + 3);
        assert_eq!(run(&mut store, &mut herdr, T0 + 4), Prep::Wait);
        assert_eq!(run(&mut store, &mut herdr, T0 + 5), Prep::Wait);
        assert!(herdr.calls.iter().any(|call| matches!(call, gear_herdr::fake::Call::PaneType { text, .. } if text == "/compact")));
        assert!(!herdr
            .calls
            .iter()
            .any(|call| matches!(call, gear_herdr::fake::Call::Prompt { .. })));
    }

    /// The facts of a lane round, with the defaults of a seat that works.
    /// The facts of a lane round, with the defaults of a seat that works and
    /// already ran a round on its CLI: the second task on a lane.
    fn lane_facts() -> Facts {
        Facts {
            seat: "p:heat".into(),
            seat_state: SeatState::Active,
            role: Role::Dev,
            attempt: 1,
            followup_of: None,
            fresh: false,
            last_round_cli: Some("codex".into()),
            earlier_seat: None,
            earlier_cli: None,
            earlier_session: None,
            current_session: Some("session-a".into()),
            current_cli: Some("codex".into()),
            agent_live: true,
            open_round_session: None,
            sessions_elsewhere: Vec::new(),
        }
    }

    /// L2: a rework that ran on this seat, on the same CLI, in the session
    /// the seat runs on now → keep.
    #[test]
    fn l2_a_rework_on_the_same_session_keeps_it() {
        let mut facts = lane_facts();
        facts.role = Role::Rework;
        facts.attempt = 2;
        facts.earlier_seat = Some("p:heat".into());
        facts.earlier_cli = Some("codex".into());
        facts.earlier_session = Some("session-a".into());

        assert_eq!(choose(&facts), Action::Keep);
    }

    /// L3: the same rework, but the seat runs on another session now → resume
    /// the session of attempt n−1.
    #[test]
    fn l3_a_rework_whose_session_moved_resumes_it() {
        let mut facts = lane_facts();
        facts.role = Role::Rework;
        facts.attempt = 2;
        facts.earlier_seat = Some("p:heat".into());
        facts.earlier_cli = Some("codex".into());
        facts.earlier_session = Some("session-old".into());
        facts.current_session = Some("session-a".into());

        assert_eq!(choose(&facts), Action::Resume("session-old".into()));
    }

    /// L4: a rework that ran on another seat (or on another CLI) → a new
    /// conversation.
    #[test]
    fn l4_a_rework_on_another_seat_starts_a_new_session() {
        let mut facts = lane_facts();
        facts.role = Role::Rework;
        facts.attempt = 2;
        facts.earlier_seat = Some("p:other".into());
        facts.earlier_cli = Some("codex".into());
        facts.earlier_session = Some("session-a".into());

        assert_eq!(choose(&facts), Action::New);

        // The same seat, another CLI.
        let mut facts = facts.clone();
        facts.earlier_seat = Some("p:heat".into());
        facts.earlier_cli = Some("opencode".into());
        assert_eq!(choose(&facts), Action::New);

        facts.earlier_cli = Some("codex".into());
        facts.earlier_session = None;
        assert_eq!(choose(&facts), Action::New);
        facts.agent_live = false;
        assert_eq!(choose(&facts), Action::Fresh);
    }

    /// L5: a follow-up whose earlier attempt ran on this seat, on the same
    /// CLI, in the session the seat runs on now → keep.
    #[test]
    fn l5_a_follow_up_on_the_same_session_keeps_it() {
        let mut facts = lane_facts();
        facts.followup_of = Some("T-7".into());
        facts.earlier_seat = Some("p:heat".into());
        facts.earlier_cli = Some("codex".into());
        facts.earlier_session = Some("session-a".into());

        assert_eq!(choose(&facts), Action::Keep);
    }

    /// L6: the same follow-up, but the seat runs on another session → resume
    /// the session of the task it follows.
    #[test]
    fn l6_a_follow_up_whose_session_moved_resumes_it() {
        let mut facts = lane_facts();
        facts.followup_of = Some("T-7".into());
        facts.earlier_seat = Some("p:heat".into());
        facts.earlier_cli = Some("codex".into());
        facts.earlier_session = Some("session-old".into());
        facts.current_session = Some("session-a".into());

        assert_eq!(choose(&facts), Action::Resume("session-old".into()));
    }

    /// L7 (T-481, the user's decision): a lane keeps its conversation from one
    /// task to the next.
    #[test]
    fn l7_a_second_task_on_a_lane_keeps_its_conversation() {
        let facts = lane_facts();
        assert_eq!(choose(&facts), Action::Keep);

        // A seat that never ran a round but holds a session keeps it: the
        // conversation the agent was onboarded with.
        let mut facts = facts.clone();
        facts.last_round_cli = None;
        assert_eq!(choose(&facts), Action::Keep);
        facts.current_session = None;
        assert_eq!(choose(&facts), Action::New);

        // A follow-up whose earlier attempt ran on another seat: its session
        // cannot be used, so the lane keeps its own conversation (T-481).
        let mut facts = lane_facts();
        facts.followup_of = Some("T-7".into());
        facts.earlier_seat = Some("p:other".into());
        facts.earlier_cli = Some("codex".into());
        facts.earlier_session = Some("session-a".into());
        assert_eq!(choose(&facts), Action::Keep);

        facts.earlier_seat = Some("p:heat".into());
        facts.earlier_session = None;
        assert_eq!(choose(&facts), Action::New);
        facts.agent_live = false;
        assert_eq!(choose(&facts), Action::Fresh);
    }

    /// L7 (T-481): the captain's `fresh:` mark says the task is unrelated, so
    /// the lane starts a new conversation even when it holds one.
    #[test]
    fn l7_a_task_marked_fresh_starts_a_new_conversation() {
        let mut facts = lane_facts();
        facts.fresh = true;
        assert_eq!(choose(&facts), Action::New);

        // A seat without a live agent starts its agent plainly: fresh.
        facts.agent_live = false;
        assert_eq!(choose(&facts), Action::Fresh);
    }

    /// L7 (T-481): the CLI that made the seat's conversation changed, so the
    /// round cannot continue it: a new conversation.
    #[test]
    fn l7_a_lane_whose_cli_changed_starts_a_new_conversation() {
        let mut facts = lane_facts();
        facts.current_cli = Some("pi".into());
        assert_eq!(choose(&facts), Action::New);

        // The same CLI as the seat's last round: the conversation stays.
        facts.last_round_cli = Some("pi".into());
        assert_eq!(choose(&facts), Action::Keep);
    }

    /// A second task of the lane `heat` and its first attempt, written
    /// straight into the store (T-481): the lane keeps its conversation.
    fn second_task(store: &mut Store, task: &str) {
        store
            .write(|tx| {
                tx.insert_task(&gear_store::TaskRow {
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                    project: "p".into(),
                    id: task.into(),
                    rank: 2,
                    state: gear_model::TaskState::Ready,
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
                tx.insert_attempt(&gear_store::AttemptRow {
                    project: "p".into(),
                    task: task.into(),
                    n: 1,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Delivered,
                    candidate: None,
                    report: None,
                    safe_point: None,
                    started: T0,
                    updated: T0,
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                })
            })
            .unwrap();
    }

    /// The round the lane ran before (T-481): T-1, on `cli`, in `session`.
    fn previous_round(store: &mut Store, cli: &str, session: &str) {
        store
            .write(|tx| {
                let key = gear_store::RoundKey {
                    project: "p".into(),
                    task: "T-1".into(),
                    attempt: 1,
                    role: "dev".into(),
                };
                tx.insert_round(&gear_store::NewRound {
                    key: key.clone(),
                    seat: "p:heat".into(),
                    generation: 1,
                    cli: cli.into(),
                    model: None,
                    start_at: T0,
                })?;
                tx.add_round_session(&key, session)
            })
            .unwrap();
    }

    /// A project whose lane model carries a context window, and a codex log
    /// that reports the given context (T-481: keep or compact).
    fn lane_window(store: &mut Store, context: i64) -> (tempfile::TempDir, String) {
        let text = r#"
[project]
id = "p"
herdr_session = "sess"
repo = "/repo"
[quota]
lanes = 1
temps = 1
[captain]
pane = "p:captain"
kind = "pi"
profile = "pi"
[[lanes]]
name = "heat"
duty = "test"
owns = []
kind = "codex"
profile = "codex"
models = [{ model = "test-model", context_window_k = 100 }]
[models]
lanes = [{ model = "test-model", context_window_k = 100 }]
"#;
        store
            .write(|tx| {
                let mut project = tx.get_project("p")?.unwrap();
                project.config_toml = text.into();
                tx.update_project(&project)?;
                tx.set_meta(&crate::model::model_meta_key("p:heat"), "test-model")
            })
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        std::fs::write(
            &path,
            format!(
                "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":{context}}},\"last_token_usage\":{{\"input_tokens\":{context},\"cache_write_input_tokens\":0}}}}}}}}\n"
            ),
        )
        .unwrap();
        let session = path.to_string_lossy().into_owned();
        (dir, session)
    }

    /// T-481: a second task on a lane, on the same CLI, keeps the lane's
    /// conversation — no `/new` is typed.
    #[test]
    fn a_second_task_on_a_lane_keeps_its_conversation() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        let (_dir, session) = lane_window(&mut store, 100);
        previous_round(&mut store, "codex", &session);
        second_task(&mut store, "T-2");
        store
            .write(|tx| tx.set_binding_session_ref("p:heat", 1, &session))
            .unwrap();

        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-2", 1, T0 + 10).unwrap(),
            Prep::Ready,
            "keep needs nothing from Herdr"
        );
        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-2", 1))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.session_action.as_deref(), Some("keep"));
        assert!(
            !herdr
                .calls
                .iter()
                .any(|call| matches!(call, gear_herdr::fake::Call::PaneType { text, .. } if text == "/new")),
            "a kept conversation is not restarted"
        );
    }

    /// T-481: a kept conversation whose context is large is compacted before
    /// the packet (§3.5).
    #[test]
    fn a_large_context_compacts_a_kept_conversation() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        let (_dir, session) = lane_window(&mut store, 60_000);
        previous_round(&mut store, "codex", &session);
        second_task(&mut store, "T-2");
        store
            .write(|tx| tx.set_binding_session_ref("p:heat", 1, &session))
            .unwrap();

        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-2", 1, T0 + 10).unwrap(),
            Prep::Wait,
            "the compaction runs first"
        );
        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-2", 1))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.session_action.as_deref(), Some("compact"));
        assert!(herdr
            .calls
            .iter()
            .any(|call| matches!(call, gear_herdr::fake::Call::PaneType { text, .. } if text == "/compact")));
    }

    /// T-481: a rework whose earlier work ran on another CLI starts a new
    /// conversation, is marked a new-session recovery, and its packet names
    /// the CLI and session of that earlier work.
    #[test]
    fn a_rework_on_another_cli_is_a_new_session_recovery() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        store
            .write(|tx| {
                tx.refresh_attempt_session("p", "T-1", 1, Some("session-x"), "pi")?;
                tx.insert_attempt(&gear_store::AttemptRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    n: 2,
                    seat: "p:heat".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: AttemptState::Delivered,
                    candidate: None,
                    report: None,
                    safe_point: None,
                    started: T0,
                    updated: T0,
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                })?;
                tx.insert_contract(&gear_store::ContractRow {
                    project: "p".into(),
                    task: "T-1".into(),
                    version: 1,
                    goal: "the goal".into(),
                    accept: "the acceptance".into(),
                    evidence_files: vec![],
                    evidence_due_min: None,
                    body: String::new(),
                    created: T0,
                    mechanical: None,
                })
            })
            .unwrap();

        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 2, T0 + 10).unwrap(),
            Prep::Wait,
            "a new conversation is started"
        );
        let attempt = store
            .read(|tx| tx.get_attempt("p", "T-1", 2))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.session_action.as_deref(), Some("new"));
        assert_eq!(
            store.read(|tx| tx.session_recovery("p", "T-1", 2)).unwrap(),
            Some(("pi".to_string(), "session-x".to_string())),
            "the round is marked a new-session recovery"
        );
        let packet = store
            .read(|tx| gear_app::plan::render_task_packet(tx, "p", "T-1"))
            .unwrap();
        assert!(
            packet.contains(
                "Earlier work on this task ran in pi session session-x; \
                 read it for reference if your CLI can."
            ),
            "{packet}"
        );
    }

    /// L1: a seat without a live agent has its agent started plainly, and the
    /// action becomes `fresh`.
    #[test]
    fn l1_a_seat_without_a_live_agent_starts_fresh() {
        let mut facts = lane_facts();
        facts.agent_live = false;
        assert_eq!(choose(&facts), Action::Fresh);

        // A rule that says `resume` keeps its resume args.
        let mut facts = facts;
        facts.attempt = 2;
        facts.role = Role::Rework;
        facts.earlier_seat = Some("p:heat".into());
        facts.earlier_cli = Some("codex".into());
        facts.earlier_session = Some("session-old".into());
        assert_eq!(choose(&facts), Action::Resume("session-old".into()));
    }

    /// V1: a re-review on the seat that judged the task before, on the same
    /// session → keep; on another session → resume it.
    #[test]
    fn v1_a_re_review_keeps_or_resumes_the_session_of_the_earlier_round() {
        let mut facts = Facts {
            seat: "p:review-1".into(),
            seat_state: SeatState::Standby,
            role: Role::Review,
            attempt: 1,
            followup_of: None,
            fresh: false,
            last_round_cli: None,
            earlier_seat: Some("p:review-1".into()),
            earlier_cli: Some("codex".into()),
            earlier_session: Some("session-r".into()),
            current_session: Some("session-r".into()),
            current_cli: Some("codex".into()),
            agent_live: true,
            open_round_session: None,
            sessions_elsewhere: Vec::new(),
        };
        assert_eq!(choose(&facts), Action::Keep);

        facts.agent_live = false;
        assert_eq!(choose(&facts), Action::Resume("session-r".into()));
        facts.agent_live = true;
        facts.current_session = Some("session-other".into());
        assert_eq!(choose(&facts), Action::Resume("session-r".into()));
    }

    /// V2: a review of another task (or on another seat) → a new conversation.
    #[test]
    fn v2_a_review_of_another_task_starts_a_new_session() {
        let mut facts = Facts {
            seat: "p:review-2".into(),
            seat_state: SeatState::Standby,
            role: Role::Review,
            attempt: 1,
            followup_of: None,
            fresh: false,
            last_round_cli: None,
            earlier_seat: None,
            earlier_cli: None,
            earlier_session: None,
            current_session: Some("session-r".into()),
            current_cli: Some("codex".into()),
            agent_live: true,
            open_round_session: None,
            sessions_elsewhere: Vec::new(),
        };
        assert_eq!(choose(&facts), Action::New);

        // The earlier round of this task ran on another seat.
        facts.earlier_seat = Some("p:review-1".into());
        facts.earlier_cli = Some("codex".into());
        facts.earlier_session = Some("session-r".into());
        assert_eq!(choose(&facts), Action::New);
    }

    /// S1: the agent died while its round was open → the round resumes its
    /// session, in the same round.
    #[test]
    fn s1_a_dead_agent_in_an_open_round_resumes_the_round_session() {
        let mut facts = lane_facts();
        facts.open_round_session = Some("session-a".into());
        facts.agent_live = false;
        assert_eq!(choose(&facts), Action::Resume("session-a".into()));

        // The agent was restarted: it runs on another session now.
        let mut facts = lane_facts();
        facts.open_round_session = Some("session-old".into());
        facts.current_session = Some("session-new".into());
        assert_eq!(choose(&facts), Action::Resume("session-old".into()));

        // The round goes on: the agent is alive on the round's session.
        let mut facts = lane_facts();
        facts.open_round_session = Some("session-a".into());
        assert_ne!(choose(&facts), Action::Resume(String::new()));
    }

    /// S3: a review round whose earlier session another pane's live agent
    /// holds starts a new conversation; the same round without such an agent
    /// resumes it.
    #[test]
    fn s3_a_review_of_a_session_held_elsewhere_starts_fresh() {
        let mut facts = Facts {
            seat: "p:review-1".into(),
            seat_state: SeatState::Standby,
            role: Role::Review,
            attempt: 1,
            followup_of: None,
            fresh: false,
            last_round_cli: None,
            earlier_seat: Some("p:review-1".into()),
            earlier_cli: Some("codex".into()),
            earlier_session: Some("session-r".into()),
            current_session: Some("session-other".into()),
            current_cli: Some("codex".into()),
            agent_live: true,
            open_round_session: None,
            sessions_elsewhere: Vec::new(),
        };
        assert_eq!(choose(&facts), Action::Resume("session-r".into()));

        facts.sessions_elsewhere = vec!["session-r".into()];
        assert_eq!(
            choose(&facts),
            Action::Fresh,
            "another pane's agent holds it"
        );

        // Another session held elsewhere is not this round's concern.
        facts.sessions_elsewhere = vec!["session-z".into()];
        assert_eq!(choose(&facts), Action::Resume("session-r".into()));
    }

    /// S3: an S1 resume of a session another pane's live agent holds starts a
    /// new conversation (the original symptom: the seat sat locked).
    #[test]
    fn s3_an_s1_resume_of_a_session_held_elsewhere_starts_fresh() {
        // The agent of the open round died, and another pane's live agent runs
        // the round's session.
        let mut facts = lane_facts();
        facts.open_round_session = Some("session-a".into());
        facts.agent_live = false;
        facts.sessions_elsewhere = vec!["session-a".into()];
        assert_eq!(choose(&facts), Action::Fresh);

        // The agent was restarted on another session, and the round's session
        // is held elsewhere.
        let mut facts = lane_facts();
        facts.open_round_session = Some("session-old".into());
        facts.current_session = Some("session-new".into());
        facts.sessions_elsewhere = vec!["session-old".into()];
        assert_eq!(choose(&facts), Action::Fresh);

        // With no such holder, S1 resumes as it did.
        facts.sessions_elsewhere = Vec::new();
        assert_eq!(choose(&facts), Action::Resume("session-old".into()));
    }

    /// F1 of the T-423 review (S3): the recovery of an open round calls `s1`
    /// directly, so the guard holds there too — a lane round whose session
    /// another pane's live agent holds starts a new conversation.
    #[test]
    fn s3_an_open_lane_round_held_elsewhere_is_not_resumed() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        let key = gear_store::RoundKey {
            project: "p".into(),
            task: "T-1".into(),
            attempt: 1,
            role: "dev".into(),
        };
        store
            .write(|tx| {
                tx.insert_round(&gear_store::NewRound {
                    key: key.clone(),
                    seat: seat.id.clone(),
                    generation: 1,
                    cli: "codex".into(),
                    model: None,
                    start_at: T0,
                })?;
                tx.add_round_session(&key, "round-session")?;
                // The seat was restarted on another session: S1 would resume
                // the round's.
                tx.set_binding_session_ref(&seat.id, 1, "replacement")
            })
            .unwrap();
        herdr.exit_agent("w1:p1");
        // Another pane's live agent runs the round's session.
        herdr.add_agent("w9:p1", "codex", gear_herdr::AgentStatus::Idle);
        herdr.set_agent_session("w9:p1", "round-session");

        assert_eq!(
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 10).unwrap(),
            Prep::Ready,
            "the seat starts a new conversation"
        );

        let state = store
            .read(|tx| tx.get_meta("engine.session_step.p:heat"))
            .unwrap()
            .unwrap();
        let state: serde_json::Value = serde_json::from_str(&state).unwrap();
        assert_eq!(
            state["action"], "fresh",
            "S1 does not resume a held session: {state}"
        );
        assert!(
            !herdr.calls.iter().any(|call| matches!(call, gear_herdr::fake::Call::AgentStart { args, .. } if args.contains(&"round-session".to_string()))),
            "the held session is not started: {:?}",
            herdr.calls
        );
    }

    /// F1 of the T-423 review (S3): an open **review** round in the same
    /// recovery starts a new conversation too.
    #[test]
    fn s3_an_open_review_round_held_elsewhere_is_not_resumed() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        let key = gear_store::RoundKey {
            project: "p".into(),
            task: "T-1".into(),
            attempt: 1,
            role: "review".into(),
        };
        store
            .write(|tx| {
                tx.insert_round(&gear_store::NewRound {
                    key: key.clone(),
                    seat: seat.id.clone(),
                    generation: seat.generation,
                    cli: "codex".into(),
                    model: None,
                    start_at: T0,
                })?;
                tx.add_round_session(&key, "review-held")?;
                tx.set_binding_session_ref(&seat.id, seat.generation, "review-other")
            })
            .unwrap();
        herdr.exit_agent("w2:p2");
        herdr.add_agent("w9:p1", "codex", gear_herdr::AgentStatus::Idle);
        herdr.set_agent_session("w9:p1", "review-held");

        assert_eq!(
            prepare_review(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 10).unwrap(),
            Prep::Ready,
            "the review starts a new conversation"
        );
        let action = store
            .read(|tx| tx.get_meta(&review_action_key("p", "T-1", 1)))
            .unwrap()
            .unwrap();
        let action: serde_json::Value = serde_json::from_str(&action).unwrap();
        assert_eq!(
            action["action"], "fresh",
            "a held review session is not resumed: {action}"
        );
    }

    /// S3: both facts builders read the sessions of the other panes' live
    /// agents from Herdr, never the seat's own.
    #[test]
    fn s3_the_facts_name_the_sessions_the_other_panes_hold() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w3:p3", "codex", gear_herdr::AgentStatus::Idle);
        herdr.add_agent("w4:p4", "codex", gear_herdr::AgentStatus::Idle);
        herdr.set_agent_session("w1:p1", "lane-own");
        herdr.set_agent_session("w2:p2", "review-own");
        herdr.set_agent_session("w3:p3", "held-a");
        herdr.set_agent_session("w4:p4", "held-b");

        let lane = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        let facts = super::lane_facts(&mut store, &mut herdr, "p", &lane, "T-1", 1).unwrap();
        assert_eq!(
            facts.sessions_elsewhere,
            vec!["review-own".to_string(), "held-a".into(), "held-b".into()]
        );

        let review = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();
        let facts = super::review_facts(&mut store, &mut herdr, "p", &review, "T-1", 1).unwrap();
        assert_eq!(
            facts.sessions_elsewhere,
            vec!["lane-own".to_string(), "held-a".into(), "held-b".into()]
        );
    }

    /// The round row is created once: two calls over the same round make one
    /// row, and the action is the same both times.
    #[test]
    fn the_round_row_is_created_once_over_two_calls() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();

        let first = prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 10).unwrap();
        let second =
            prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 12).unwrap();

        assert_eq!(first, Prep::Wait, "the seat has no session yet: a new one");
        assert_eq!(second, Prep::Wait, "the round goes on with its action");
        let rounds = store.read(|tx| tx.rounds_of_task("p", "T-1")).unwrap();
        assert_eq!(rounds.len(), 1, "one round row: {rounds:?}");
        assert_eq!(rounds[0].role, "dev");
        assert_eq!(rounds[0].seat, "p:heat");
        let action = store
            .read(|tx| tx.get_attempt("p", "T-1", 1))
            .unwrap()
            .unwrap()
            .session_action;
        assert_eq!(action.as_deref(), Some("new"), "the action is recorded");
    }

    /// A rework's round row carries the role `rework`.
    #[test]
    fn a_rework_round_is_a_rework() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w1:p1", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
        store
            .write(|tx| {
                // The first attempt is handed in; the rework starts.
                let mut attempt = tx.get_attempt("p", "T-1", 1)?.unwrap();
                attempt.state = AttemptState::Submitted;
                attempt.candidate = Some("abc1234".into());
                tx.update_attempt(&attempt)?;
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0)
            })
            .unwrap();

        prepare_lane(&mut store, &mut herdr, &cfg(), &seat, "T-1", 2, T0 + 10).unwrap();

        let rounds = store.read(|tx| tx.rounds_of_task("p", "T-1")).unwrap();
        assert_eq!(rounds.len(), 1, "{rounds:?}");
        assert_eq!(rounds[0].role, "rework", "the role of the row");
        assert_eq!(rounds[0].attempt, 2);
    }

    /// A review round: its action is recorded, and the round row is a review.
    #[test]
    fn a_review_round_is_recorded_on_its_own_key() {
        let mut store = world();
        let mut herdr = FakeHerdr::new();
        herdr.add_agent("w2:p2", "codex", gear_herdr::AgentStatus::Idle);
        let seat = store.read(|tx| tx.get_seat("p:review-1")).unwrap().unwrap();

        let prep =
            prepare_review(&mut store, &mut herdr, &cfg(), &seat, "T-1", 1, T0 + 10).unwrap();

        assert_eq!(prep, Prep::Wait, "a review of a new task starts a session");
        let rounds = store.read(|tx| tx.rounds_of_task("p", "T-1")).unwrap();
        assert_eq!(rounds.len(), 1, "{rounds:?}");
        assert_eq!(rounds[0].role, "review");
        let action = store
            .read(|tx| tx.get_meta(&review_action_key("p", "T-1", 1)))
            .unwrap();
        let action: serde_json::Value = serde_json::from_str(action.as_deref().unwrap()).unwrap();
        assert_eq!(action["action"], "new", "the action is recorded");
    }

    /// An engine that knows the codex profile.
    fn cfg() -> EngineCfg {
        let mut cfg = EngineCfg {
            db_path: crate::testtmp::temp("gear-engine-tests")
                .join("gear.db")
                .to_string_lossy()
                .into_owned(),
            ..Default::default()
        };
        cfg.profiles
            .insert("codex".to_string(), gear_herdr::builtin("codex").unwrap());
        cfg
    }

    /// A project with a lane, a reviewer and a task whose attempt is handed
    /// in.
    fn world() -> Store {
        let mut store = Store::open_in_memory().unwrap();
        store
            .write(|tx| {
                tx.insert_project(&gear_store::ProjectRow {
                    id: "p".into(),
                    herdr_session: "sess".into(),
                    config_toml: String::new(),
                    config_version: 1,
                    quota_lanes: 1,
                    quota_temps: 2,
                    quota_includes_captain: false,
                    plan_version: 0,
                    created: T0,
                })?;
                testing::seed_active_seat(
                    tx,
                    "p",
                    "heat",
                    gear_model::SeatRole::Lane,
                    "w1:p1",
                    "codex",
                    T0,
                )?;
                testing::seed_temp_seat(tx, "p", "review-1", "T-1", "w2:p2", "codex", T0)?;
                tx.insert_task(&gear_store::TaskRow {
                    repo: None,
                    base: None,
                    gate: None,
                    rework_estimate_min: None,
                    project: "p".into(),
                    id: "T-1".into(),
                    rank: 1,
                    state: gear_model::TaskState::Ready,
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
                gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T0)?;
                Ok(())
            })
            .unwrap();
        store
    }
}
