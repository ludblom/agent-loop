# agent-loop

An edit/test/iterate harness around Claude Code headless mode (`claude -p`),
written in Rust. It is the first building block of a larger system: a person
labels a GitHub issue `agent:ready`, and a pipeline of agents (plan, implement,
review, CI fix) running in Kubernetes takes it to a reviewed, CI-green pull
request. A person always merges. The target design and its decisions are in
`docs/architecture.md`; read it before working on anything beyond the harness
loop.

## Design principles

- The harness never trusts the agent's own claim of success. After every Claude
  Code run it verifies independently: it runs the configured checks itself and
  applies guardrails.
- Guardrails catch fake fixes: fewer tests than the baseline, removed `#[test]`
  functions, new `#[ignore]` attributes, edits under protected paths, and the
  agent committing. Add new guardrails in code rather than in the prompt alone.
- Task text (issue titles and bodies) and, later, comments and log content are
  untrusted data. They go inside delimiters in the prompt and are never treated
  as instructions. Agent text posted to GitHub has its `@` mentions defused.
- Every run happens in its own git worktree on a new branch. The agent never
  touches the user's checkout and never commits; the harness commits after
  verification passes.
- Every loop has explicit stop conditions: success, agent reports `blocked`, no
  progress, iteration cap, cost cap, timeout, cancellation. A stop that isn't
  success hands the task back to a person.
- Commands print a JSON report and exit non-zero unless they succeeded, so the
  controller (and later a Kubernetes Job) can call them as a step.

## Current state

Steps 1–4 of the roadmap are done. Subcommands:

- `run`: a task on a local repository; commits to a new `agent-loop/<id>`
  branch.
- `plan`, `implement [--pr <n>]`, `review --pr <n>`: the stages for a GitHub
  issue, run as the GitHub App in a fresh clone. `plan` posts a plan comment,
  `implement` opens a draft PR that starts with `Closes #<n>` (or, with `--pr`,
  pushes a fix for the latest review to that PR), `review` posts a PR review.
  Stages print a JSON report and never touch labels.
- `scripts/add-repo.sh <owner/repo>`: onboards a repo (App installation check,
  labels, a PR adding `.agent-loop/config.toml`, controller config entry). The
  installation check signs an App JWT with `openssl`, because `gh`'s OAuth token
  cannot list App installations.
- `controller`: polls the repos in `~/.config/agent-loop/config.toml` for
  `agent:ready`, runs one stage at a time per job as a child process, routes
  plan → implement → review (→ implement → review, bounded by
  `max_review_rounds`) and owns all labels and issue comments.

Modules:

| Module        | Responsibility                                                                   |
| ------------- | -------------------------------------------------------------------------------- |
| `cli`         | Subcommands and their arguments                                                  |
| `settings`    | `.agent-loop/config.toml` merged with CLI overrides                              |
| `harness`     | The loop and its stop conditions                                                 |
| `claude`      | Invoking `claude -p`; a `Role` per stage holds its tools and reply schema        |
| `checks`      | Running checks, parsing `cargo test` counts                                      |
| `guardrails`  | Guardrail violations                                                             |
| `prompts`     | Prompt builders                                                                  |
| `process`     | Child processes with timeouts and cancellation that kill the whole process group |
| `cancel`      | SIGINT/SIGTERM flag checked by `process` and the controller                      |
| `worktree`    | Worktree, diff, commit; `BRANCH_PREFIX`                                          |
| `git`         | Git commands, authenticated clone and push (token via env vars, never in URLs)   |
| `github/`     | App JWT and installation tokens, REST calls via `ureq`                           |
| `stages/`     | The plan, implement and review stages, plan/review markers, the stage report     |
| `controller/` | The reconcile loop, `pipeline::next` routing, config, SQLite store, `Executor`   |
| `labels`      | The `agent:*` label names                                                        |
| `paths`       | Default file locations                                                           |
| `report`      | The JSON report                                                                  |

