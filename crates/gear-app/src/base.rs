//! The hand-in gate (T-19): a result may only be handed in from a branch that
//! contains the project's current integration branch.
//!
//! T-221 relaxes that rule for a base that moved *during* the lane's own
//! work: M4's T-175 was refused twice because `dev` advanced while the lane
//! merged and ran its 12-minute suite, and merges land every ten minutes — a
//! lane could race `dev` forever. A candidate that does not contain the
//! current tip is accepted when it is based on a commit of the integration
//! branch that is at most `timing.handin_base_window_min` minutes old and the
//! tip merges into the candidate without a conflict. The merge gate still runs
//! the full suite on the merged result.
//!
//! Two reworks (T-13, T-15) came only from hand-ins that had not merged `dev`:
//! the candidate was fine on its own base and could not pass the merge gate.
//! A mechanical check beats a written rule, so [`require_current_base`] fetches
//! and compares before anything is written. It never accepts unchecked: a
//! fetch that fails (offline, no remote) or a candidate git cannot place is a
//! `BadFormat`, not a pass.
//!
//! Git runs **outside** any store transaction, in the lane's own worktree (the
//! caller's working directory), like the read-only Herdr calls of identity.

use crate::Env;
use gear_model::{ErrorCode, GearError, GearResult};
use gear_store::{Store, Tx};
use std::path::{Path, PathBuf};
use std::process::Command;

/// What a hand-in must prove: the worktree to check in and the integration
/// branch it must contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseGate {
    pub worktree: PathBuf,
    pub integration: String,
    /// How many minutes a hand-in may be behind the integration branch and
    /// still be accepted (T-221): `timing.handin_base_window_min`.
    pub window_min: u32,
}

/// The gate for a `gear send --kind result` in this process: the lane's working
/// directory and the integration branch of the repo the lane works in (T-54):
/// the repo the lane is bound to with `repo =`, else the project's root, with
/// that repo's own integration branch (`[conventions].integration` for the
/// root). No `GEAR_CTX`, or a config that cannot be read → `BadFormat`: a
/// hand-in is never accepted unchecked.
/// Whether GEAR may delete this branch on a remote by itself: only a branch
/// under a prefix (`<project>/...`, as every branch GEAR names is). A
/// top-level name such as `dev`, `main` or `staging` is shared by people,
/// projects and the release flow and is never deleted (SelyraAI 2026-11-12:
/// the landing's reclaim deleted the shared `dev` twice).
pub fn may_delete_branch(branch: &str) -> bool {
    let name = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    name.contains('/') && !name.starts_with('/') && !name.ends_with('/')
}

/// Whether `branch` is one GEAR made for `project` by itself, so the reclaim
/// may delete it: a name expanded from one of the project's own branch
/// templates (`[conventions]` task, review, direction, feature and seat
/// branches), never a project's integration, release or staging branch, and
/// never a top-level name ([`may_delete_branch`]).
///
/// The namespace alone (`<project>/...`) proves nothing: MissHerAI's own
/// integration branch `selina/dev`, with open pull requests on it, was deleted
/// by M1's reclaim because the registered config named `dev` (2026-11-17), as
/// the shared `dev` had been before (2026-11-12). A branch GEAR did not make
/// is people's work and stays.
pub fn gear_made_branch(
    config: &crate::config::ProjectConfig,
    project: &str,
    branch: &str,
) -> bool {
    let name = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    if !may_delete_branch(name) {
        return false;
    }
    let conventions = &config.conventions;
    let protected = config
        .repos()
        .into_iter()
        .any(|repo| repo.integration == name || repo.release == name)
        || [
            conventions.integration.as_str(),
            conventions.release.as_str(),
            conventions.staging.as_str(),
        ]
        .contains(&name);
    if protected {
        return false;
    }
    let task_like = [
        conventions.task_branch.as_str(),
        conventions.review_branch.as_str(),
        conventions.direction_branch.as_str(),
    ];
    task_like
        .iter()
        .any(|template| matches_template(template, config, project, name, true))
        || matches_template(&conventions.feature_branch, config, project, name, false)
        || matches_template(&conventions.seat_branch, config, project, name, false)
}

