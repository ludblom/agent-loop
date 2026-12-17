# agent-loop

An AI-native engineering pipeline in Rust. A person labels a GitHub issue
`agent:ready`; agents plan the work, implement it and review it, and the issue
ends with a reviewed draft pull request. A person always merges.

At its core is an edit/test/iterate harness around Claude Code headless mode
(`claude -p`). Given a Rust repository and a task, it lets Claude Code work in an
isolated git worktree, verifies the result itself, and commits to a new branch
only when the checks pass. The agent's own claim of success is never trusted:
after every run the harness runs the checks and applies guardrails on its own.

The design and where it is heading are in `docs/architecture.md`.

## Requirements

- Rust toolchain (`cargo`)
- `git`
- [Claude Code](https://claude.com/claude-code) on `PATH`, signed in (tested
  with 2.1.348)

## Quick start

```sh
cargo build --release

./target/release/agent-loop run \
  --repo ../my-crate \
  --task "The add function returns wrong results. Fix it." \
  --allow-failing-baseline
```

`--allow-failing-baseline` is there because this task is to fix a failing test.
Without it, the harness refuses to start when the checks already fail before
any change, since the cause is then usually the repository or its environment.

The task can also come from a file, for example a ticket body:

```sh
./target/release/agent-loop run --repo ../my-crate --task-file ticket.md
```

On success the fix is committed on a branch named `agent-loop/<id>` in the
target repo. Your own checkout and current branch are never touched. Review the
branch and merge it yourself:

```sh
cd ../my-crate
git log agent-loop/1797426009-218314
git merge agent-loop/1797426009-218314
```

## Working on a GitHub issue

Work on an issue runs in three stages. Each stage is its own command that works
as a GitHub App, clones the repository fresh, posts its result on GitHub and
prints a JSON report:

```sh
export AGENT_LOOP_APP_ID=123456
agent-loop plan you/your-repo 1
agent-loop implement you/your-repo 1
agent-loop review you/your-repo 1 --pr 2
agent-loop implement you/your-repo 1 --pr 2
```

| Stage                | Tools                | Reads                                  | Posts                                                      |
| -------------------- | -------------------- | -------------------------------------- | ---------------------------------------------------------- |
| `plan`               | read-only            | issue                                  | the plan as an issue comment, or stops with `blocked`      |
| `implement`          | edit + `cargo`       | issue, latest plan                     | a branch and a draft pull request that starts `Closes #n`  |
| `review --pr <n>`    | read-only            | issue, latest plan, pull request diff  | a pull request review: approve or request changes          |
| `implement --pr <n>` | edit + `cargo`       | issue, latest plan, review feedback    | a commit on the pull request's branch and a comment on it  |

The implement stage is the harness loop described below; its checks and
guardrails decide whether the work is accepted. The plan and review stages run
Claude Code once with read-only tools, and the harness refuses their result if
the checkout changed anyway.

Stages only trust plans and reviews that the App itself posted, recognised by a
hidden marker on the first line. The App cannot approve or request changes on
its own pull request, so its reviews are comments whose marker carries the
verdict. A review stage only accepts pull requests from an `agent-loop/` branch
in the same repository.

Review feedback for `implement --pr` is everything on the pull request's latest
commit: the App's own review if it requested changes, and reviews ("Request
changes" or "Comment", with their inline comments) from people with write access
to the repository. Reviews from anyone else are ignored. The review stage also
reads those people's earlier reviews, so it treats changes they asked for as in
scope.

The stages do not touch labels; the controller does. On failure an implement
stage keeps its local clone for inspection and pushes nothing.

The implement stage builds in a cargo target directory shared by all runs on the
same repository, `~/.cache/agent-loop/target/<owner>/<repo>` (or under
`$XDG_CACHE_HOME`), so only the first run compiles everything. Its size grows
over time; delete it to start fresh.

### GitHub App setup

1. Create an App at <https://github.com/settings/apps/new> with the webhook
   turned off and these repository permissions: Contents, Issues and Pull
   requests read and write. Its name becomes the `<name>[bot]` login that
   stages look for on plans and reviews.
2. Note the **App ID** (not the Client ID) and generate a private key.
3. Install the App on the repositories it should work on.
4. Store the key outside any repository:

   ```sh
   mkdir -p ~/.config/agent-loop
   mv ~/Downloads/<app-name>.*.private-key.pem ~/.config/agent-loop/app.pem
   chmod 600 ~/.config/agent-loop/app.pem
   ```