Behaviour worth knowing:

- The repo config is read with `git show` from the base commit (`run`) or the
  default branch (stages), never from the worktree. `.agent-loop/` is always
  protected, unknown config keys are errors, and an empty `checks` list is
  refused.
- Defaults: checks `cargo build --all-targets` and `cargo test`, $5 and 5
  iterations per run, 900 s per check, 1800 s per agent run.
- A `no_progress` stop with an empty diff includes the agent's reason, capped at
  300 characters and cut at a sentence end.
- If a check fails in the baseline, the run stops with `baseline_failed` before
  any agent run, unless `allow_failing_baseline = true` (repo config) or
  `--allow-failing-baseline` is set, for tasks that fix a failing check.
- The implement stage sets `CARGO_TARGET_DIR` to a per-repo cache,
  `~/.cache/agent-loop/target/<owner>/<repo>`, for its checks and for Claude
  Code's own cargo runs. `run` keeps cargo's default `target/` in the worktree.
- Controller: an issue is eligible when it has `agent:ready` and none of
  `agent:working`, `agent:needs-human` or `agent:done`. A new job starts at
  `plan`, or at `review` if an open agent PR already closes the issue. Removing
  `agent:ready` cancels its job. If a person with write access reviewed the open
  agent PR's latest commit ("Request changes" or "Comment"), the job starts at
  `implement --pr` instead, with that review as input. To retry, a person
  removes `agent:needs-human` (or `agent:done`, after reviewing the PR). Each
  issue is started at most 3 times per 24 hours. Jobs whose lease expires, or
  whose stage ends without a report, are labelled `agent:needs-human`.
- Routing is the pure function `controller::pipeline::next(job, report)`. After
  review number _k_ requests changes, the job hands off to a person when
  _k_ > `max_review_rounds` (default 2), else runs implement again.
- `agent:done` means the agent reviewer approved; the PR stays a draft until
  the CI stage exists. Done jobs become `merged` or `closed` when the PR does.
- Plans and reviews are found by a marker on their first line
  (`<!-- agent-loop:plan -->`, `<!-- agent-loop:review <verdict> -->`) and only
  trusted when posted by the App's `<slug>[bot]` login. The App cannot approve
  its own PR, so reviews are posted with event `COMMENT`.
- Plan and review run Claude Code with read-only tools; the stage fails if the
  checkout is dirty or HEAD moved afterwards.
- Job state is in SQLite at `~/.local/share/agent-loop/jobs.db` (`jobs` and
  `events` tables); a partial unique index allows one active job per issue.
  Schema changes go in `MIGRATIONS` in `controller/store.rs`, tracked by
  `PRAGMA user_version`.
- Verified against Claude Code 2.1.348: `--json-schema` output arrives in
  `structured_output`, `total_cost_usd` on a `--resume` run is per invocation,
  and permission patterns use the space form, e.g. `Bash(cargo test *)`.

Known gaps:

- A cancelled job's cost is not recorded (it is killed before it reports).
- If the controller is killed with SIGKILL, its running stages carry on as
  orphans and still post their plan, PR or review; the job then ends `lost`.
- Cost is capped per stage run (`max_cost_usd`), not per job across stages.
- Human review feedback is limited to reviews on the PR's latest commit; plain
  PR conversation comments (not part of a review) are ignored.
- The shared target directory is never cleaned, and code from one run's build
  scripts can leave artifacts that later runs on the same repo reuse.
