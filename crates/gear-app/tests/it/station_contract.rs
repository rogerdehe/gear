//! T-49: persisted stations from shared voyage facts, closed by plan decisions.
use gear_app::identity::Fingerprint;
use gear_app::{draft, home, mail, plan, station, Env};
use gear_model::{AttemptState, ErrorCode, GearCtx, MsgKind, MsgState, SeatRole, TaskState};
use gear_store::{testing, AttemptRow, AttemptStep, MessageRow, NewMessage, Store, VoyageIssueRow};

const T0: i64 = 1_800_000_000;
const PANE: &str = "w1:p1";

fn captain() -> (Env, Fingerprint) {
    (
        Env {
            ctx: Some(GearCtx {
                project: "p".into(),
                seat: "captain".into(),
                generation: 1,
            }),
            pane_id: Some(PANE.into()),
            admin: false,
        },
        Fingerprint {
            pane_id: PANE.into(),
            kind: Some("codex".into()),
            session_ref: None,
        },
    )
}

fn apply(
    store: &mut Store,
    decisions: &str,
    rid: &str,
    now: i64,
) -> gear_model::GearResult<plan::ApplyResult> {
    let base = store.read(|tx| tx.plan_version("p")).unwrap();
    let text = format!("<!-- gear-plan project=p base={base} -->\n# Decisions\n{decisions}\n");
    let parsed = draft::parse(&text).unwrap();
    let (env, fp) = captain();
    plan::apply(store, &env, Some(&fp), None, &parsed, &text, rid, now)
}

fn seed(store: &mut Store, eta: &str, count: usize) {
    store
        .write(|tx| {
            testing::seed_project(tx, "p", "sess", T0)?;
            testing::seed_active_seat(tx, "p", "captain", SeatRole::Captain, PANE, "codex", T0)?;
            testing::seed_active_seat(tx, "p", "heat", SeatRole::Lane, "w1:p2", "opencode", T0)?;
            Ok(())
        })
        .unwrap();
    let mut text = format!("<!-- gear-plan project=p base=0 -->\n# Milestone M2: course\ndone: ship it\nbar: stable\neta: {eta}\ndepart: now\n# Queue\n");
    for n in 1..=count {
        let estimate = match n {
            4 => 30,
            5 => 60,
            _ => 10,
        };
        text.push_str(&format!("## NEW [must] lane=heat milestone=M2\ngoal: task {n}\naccept: works\nestimate: {estimate}\ndeps: -\n"));
    }
    let (env, fp) = captain();
    // T-461: the first departure is the user's too.
    let mut draft = draft::parse(&text).unwrap();
    draft.confirmed = true;
    draft.decisions.push(
        "2026-10-27 10:05 confirmed: milestone M2 departs | why: the user said depart".to_string(),
    );
    plan::apply(store, &env, Some(&fp), None, &draft, &text, "seed", T0).unwrap();
}

fn world(eta: &str, count: usize) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    seed(&mut store, eta, count);
    store
}

fn finish(store: &mut Store, n: i64) {
    finish_with(store, n, true);
}

fn finish_with(store: &mut Store, n: i64, merged: bool) {
    store
        .write(|tx| {
            let id = format!("T-{n}");
            let mut task = tx.get_task("p", &id)?.unwrap();
            task.state = TaskState::Done;
            tx.update_task(&task)?;
            tx.insert_attempt(&AttemptRow {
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
                candidate: None,
                report: None,
                safe_point: None,
                started: T0 + (n - 1) * 1200,
                updated: T0 + n * 1200,
            })?;
            tx.set_attempt_time("p", &id, 1, AttemptStep::Started, T0 + (n - 1) * 1200)?;
            tx.set_attempt_time("p", &id, 1, AttemptStep::Settled, T0 + n * 1200)?;
            if merged {
                tx.set_attempt_time("p", &id, 1, AttemptStep::Merged, T0 + n * 1200)?;
            }
            Ok(())
        })
        .unwrap();
}

fn check(store: &mut Store, seconds: i64) -> Vec<String> {
    store
        .write(|tx| station::checkpoints(tx, "p", T0 + seconds))
        .unwrap()
}

fn item(store: &mut Store, id: &str) -> MessageRow {
    store.read(|tx| tx.get_message("p", id)).unwrap().unwrap()
}

/// The same apply, confirmed by the user (T-461): the draft carries the flag
/// and a `confirmed:` line.
fn apply_confirmed(
    store: &mut Store,
    decisions: &str,
    rid: &str,
    now: i64,
) -> gear_model::GearResult<plan::ApplyResult> {
    let base = store.read(|tx| tx.plan_version("p")).unwrap();
    let text = format!(
        "<!-- gear-plan project=p base={base} -->\n# Decisions\n{decisions}\n- 2026-10-27 10:05 confirmed: the goal clause is met | why: the user said land\n"
    );
    let mut parsed = draft::parse(&text).unwrap();
    parsed.confirmed = true;
    let (env, fp) = captain();
    plan::apply(store, &env, Some(&fp), None, &parsed, &text, rid, now)
}

