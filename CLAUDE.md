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
- Guardrails catch fake fixes: fewer tests than the baseline, new `#[ignore]`
  attributes, and edits under protected paths. Add new guardrails here rather
  than in the prompt alone.
- Task text (ticket bodies) and, later, log content are untrusted data. They go
  inside delimiters in the prompt and are never treated as instructions.
- Every run happens in its own git worktree on a new branch. The agent never
  touches the user's checkout and never commits; the harness commits after
  verification passes.
- Every loop has explicit stop conditions: success, agent reports `blocked`, no
  progress between iterations, iteration cap, cost cap. A stop that isn't
  success hands the task back to a person.
- The binary prints a JSON report and exits non-zero unless it succeeded, so a
  future orchestrator can call it as a step.

## Current state

- Builds and runs end to end. Subcommands: `run` (local repo and task), `issue`
  (GitHub issue as the App, draft PR) and `controller` (polls for `agent:ready`,
  runs `issue` jobs as child processes, SQLite job store in `src/controller/`).
  Modules: `cli` (subcommands), `issue` (the issue flow), `github` (App auth and
  REST via `ureq`), `git` (commands, authenticated clone and push), `settings`
  (the `.agent-loop/config.toml` repo config merged with CLI overrides),
  `harness` (the loop and stop conditions), `claude` (invoking `claude -p`),
  `checks` (running checks, parsing test counts), `process` (child processes
  with timeouts that kill the whole process group), `guardrails`, `prompts`,
  `worktree` (git), `report` (JSON output).
- The repo config is read from the base commit with `git show`, never from the
  worktree, and `.agent-loop/` is always protected.
- Verified against Claude Code 2.1.348: `--json-schema` output arrives in
  `structured_output`, and `total_cost_usd` on a `--resume` run is per
  invocation.
- Permission patterns use the space form, e.g. `Bash(cargo test *)`.

## Test setup

- Sandbox repo: `ludblom/agent-loop-sandbox` (private, local copy at
  `~/repo/agent-loop-sandbox`), with seed issues and the `agent:*` labels.
- GitHub App `agent-loop-ludblom`, App ID 6250338, installed on the sandbox
  only. Key at `~/.config/agent-loop/app.pem`.
- GitHub Actions is blocked on the account, so the sandbox CI workflow is
  disabled.

## Conventions

- Rust 2021, `anyhow` for errors, `clap` derive for the CLI,
  `serde`/`serde_json`.
- Synchronous `std::process::Command`. The controller runs jobs as child
  processes and polls them, so it needs no async runtime. Revisit `tokio` when
  `kube-rs` arrives in step 6.
- Keep `main.rs` small as features grow: split into modules (worktree, claude,
  checks, guardrails, prompts) before adding the next phase.
- Run `cargo fmt`, `cargo clippy --all-targets -- -D warnings` and `cargo test`
  before considering a change done. Add unit tests for pure functions such as
  `tail`, `guardrail_violations` and the prompt builders.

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
4. Plan and review stages, with the review/implement loop bounded by round
   count.
5. CI stage: watch CI on the agent's PR and run ci-fix on failures, bounded by
   round count. When green and approved, mark the PR ready for review and assign
   a person.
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