/// Whether `name` is `template` expanded for `project`. Each placeholder
/// takes only what GEAR fills in: `{project}` the project, `{lane}` one of the
/// config's lanes, `{seat}` a lane, `captain`, `merge` or `review-<k>`, `{n}`
/// digits, `{task}` `t-<digits>`, `{feature}` `f-<digits>`, `{voyage}` a
/// milestone (`M<digit>...`) or `between-voyages`. Anything else is not GEAR's
/// (`selina/docs/flow` is not a seat branch). A task's branch may carry a
/// rework suffix (`t53-v2`) when `suffix` is set.
fn matches_template(
    template: &str,
    config: &crate::config::ProjectConfig,
    project: &str,
    name: &str,
    suffix: bool,
) -> bool {
    #[derive(Clone, Copy)]
    enum Part<'a> {
        Literal(&'a str),
        Var(&'a str),
    }
    let mut parts = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}') else {
            break;
        };
        if open > 0 {
            parts.push(Part::Literal(&rest[..open]));
        }
        match &rest[open + 1..open + close] {
            "project" => parts.push(Part::Literal(project)),
            var @ ("n" | "task" | "feature" | "lane" | "seat" | "voyage") => {
                parts.push(Part::Var(var))
            }
            _ => return false,
        }
        rest = &rest[open + close + 1..];
    }
    if !rest.is_empty() {
        parts.push(Part::Literal(rest));
    }
    let lanes: Vec<&str> = config.lanes.iter().map(|lane| lane.name.as_str()).collect();
    let digits = |text: &str| !text.is_empty() && text.chars().all(|c| c.is_ascii_digit());
    let fits = |var: &str, value: &str| match var {
        "n" => digits(value),
        "task" => value.strip_prefix("t-").is_some_and(digits),
        "feature" => value.strip_prefix("f-").is_some_and(digits),
        "lane" => lanes.contains(&value),
        "seat" => {
            lanes.contains(&value)
                || value == "captain"
                || value == "merge"
                || value.strip_prefix("review-").is_some_and(digits)
        }
        "voyage" => {
            value == gear_model::branch::BETWEEN_VOYAGES
                || (value.starts_with('M')
                    && value[1..].starts_with(|c: char| c.is_ascii_digit())
                    && !value.contains('/'))
        }
        _ => false,
    };
    fn walk(
        parts: &[Part<'_>],
        name: &str,
        suffix: bool,
        fits: &dyn Fn(&str, &str) -> bool,
    ) -> bool {
        let Some((first, more)) = parts.split_first() else {
            return name.is_empty()
                || (suffix
                    && name.strip_prefix('-').is_some_and(|tail| {
                        !tail.is_empty()
                            && tail.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                    }));
        };
        match *first {
            Part::Literal(text) => name
                .strip_prefix(text)
                .is_some_and(|rest| walk(more, rest, suffix, fits)),
            Part::Var(var) => {
                let segment = name.find('/').unwrap_or(name.len());
                (1..=segment).any(|len| {
                    name.is_char_boundary(len)
                        && fits(var, &name[..len])
                        && walk(more, &name[len..], suffix, fits)
                })
            }
        }
    }
    walk(&parts, name, suffix, &fits)
}

pub fn gate_for(store: &mut Store, env: &Env) -> GearResult<BaseGate> {
    let ctx = env.ctx.as_ref().ok_or_else(|| {
        GearError::new(
            ErrorCode::BadFormat,
            "a hand-in needs GEAR_CTX: it names the project whose integration branch the candidate must contain",
        )
    })?;
    let config = crate::config::latest(store, &ctx.project)?;
    // The lane's own repo: a lane in a child repo is checked against that
    // repo's integration branch, not the root's (T-54). A lane whose open task
    // names a base of its own is checked against that branch instead (T-579):
    // a member of a feature works on the feature's branch, and its work
    // contains that branch, not the integration branch the feature has not
    // reached yet.
    let base = store.read(|tx| {
        let Some(attempt) = tx.open_attempts_of_seat(&ctx.seat_id())?.into_iter().next() else {
            return Ok(None);
        };
        Ok(tx
            .get_task(&ctx.project, &attempt.task)?
            .and_then(|task| task.base)
            .filter(|base| !base.trim().is_empty()))
    })?;
    let integration = base.unwrap_or_else(|| config.repo_of_lane(&ctx.seat).integration);
    let window_min = config.timing.handin_base_window_min;
    let worktree = std::env::current_dir().map_err(|e| {
        GearError::new(
            ErrorCode::BadFormat,
            format!("cannot read the working directory for the hand-in check: {e}"),
        )
    })?;
    Ok(BaseGate {
        worktree,
        integration,
        window_min,
    })
}

/// The task branch of a lane (T-252): the project's
/// `[conventions].task_branch` template with `{project}`, `{lane}` and `{n}`
/// filled in — `<lane>/t<n>` by default (conventions 17 §3).
pub fn task_branch(
    conventions: &crate::config::Conventions,
    project: &str,
    lane: &str,
    task: &str,
) -> String {
    gear_model::branch::expand(&conventions.task_branch, project, lane, task)
}

/// The branch a task's work is pushed to (T-83, T-579): the branch the task
/// itself names with `task_branch_override` — a member of a feature pushes to
/// the feature's branch (M6.2) — else the project's `[conventions].task_branch`
/// template expanded as [`task_branch`] does.
pub fn pushed_branch(
    store: &mut Store,
    conventions: &crate::config::Conventions,
    project: &str,
    lane: &str,
    task: &str,
) -> GearResult<String> {
    store.read(|tx| task_branch_of(tx, conventions, project, lane, task))
}

