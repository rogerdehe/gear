//! The task overrun doorbell: a task of a departed voyage that has taken twice
//! its estimate, and again three times, is one item for the captain.
//!
//! The lane's own question (`overrun`) asks each round at its own budget, so a
//! task whose rounds each stay near their budget never asks the captain: its
//! reworks, waits and set-asides add up unseen. This measure is the task's
//! whole time, from its first start, the way `gear report time` counts it, so
//! the doorbell and the report name the same minutes.
use gear_model::{GearResult, MsgKind, MsgState, TaskState, Ts};
use gear_store::{NewMessage, TaskRow, Tx};

/// The multiples of the estimate that ring, lowest first.
const RUNGS: [i64; 2] = [2, 3];

fn key(project: &str, task: &str) -> String {
    format!("engine.task_overrun.{project}.{task}")
}

fn thread(task: &str) -> String {
    format!("task-overrun:{task}")
}

/// Look at every task of the project's departed voyages at `now`.
pub(crate) fn scan(tx: &Tx<'_>, project: &str, now: Ts) -> GearResult<bool> {
    let departed: std::collections::BTreeSet<String> = tx
        .voyages_of_project(project)?
        .into_iter()
        .filter(|voyage| voyage.departure.is_some())
        .map(|voyage| voyage.milestone)
        .collect();
    let mut changed = false;
    for milestone in &departed {
        for task in tx.tasks_of_voyage(project, milestone)? {
            changed |= look(tx, project, &task, now)?;
        }
    }
    Ok(changed)
}

fn look(tx: &Tx<'_>, project: &str, task: &TaskRow, now: Ts) -> GearResult<bool> {
    let state_key = key(project, &task.id);
    let rung: i64 = tx
        .get_meta(&state_key)?
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if matches!(task.state, TaskState::Done | TaskState::Cancelled) {
        if rung == 0 {
            return Ok(false);
        }
        let mut changed = false;
        for item in tx.thread_messages(project, &thread(&task.id))? {
            if matches!(item.state, MsgState::Open | MsgState::Waiting) {
                tx.update_message_state(
                    project,
                    &item.id,
                    MsgState::Resolved,
                    Some("the task is finished"),
                    None,
                    None,
                    now,
                )?;
                changed = true;
            }
        }
        return Ok(changed);
    }
    let Some(estimate) = gear_board::voyage::estimate_of(tx, project, task)?.filter(|e| *e > 0)
    else {
        return Ok(false);
    };
    let attempts = tx.attempts_of_task(project, &task.id)?;
    let mut starts = Vec::new();
    for attempt in &attempts {
        if let Some(started) = tx.attempt_times(project, &task.id, attempt.n)?.started {
            starts.push(started);
        }
    }
    let Some(first) = starts.into_iter().min() else {
        return Ok(false);
    };
    let span = (now - first).max(0);
    let reached = RUNGS
        .iter()
        .copied()
        .filter(|multiple| span >= multiple * estimate * 60)
        .max()
        .unwrap_or(0);
    if reached <= rung {
        return Ok(false);
    }
    let Some(captain) = tx.captain_of(project)? else {
        return Ok(false);
    };
    let worked: i64 = tx
        .rounds_of_task(project, &task.id)?
        .iter()
        .filter(|round| round.role == "dev" || round.role == "rework")
        .map(|round| round.active_s)
        .sum();
    let latest = attempts.iter().max_by_key(|attempt| attempt.n);
    let progress = match latest {
        Some(attempt) => {
            let mut lines = tx.progress_of_attempt(project, &task.id, attempt.n)?;
            lines.retain(|m| m.sender == attempt.seat);
            lines.sort_by_key(|m| m.created);
            lines
                .pop()
                .map(|m| first_line(&m.body))
                .unwrap_or_else(|| "none yet".into())
        }
        None => "none yet".into(),
    };
    let now_doing = match (&task.state, &task.wait_on) {
        (_, Some(on)) => format!("waiting on {on}"),
        (TaskState::Verifying, None) => "handed in, under review or waiting for a verdict".into(),
        (TaskState::Running, None) => "running".into(),
        (other, None) => format!("{other:?}").to_lowercase(),
    };
    let lane = task.lane.as_deref().unwrap_or("its lane");
    let body = format!(
        "{task_id} has taken {reached}x its estimate: {minutes} min since its first start on a {estimate} min estimate ({worked} min of it worked, {attempts} attempts). Now: {now_doing}. Lane {lane}'s last progress: {progress}\nYour call: cut its scope, split it, or let it run.",
        task_id = task.id,
        minutes = span / 60,
        worked = worked / 60,
        attempts = attempts.len(),
    );
    let urgent = reached >= 3;
    let existing = tx
        .thread_messages(project, &thread(&task.id))?
        .into_iter()
        .find(|m| m.recipient == captain.id && m.kind == MsgKind::System);
    match existing {
        Some(item) => {
            tx.update_message_body(project, &item.id, &body)?;
            tx.set_message_urgent(project, &item.id, urgent)?;
            if !matches!(item.state, MsgState::Open) {
                tx.update_message_state(project, &item.id, MsgState::Open, None, None, None, now)?;
            }
        }
        None => {
            tx.insert_message(&NewMessage {
                project: project.to_string(),
                thread: thread(&task.id),
                task: Some(task.id.clone()),
                attempt: latest.map(|attempt| attempt.n),
                sender: "engine".into(),
                sender_gen: 0,
                recipient: captain.id,
                kind: MsgKind::System,
                urgent,
                body,
                reply_to: None,
                needs_ack: false,
                state: MsgState::Open,
                created: now,
                meta: None,
            })?;
        }
    }
    tx.set_meta(&state_key, &reached.to_string())?;
    Ok(true)
}

