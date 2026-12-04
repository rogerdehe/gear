//! Where a project's branches are handed over (local mode): through a git
//! remote, or in the one repository every seat's worktree belongs to.
//!
//! Every seat works in a linked worktree of one repository (Herdr worktrees),
//! so a commit on a task branch is already visible to every other seat as a
//! local branch. A remote is how teams share work, not something a hand-off
//! needs: a fresh `git init` repository has none, and a repository whose every
//! push needs a person (a fingerprint on each push) cannot be pushed by any
//! agent. In local mode (`[conventions] remote = ""`) GEAR reads
//! `refs/heads/<branch>` wherever it read `refs/remotes/<remote>/<branch>`,
//! fetches nothing, and moves a branch with a guarded `git update-ref` where it
//! pushed. No fake remote is made and nothing is written into git's config.
//!
//! A local move never touches a person's working tree: a branch checked out in
//! another worktree is refused with the worktree's path and the command a
//! person runs there ([`checked_out_elsewhere`]). In remote mode git itself
//! refuses a push into a checked-out branch; local mode gives the same safety
//! explicitly, since `update-ref` would move it silently.

use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where a project's branches are handed over: `[conventions].remote`.
///
/// `remote = "origin"` (the default) is [`Origin::Remote`]; `remote = ""` is
/// [`Origin::Local`]. Only the exact empty string is local mode: a name of
/// blanks stays a remote, which validation refuses (config.rs).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
pub enum Origin {
    /// A git remote of that name: hand-offs are pushed and fetched.
    Remote(String),
    /// No remote (local mode): hand-offs are local branches of the one
    /// repository.
    Local,
}

impl Default for Origin {
    fn default() -> Self {
        Origin::Remote(gear_model::layout::REMOTE.to_string())
    }
}

impl From<String> for Origin {
    fn from(name: String) -> Self {
        Origin::from_name(&name)
    }
}

impl From<&str> for Origin {
    fn from(name: &str) -> Self {
        Origin::from_name(name)
    }
}

impl Origin {
    /// The origin a config value names: `""` is local mode, anything else a
    /// remote of that name.
    pub fn from_name(name: &str) -> Origin {
        if name.is_empty() {
            Origin::Local
        } else {
            Origin::Remote(name.to_string())
        }
    }

    /// Whether this is local mode.
    pub fn is_local(&self) -> bool {
        matches!(self, Origin::Local)
    }

    /// The remote's name; `None` in local mode.
    pub fn name(&self) -> Option<&str> {
        match self {
            Origin::Remote(name) => Some(name),
            Origin::Local => None,
        }
    }

    /// The config value: the remote's name, or `""` in local mode.
    pub fn as_config(&self) -> &str {
        self.name().unwrap_or("")
    }

    /// How a message names where branches live: the remote's name, or "the
    /// local repository".
    pub fn label(&self) -> &str {
        self.name().unwrap_or("the local repository")
    }