/// The branch of a known task (T-602): the branch the task itself names — its
/// `task_branch_override`, set on a member of a feature and on the feature's
/// integration task (M6.2) — else the project's `[conventions].task_branch`
/// template as [`task_branch`] expands it. This is the one place that names a
/// task's branch: GEAR F-2's reviewer was told `mast/t600`, a branch that never
/// existed, and its hand-in was refused until it pushed to the feature's branch.
///
/// A caller with no store in hand keeps the template ([`task_branch`]).
pub fn task_branch_of(
    tx: &Tx<'_>,
    conventions: &crate::config::Conventions,
    project: &str,
    lane: &str,
    task: &str,
) -> GearResult<String> {
    if let Some(branch) = tx.task_branch_override(project, task)? {
        return Ok(branch);
    }
    // A task keeps the branch of its first handed-in attempt, whichever lane
    // works on it now (Lawrence M2 F-71: T-126 moved from web to align, and its
    // rework named `align/t126`, a branch that never existed). An attempt that
    // never handed in may have pushed nothing: a task moved after one works on
    // its new lane's branch (spider M1.1 T-33: material was sent to
    // `spider/base/t33`, which never existed, and waited two hours).
    let first_lane = tx
        .attempts_of_task(project, task)?
        .into_iter()
        .filter(|attempt| attempt.candidate.is_some())
        .min_by_key(|attempt| attempt.n)
        .and_then(|attempt| {
            attempt
                .seat
                .split_once(':')
                .map(|(_, name)| name.to_string())
        });
    Ok(task_branch(
        conventions,
        project,
        first_lane.as_deref().unwrap_or(lane),
        task,
    ))
}

/// Refuse unless `candidate` is on `<remote>/<branch>` (T-83): M2.1's T-60 was
/// reviewed from an unpushed branch and could not be merged, and the captain
/// fixed it by hand. The branch is fetched first, so the check is about the
/// remote as it is now. `origin` is the project's `[conventions].remote`
/// (T-257): `origin` unless the project names its own; in local mode the
/// candidate must be on the local task branch.
/// The files a candidate changes against `base` (T-675): the non-empty lines
/// of `git diff --name-only <base>...<candidate>`, `None` when git cannot tell
/// (no repo, an unknown commit).
pub fn changed_files(worktree: &Path, base: &str, candidate: &str) -> Option<Vec<String>> {
    let output = Command::new("git")
        .args(["diff", "--name-only", &format!("{base}...{candidate}")])
        .current_dir(worktree)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    Some(
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

pub fn require_pushed(
    worktree: &Path,
    origin: &crate::origin::Origin,
    branch: &str,
    candidate: &str,
) -> GearResult<()> {
    let where_ = worktree.display();
    let reference = origin.branch_ref(branch);
    // Local mode: the task branch is a local branch of the one repository
    // every seat works in, so it is read where it is; there is nothing to push.
    let Some(remote) = origin.name() else {
        let committed = Command::new("git")
            .args(["merge-base", "--is-ancestor", candidate, &reference])
            .current_dir(worktree)
            .output()
            .map_err(|error| {
                GearError::new(
                    ErrorCode::BadFormat,
                    format!("cannot check {candidate} against {reference} in {where_}: {error}"),
                )
            })?;
        if committed.status.success() {
            return Ok(());
        }
        return Err(GearError::new(
            ErrorCode::BadFormat,
            format!(
                "{candidate} is not on the branch {branch}: commit the work to {branch} before handing in"
            ),
        ));
    };
    // Fetch the branch itself: a branch pushed since the lane's last fetch
    // must be seen. A fetch that fails is a refusal, never a pass: the local
    // remote-tracking ref may be stale (the branch deleted on the remote), and
    // an unseen branch is one the merge worker could not fetch either.
    let fetched = Command::new("git")
        .args(["fetch", remote, &format!("{branch}:refs/remotes/{remote}/{branch}")])
        .current_dir(worktree)
        .output()
        .map_err(|error| {
            GearError::new(
                ErrorCode::BadFormat,
                format!("cannot fetch {remote}/{branch} in {where_}, so the hand-in cannot be checked: {error}"),
            )
        })?;
    if !fetched.status.success() {
        return Err(GearError::new(
            ErrorCode::BadFormat,
            format!(
                "cannot fetch {remote}/{branch} in {where_}, so the hand-in cannot be checked: push the task branch first (`git push {remote} {branch}`): {}",
                String::from_utf8_lossy(&fetched.stderr).trim()
            ),
        ));
    }
    let pushed = Command::new("git")
        .args(["merge-base", "--is-ancestor", candidate, &reference])
        .current_dir(worktree)
        .output()
        .map_err(|error| {
            GearError::new(
                ErrorCode::BadFormat,
                format!("cannot check {candidate} against {reference} in {where_}: {error}"),
            )
        })?;
    if pushed.status.success() {
        return Ok(());
    }
    Err(GearError::new(
        ErrorCode::BadFormat,
        format!(
            "{candidate} is not on {reference}: push the task branch before handing in (`git push {remote} {branch}`)"
        ),
    ))
}

/// Whether `candidate` contains `base`: `git merge-base --is-ancestor base
/// candidate` in `worktree`.
///
/// Git that cannot place a commit is an error, never a "no": a check that
/// cannot answer must not pass silently (T-19's rule).
pub fn contains(worktree: &Path, base: &str, candidate: &str) -> GearResult<bool> {
    let where_ = worktree.display();
    let checked = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["merge-base", "--is-ancestor", base, candidate])
        .output()
        .map_err(|error| {
            GearError::new(
                ErrorCode::BadFormat,
                format!("cannot check whether {candidate} contains {base} in {where_}: {error}"),
            )
        })?;
    match checked.status.code() {
        // 0: the base is an ancestor of the candidate — the candidate carries it.
        Some(0) => Ok(true),
        // 1: the base is not an ancestor of the candidate — it does not carry it.
        Some(1) => Ok(false),
        _ => Err(GearError::new(
            ErrorCode::BadFormat,
            format!(
                "cannot check whether {candidate} contains {base} in {where_}: {}",
                excerpt(&checked.stderr)
            ),
        )),
    }
}

/// Run git in `dir`; a git that cannot be started is an error string, the
/// caller reads the exit status and the output.
fn git(dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|error| format!("cannot run git in {}: {error}", dir.display()))
}