fn first_line(body: &str) -> String {
    let line = body.lines().next().unwrap_or("").trim();
    if line.chars().count() > 200 {
        format!("{}…", line.chars().take(200).collect::<String>())
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gear_model::{SeatRole, TaskState};
    use gear_store::{testing, ContractRow, Store};
    const T: i64 = 1_800_000_000;

    fn world() -> Store {
        let mut s = Store::open_in_memory().unwrap();
        s.write(|tx| {
            testing::seed_project(tx, "p", "sess", T)?;
            testing::seed_active_seat(tx, "p", "captain", SeatRole::Captain, "w1:p1", "codex", T)?;
            testing::seed_active_seat(tx, "p", "heat", SeatRole::Lane, "w1:p2", "codex", T)?;
            tx.set_voyage_departure("p", "M1", T, 1, T)?;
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
                estimate_min: Some(60),
                issue: None,
                updated: T,
            })?;
            tx.insert_contract(&ContractRow {
                project: "p".into(),
                task: "T-1".into(),
                version: 1,
                goal: "g".into(),
                accept: "a".into(),
                evidence_files: vec![],
                evidence_due_min: None,
                body: String::new(),
                created: T,
                mechanical: None,
            })?;
            gear_app::tasks::start_attempt(tx, "p", "T-1", "p:heat", 1, T)?;
            gear_app::tasks::on_delivery_confirmed(tx, "p", "T-1", 1, T)?;
            tx.insert_message(&NewMessage {
                project: "p".into(),
                thread: "T-1".into(),
                task: Some("T-1".into()),
                attempt: Some(1),
                sender: "p:heat".into(),
                sender_gen: 1,
                recipient: "p:captain".into(),
                kind: MsgKind::Progress,
                urgent: false,
                body: "the real run is in QA repair\nsecond line".into(),
                reply_to: None,
                needs_ack: false,
                state: MsgState::Open,
                created: T + 600,
                meta: None,
            })?;
            Ok(())
        })
        .unwrap();
        s
    }

    fn items(s: &mut Store) -> Vec<gear_store::MessageRow> {
        s.read(|tx| tx.thread_messages("p", "task-overrun:T-1"))
            .unwrap()
    }

    fn scan_at(s: &mut Store, at: i64) {
        s.write(|tx| scan(tx, "p", T + at)).unwrap();
    }

    #[test]
    fn a_task_at_twice_and_three_times_its_estimate_rings_the_captain_once_each() {
        let mut s = world();
        scan_at(&mut s, 119 * 60);
        assert!(items(&mut s).is_empty(), "under 2x nothing rings");

        scan_at(&mut s, 125 * 60);
        let found = items(&mut s);
        assert_eq!(found.len(), 1);
        let item = &found[0];
        assert_eq!(item.recipient, "p:captain");
        assert!(!item.urgent);
        assert!(
            item.body.contains("T-1 has taken 2x its estimate: 125 min"),
            "{}",
            item.body
        );
        assert!(
            item.body.contains("the real run is in QA repair"),
            "{}",
            item.body
        );
        assert!(!item.body.contains("second line"), "{}", item.body);

        // Seen and closed by the captain: the next tick at the same rung
        // brings nothing back.
        s.write(|tx| {
            tx.update_message_state(
                "p",
                &item.id,
                MsgState::Resolved,
                Some("seen"),
                None,
                None,
                T + 126 * 60,
            )
        })
        .unwrap();
        scan_at(&mut s, 150 * 60);
        assert_eq!(items(&mut s)[0].state, MsgState::Resolved);

        scan_at(&mut s, 185 * 60);
        let found = items(&mut s);
        assert_eq!(found.len(), 1, "one item per task");
        assert_eq!(found[0].state, MsgState::Open);
        assert!(found[0].urgent);
        assert!(
            found[0].body.contains("3x its estimate: 185 min"),
            "{}",
            found[0].body
        );

        scan_at(&mut s, 400 * 60);
        assert_eq!(items(&mut s)[0].body, found[0].body, "no rung past 3x");
    }

    #[test]
    fn a_task_found_far_past_its_estimate_rings_once_and_closes_when_it_lands() {
        let mut s = world();
        scan_at(&mut s, 376 * 60);
        let found = items(&mut s);
        assert_eq!(found.len(), 1);
        assert!(
            found[0].body.contains("3x its estimate: 376 min"),
            "{}",
            found[0].body
        );

        s.write(|tx| {
            let mut task = tx.get_task("p", "T-1")?.unwrap();
            task.state = TaskState::Done;
            tx.update_task(&task)
        })
        .unwrap();
        scan_at(&mut s, 380 * 60);
        assert_eq!(items(&mut s)[0].state, MsgState::Resolved);
    }
}