/// A labeled GitHub issue of voyage M2, as the label scan records it (T-645).
fn labeled_issue(store: &mut Store, number: i64, labeled: i64) {
    store
        .write(|tx| {
            tx.upsert_voyage_issue(&VoyageIssueRow {
                project: "p".into(),
                number,
                milestone: "M2".into(),
                title: format!("issue {number}"),
                body_hash: "hash".into(),
                labeled,
                first_seen: T0,
                last_seen: T0,
            })
        })
        .unwrap();
}

/// The issue's intake item in `state` (T-648: a resolved one defers it).
fn intake_item(store: &mut Store, number: i64, state: MsgState) {
    store
        .write(|tx| {
            tx.insert_message(&NewMessage {
                meta: None,
                project: "p".into(),
                thread: format!("intake:M2:#{number}"),
                task: None,
                attempt: None,
                sender: "engine".into(),
                sender_gen: 0,
                recipient: "p:captain".into(),
                kind: MsgKind::System,
                urgent: false,
                body: "the issue".into(),
                reply_to: None,
                needs_ack: false,
                state,
                created: T0,
            })
        })
        .unwrap();
}

#[test]
fn eta_quarters_ring_once_and_a_newer_station_supersedes_the_one_before() {
    let mut store = world("4h", 5);
    assert!(check(&mut store, 3599).is_empty());
    let first = check(&mut store, 3600);
    assert_eq!(first.len(), 1);
    let message = item(&mut store, &first[0]);
    assert!(message.body.contains("25% eta"), "{}", message.body);
    // The goal, the station line, and the reminder that a station never
    // stops the voyage.
    assert_eq!(message.body.lines().count(), 3);
    assert!(message.body.contains("A station never stops the voyage"));
    // T-336: the voyage's goal line first, the text of today second.
    assert_eq!(message.body.lines().next(), Some("Your goal, voyage M2: done: ship it · bar: stable · 5 tasks left in the voyage. Judge every decision against it."), "{}", message.body);
    assert!(
        message
            .body
            .lines()
            .nth(1)
            .unwrap()
            .starts_with("Station M2 ["),
        "{}",
        message.body
    );
    assert_eq!(message.state, MsgState::Open);
    assert!(check(&mut store, 3601).is_empty());
    assert!(check(&mut store, 7199).is_empty());
    let second = check(&mut store, 7200);
    assert_eq!(second.len(), 1);
    assert!(item(&mut store, &second[0]).body.contains("50% eta"));
    let third = check(&mut store, 10800);
    assert_eq!(third.len(), 1);
    assert!(item(&mut store, &third[0]).body.contains("75% eta"));
    // The course station (row B10) rings every 60 min of voyage time.
    let fourth = check(&mut store, 14400);
    assert_eq!(fourth.len(), 1);
    assert!(item(&mut store, &fourth[0]).body.contains("240 min"));
    // T-568: a newer station resolves the one before it, and never rewrites its
    // snapshot: the earlier body is exactly what it was.
    let earlier = item(&mut store, &first[0]);
    assert_eq!(earlier.body, message.body, "the snapshot is not rewritten");
    assert_eq!(earlier.state, MsgState::Resolved);
    assert_eq!(
        earlier.result.as_deref(),
        Some(format!("superseded by {}", second[0]).as_str()),
        "the station right after it is the one that replaced it"
    );
}

/// T-568: three station items on one thread leave one open — the newest.
#[test]
fn three_stations_on_one_thread_leave_only_the_newest_open() {
    let mut store = world("8h", 5);
    let first = check(&mut store, 3600).remove(0);
    let second = check(&mut store, 7200).remove(0);
    let third = check(&mut store, 10800).remove(0);

    let thread = store
        .read(|tx| Ok(tx.thread_messages("p", "station:M2")?))
        .unwrap();
    assert_eq!(thread.len(), 3, "{thread:?}");
    let open: Vec<&MessageRow> = thread
        .iter()
        .filter(|item| item.state == MsgState::Open)
        .collect();
    assert_eq!(open.len(), 1, "{thread:?}");
    assert_eq!(open[0].id, third, "the newest is the one left open");
    assert!(
        open[0]
            .body
            .lines()
            .nth(1)
            .unwrap()
            .starts_with("Station M2 ["),
        "{}",
        open[0].body
    );
    // The other two say why they closed, and keep their snapshots.
    for (id, by) in [(&first, &second), (&second, &third)] {
        let closed = item(&mut store, id);
        assert_eq!(closed.state, MsgState::Resolved, "{closed:?}");
        assert_eq!(
            closed.result.as_deref(),
            Some(format!("superseded by {by}").as_str())
        );
        assert!(closed
            .body
            .lines()
            .nth(1)
            .unwrap()
            .starts_with("Station M2 ["));
    }
}