/// Whether `commit` is on `reference` (M7.3): by ancestry, or by the trailers
/// a squashed merge carries — a commit whose full sha is named by
/// `Gear-Candidate:` or `Gear-Source:` in a commit of `reference` has landed
/// there, though its own sha is not an ancestor.
///
/// A commit git cannot resolve is `Ok(false)`: it is not on the branch. Any
/// other git failure is `Err` — a check that cannot answer never passes.
pub fn landed_in(dir: &Path, reference: &str, commit: &str) -> Result<bool, String> {
    let resolved = git(
        dir,
        &["rev-parse", "--verify", &format!("{commit}^{{commit}}")],
    )?;
    if !resolved.status.success() {
        return Ok(false);
    }
    let sha = String::from_utf8_lossy(&resolved.stdout).trim().to_string();
    if sha.is_empty() {
        return Ok(false);
    }
    let ancestor = git(dir, &["merge-base", "--is-ancestor", &sha, reference])?;
    match ancestor.status.code() {
        Some(0) => return Ok(true),
        Some(1) => {}
        _ => {
            return Err(format!(
                "cannot check whether {sha} is on {reference} in {}: {}",
                dir.display(),
                excerpt(&ancestor.stderr)
            ))
        }
    }
    let candidate = format!("--grep=Gear-Candidate: {sha}");
    let source = format!("--grep=Gear-Source: {sha}");
    let logged = git(
        dir,
        &[
            "log",
            "-1",
            "--format=%H",
            "-F",
            &candidate,
            &source,
            reference,
        ],
    )?;
    if !logged.status.success() {
        return Err(format!(
            "cannot read the commits of {reference} in {}: {}",
            dir.display(),
            excerpt(&logged.stderr)
        ));
    }
    Ok(!String::from_utf8_lossy(&logged.stdout).trim().is_empty())
}

/// The tree `git merge-tree --write-tree <release> <integration>` writes, or
/// `None` when the two conflict.
fn merged_tree(dir: &Path, release: &str, integration: &str) -> Result<Option<String>, String> {
    let merged = git(dir, &["merge-tree", "--write-tree", release, integration])?;
    match merged.status.code() {
        Some(0) => {
            let tree = String::from_utf8_lossy(&merged.stdout)
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .to_string();
            Ok(Some(tree))
        }
        // 1: the merge conflicts — the integration branch does not fit.
        Some(1) => Ok(None),
        _ => Err(format!(
            "cannot merge {integration} into {release} in {}: {}",
            dir.display(),
            excerpt(&merged.stderr)
        )),
    }
}

