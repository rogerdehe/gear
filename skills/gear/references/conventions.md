# Working conventions (`gear --skill conventions`)

The one default way of working every GEAR project shares. The captain and every lane read the same text.

## 1. A project, a voyage, a lane

- A **project** is one piece of work with a goal: a new product, or one requirement inside an existing repo (then the project gets a short name, e.g. `billing-v2`, and its own integration branch cut from the mainline). Two projects on one repository never share an integration branch, since two voyages on one branch cannot be released apart. A project that names none there gets `<project>/dev`: registration writes it into its config and, when the remote has no such branch, cuts it from the release branch (push it first from another commit if the user chose one). A project may name its own (`testing`, `billing-v2/dev`…); naming the other project's branch is refused. The CI takes the branch from `$GEAR_GATE_INTEGRATION`. Its code may be one git repository or a folder of several (§9).
- A **voyage** is one milestone: a `done:` sentence, a `bar:`, an `eta:` style, and its own folder `gear/voyages/<milestone>/` holding its plan (`plan.md`), its `reports/` and its `reviews/`. Its id is any word without spaces (`M1`, `sprint-3`, `2026-q4`); this guide writes `M<n>`. The folder is a convention too (`voyage_dir`, §3).
- A **lane** is a long-lived agent with a declared **duty** (one sentence) and **owned paths**; lanes never own the same path. A lane whose duty cannot be stated is not opened. A changed duty is a new lane, not a rename.
- A **temp worker** (today: a reviewer) starts clean for one job and ends with one deliverable. Clean context always comes from a new session, never from clearing an old one.

## 2. Names