#[test]
fn three_done_uses_exactly_the_shared_pace_projection_and_slowest_lane() {
    let mut store = world("8h", 5);
    for n in 1..=3 {
        finish(&mut store, n);
    }
    let ids = check(&mut store, 3600);
    assert_eq!(ids.len(), 1);
    let message = item(&mut store, &ids[0]);
    let report = store
        .read(|tx| gear_board::voyage::reports(tx, "p", T0 + 3600))
        .unwrap()
        .remove(0);
    assert_eq!(report.pace(), Some(2.0));
    assert_eq!(report.remaining_estimate_min, Some(90));
    assert_eq!(report.projected_min, Some(60 + 90 * 2));
    assert_eq!(message.body, format!("Your goal, voyage M2: done: ship it · bar: stable · 2 tasks left in the voyage. Judge every decision against it.\nStation M2 [60 min, 3 done] · elapsed 60m / eta 8h · time left 420m · pace 2.00x · projected finish 240m from departure · tasks left 2 (90m) · lanes heat 180m · slowest lane heat 180m\nA station never stops the voyage: keep every lane working; what only the user can do waits for the landing."));
    assert!(check(&mut store, 3601).is_empty());
    let (env, fp) = captain();
    let page = home::build(&mut store, &env, Some(&fp), T0 + 3601).unwrap();
    assert!(page
        .text
        .contains("next: gear plan apply gear/voyages/M2/plan.md"));
    assert!(page.text.contains(&format!(
        "station {}: keep course|time-box|cut|move",
        ids[0]
    )));
}

#[test]
fn simultaneous_and_missed_checkpoints_coalesce_into_one_line() {
    let mut store = world("4h", 8);
    for n in 1..=6 {
        finish(&mut store, n);
    }
    let ids = check(&mut store, 10801);
    assert_eq!(ids.len(), 1);
    let message = item(&mut store, &ids[0]);
    assert!(
        message.body.contains("25% eta, 50% eta, 75% eta, 3–6 done"),
        "{}",
        message.body
    );
    assert_eq!(message.body.lines().count(), 3);
    assert!(
        message
            .body
            .lines()
            .next()
            .unwrap()
            .starts_with("Your goal, voyage M2: "),
        "{}",
        message.body
    );
    assert!(check(&mut store, 10802).is_empty());
}

#[test]
fn each_third_completion_is_a_station_including_the_final_task() {
    let mut store = world("8h", 6);
    assert!(check(&mut store, 0).is_empty()); // watch it while it is active
    for n in 1..=3 {
        finish(&mut store, n);
    }
    assert_eq!(check(&mut store, 3600).len(), 1);
    for n in 4..=6 {
        finish(&mut store, n);
    }
    let ids = check(&mut store, 7200);
    // The final station, and (L-78) the urgent "ready to land" item.
    assert_eq!(ids.len(), 2, "{ids:?}");
    let bodies: Vec<String> = ids.iter().map(|id| item(&mut store, id).body).collect();
    assert!(bodies.iter().any(|b| b.contains("[6 done]")), "{bodies:?}");
    let land = ids
        .iter()
        .find(|id| item(&mut store, id).body.contains("ready to land"))
        .unwrap()
        .clone();
    assert!(item(&mut store, &land).urgent);
    // T-171: the landing item points at the three steps of the landing
    // (design §7.5): the report first, the user before the lanes.
    let land_body = item(&mut store, &land).body.clone();
    // T-336: the goal line first, the landing text second.
    assert!(
        land_body.starts_with("Your goal, voyage M2: done: ship it · bar: stable · "),
        "{land_body}"
    );
    assert!(
        land_body
            .lines()
            .nth(1)
            .unwrap()
            .starts_with("Voyage M2 is ready to land: all 6 tasks are done and merged"),
        "{land_body}"
    );
    assert!(
        land_body.contains("Run `gear report voyage`"),
        "{land_body}"
    );
    assert!(
        land_body.contains("Review it with the user first"),
        "{land_body}"
    );
    assert!(
        land_body.contains("It retires every lane and releases every reviewer"),
        "{land_body}"
    );
    assert!(land_body.contains("station <id>: land"), "{land_body}");
    apply(
        &mut store,
        &format!("- done (1): met | evidence: all 6 tasks merged\n- station {land}: land"),
        "land",
        T0 + 7300,
    )
    .unwrap();
    assert_eq!(item(&mut store, &land).state, MsgState::Resolved);
    assert!(
        check(&mut store, 14400).is_empty(),
        "landed voyages do not keep producing time stations"
    );
    let mut historical = world("8h", 3);
    for n in 1..=3 {
        finish(&mut historical, n);
    }
    assert!(
        check(&mut historical, 20000).is_empty(),
        "no retroactive spam for old finished voyages"
    );
}