/// The tree of `reference` (`git rev-parse <reference>^{tree}`).
pub fn tree_of(dir: &Path, reference: &str) -> Result<String, String> {
    let resolved = git(dir, &["rev-parse", &format!("{reference}^{{tree}}")])?;
    if !resolved.status.success() {
        return Err(format!(
            "cannot resolve the tree of {reference} in {}: {}",
            dir.display(),
            excerpt(&resolved.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&resolved.stdout).trim().to_string())
}

/// Whether `integration` adds nothing to `release` (M7.3): it is an ancestor
/// of `release`, or its content is already there — a merge of the two writes
/// the tree `release` already has (a squash landed the same content).
pub fn adds_nothing(dir: &Path, release: &str, integration: &str) -> Result<bool, String> {
    let ancestor = git(dir, &["merge-base", "--is-ancestor", integration, release])?;
    match ancestor.status.code() {
        Some(0) => return Ok(true),
        Some(1) => {}
        _ => {
            return Err(format!(
                "cannot check whether {integration} is on {release} in {}: {}",
                dir.display(),
                excerpt(&ancestor.stderr)
            ))
        }
    }
    let Some(tree) = merged_tree(dir, release, integration)? else {
        return Ok(false);
    };
    Ok(tree == tree_of(dir, release)?)
}

/// The paths `integration` adds to `release` (M7.3): what the merged tree
/// changes against `release`'s own tree, `git diff --name-only`.
pub fn added_paths(dir: &Path, release: &str, integration: &str) -> Result<Vec<String>, String> {
    let tree = merged_tree(dir, release, integration)?.ok_or_else(|| {
        format!(
            "cannot merge {integration} into {release} in {}: the merge conflicts",
            dir.display()
        )
    })?;
    let release_tree = tree_of(dir, release)?;
    let diffed = git(dir, &["diff", "--name-only", &release_tree, &tree])?;
    if !diffed.status.success() {
        return Err(format!(
            "cannot diff {release_tree} against {tree} in {}: {}",
            dir.display(),
            excerpt(&diffed.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&diffed.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// Fetch the integration branch and name the ref that holds it (design
/// §10.7, row B03-01): the answer about a candidate must be about the remote
/// as it is now, so the branch is fetched first — a local tracking ref may be
/// stale.
pub fn fetch_integration(
    repo_path: &str,
    origin: &crate::origin::Origin,
    integration: &str,
) -> GearResult<String> {
    let reference = origin.branch_ref(integration);
    // Local mode: the integration branch is here as it is now.
    let Some(remote) = origin.name() else {
        return Ok(reference);
    };
    let fetched = Command::new("git")
        .args([
            "fetch",
            remote,
            &format!("+refs/heads/{integration}:{reference}"),
        ])
        .current_dir(repo_path)
        .output()
        .map_err(|error| {
            GearError::new(
                ErrorCode::BadFormat,
                format!(
                    "cannot fetch {remote}/{integration} in {repo_path} to tell whether the work is merged: {error}"
                ),
            )
        })?;
    if !fetched.status.success() {
        return Err(GearError::new(
            ErrorCode::BadFormat,
            format!(
                "cannot fetch {remote}/{integration} in {repo_path} to tell whether the work is merged: {}",
                excerpt(&fetched.stderr)
            ),
        ));
    }
    Ok(reference)
}

/// Refuse unless `candidate` contains the current `<remote>/<integration>`:
/// `git fetch <remote>`, then `git merge-base --is-ancestor
/// <remote>/<integration> <candidate>` in `worktree`. `remote` is the
/// project's `[conventions].remote` (T-257). Nothing is written here; the
/// caller runs this before its transaction, so a stale hand-in stores nothing
/// at all.
///
/// `window_min` is the window in which a base that moved during the lane's
/// own work is still accepted (T-221): a candidate that does not contain the
/// current tip is accepted when it is based on a commit of the integration
/// branch that is at most `window_min` minutes old (committer time) and the
/// tip merges into the candidate without a conflict. `0` is the strict rule:
/// only a candidate that contains the current tip is accepted.
pub fn require_current_base(
    worktree: &Path,
    origin: &crate::origin::Origin,
    integration: &str,
    candidate: &str,
    window_min: u32,
) -> GearResult<()> {
    let where_ = worktree.display();
    // 1. the fetch: the configured source explicitly, into its own tracking ref.
    //    A plain `git fetch <remote>` follows `remote.<remote>.fetch`, which a
    //    lane's clone may restrict to another branch — the fetch would succeed
    //    and leave `<remote>/<integration>` stale (review F1). A remote branch
    //    that does not exist makes this fetch fail, and the hand-in is refused.
    //    Local mode reads the local integration branch, which is current.
    let reference = origin.branch_ref(integration);
    if let Some(remote) = origin.name() {
        let refspec = format!("+refs/heads/{integration}:{reference}");
        let fetched = Command::new("git")
            .arg("-C")
            .arg(worktree)
            .args(["fetch", "--quiet", remote, &refspec])
            .output();
        match fetched {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                return Err(GearError::new(
                    ErrorCode::BadFormat,
                    format!(
                        "cannot fetch {remote}/{integration} in {where_}, so the hand-in cannot be checked: {}",
                        excerpt(&out.stderr)
                    ),
                ))
            }
            Err(e) => {
                return Err(GearError::new(
                    ErrorCode::BadFormat,
                    format!("cannot run git in {where_}, so the hand-in cannot be checked: {e}"),
                ))
            }
        }
    }

    // 2. the candidate must contain the refreshed integration branch.
    let short = origin.short(integration);
    let checked = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["merge-base", "--is-ancestor", &reference, candidate])
        .output();
    match checked {
        // 0: the reference is an ancestor of the candidate — current.
        Ok(out) if out.status.success() => Ok(()),
        // 1: it is not — the hand-in is behind the tip. The instruction names
        //    the remote ref: a lane's local branch may lag behind the fetch
        //    (review F3).
        //
        //    The tip may have moved while the lane merged and ran its suite
        //    (T-221): a base that is only just behind is not a stale base.
        //    Such a candidate is accepted when it is based on a commit of the
        //    integration branch that is at most `window_min` minutes old and
        //    the tip merges into it without a conflict — the merge gate still
        //    runs the full suite on the merged result.
        Ok(out) if out.status.code() == Some(1) => {
            if window_min > 0
                && based_on_recent_base(worktree, &reference, candidate, window_min)?
                && merges_clean(worktree, &reference, candidate)?
            {
                return Ok(());
            }
            Err(GearError::new(
                ErrorCode::BadFormat,
                format!(
                    "{candidate} does not contain the current {short}: merge {short} into your branch, build, then hand in again"
                ),
            ))
        }
        // Anything else (unknown revision, not a repository, …): unverifiable.
        Ok(out) => Err(GearError::new(
            ErrorCode::BadFormat,
            format!(
                "cannot check {candidate} against {short} in {where_}: {}",
                excerpt(&out.stderr)
            ),
        )),
        Err(e) => Err(GearError::new(
            ErrorCode::BadFormat,
            format!("cannot run git in {where_}, so the hand-in cannot be checked: {e}"),
        )),
    }
}

/// Whether the candidate is based on a commit of the integration branch that
/// is at most `window_min` minutes old (committer time): the base moved
/// during the lane's own work, but only just (T-221).
///
/// The commits are the ones of the integration branch that git itself finds
/// in the window (`--since`), so the list is short: a branch that lands a
/// merge every ten minutes has a handful.
fn based_on_recent_base(
    worktree: &Path,
    reference: &str,
    candidate: &str,
    window_min: u32,
) -> GearResult<bool> {
    let where_ = worktree.display();
    let now = now_secs();
    let since = now - i64::from(window_min) * 60;
    let listed = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args([
            "log",
            "--format=%H %ct",
            &format!("--since=@{since}"),
            reference,
        ])
        .output()
        .map_err(|error| {
            GearError::new(
                ErrorCode::BadFormat,
                format!("cannot read the commits of {reference} in {where_}: {error}"),
            )
        })?;
    if !listed.status.success() {
        return Err(GearError::new(
            ErrorCode::BadFormat,
            format!(
                "cannot read the commits of {reference} in {where_}: {}",
                excerpt(&listed.stderr)
            ),
        ));
    }
    for line in String::from_utf8_lossy(&listed.stdout).lines() {
        let mut parts = line.split_whitespace();
        let (Some(sha), Some(when)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(when) = when.parse::<i64>() else {
            continue;
        };
        // "At most `window_min` minutes older than now": a commit of the
        // future (a skewed clock) is not older than now, and is inside the
        // window too.
        if now - when > i64::from(window_min) * 60 {
            continue;
        }
        if contains(worktree, sha, candidate)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the tip of the integration branch merges into the candidate
/// without a conflict: `git merge-tree --write-tree` says so (git 2.38 and
/// later). It writes the merged tree's objects and touches neither the index
/// nor the worktree.
fn merges_clean(worktree: &Path, reference: &str, candidate: &str) -> GearResult<bool> {
    let where_ = worktree.display();
    let merged = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["merge-tree", "--write-tree", reference, candidate])
        .output()
        .map_err(|error| {
            GearError::new(
                ErrorCode::BadFormat,
                format!("cannot run git in {where_}, so the hand-in cannot be checked: {error}"),
            )
        })?;
    match merged.status.code() {
        // 0: the merge is clean — the suite runs on the merged result.
        Some(0) => Ok(true),
        // 1: the merge conflicts — the tip does not fit into the candidate.
        Some(1) => Ok(false),
        // Anything else (an unknown revision, a git without `--write-tree`):
        // unverifiable, never a pass.
        _ => Err(GearError::new(
            ErrorCode::BadFormat,
            format!(
                "cannot check whether {candidate} merges with {reference} in {where_}: {}",
                excerpt(&merged.stderr)
            ),
        )),
    }
}

/// The wall clock in seconds since the epoch: the clock the commit times are
/// compared with.
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A bounded excerpt of a command's stderr: the `fatal:`/`error:` lines (the
/// reason), else the last lines — never only the boilerplate last sentence
/// (review F4). At most four lines, at most ~400 characters.
fn excerpt(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let mut picked: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| line.starts_with("fatal:") || line.starts_with("error:"))
        .collect();
    if picked.is_empty() {
        picked = lines.iter().rev().take(2).copied().collect::<Vec<_>>();
        picked.reverse();
    }
    picked.truncate(4);
    let joined = picked.join(" / ");
    if joined.is_empty() {
        "no output".to_string()
    } else if joined.chars().count() > 400 {
        // Head and tail, cut on characters and never inside one: a long
        // multibyte path must not panic the check, and the reason at the end of
        // git's fatal line must survive the cut (review round 2, F5).
        let chars: Vec<char> = joined.chars().collect();
        let head: String = chars[..300].iter().collect();
        let tail: String = chars[chars.len() - 100..].iter().collect();
        format!("{head}…{tail}")
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gear_store::testing;

    const NOW: i64 = 1_800_000_000;

    fn world() -> Store {
        let mut store = Store::open_in_memory().unwrap();
        store
            .write(|tx| {
                testing::seed_project(tx, "p", "sess", NOW)?;
                Ok(())
            })
            .unwrap();
        store
    }

    /// T-602: the branch of a known task is one place — the branch the task
    /// names when it names one (a member of a feature, the feature's integration
    /// task), else the project's template.
    #[test]
    fn task_branch_of_reads_the_override_then_the_template() {
        let mut store = world();
        let conventions = crate::config::Conventions::default();
        let branch = store
            .read(|tx| task_branch_of(tx, &conventions, "p", "mast", "T-9"))
            .unwrap();
        assert_eq!(
            branch,
            task_branch(&conventions, "p", "mast", "T-9"),
            "no override: the project's template, `{{lane}}/t{{n}}` by default"
        );
        assert_eq!(branch, "mast/t9");

        store
            .write(|tx| tx.set_task_branch_override("p", "T-9", "p/feature/f-1"))
            .unwrap();
        let branch = store
            .read(|tx| task_branch_of(tx, &conventions, "p", "mast", "T-9"))
            .unwrap();
        assert_eq!(branch, "p/feature/f-1", "the branch the task itself names");

        // The other task of the same project keeps the template: an override
        // belongs to one task.
        let other = store
            .read(|tx| task_branch_of(tx, &conventions, "p", "mast", "T-10"))
            .unwrap();
        assert_eq!(other, "mast/t10");
    }

    /// F-71: a task moved to another lane after its first attempt keeps the
    /// branch that attempt was told; the rework is not sent to a branch that
    /// never existed.
    #[test]
    fn a_task_moved_to_another_lane_keeps_its_first_branch() {
        let mut store = world();
        let conventions = crate::config::Conventions::default();
        store
            .write(|tx| {
                tx.insert_attempt(&gear_store::AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-9".into(),
                    n: 1,
                    seat: "p:web".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: gear_model::AttemptState::Rejected,
                    candidate: Some("abc1234".into()),
                    report: None,
                    safe_point: None,
                    started: NOW,
                    updated: NOW,
                })
            })
            .unwrap();
        let branch = store
            .read(|tx| task_branch_of(tx, &conventions, "p", "align", "T-9"))
            .unwrap();
        assert_eq!(branch, "web/t9");
    }

    /// spider M1.1 T-33: a task moved after an attempt that never handed in
    /// works on the new lane's branch: the old one may never have existed.
    #[test]
    fn a_task_moved_before_any_hand_in_takes_the_new_lanes_branch() {
        let mut store = world();
        let conventions = crate::config::Conventions::default();
        store
            .write(|tx| {
                tx.insert_attempt(&gear_store::AttemptRow {
                    session_ref: None,
                    session_cli: None,
                    session_action: None,
                    sent_at: None,
                    project: "p".into(),
                    task: "T-9".into(),
                    n: 1,
                    seat: "p:web".into(),
                    generation: 1,
                    contract_version: 1,
                    adopted_version: 1,
                    pending_update: None,
                    state: gear_model::AttemptState::Abandoned,
                    candidate: None,
                    report: None,
                    safe_point: None,
                    started: NOW,
                    updated: NOW,
                })
            })
            .unwrap();
        let branch = store
            .read(|tx| task_branch_of(tx, &conventions, "p", "align", "T-9"))
            .unwrap();
        assert_eq!(branch, "align/t9");
    }
}

#[cfg(test)]
mod may_delete_tests {
    use super::{gear_made_branch, may_delete_branch};

    fn config(integration: &str) -> crate::config::ProjectConfig {
        crate::config::parse(&format!(
            r#"[project]
id = "selina"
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
name = "hull"
duty = "everything"
owns = ["src/"]
kind = "codex"
profile = "codex"

[conventions]
integration = "{integration}"
gate = "make test"
"#
        ))
        .unwrap()
    }

    /// MissHerAI 2026-11-17: the registered config named `dev`, and the
    /// reclaim deleted the project's real integration branch `selina/dev`.
    /// Only a branch made from one of GEAR's templates may be deleted.
    #[test]
    fn only_a_branch_gear_made_is_deletable() {
        let config = config("dev");
        for kept in [
            "selina/dev",
            "selina/main",
            "selina/release-1",
            "selina/docs/flow",
            "dev",
            "main",
            "staging",
            "other/hull/M1",
            "selina/docs/M1",
            "selina/hull/notes",
            "deck/t12",
        ] {
            assert!(!gear_made_branch(&config, "selina", kept), "{kept}");
        }
        for made in [
            "hull/t12",
            "hull/t12-v2",
            "review/t12",
            "selina/direction/t-12",
            "selina/feature/f-3",
            "selina/hull/M1",
            "selina/captain/between-voyages",
            "selina/merge/M1",
            "selina/review-4/M7.3",
        ] {
            assert!(gear_made_branch(&config, "selina", made), "{made}");
        }
    }

    /// The configured integration branch is never deletable, even when it
    /// matches a template.
    #[test]
    fn the_integration_branch_is_never_deletable() {
        let config = config("selina/dev/M1");
        assert!(!gear_made_branch(&config, "selina", "selina/dev/M1"));
    }

    #[test]
    fn a_shared_top_level_branch_is_never_deletable() {
        for shared in ["dev", "main", "staging", "refs/heads/dev", "/x", "x/"] {
            assert!(!may_delete_branch(shared), "{shared}");
        }
        for owned in ["p/dev", "p/hull/t9", "refs/heads/p/captain/M1", "hull/t10"] {
            assert!(may_delete_branch(owned), "{owned}");
        }
    }
}

#[cfg(test)]
mod landed_tests {
    use super::*;
    use std::process::Command;

    /// A scratch git repo: `git init` on `release`, one commit, and the
    /// identity every commit needs.
    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        run(&path, &["init", "-q", "-b", "release"]);
        run(&path, &["commit", "-q", "--allow-empty", "-m", "base"]);
        (dir, path)
    }

    /// Run git in `dir`, failing the test on a non-zero exit.
    fn run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.email=a@b", "-c", "user.name=a"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Commit an empty change with `message` on the current branch; its sha.
    fn commit(dir: &Path, message: &str) -> String {
        run(dir, &["commit", "-q", "--allow-empty", "-m", message]);
        run(dir, &["rev-parse", "HEAD"])
    }

    /// Commit a file `name` with `content` on the current branch; its sha.
    fn commit_file(dir: &Path, name: &str, content: &str) -> String {
        std::fs::write(dir.join(name), content).unwrap();
        run(dir, &["add", name]);
        run(dir, &["commit", "-q", "-m", &format!("add {name}")]);
        run(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn an_ancestor_is_landed() {
        let (_tmp, dir) = repo();
        let base = run(&dir, &["rev-parse", "HEAD"]);
        assert_eq!(landed_in(&dir, "release", &base), Ok(true));
    }

    #[test]
    fn a_squashed_commit_is_landed_by_its_trailer() {
        let (_tmp, dir) = repo();
        run(&dir, &["switch", "-q", "-c", "feature"]);
        let candidate = commit(&dir, "the work");
        let source = commit(&dir, "more work");
        run(&dir, &["switch", "-q", "release"]);
        commit(
            &dir,
            &format!("T-1: the goal\n\nGear-Candidate: {candidate}\nGear-Source: {source}"),
        );
        assert_eq!(landed_in(&dir, "release", &candidate), Ok(true));
        assert_eq!(landed_in(&dir, "release", &source), Ok(true));
        // The full sha resolves to itself, and a prefix resolves too.
        assert_eq!(landed_in(&dir, "release", &candidate[..7]), Ok(true));
    }

    #[test]
    fn an_unrelated_commit_is_not_landed() {
        let (_tmp, dir) = repo();
        run(&dir, &["switch", "-q", "-c", "feature"]);
        let unrelated = commit(&dir, "elsewhere");
        run(&dir, &["switch", "-q", "release"]);
        assert_eq!(landed_in(&dir, "release", &unrelated), Ok(false));
        // A commit git cannot resolve is not landed, not an error.
        assert_eq!(landed_in(&dir, "release", "deadbeef"), Ok(false));
    }

    #[test]
    fn adds_nothing_for_an_ancestor_and_for_a_squashed_branch() {
        let (_tmp, dir) = repo();
        assert_eq!(adds_nothing(&dir, "release", "release"), Ok(true));
        run(&dir, &["switch", "-q", "-c", "integration"]);
        commit_file(&dir, "a.txt", "a");
        run(&dir, &["switch", "-q", "release"]);
        // The same content landed on release by a squash: another commit, the
        // same tree.
        commit_file(&dir, "a.txt", "a");
        assert_eq!(adds_nothing(&dir, "release", "integration"), Ok(true));
        assert_eq!(added_paths(&dir, "release", "integration"), Ok(vec![]));
    }

    #[test]
    fn a_branch_with_a_change_of_its_own_adds_paths() {
        let (_tmp, dir) = repo();
        run(&dir, &["switch", "-q", "-c", "integration"]);
        commit_file(&dir, "a.txt", "a");
        commit_file(&dir, "b.txt", "b");
        run(&dir, &["switch", "-q", "release"]);
        commit_file(&dir, "a.txt", "a");
        assert_eq!(adds_nothing(&dir, "release", "integration"), Ok(false));
        assert_eq!(
            added_paths(&dir, "release", "integration"),
            Ok(vec!["b.txt".to_string()])
        );
    }
}