    /// What a seat does with its work before it stops: `commit and push`, or
    /// `commit` in local mode, where nothing is pushed.
    pub fn commit_and_push(&self) -> &'static str {
        match self {
            Origin::Remote(_) => "commit and push",
            Origin::Local => "commit",
        }
    }

    /// The prefix of every branch ref: `refs/remotes/<remote>/` or
    /// `refs/heads/`.
    pub fn ref_prefix(&self) -> String {
        match self {
            Origin::Remote(name) => format!("refs/remotes/{name}/"),
            Origin::Local => "refs/heads/".to_string(),
        }
    }

    /// The full ref that holds `branch`: `refs/remotes/<remote>/<branch>` or
    /// `refs/heads/<branch>`.
    pub fn branch_ref(&self, branch: &str) -> String {
        format!("{}{branch}", self.ref_prefix())
    }

    /// The short name of `branch` as git and a message write it:
    /// `<remote>/<branch>` or `<branch>`.
    pub fn short(&self, branch: &str) -> String {
        match self {
            Origin::Remote(name) => format!("{name}/{branch}"),
            Origin::Local => branch.to_string(),
        }
    }

    /// `git fetch [flags] <remote> <refspecs>` in `dir`; nothing in local
    /// mode, where every branch is already here. The error is git's words.
    pub fn fetch(&self, dir: &Path, flags: &[&str], refspecs: &[&str]) -> Result<(), String> {
        let Origin::Remote(name) = self else {
            return Ok(());
        };
        let mut args = vec!["fetch"];
        args.extend_from_slice(flags);
        args.push(name);
        args.extend_from_slice(refspecs);
        run(dir, &args).map(|_| ())
    }

    /// Fetch `branch` into the ref [`Origin::branch_ref`] names (forced, as a
    /// tracking ref is); nothing in local mode.
    pub fn fetch_branch(&self, dir: &Path, branch: &str) -> Result<(), String> {
        let spec = format!("+refs/heads/{branch}:{}", self.branch_ref(branch));
        self.fetch(dir, &["--quiet"], &[&spec])
    }

    /// Fetch every branch into its tracking ref, pruning the ones the remote
    /// deleted; nothing in local mode.
    pub fn fetch_all(&self, dir: &Path) -> Result<(), String> {
        let spec = format!("+refs/heads/*:{}*", self.ref_prefix());
        self.fetch(dir, &["--prune"], &[&spec])
    }

    /// The commit `branch` is at, as `dir` sees it now (no fetch); `None` when
    /// the ref does not exist.
    pub fn tip(&self, dir: &Path, branch: &str) -> Option<String> {
        run(
            dir,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{}^{{commit}}", self.branch_ref(branch)),
            ],
        )
        .ok()
        .filter(|sha| !sha.is_empty())
    }

    /// The branches under `prefix` (short names, without the remote), as
    /// `dir` sees them now.
    pub fn branches(&self, dir: &Path, prefix: &str) -> Vec<String> {
        let pattern = format!("{}{prefix}", self.ref_prefix());
        let strip = self.ref_prefix();
        run(dir, &["for-each-ref", "--format=%(refname)", &pattern])
            .map(|out| {
                out.lines()
                    .filter_map(|line| line.trim().strip_prefix(&strip))
                    .filter(|name| *name != "HEAD")
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Move the local branch `branch` to `new` (local mode's push): fast-forward
/// only, and guarded — `git update-ref refs/heads/<branch> <new> <old>` fails
/// when the branch moved after it was read, so a merge train that lost the
/// race fails exactly as its push would (`non-fast-forward`). A branch that
/// does not exist yet is created (the old value is "none").
///
/// A branch checked out in a worktree other than `dir`'s is never moved: the
/// error names the worktree and the command a person runs there. `dir`'s own
/// checkout of the branch moves only when it already stands on `new`.
pub fn move_branch(dir: &Path, branch: &str, new: &str) -> Result<(), String> {
    let new = run(
        dir,
        &["rev-parse", "--verify", &format!("{new}^{{commit}}")],
    )?;
    guard_checkout(dir, branch, &new)?;
    let reference = format!("refs/heads/{branch}");
    let old = run(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{reference}^{{commit}}"),
        ],
    )
    .ok()
    .filter(|sha| !sha.is_empty());
    match old {
        Some(old) if old == new => Ok(()),
        Some(old) => {
            if !ancestor(dir, &old, &new) {
                return Err(format!(
                    "! [rejected] {new} -> {branch} (non-fast-forward): {branch} moved to {old}"
                ));
            }
            run(dir, &["update-ref", &reference, &new, &old])
                .map(|_| ())
                .map_err(|error| {
                    format!("! [rejected] {new} -> {branch} (non-fast-forward): {error}")
                })
        }
        None => run(dir, &["update-ref", &reference, &new, ""]).map(|_| ()),
    }
}

/// Delete the local branch `branch` (local mode's remote delete), guarded like
/// [`move_branch`]: only a branch GEAR may delete
/// ([`crate::base::may_delete_branch`]), never one checked out in any
/// worktree, and only at the commit it was read at. A branch already gone
/// counts as deleted.
pub fn delete_branch(dir: &Path, branch: &str) -> Result<(), String> {
    if !crate::base::may_delete_branch(branch) {
        return Err(format!(
            "{branch} is a shared branch: GEAR deletes only the branches it made"
        ));
    }
    if let Some(path) = checked_out(dir, branch) {
        return Err(format!(
            "{branch} is checked out in {}, so it stays",
            path.display()
        ));
    }
    let reference = format!("refs/heads/{branch}");
    let Some(old) = run(dir, &["rev-parse", "--verify", "--quiet", &reference])
        .ok()
        .filter(|sha| !sha.is_empty())
    else {
        return Ok(());
    };
    run(dir, &["update-ref", "-d", &reference, &old]).map(|_| ())
}

/// The worktree of `dir`'s repository that has `branch` checked out, other
/// than `dir`'s own; `None` when there is none.
pub fn checked_out_elsewhere(dir: &Path, branch: &str) -> Option<PathBuf> {
    let own = toplevel(dir);
    worktrees_on(dir, branch)
        .into_iter()
        .find(|path| own.as_ref() != Some(&canonical(path)))
}

/// Any worktree of `dir`'s repository that has `branch` checked out, `dir`'s
/// own included.
pub fn checked_out(dir: &Path, branch: &str) -> Option<PathBuf> {
    worktrees_on(dir, branch).into_iter().next()
}

/// What every refusal of a checked-out branch says, so a caller can tell it
/// from a race: it stands until a person acts.
pub const CHECKED_OUT: &str = "a worktree GEAR does not change";

/// The words for a branch GEAR may not move because a person's checkout has
/// it: the worktree, and the command that brings it there.
pub fn checked_out_reason(branch: &str, path: &Path, new: &str) -> String {
    format!(
        "{branch} is checked out in {path}, {CHECKED_OUT}: run `git -C {path} merge --ff-only {new}` there to move it",
        path = path.display()
    )
}

/// Refuse a move of `branch` checked out in another worktree, or in `dir`'s
/// own unless it already stands on `new`.
fn guard_checkout(dir: &Path, branch: &str, new: &str) -> Result<(), String> {
    if let Some(path) = checked_out_elsewhere(dir, branch) {
        return Err(checked_out_reason(branch, &path, new));
    }
    if checked_out(dir, branch).is_some() {
        let head = run(dir, &["rev-parse", "HEAD"]).unwrap_or_default();
        if head != new {
            return Err(checked_out_reason(branch, dir, new));
        }
    }
    Ok(())
}

/// The worktrees (`git worktree list --porcelain`) that have `branch` checked
/// out.
fn worktrees_on(dir: &Path, branch: &str) -> Vec<PathBuf> {
    let Ok(listed) = run(dir, &["worktree", "list", "--porcelain"]) else {
        return Vec::new();
    };
    let wanted = format!("branch refs/heads/{branch}");
    let mut path = None;
    let mut found = Vec::new();
    for line in listed.lines() {
        if let Some(rest) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(rest.trim()));
        } else if line.trim() == wanted {
            if let Some(path) = path.take() {
                found.push(path);
            }
        }
    }
    found
}

/// `dir`'s worktree root, canonical.
fn toplevel(dir: &Path) -> Option<PathBuf> {
    run(dir, &["rev-parse", "--show-toplevel"])
        .ok()
        .map(|top| canonical(Path::new(&top)))
}

/// A path with its links resolved (a temp folder is `/private/var/...` on
/// macOS), or the path itself when it cannot be.
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Whether `old` is an ancestor of `new`.
fn ancestor(dir: &Path, old: &str, new: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["merge-base", "--is-ancestor", old, new])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// Run git in `dir`: the trimmed stdout, or git's words.
fn run(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|error| format!("cannot run git in {}: {error}", dir.display()))?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if said.is_empty() {
            format!("git {} failed in {}", args.join(" "), dir.display())
        } else {
            said
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Whether the repository in `dir` has no git remote at all (`git remote`
/// prints nothing): what registration writes local mode for. A directory git
/// cannot read is not that.
pub fn has_no_remote(dir: &Path) -> bool {
    matches!(run(dir, &["remote"]), Ok(out) if out.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A repository on `dev` with one commit, and a linked worktree on
    /// `p/hull/t1` one commit ahead: local mode's two seats.
    fn repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let scratch = tempfile::tempdir().unwrap();
        let main = scratch.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        for args in [
            vec!["init", "-q", "-b", "dev"],
            vec!["config", "user.email", "t@t"],
            vec!["config", "user.name", "t"],
            vec!["commit", "-q", "--allow-empty", "-m", "one"],
        ] {
            run(&main, &args).unwrap();
        }
        let lane = scratch.path().join("lane");
        run(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "p/hull/t1",
                &lane.to_string_lossy(),
            ],
        )
        .unwrap();
        run(&lane, &["commit", "-q", "--allow-empty", "-m", "two"]).unwrap();
        (scratch, main, lane)
    }

    #[test]
    fn an_empty_name_is_local_mode_and_a_name_is_a_remote() {
        assert_eq!(Origin::from_name(""), Origin::Local);
        assert_eq!(Origin::from_name("origin"), Origin::default());
        assert_eq!(Origin::from_name(" "), Origin::Remote(" ".into()));
        let local = Origin::Local;
        assert_eq!(local.branch_ref("dev"), "refs/heads/dev");
        assert_eq!(local.short("dev"), "dev");
        assert_eq!(local.as_config(), "");
        let remote = Origin::default();
        assert_eq!(remote.branch_ref("dev"), "refs/remotes/origin/dev");
        assert_eq!(remote.short("dev"), "origin/dev");
    }

    #[test]
    fn a_local_move_refuses_a_branch_another_worktree_has_checked_out() {
        let (_scratch, main, lane) = repo();
        // `dev` is checked out in the main checkout: the lane may not move it.
        let reason = move_branch(&lane, "dev", "HEAD").unwrap_err();
        let path = canonical(&main);
        assert!(reason.contains(&path.display().to_string()), "{reason}");
        assert!(reason.contains("merge --ff-only"), "{reason}");
        // Detached, the main checkout no longer holds it: the move goes through.
        run(&main, &["switch", "-q", "--detach"]).unwrap();
        move_branch(&lane, "dev", "HEAD").unwrap();
        assert_eq!(
            Origin::Local.tip(&main, "dev"),
            Origin::Local.tip(&lane, "p/hull/t1")
        );
    }

    #[test]
    fn a_local_move_is_fast_forward_only_and_delete_spares_checkouts() {
        let (_scratch, main, lane) = repo();
        run(&main, &["switch", "-q", "--detach"]).unwrap();
        // A side commit on `dev` that the lane's work does not carry.
        run(&main, &["commit", "-q", "--allow-empty", "-m", "side"]).unwrap();
        move_branch(&main, "dev", "HEAD").unwrap();
        let reason = move_branch(&lane, "dev", "HEAD").unwrap_err();
        assert!(reason.contains("non-fast-forward"), "{reason}");
        // The lane's branch is checked out in the lane: it stays.
        assert!(delete_branch(&main, "p/hull/t1").is_err());
        assert!(delete_branch(&main, "dev").is_err());
        run(&lane, &["switch", "-q", "--detach"]).unwrap();
        delete_branch(&main, "p/hull/t1").unwrap();
        assert_eq!(Origin::Local.tip(&main, "p/hull/t1"), None);
        // Gone already counts as deleted.
        delete_branch(&main, "p/hull/t1").unwrap();
    }
}