fn reply(
    store: &mut Store,
    ids: Vec<String>,
    mode: mail::ReplyMode,
    rid: &str,
) -> gear_model::GearResult<mail::ReplyResult> {
    let (env, fp) = captain();
    mail::reply(
        store,
        &env,
        Some(&fp),
        &mail::ReplyArgs {
            ids,
            mode,
            text: "keep course".into(),
            wait_on: None,
            wait_until: Some(T0 + 10000),
            downgrade: false,
            false_alarm: false,
            request_id: rid.into(),
        },
        T0 + 3601,
    )
}

#[test]
fn only_a_plan_decision_naming_the_item_can_close_it() {
    let mut store = world("4h", 5);
    let id = check(&mut store, 3600).remove(0);
    // T-542: a resolve is still refused on a station item; a wait is not.
    let error = reply(
        &mut store,
        vec![id.clone()],
        mail::ReplyMode::Resolve,
        "resolve",
    )
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::BadFormat);
    assert!(error.detail.contains("# Decisions"));
    assert_eq!(item(&mut store, &id).state, MsgState::Open);
    reply(&mut store, vec![id.clone()], mail::ReplyMode::Note, "note").unwrap();
    assert_eq!(item(&mut store, &id).state, MsgState::Open);
    apply(&mut store, "- keep course", "unrelated", T0 + 3602).unwrap();
    assert_eq!(item(&mut store, &id).state, MsgState::Open);
    let second = check(&mut store, 7200).remove(0);
    // T-568: the newer station resolved the older one, saying so.
    assert_eq!(
        item(&mut store, &id).result.as_deref(),
        Some(format!("superseded by {second}").as_str())
    );
    // A decision names the item that is still open: the newest station.
    let decision = format!("- station {second}: time-box keep only the core");
    apply(&mut store, &decision, "decision", T0 + 7201).unwrap();
    let message = item(&mut store, &second);
    assert_eq!(message.state, MsgState::Resolved);
    assert_eq!(
        message.result.as_deref(),
        Some(decision.trim_start_matches("- "))
    );
    assert_eq!(message.resolved, Some(T0 + 7201));
    let third = check(&mut store, 10800).remove(0);
    assert_eq!(
        item(&mut store, &third).state,
        MsgState::Open,
        "names exactly one item"
    );
    apply(&mut store, &decision, "retained-decision", T0 + 7202).unwrap();
    assert_eq!(
        item(&mut store, &second),
        message,
        "retaining a decision in later plans is safe"
    );
}

#[test]
fn invalid_station_decisions_and_mixed_replies_are_atomic() {
    let mut store = world("4h", 5);
    let id = check(&mut store, 3600).remove(0);
    let base = store.read(|tx| tx.plan_version("p")).unwrap();
    for (text, rid) in [
        (format!("- station {id}: done"), "bad-action"),
        (
            format!("- station {id}: keep course\n- station M-999: cut"),
            "bad-id",
        ),
        (format!("- station {id}: cutting"), "bad-prefix"),
    ] {
        assert_eq!(
            apply(&mut store, &text, rid, T0 + 3601).unwrap_err().code,
            ErrorCode::BadFormat
        );
        assert_eq!(store.read(|tx| tx.plan_version("p")).unwrap(), base);
        assert_eq!(item(&mut store, &id).state, MsgState::Open);
    }
    let ordinary = store
        .write(|tx| {
            Ok(tx
                .insert_message(&NewMessage {
                    meta: None,
                    project: "p".into(),
                    thread: "ordinary".into(),
                    task: None,
                    attempt: None,
                    sender: "p:heat".into(),
                    sender_gen: 1,
                    recipient: "p:captain".into(),
                    kind: MsgKind::Question,
                    urgent: false,
                    body: "question".into(),
                    reply_to: None,
                    needs_ack: false,
                    state: MsgState::Open,
                    created: T0 + 3600,
                })?
                .id)
        })
        .unwrap();
    assert!(reply(
        &mut store,
        vec![ordinary.clone(), id],
        mail::ReplyMode::Resolve,
        "mixed"
    )
    .is_err());
    assert_eq!(item(&mut store, &ordinary).state, MsgState::Open);
    assert!(apply(
        &mut store,
        &format!("- station {ordinary}: cut"),
        "not-station",
        T0 + 3601
    )
    .is_err());
}