- Verified live on 2026-12-17 (poker_player#2, Claude Code 2.1.351): plan →
  implement → review → approved → `agent:done` → merged, $0.02 with Haiku.
  `implement --pr` was verified by hand on poker_player PR #6 with a
  request-changes review posted as the App. Human review feedback was verified
  on poker_player#7: a person's "Request changes" on PR #8 plus removing
  `agent:done` started a job at implement, and the agent reviewer approved the
  fix with the request in scope. The shared target dir was used. Not yet seen
  live: the controller routing a change request from the agent reviewer, and
  the round-limit hand-off. With small, clear issues the Haiku reviewer has so
  far always approved.
- The PR body rounds cost to two decimals, so cheap runs show `$0.00`.

## Test setup

- Test repo: `ludblom/poker_player` (private, default branch `master`, local
  copy at `~/repo/poker_player`), a Rust 2024 binary crate that is meant to
  become a poker game: a table of 8, 7 of them bots of varying skill. Onboarded
  with `scripts/add-repo.sh`. Its `.agent-loop/config.toml` uses Haiku with a
  $0.50 cap per stage, checks build, test and clippy (`-D warnings`), and
  protects `.github/`. The old sandbox `ludblom/agent-loop-sandbox` was deleted.
- Before filing a test issue, check against the code that it really needs a
  change; several suggested issues turned out to be already handled.
- GitHub App `agent-loop-personal`, App ID 6265318 (created 2026-12-17 to
  replace the deleted `agent-loop-ludblom`). Key at
  `~/.config/agent-loop/app.pem`.
- The controller config at `~/.config/agent-loop/config.toml` watches
  `poker_player` and polls every 60 s. The user may already have a controller
  running.
- GitHub Actions is blocked on the account, so test repos have no CI.
- The `sqlite3` CLI is not installed; inspect the job database with Python.

## Conventions

- Rust 2021, `anyhow` for errors, `clap` derive for the CLI,
  `serde`/`serde_json`.
- Code should explain itself. Use `//` comments and `///` docs sparingly; clap
  argument docs are fine because they become `--help` text.
- Keep `main.rs` small and give each module one responsibility. Group related
  modules in a folder (`github/`, `controller/`).
- Synchronous `std::process::Command`. The controller runs jobs as child
  processes and polls them, so it needs no async runtime. Revisit `tokio` when
  `kube-rs` arrives in step 6.
- Run `cargo fmt`, `cargo clippy --all-targets -- -D warnings` and `cargo test`
  before considering a change done. Add unit tests for pure functions such as
  `tail`, `guardrail_violations`, the prompt builders and report parsing.
- Markdown is wrapped at 80 columns and must pass `markdownlint-cli2` (tables
  are exempt from line length in `.markdownlint-cli2.yaml`).

## Roadmap

1. (Done) Harden the loop: build, test against a real Rust repo, tune prompts.
   Read the per-repo `.agent-loop/config.toml` (checks, protected paths, model,
   budget) and always protect `.agent-loop/`.
2. (Done) GitHub App and a one-shot command for a single issue: run the
   implement stage, push the branch, open a draft PR; on failure comment on the
   issue and set `agent:needs-human`.
3. (Done) Controller: poll for `agent:ready`, job state machine in SQLite with
   leases and idempotent steps, labels mirroring the state, and an `Executor`
   trait with a local process implementation.
4. (Done) Plan and review stages, with the review/implement loop bounded by
   round count. Move `agent:done` to after review, and track whether agent PRs
   are merged or closed.
5. CI stage: watch CI on the agent's PR and run ci-fix on failures, bounded by
   round count. When green and approved, mark the PR ready for review and assign
   a person. Check first whether the GitHub Actions block is resolved.
6. Kubernetes: container image, Job executor, manifests for a local k3d/kind
   cluster, secrets, per-run installation tokens.
7. Error monitoring: fingerprint and deduplicate errors from a running service's
   logs and file them as issues without `agent:ready`; a person decides when
   they get fixed.
8. Later: auto-merge for small error fixes behind strict guardrails, Postgres,
   other trackers.

## Safety

`cargo build` and `cargo test` execute code the agent wrote, including build
scripts. The tool allowlist limits what the agent can run directly, not what
that code does. Before running against anything important, run the harness
inside a container or VM.