| Option                 | Environment variable     | Default                        |
| ---------------------- | ------------------------ | ------------------------------ |
| `--app-id <id>`        | `AGENT_LOOP_APP_ID`      | required                       |
| `--private-key <path>` | `AGENT_LOOP_PRIVATE_KEY` | `~/.config/agent-loop/app.pem` |

The key never leaves the machine. Each run exchanges it for a short-lived
installation token scoped to the one repository, and git receives that token
through environment variables, never in a URL or on the command line.

## Repo configuration

A repository can describe how agents work on it in `.agent-loop/config.toml`.
Every key is optional:

```toml
model = "sonnet"
allow_failing_baseline = false  # true: start even if the checks already fail
checks = [
  "cargo build --all-targets",
  "cargo test",
  "cargo clippy --all-targets -- -D warnings",
]
protect = ["tests/", "Cargo.toml"]

[budget]
max_cost_usd = 2.0     # per stage run
max_iterations = 5
max_review_rounds = 2  # fix rounds after a review requests changes

[timeouts]
check_secs = 900   # per check command
agent_secs = 1800  # per Claude Code run
```

The file is read through git from the base commit, or by the stage commands from
the default branch, never from the agent's working copy, and `.agent-loop/` is
always protected, so an agent cannot weaken its own checks. Unknown keys are an
error, so a typo such as `protected` does not silently drop a guardrail. An
empty `checks` list is refused.

## Adding a repository

`scripts/add-repo.sh` sets a repository up for agent-loop. It needs `gh` signed
in with access to the repository, plus `jq`, `curl` and `openssl`:

```sh
scripts/add-repo.sh you/another-repo --app-id 123456 --model sonnet \
  --protect tests/ --protect .github/ --dry-run
```

It checks that the App is installed on the repository (using the App key),
creates the `agent:*` labels, opens a pull request that adds
`.agent-loop/config.toml` if the default branch has none, and adds a `[[repo]]`
entry to the controller config. Every step skips what is already in place, so
it is safe to run again. A repository without a `Cargo.toml` needs its checks
passed with `--check`. Run it with `--dry-run` first, merge the config pull
request after checking the checks, and restart the controller.

## Running the controller

`agent-loop controller` keeps running and works on issues by itself: you add the
`agent:ready` label, it does the rest.

```sh
agent-loop controller
```

It reads `~/.config/agent-loop/config.toml` (or `--config <path>`):

```toml
poll_interval_secs = 60   # default 60
max_concurrent_jobs = 2   # default 1
# database = "~/.local/share/agent-loop/jobs.db"

[github_app]
app_id = 123456
# private_key = "~/.config/agent-loop/app.pem"

[[repo]]
name = "you/your-repo"

# [[repo]]
# name = "you/another-repo"
```

Every poll it lists open issues labelled `agent:ready` in each repo and queues a
job for each eligible one. A job runs the stages one at a time, each as an
`agent-loop <stage>` child process, up to `max_concurrent_jobs` processes at a
time. Each stage's JSON report is read from its standard output, and the
controller alone decides the next stage:

```text
plan ──► implement ──► review ──► approved: agent:done
              ▲           │
              └───────────┘ changes requested, at most max_review_rounds times
```

| Situation                                                        | What the controller does                                       |
| ---------------------------------------------------------------- | -------------------------------------------------------------- |
| `agent:ready` and no other `agent:*` label                       | Queues a job at `plan` and sets `agent:working`                |
| An open agent pull request already closes the issue              | Queues the job at `review` of that pull request instead        |
| ... and a person reviewed its latest commit                      | Queues the job at `implement` on that pull request             |
| `agent:working`, `agent:needs-human` or `agent:done` is also set | Leaves the issue alone                                         |
| The reviewer approves                                            | Sets `agent:done` and comments; the pull request stays a draft |
| A stage stops without success, or the round limit is reached     | Sets `agent:needs-human` and comments with the reason          |
| `agent:ready` removed while a job is queued or running           | Cancels the job and clears `agent:working`, without a comment  |
| A stage crashes without a report, or its lease expires           | Sets `agent:needs-human` and comments                          |
| A job's pull request is merged or closed                         | Records it in the job store                                    |