#[test]
fn unknown_eta_keeps_task_stations_and_unknown_measurements_honest() {
    // T-387: `apply` refuses a prose eta, so the seed is a duration and the
    // prose is written the way a row older than T-387 carries it.
    let mut store = world("4h", 5);
    store
        .write(|tx| {
            let mut voyage = tx.get_voyage("p", "M2")?.unwrap();
            voyage.eta = Some("soon".into());
            tx.upsert_voyage(&voyage)
        })
        .unwrap();
    // An unknown eta rings no eta station; the course station (row B10) does
    // not need one: the voyage time is known.
    let ids = check(&mut store, 3600);
    assert_eq!(ids.len(), 1);
    assert!(
        !item(&mut store, &ids[0]).body.contains("% eta"),
        "{}",
        item(&mut store, &ids[0]).body
    );
    // Legacy completions may have no attempt timestamps.
    store
        .write(|tx| {
            for n in 1..=3 {
                let mut task = tx.get_task("p", &format!("T-{n}"))?.unwrap();
                task.state = TaskState::Done;
                tx.update_task(&task)?;
            }
            Ok(())
        })
        .unwrap();
    let ids = check(&mut store, 3601);
    assert_eq!(ids.len(), 1);
    let body = item(&mut store, &ids[0]).body;
    assert!(body.contains("pace - · projected finish -"), "{body}");
    assert!(body.contains("3 done"));
}

/// Design §10.7 row B10: besides the 25/50/75% stations, a course station
/// every 60 min of voyage time. Its text gives elapsed / eta, the time left,
/// the per-lane projection and the lane that sets it, and the tasks left; it
/// is urgent when the projected finish is past the eta; it is answered in
/// `# Decisions` like any station.
#[test]
fn a_course_station_every_hour_answers_like_any_station() {
    let mut store = world("12h", 5);
    for n in 1..=2 {
        finish(&mut store, n);
    }
    assert!(
        check(&mut store, 3599).is_empty(),
        "no station before the first hour"
    );
    let first = check(&mut store, 3600);
    assert_eq!(first.len(), 1, "one station at 60 min");
    let message = item(&mut store, &first[0]);
    let body = message.body.clone();
    assert!(body.contains("60 min"), "{body}");
    assert!(body.contains("elapsed 60m / eta 12h"), "{body}");
    assert!(body.contains("time left 660m"), "{body}");
    assert!(body.contains("lanes heat 200m"), "{body}");
    assert!(body.contains("slowest lane heat 200m"), "{body}");
    assert!(body.contains("tasks left 3 (100m)"), "{body}");
    assert!(
        !message.urgent,
        "the projection (240m) is inside the eta (12h)"
    );
    assert!(check(&mut store, 3601).is_empty(), "one station per hour");
    let second = check(&mut store, 7200);
    assert_eq!(second.len(), 1, "one station at 120 min");
    assert!(item(&mut store, &second[0]).body.contains("120 min"));
    // Answered in `# Decisions` like any station.
    let decision = format!("- station {}: time-box keep the core", first[0]);
    apply(&mut store, &decision, "course", T0 + 7201).unwrap();
    assert_eq!(item(&mut store, &first[0]).state, MsgState::Resolved);
    assert_eq!(
        item(&mut store, &second[0]).state,
        MsgState::Open,
        "names exactly one item"
    );
}

#[test]
fn a_course_station_is_urgent_when_the_projection_is_past_the_eta() {
    let mut store = world("1h", 5);
    for n in 1..=3 {
        finish(&mut store, n);
    }
    let ids = check(&mut store, 3600);
    assert_eq!(ids.len(), 1);
    let message = item(&mut store, &ids[0]);
    assert!(
        message
            .body
            .contains("projected finish 240m from departure"),
        "{}",
        message.body
    );
    assert!(
        message.urgent,
        "the projected finish (240m) is past the eta (1h)"
    );
}

/// T-414: the eta markers do not stop at 75%. A voyage still sailing past its
/// eta keeps getting one station per crossed quarter, each naming the quarter
/// and how far past the eta the voyage is.
#[test]
fn a_voyage_past_its_eta_keeps_getting_quarter_stations() {
    let mut store = world("8h", 5);
    let at_eta = check(&mut store, 9 * 3600);
    assert_eq!(at_eta.len(), 1, "{at_eta:?}");
    let message = item(&mut store, &at_eta[0]);
    assert!(message.body.contains("100% eta"), "{}", message.body);
    assert!(message.urgent, "a crossed 100% quarter is urgent");
    assert!(
        check(&mut store, 9 * 3600).is_empty(),
        "one station per quarter"
    );
    assert!(
        check(&mut store, 9 * 3600 + 1).is_empty(),
        "no second station for the same quarter"
    );
    let later = check(&mut store, 10 * 3600);
    assert_eq!(later.len(), 1, "{later:?}");
    let body = item(&mut store, &later[0]).body;
    assert!(body.contains("125% eta (past eta by 120 min)"), "{body}");
    assert!(
        item(&mut store, &later[0]).urgent,
        "a crossed 100%+ quarter is urgent"
    );
    assert!(body.contains("Past the eta: speed up (rebalance lanes, cut waiting, fix rework fast); the eta does not move."), "{body}");
    assert!(
        check(&mut store, 10 * 3600).is_empty(),
        "one station per quarter"
    );
}