| Object | Rule | Example |
|---|---|---|
| Lane | one short word from its duty | `engine`, `data` |
| Agent / workspace | `<project>-<lane>` (≤ 32 chars) | `acme-engine` |
| Reviewer seat (workspace) | `<project>-review-<k>` | `acme-review-1` |
| Reviewer agent (one job) | `<project>-review-<k>` (its seat's name; the task under review shows in its title, `Review T-<n>`) | `acme-review-1` |
| Captain | `<project>-captain` | `acme-captain` |
| Task | `T-<n>` in text, `t<n>` in branches | `T-12`, `engine/t12` |

Names are derived, never invented (`lane-a`, `agent-3`, `bot` are not allowed).

## 3. Branches

| Branch | Role |
|---|---|
| `main` (release) | released state; reaches it only through the user's decision at a voyage's end. GEAR's work ends on the integration branch: it never merges into the release branch or asks anyone to, and what follows (a deploy, a human review, a release) is the project's |
| `dev` (integration) | always builds and passes the gate; the engine merges passed tasks into it |
| `<lane>/t<n>` | a task branch, cut from the latest integration branch of the lane's repo, pushed as you commit, deleted after the merge |
| `home/<lane>` | the anchor of a lane's long-lived worktree; never committed to |

Lanes create, switch and push their own task branches only. They never merge, rebase shared branches, push `dev`/`main`, force-push or delete branches. They never run `git stash`: every worktree of the repository shares one stash, so a stash can carry their work to another lane or theirs to them — work set aside is committed on the task branch and pushed.

The branch names, the remote and the voyage folder are configuration: a project names its own in `[conventions]`, as templates with the placeholders filled in. These are the defaults (the names GEAR itself uses):

| `[conventions]` | Default | Filled in |
|---|---|---|
| `integration` / `release` / `staging` | `dev` / `main` / none | — |
| `task_branch` | `{lane}/t{n}` | `{project}`, `{lane}`, `{n}` |
| `review_branch` | `review/t{n}` | `{project}`, `{lane}`, `{n}` |
| `seat_branch` | `{project}/{seat}/{voyage}` | `{project}`, `{seat}`, `{voyage}` (`between-voyages` when no voyage is under way) |
| `remote` | `origin` | — (the git remote a hand-in is checked against; `""` is local mode: no remote, every hand-off is a local branch of the one repository and nothing is pushed — registration writes it for a repository with no remote, and `[github]` needs a remote) |
| `voyage_dir` | `gear/voyages/{milestone}` | `{project}`, `{milestone}`; its `plan.md`, `reports/` and `reviews/` |
| `merge_method` | `squash` | — (`squash`: one commit per task, a feature replays its tasks' commits; `merge`: merge commits) |
| `merge_message` | `merge({task}): {source}` | `{project}`, `{task}`, `{source}` |
| `review_message` | `review({task}): {what}` | `{project}`, `{task}`, `{attempt}`, `{what}` |
| `plan_message` | `{milestone}: {what}` | `{project}`, `{milestone}`, `{what}` |

A task's merge lands as one commit on the integration tip by default (`merge_method = "squash"`): subject `T-n: <goal>`, the lane's commit subjects in the body, and the trailers `Gear-Task`, `Gear-Attempt`, `Gear-Candidate` and one `Gear-Source` per merged commit. A feature's integration task replays its members' commits onto the integration tip, one commit per member, each carrying `Gear-Task`; a replay that conflicts falls back to one squashed commit. With `merge_method = "merge"` the engine keeps merge commits, as before. The trailers are how GEAR finds a landed commit whose own sha is no ancestor of the branch (a squash): the lost-merge scan, the coverage report, the plan's merged check and the branch sweep read them.

## 4. Worktrees — always through Herdr

Herdr creates and removes every worktree; its config decides the path. A lane keeps one worktree for life (its build cache persists); a reviewer seat keeps one between jobs. One agent, one worktree. Nobody edits in the main checkout. Removing a worktree, closing a session and deleting a branch are separate acts; nothing uncommitted or unmerged is ever thrown away.

A lane's worktree holds only its repo (§9).

## 5. The lane's task loop

0. **Start.** The delivery names the task, its branch and its packet: run `gear` first, then in the lane's repo (§9) `git fetch origin && git switch -c <branch> origin/<integration>` (or switch back to it for a rework). The delivery names `origin`; a project whose remote is called otherwise (`[conventions].remote`) fetches from that name, and one in local mode names no remote: `git switch -c <branch> <integration>`.
1. **Orient.** Read the packet completely (goal, acceptance, the voyage's `done:`/`bar:`), the files it names, the recent history of the area.
   **You implement; you never design.** When the packet is unclear, contradicts the design or a message, or you catch yourself weighing two readings, stop at once and ask (§6) with your default, then go on with the default. A design question is the captain's work, not yours.
2. **Reproduce before fixing** a bug. If you cannot observe it, your model is wrong: ask.
3. **Implement the minimum** the goal needs. No side refactors; what you notice goes into the brief under "Out of scope".
4. **Verify at the depth the change deserves:**

   | Change | Minimum |
   |---|---|
   | docs, pure refactor | build clean + tests of the touched unit |
   | logic | the unit's tests + its callers' tests |
   | interface | the above + every test using a fake of it |
   | process, IO, an external tool or agent | the above + one run in the real environment, stated in the brief |
   | schema / migration | migrate a real database + the store's tests |

   A bug fix is shown red before, green after. The same failure three times → `gear send --kind question`; do not grind.
5. **One branch per task, every round.** Commit small and push to the task's branch at least every 15 minutes; each commit builds. A rework continues on the same branch — never a new one. Before handing in, merge (never rebase) the latest integration branch into it, build, and push: the engine merges only what is on `origin/<lane>/t<n>`.
6. **Hand in** with the exact command in your packet; the result text is the final brief:

   ```
   Scope: <task> — <what shipped, one line>
   Files: <path> — <what/why>, one line each
   Verification: <command> → <result>, one line each
   Open questions: <…> | none
   Out of scope: <noticed, not touched> | none
   ```

   Add `--friction "<what cost time the captain could fix>"` to a result or review when applicable; it is required when the round exceeds its budget. Include a missing permission, slow build or test, unclear contract, missing tool or fixture, or costly step, and the checks the captain asked for when they took a fifth of the round or more (name them and their minutes). **Then end your turn.** The next task is delivered as soon as you are idle.
7. **Rework comes first.** A sent-back task is delivered before new work; do exactly the rework note.

When GEAR asks at the estimate, answer with `gear send --kind progress --task T-<n> --attempt <a> --contract <c> --left <minutes> --blocker "<what stops you, or none>" "<done; left>"`, then continue. To wait for another task's merge, send `gear send --kind blocked --task T-<n> --attempt <a> --contract <c> --on T-<m> "<done; what waits>"`; GEAR pauses the clock and resumes this session when it lands.

## 6. Asking for a decision

```
Question: <one sentence>
Options: <a> | <b> | <c>
Context: <the facts, bulleted>
Default: <the option you take if no answer comes, or "block">
```

Send it with `gear send --kind question`, then continue with other ready work if there is any. Architecture and scope questions always go to the captain.

## 7. Review and merge (what the engine does)

- A hand-in starts a temp reviewer on a different model from the writer's, on a local branch `review/t<n>`; it pushes its review commit onto the task's branch, so no review branch reaches the remote. What it delivers: `gear --skill review`.
- A **pass** is settled and merged by the engine: it merges the candidate into the integration branch of the task's repo, runs that repo's gate (`[[repos]].gate`, falling back to `[conventions].gate`), pushes, and deletes the task branch (and an old review branch, if one is left). A merge that fails (conflict, red gate) goes to the captain once.
- A **fail** goes to the captain, who judges it against the bar and writes the rework (`gear --skill course`).
- Status comes from facts: an attempt exists → in progress; handed in → in review; merged → done. "The agent said done" is not a fact.

## 8. Overridable (`[conventions]`)

```toml
[conventions]
integration = "dev"     # the integration branch
release = "main"        # the release branch
gate = "make test"      # the project's own build + test, run before every merge; no default; when it could not judge (a CI service refused a request) it exits 75 or, behind a wrapper such as make that hides that code, creates the file $GEAR_GATE_TEMPFAIL names: the merge is retried, not failed
merge_parallel = 1      # how many merges gate at once (a merge train); default 1: one after the other
merge_batch = 1         # how many passed merges are merged together and gated once (a batch merge); default 1
feature_branch = "{project}/feature/{feature}"  # the branch a feature's members merge into; a template that must name {feature}; default {project}/feature/{feature}
feature_check = "make check"  # run on the feature branch after a member merges; default none
feature_max_tasks = 10  # at most this many tasks in one feature; more is a voyage of its own; default 10
standalone_max_tasks = 8  # a voyage may hold this many tasks outside any feature; more at departure, or an apply adding more, is refused without a `standalone:` decision; default 8, 0 = no check
max_task_min = 60       # no task is planned longer than this; a plan that asks for more is refused
branch_max_age_min = 120  # a task branch older than this is named to the captain
branch_max_per_lane = 3   # more than lanes × this open-voyage task branches is named to the captain
push_interval_min = 20    # a lane this long without a push is asked to tell the captain why
push_reply_min = 10       # its time to answer; no answer is an urgent item to the captain
scratch_dir = "~/gear-scratch"  # where a seat's temp files go; default none: <worktree>/.gear/tmp
worktree_setup = "cd web && npm ci"  # run once in each worktree GEAR opens for a lane or reviewer, before its agent starts, and in the merge worktree before every gate; default none
```

Each seat GEAR starts gets its own scratch directory and `TMPDIR` points at it, so temp files — the agent's own, a build's, a test's — land there and never in the system temp directory: `scratch_dir` names the parent (`<scratch_dir>/<project>/<seat>`, `~` is the home folder), and without it the seat's worktree holds them in `.gear/tmp`, which GEAR adds once to the repository's `info/exclude`. The directory is removed when the seat is released or retired; the worktree and its build cache stay.

**Merges land one after the other on the integration branch;** with `merge_parallel` above 1 they gate side by side as a train: each merge is built on the commit the merge ahead of it will land, so every gate checks the branch exactly as it will be, and they land in that order, each a fast-forward of the one before. A gate that says no fails its merge as it would alone, and the merges behind it go back to the queue and gate again from the new tip; a merge that cannot be built (a conflict) steps aside and the next one is built in its place. Raise it only as far as the gate can run side by side: a gate that runs on this machine takes its cores each time, a gate that runs in a remote CI takes that CI's concurrent runs. Pull-request mode always lands one merge at a time. With `merge_batch` above 1 the passed merges are merged together and gated once and land together. A gate may write the repo-relative paths whose tests failed, one per line, to the file `$GEAR_GATE_FAILED` names, and the task whose changes match them is the one that fails, the others merge again. Beside it, every gate run is told what it judges: `$GEAR_GATE_PROJECT` (the project id), `$GEAR_GATE_INTEGRATION` (the integration branch it merges into: a CI that compares a candidate with the integration branch reads it here, never a name written into the CI), `$GEAR_GATE_ROUND` (the id of the run's first merge op, lowercase without the dash, e.g. `o6543`) and `$GEAR_GATE_TASKS` (the task ids of the merges the run judges, space-separated, in merge order, e.g. `T-637 T-646 T-662`). A gate that runs CI elsewhere names its CI branch `<project>/gate/<round>` and puts the tasks in the CI run's title, so every gate branch has an owner and every run says what it judged.

`max_task_min` (default 60) caps a task's `estimate:`: a lane works unattended and is reviewed only at its hand-in, so a task of hours is a stretch nobody checks and one wrong turn costs all of it — bigger work is cut into tasks of at most `max_task_min`, each with its own test cycle (`gear --skill decompose` §1 rule 5). A rework estimate (`estimate=` on a fail verdict) is not capped.

The engine sweeps the remote every 10 minutes. A cancelled task's branches are deleted (the captain is told each commit, so one can be restored). A task branch older than `branch_max_age_min` (default 120), or more task branches of the open voyages than lanes × `branch_max_per_lane` (default 3: two hand-ins out and one sent back), is named to the captain in one urgent item: a voyage's branch is meant to merge within that time, so its work is stuck and the captain decides — get it reviewed and merged, finish the rework first, or cancel the task.

`[conventions] task_branch` (default `{lane}/t{n}`) and `review_branch` (default `review/t{n}`, local to the reviewer's worktree) name the branches; `{project}`, `{lane}`, `{n}` are filled in, e.g. `task_branch = "{project}/{lane}/t{n}"`. `seat_branch` (default `{project}/{seat}/{voyage}`, project / seat / voyage, as a task is project / lane / task) names the branch of each seat's own worktree, and of the merge worktree as seat `merge`, so Herdr names the worktree `<project>-<seat>` and `prometheus/web/M6.2` sits beside the lane's task branches `prometheus/web/t675` instead of above them, one branch per voyage (`between-voyages` when no voyage is under way). Re-apply the config after changing it: GEAR renames the branch of each seat's worktree that still stands on the old name (`git branch -m`, and on the remote when it was pushed), and names a seat whose worktree is on another branch instead of touching it.

The gate has no default: GEAR cannot know another project's build and test, so a project that names none is refused at `gear admin init` until it does (`npm test`, `go test ./...`, `cargo test`, `make test` — whatever the project already runs,  exits non-zero on any failure and runs in seconds).

A repo may also carry a `[github]` mode (issues in, pull requests out); what the engine writes there and when: `gear --skill github`.

Everything else here is not overridable.

## 9. A project of several repos

A project may be one git repository or a folder of several. The config names the repos; a lane names the repo it works in.

```toml
[[repos]]
name = "api"                 # [a-z][a-z0-9-]*, unique
path = "services/api"        # relative to project.repo
integration = "dev"          # optional; defaults to [conventions]
release = "main"             # optional
gate = "make test"           # optional; else [conventions].gate, which then must be named

[[lanes]]
name = "api"
duty = "The API service"
owns = ["src/"]              # relative to the lane's repo
repo = "api"                 # the [[repos]] entry; without it the project root
```

A lane without a `repo` works in the project root, exactly as before.

A lane may also run its own model and CLI instead of `[models] lanes`: a `models` list in its `[[lanes]]` block replaces the lane chain for that lane alone, its first entry being the model the engine starts and restarts it on (and the one the quota policy walks). E.g. two lanes on one model, one on another, one on a CLI of its own:

```toml
[models]
lanes = ["provider/fast-model"]

[[lanes]]
name = "api"
duty = "The API service"
owns = ["src/"]
repo = "api"
models = [{ model = "<model-id>", cli = "pi" }]   # pi | codex | opencode | claude

[[lanes]]
name = "web"
duty = "The web client"
owns = ["app/"]
models = [{ model = "<other-model-id>", cli = "codex" }]
```

- A lane's worktree holds only its repo: it is cut from that repo's integration branch, reviewed against it and merged into it with that repo's gate.
- `owns` paths are relative to the lane's repo, so two lanes may own the same path in two repos.
- A repo may have several lanes, each owning its own paths. A task changes one repo; a requirement that crosses repos is cut into a contract task first, then one task per repo (`gear --skill decompose`).

## 10. Role charters

At kickoff the captain proposes, and the user confirms with the staffing, one charter per role: for each lane and for the reviewers, written for the agent and model that role runs. A lane on a fast, simple agent implements its packet without designing; a lane on a strong agent and model designs inside its own task and owned paths and still never decides for the whole project; the captain always holds the whole picture.

A charter is configuration, not code: `charter = """…"""` in a lane's `[[lanes]]` block, `charter = """…"""` under `[temps]`. The fixed rules that ship with the skill (`references/rules/lane.md`, `references/rules/review.md`) hold a role's stance and the GEAR working rules (asking, pushing, reporting) every seat keeps: a charter replaces the stance, the working rules are always rendered, and a role that names no charter renders as the fixed file does today. GEAR renders the result into the seat's own rules file (`rules/lanes/<lane>.md`, `rules/review.md`) together with the voyage's `done:` and `bar:`, and gives it to the agent once per conversation: at a new session, never again in a resumed one, which already holds the charter it started with. The captain's guide (`gear --skill captain`) stays a skill topic, with the captain's hand-fix and urgent-fix text.