To retry an issue that ended in `agent:needs-human`, remove that label; the
issue is picked up again on the next poll if it still has `agent:ready`. As a
cost guard, an issue is started at most three times per 24 hours.

Job state lives in SQLite at `~/.local/share/agent-loop/jobs.db`: a `jobs` table
and an append-only `events` table. A job is `queued` or `working` on its current
stage, and ends `done` (approved, waiting for a person), `needs_human`,
`cancelled`, `failed` or `lost`. A `done` job becomes `merged` or `closed` when
a person merges or closes its pull request. A job also records its pull request,
its review round count and the cost of all its stages. A partial unique index
allows only one active job per issue, and leases detect jobs a crashed
controller lost track of. The database schema is migrated on start.

Ctrl-C or SIGTERM stops the controller cleanly: running stages are cancelled,
which kills their Claude Code and cargo processes and clears `agent:working`.
Issues still labelled `agent:ready` are picked up again on the next start, at
`review` if they already have a pull request. Jobs that were queued between two
stages continue where they were.

## Options

Options for `agent-loop run`. Apart from the first four, the stage commands
accept them too. Command-line options override the repo configuration.

| Option                     | Default                                   | Description                                                             |
| -------------------------- | ----------------------------------------- | ----------------------------------------------------------------------- |
| `--repo <path>`            | `.`                                       | Git repository to work on                                               |
| `--task <text>`            | ----------------------------------------- | Task description (or use `--task-file`)                                 |
| `--task-file <path>`       | ----------------------------------------- | File containing the task description                                    |
| `--base <ref>`             | `HEAD`                                    | Commit or branch the worktree starts from; the repo config is read here |
| `--check <cmd>`            | `cargo build --all-targets`, `cargo test` | Shell command that must succeed; repeat for several                     |
| `--protect <path>`         | `.agent-loop/`                            | File or directory the agent must not change; repeat for several         |
| `--max-iterations <n>`     | `5`                                       | Agent runs before giving up                                             |
| `--max-cost-usd <usd>`     | `5.0`                                     | Total spend across all runs                                             |
| `--model <name>`           | Claude Code's default                     | Model, e.g. `sonnet`, `opus`, `haiku`                                   |
| `--allow-failing-baseline` | off                                       | Start even if the checks fail before any change                         |

`--check` replaces the checks from the repo config, so list every check you
want. `--protect` adds to the protected paths from the repo config:

```sh
agent-loop run --repo ../my-crate --task-file ticket.md \
  --check "cargo build --all-targets" \
  --check "cargo clippy --all-targets -- -D warnings" \
  --check "cargo test" \
  --protect tests/ --protect Cargo.toml \
  --model sonnet --max-cost-usd 2
```

## How it works

1. **Worktree.** A new git worktree is created from `--base` on a new branch
   `agent-loop/<id>`, under the system temp directory.
2. **Settings.** The repo config is read from the base commit (for the stage
   commands, always the default branch, even when continuing a pull request)
   and merged with the command-line options.
3. **Baseline.** The checks run once before any change, to record how many tests
   ran. If a check already fails, the run stops with `baseline_failed`, unless
   `allow_failing_baseline` is set because the task is to fix it.
4. **Agent run.** Claude Code runs in the worktree with a prompt holding the
   task and the list of checks. The task text sits inside `<task>` delimiters
   and is treated as data, not instructions. The agent can only read and edit
   files and run `cargo build`, `check`, `test`, `clippy` and `fmt`. It answers
   with a structured reply: `done` or `blocked`, plus a summary.
5. **Verification.** The harness runs the checks itself and applies the
   guardrails to the diff against the base commit.
6. **Decision.**
   - Checks pass and no guardrail fired: the harness commits and stops with
     `success`.
   - Otherwise the failing check output and any violations go back to the same
     Claude Code session (`--resume`), and the loop starts again from step 4.

### Guardrails

These catch fake fixes:

| Violation                | Fires when                                             |
| ------------------------ | ------------------------------------------------------ |
| `fewer_tests`            | Fewer tests ran than in the baseline (deleted tests)   |
| `removed_test_functions` | The diff removes more `#[test]` functions than it adds |
| `new_ignore_attribute`   | The diff adds an `#[ignore]` attribute                 |
| `protected_path_changed` | A file under a protected path changed                  |
| `agent_committed`        | The agent made a git commit itself                     |

### Stop conditions

Every run ends with one of these outcomes:

| Outcome           | Meaning                                                                          |
| ----------------- | -------------------------------------------------------------------------------- |
| `success`         | Checks pass, no violations, changes committed                                    |
| `baseline_failed` | The checks failed before any change, and failing checks are not allowed          |
| `blocked`         | The agent reported that it needs help from a person                              |
| `no_progress`     | The agent changed nothing, or the diff was the same as in the previous iteration |
| `iteration_cap`   | `--max-iterations` reached                                                       |
| `cost_cap`        | `--max-cost-usd` spent                                                           |
| `error`           | Something failed (git, Claude Code, a bad argument)                              |

Anything other than `success` hands the task back to a person. The worktree is
kept so its state can be looked at; on success it is removed and only the branch
remains.

## Output

The binary prints a JSON report on stdout and exits `0` only on `success`, so it
can be called as one step of a larger pipeline:

```json
{
  "outcome": "success",
  "detail": "Fixed `add` in src/lib.rs: changed `a - b` to `a + b`.",
  "branch": "agent-loop/1797426009-218314",
  "worktree": null,
  "commit": "5e23b95d14b550483a3cb329eceb091ebcfb3edd",
  "settings": {
    "model": "haiku",
    "checks": ["cargo build --all-targets", "cargo test"],
    "protected_paths": [".agent-loop/"],
    "max_cost_usd": 0.5,
    "max_iterations": 5,
    "check_timeout_secs": 900,
    "agent_timeout_secs": 1800
  },
  "baseline_tests": { "passed": 0, "failed": 1, "ignored": 0 },
  "total_cost_usd": 0.0069,
  "iterations": [
    {
      "number": 1,
      "cost_usd": 0.0069,
      "agent_status": "done",
      "agent_summary": "Fixed `add` in src/lib.rs: changed `a - b` to `a + b`.",
      "checks_passed": true,
      "tests": { "passed": 1, "failed": 0, "ignored": 0 },
      "violations": []
    }
  ]
}
```

For example, in a script:

```sh
if report=$(agent-loop run --repo ../my-crate --task-file ticket.md); then
  echo "fixed on $(echo "$report" | jq -r .branch)"
else
  echo "needs a person: $(echo "$report" | jq -r '.outcome + ": " + .detail')"
fi
```

## Code layout

| File                | Responsibility                                                         |
| ------------------- | ---------------------------------------------------------------------- |
| `src/main.rs`       | Entry point: parse args, run, print the report, set the exit code      |
| `src/cli.rs`        | Subcommands and their arguments                                        |
| `src/settings.rs`   | Repo configuration merged with command-line overrides                  |
| `src/harness.rs`    | The loop and its stop conditions                                       |
| `src/stages/`       | The plan, implement and review stages and their JSON report            |
| `src/controller/`   | The controller loop, stage routing, config, job store and executor     |
| `src/cancel.rs`     | Cancellation on SIGINT and SIGTERM                                     |
| `src/labels.rs`     | The `agent:*` label names                                              |
| `src/paths.rs`      | Default file locations                                                 |
| `src/github/`       | GitHub App authentication and REST calls                               |
| `src/claude.rs`     | Invoking `claude -p` and parsing its JSON result                       |
| `src/checks.rs`     | Running checks and counting tests                                      |
| `src/guardrails.rs` | Guardrail violations                                                   |
| `src/prompts.rs`    | Prompt builders                                                        |
| `src/process.rs`    | Child processes with timeouts                                          |
| `src/git.rs`        | Git commands, including authenticated clone and push                   |
| `src/worktree.rs`   | Git worktree, diff and commit                                          |
| `src/report.rs`     | The JSON report                                                        |

## Development

```sh
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

## Safety

`cargo build` and `cargo test` run code the agent wrote, including build
scripts. The tool allowlist limits what the agent can run directly, not what
that code does. Before running against anything important, run the harness
inside a container or VM.

## Roadmap

Next steps are responding to CI failures and running stages as Kubernetes Jobs.
See `docs/architecture.md` for the design.

## License

Copyright (C) 2026 Ludvig Blomkvist

agent-loop is free software: you can redistribute it and/or modify it under the
terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. It is distributed in the hope that it will be useful, but WITHOUT ANY
WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A
PARTICULAR PURPOSE. See `LICENSE` for the full text.

This license applies to every version of agent-loop, including all commits made
before the `LICENSE` file was added.