#[test]
fn a_landed_voyage_gets_no_quarter_station() {
    let mut store = world("8h", 5);
    assert!(check(&mut store, 0).is_empty()); // watch it while it is active
    for n in 1..=5 {
        finish(&mut store, n);
    }
    let ids = check(&mut store, 10 * 3600);
    assert!(
        ids.iter()
            .any(|id| item(&mut store, id).body.contains("ready to land")),
        "{ids:?}"
    );
    for id in &ids {
        let body = item(&mut store, id).body;
        assert!(!body.contains("% eta"), "{body}");
    }
    assert!(check(&mut store, 11 * 3600).is_empty());
}

#[test]
fn the_first_three_quarters_are_unchanged() {
    let mut store = world("4h", 5);
    for (seconds, quarter) in [(3600, "25% eta"), (7200, "50% eta"), (10800, "75% eta")] {
        let ids = check(&mut store, seconds);
        assert_eq!(ids.len(), 1, "{ids:?}");
        let message = item(&mut store, &ids[0]);
        assert!(message.body.contains(quarter), "{}", message.body);
        assert!(!message.body.contains("past eta by"), "{}", message.body);
        assert!(!message.body.contains("Past the eta:"), "{}", message.body);
    }
}

/// T-542: a station item waits for the user quietly — no doorbell until its
/// time, and it is the captain's item again after it.
#[test]
fn a_station_item_can_wait_for_the_user_quietly() {
    let mut store = world("8h", 6);
    assert!(check(&mut store, 0).is_empty(), "watch the voyage first");
    for n in 1..=6 {
        finish(&mut store, n);
    }
    let ids = check(&mut store, 7200);
    let land = ids
        .iter()
        .find(|id| item(&mut store, id).body.contains("ready to land"))
        .unwrap()
        .clone();
    let until = T0 + 7200 + 12 * 3600;
    let (env, fp) = captain();
    let waited = mail::reply(
        &mut store,
        &env,
        Some(&fp),
        &mail::ReplyArgs {
            ids: vec![land.clone()],
            mode: mail::ReplyMode::Wait,
            text: "waiting for the user's word on the landing".into(),
            wait_on: Some("user".into()),
            wait_until: Some(until),
            downgrade: false,
            false_alarm: false,
            request_id: "wait-land".into(),
        },
        T0 + 7201,
    )
    .unwrap();
    assert_eq!(waited.handled, vec![(land.clone(), "waiting".to_string())]);
    let message = item(&mut store, &land);
    assert_eq!(message.state, MsgState::Waiting);
    assert_eq!(message.wait_on.as_deref(), Some("user"));
    assert_eq!(message.wait_until, Some(until));

    // No doorbell before its time: the captain's waiting list leaves it out.
    let captain_id = store
        .read(|tx| tx.captain_of("p"))
        .unwrap()
        .expect("the captain")
        .id;
    let before = store
        .read(|tx| {
            let list = tx.actionable_for("p", &captain_id, T0 + 7202)?;
            let batch = mail::select_batch(
                tx,
                "p",
                &captain_id,
                T0 + 7202,
                mail::BatchLimits::default(),
            )?;
            Ok((list, batch))
        })
        .unwrap();
    assert!(
        !before.0.iter().any(|m| m.id == land),
        "not in the waiting list: {:?}",
        before.0.iter().map(|m| &m.id).collect::<Vec<_>>()
    );
    assert!(
        !before
            .1
            .iter()
            .any(|thread| thread.open.iter().any(|m| m.id == land)),
        "no doorbell: {:?}",
        before.1
    );

    // After its time it is the captain's item again.
    let after = store
        .read(|tx| tx.actionable_for("p", &captain_id, until + 1))
        .unwrap();
    assert!(
        after.iter().any(|m| m.id == land),
        "due again: {:?}",
        after.iter().map(|m| &m.id).collect::<Vec<_>>()
    );
}

/// T-542: a plan `station <id>: land` settles a station item that waits.
#[test]
fn a_station_item_in_waiting_is_settled_by_a_plan_line() {
    let mut store = world("8h", 6);
    assert!(check(&mut store, 0).is_empty(), "watch the voyage first");
    for n in 1..=6 {
        finish(&mut store, n);
    }
    let ids = check(&mut store, 7200);
    let land = ids
        .iter()
        .find(|id| item(&mut store, id).body.contains("ready to land"))
        .unwrap()
        .clone();
    let (env, fp) = captain();
    mail::reply(
        &mut store,
        &env,
        Some(&fp),
        &mail::ReplyArgs {
            ids: vec![land.clone()],
            mode: mail::ReplyMode::Wait,
            text: "waiting for the user".into(),
            wait_on: Some("user".into()),
            wait_until: Some(T0 + 7200 + 12 * 3600),
            downgrade: false,
            false_alarm: false,
            request_id: "wait-land-2".into(),
        },
        T0 + 7201,
    )
    .unwrap();
    assert_eq!(item(&mut store, &land).state, MsgState::Waiting);

    let decision = format!("- station {land}: land");
    apply(
        &mut store,
        &format!("- done (1): met | evidence: all 6 tasks merged\n{decision}"),
        "land-from-waiting",
        T0 + 7202,
    )
    .unwrap();
    let message = item(&mut store, &land);
    assert_eq!(message.state, MsgState::Resolved);
    assert_eq!(
        message.result.as_deref(),
        Some(decision.trim_start_matches("- "))
    );
}

/// A landing is refused while accepted work is not on the integration branch
/// (Prometheus M4: T-588 was called landed while it was not on dev), and a
/// landing retires every lane in the same apply (M4 landed with three lanes
/// up).
#[test]
fn a_landing_needs_every_accepted_task_merged_and_retires_the_lanes() {
    let mut store = world("8h", 6);
    assert!(check(&mut store, 0).is_empty(), "watch the voyage first");
    for n in 1..=5 {
        finish(&mut store, n);
    }
    // T-6's accepted work never reached the integration branch: no landing
    // order yet (Lawrence M2: M-1439 rang while T-124 still waited to merge).
    finish_with(&mut store, 6, false);
    assert!(
        !check(&mut store, 7200)
            .iter()
            .any(|id| item(&mut store, id).body.contains("ready to land")),
        "accepted but unmerged work is not ready to land"
    );

    store
        .write(|tx| tx.set_attempt_time("p", "T-6", 1, AttemptStep::Merged, T0 + 7201))
        .unwrap();
    let land = check(&mut store, 7202)
        .into_iter()
        .find(|id| item(&mut store, id).body.contains("ready to land"))
        .unwrap();
    // A done clause no task carries is named: every task merged is not the
    // goal met.
    let body = item(&mut store, &land).body;
    assert!(body.contains("Goal clause (1) not met yet"), "{body}");
    let lines = format!("- done (1): met | evidence: all 6 tasks merged\n- station {land}: land");
    apply(&mut store, &lines, "land-merged", T0 + 7203).unwrap();
    assert_eq!(item(&mut store, &land).state, MsgState::Resolved);
    let lane = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
    assert_eq!(lane.state, gear_model::SeatState::Retiring, "{lane:?}");
}

/// A landing order answered with `keep course` comes back when the voyage's
/// new work is done (GEAR's own M6.2 could never land again).
#[test]
fn a_kept_course_voyage_gets_a_new_landing_order_after_new_work() {
    let mut store = world("8h", 6);
    assert!(check(&mut store, 0).is_empty(), "watch the voyage first");
    for n in 1..=6 {
        finish(&mut store, n);
    }
    let land = check(&mut store, 7200)
        .into_iter()
        .find(|id| item(&mut store, id).body.contains("ready to land"))
        .unwrap();
    apply(
        &mut store,
        &format!("- station {land}: keep course | why: more work"),
        "keep",
        T0 + 7201,
    )
    .unwrap();
    let base = store.read(|tx| tx.plan_version("p")).unwrap();
    let text = format!(
        "<!-- gear-plan project=p base={base} -->\n# Queue\n## NEW [must] lane=heat milestone=M2\ngoal: more\naccept: more\nestimate: 10\ndeps: -\n"
    );
    let parsed = draft::parse(&text).unwrap();
    let (env, fp) = captain();
    plan::apply(
        &mut store,
        &env,
        Some(&fp),
        None,
        &parsed,
        &text,
        "more",
        T0 + 7202,
    )
    .unwrap();
    finish(&mut store, 7);

    let again = check(&mut store, 9000)
        .into_iter()
        .find(|id| item(&mut store, id).body.contains("ready to land"));
    assert!(again.is_some_and(|id| id != land), "a new landing order");
}

/// A landing order answered with `keep course` while no new work comes is
/// still the way to land: a later `station <id>: land` takes the landing and
/// retires the lanes, and a re-apply changes nothing (Carthage M1: the line
/// was skipped as a past decision and the voyage never counted as landed).
#[test]
fn a_kept_course_landing_order_still_takes_the_landing() {
    let mut store = world("8h", 6);
    assert!(check(&mut store, 0).is_empty(), "watch the voyage first");
    for n in 1..=6 {
        finish(&mut store, n);
    }
    let land = check(&mut store, 7200)
        .into_iter()
        .find(|id| item(&mut store, id).body.contains("ready to land"))
        .unwrap();
    let keep = format!("- station {land}: keep course | why: the final candidate is read first");
    apply(&mut store, &keep, "keep", T0 + 7201).unwrap();
    assert_eq!(item(&mut store, &land).state, MsgState::Resolved);

    let lines = format!(
        "{keep}\n- done (1): met | evidence: all 6 tasks merged\n- station {land}: land | why: the user said land"
    );
    apply(&mut store, &lines, "land", T0 + 7202).unwrap();
    let message = item(&mut store, &land);
    assert_eq!(
        message.result.as_deref(),
        Some(format!("station {land}: land | why: the user said land").as_str())
    );
    assert_eq!(message.resolved, Some(T0 + 7202));
    let lane = store.read(|tx| tx.get_seat("p:heat")).unwrap().unwrap();
    assert_eq!(lane.state, gear_model::SeatState::Retiring, "{lane:?}");

    apply(&mut store, &lines, "land-again", T0 + 7203).unwrap();
    assert_eq!(item(&mut store, &land).resolved, Some(T0 + 7202));
}

/// T-648: a labeled issue still pending refuses the landing, even when the
/// user confirmed it: it is neither planned nor deferred.
#[test]
fn a_pending_labeled_issue_refuses_the_land_even_when_confirmed() {
    let mut store = world("8h", 6);
    assert!(check(&mut store, 0).is_empty(), "watch the voyage first");
    for n in 1..=6 {
        finish(&mut store, n);
    }
    labeled_issue(&mut store, 7, 1);
    let land = check(&mut store, 7200)
        .into_iter()
        .find(|id| item(&mut store, id).body.contains("ready to land"))
        .unwrap();
    let error = apply_confirmed(
        &mut store,
        &format!("- done (1): met | evidence: all 6 tasks merged\n- station {land}: land"),
        "land-pending",
        T0 + 7201,
    )
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::BadFormat, "{error:?}");
    assert!(
        error
            .detail
            .contains("labeled issue(s) #7 are not planned or deferred"),
        "{error:?}"
    );
    assert_eq!(
        item(&mut store, &land).state,
        MsgState::Open,
        "the order stays open"
    );
}

/// T-648: a deferred issue lands, and the landing item lists it.
#[test]
fn a_deferred_labeled_issue_lands_and_is_listed() {
    let mut store = world("8h", 6);
    assert!(check(&mut store, 0).is_empty(), "watch the voyage first");
    for n in 1..=6 {
        finish(&mut store, n);
    }
    labeled_issue(&mut store, 7, 1);
    intake_item(&mut store, 7, MsgState::Resolved);
    let land = check(&mut store, 7200)
        .into_iter()
        .find(|id| item(&mut store, id).body.contains("ready to land"))
        .unwrap();
    let body = item(&mut store, &land).body;
    assert!(body.contains("issues: deferred #7"), "{body}");
    apply(
        &mut store,
        &format!("- done (1): met | evidence: all 6 tasks merged\n- station {land}: land"),
        "land-deferred",
        T0 + 7201,
    )
    .unwrap();
    assert_eq!(item(&mut store, &land).state, MsgState::Resolved);
}

/// T-667: the landing order's next hint offers `land`, not the checkpoint's
/// actions: the captain answers it with a `land` line.
#[test]
fn the_landing_order_offers_land() {
    let mut store = world("8h", 6);
    assert!(check(&mut store, 0).is_empty(), "watch the voyage first");
    for n in 1..=6 {
        finish(&mut store, n);
    }
    let land = check(&mut store, 7200)
        .into_iter()
        .find(|id| item(&mut store, id).body.contains("ready to land"))
        .unwrap();
    let message = item(&mut store, &land);
    assert_eq!(
        store
            .read(|tx| station::actions_of(tx, "p", &message))
            .unwrap(),
        "land"
    );
    let (env, fp) = captain();
    let page = home::build(&mut store, &env, Some(&fp), T0 + 7201).unwrap();
    assert!(
        page.text.contains(&format!("station {land}: land)")),
        "{}",
        page.text
    );
    assert!(
        !page.text.contains(&format!("station {land}: keep course")),
        "{}",
        page.text
    );
    let error = reply(
        &mut store,
        vec![land.clone()],
        mail::ReplyMode::Resolve,
        "land-resolve",
    )
    .unwrap_err();
    assert!(
        error.detail.contains(&format!("station {land}: land")),
        "{error:?}"
    );
}

/// A captain alone has no lane to check on: no hourly course station, but its
/// eta stations still ring.
#[test]
fn a_captain_alone_gets_no_course_station() {
    let mut store = world("8h", 5);
    store
        .write(|tx| {
            let mut project = tx.get_project("p")?.unwrap();
            project.config_toml = "[project]\nid = \"p\"\nherdr_session = \"sess\"\nrepo = \"/repo\"\n\n[quota]\nlanes = 0\ntemps = 0\n\n[captain]\npane = \"w1:p1\"\nkind = \"codex\"\nprofile = \"codex\"\n".into();
            tx.update_project(&project)?;
            Ok(())
        })
        .unwrap();
    assert!(check(&mut store, 3599).is_empty());
    assert!(check(&mut store, 3600).is_empty(), "no course station");
    let ids = check(&mut store, 2 * 3600);
    assert_eq!(ids.len(), 1, "the 25% eta station");
    let body = item(&mut store, &ids[0]).body;
    assert!(body.contains("% eta"), "{body}");
    assert!(!body.contains("120 min"), "{body}");
}
