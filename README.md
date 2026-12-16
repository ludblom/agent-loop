# agent-loop

An edit/test/iterate harness around Claude Code headless mode (`claude -p`).
Give it a Rust repository and a task; it lets Claude Code work on the task in an
isolated git worktree, verifies the result itself, and commits to a new branch
only when the checks pass.

The agent's own claim of success is never trusted. After every run the harness
runs the checks and applies guardrails on its own.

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
  --task "The add function returns wrong results. Fix it."
```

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

`agent-loop issue` works on an issue as a GitHub App and opens a draft pull
request:

```sh
export AGENT_LOOP_APP_ID=6250338
agent-loop issue ludblom/agent-loop-sandbox 1
```

It clones the repository fresh into a temporary directory, runs the same loop
with the issue title and body as the task, and then:

- **On success:** pushes the branch, opens a draft pull request that closes the
  issue and lists the checks the harness ran, labels the issue `agent:done` and
  comments with a link.
- **Otherwise:** labels the issue `agent:needs-human` and comments with the
  reason. Nothing is pushed; the local clone is kept for inspection.

While it runs, the issue carries `agent:working`.

### GitHub App setup

1. Create an App at <https://github.com/settings/apps/new> with the webhook
   turned off and these repository permissions: Contents, Issues and Pull
   requests read and write.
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
checks = [
  "cargo build --all-targets",
  "cargo test",
  "cargo clippy --all-targets -- -D warnings",
]
protect = ["tests/", "Cargo.toml"]

[budget]
max_cost_usd = 2.0
max_iterations = 5

[timeouts]
check_secs = 900   # per check command
agent_secs = 1800  # per Claude Code run
```

The file is read from the base commit through git, not from the agent's working
copy, and `.agent-loop/` is always protected, so an agent cannot weaken its own
checks. Unknown keys are an error, so a typo such as `protected` does not
silently drop a guardrail. An empty `checks` list is refused.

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
app_id = 6250338
# private_key = "~/.config/agent-loop/app.pem"

[[repo]]
name = "ludblom/agent-loop-sandbox"

# [[repo]]
# name = "ludblom/another-repo"
```

Every poll it lists open issues labelled `agent:ready` in each repo and starts
an `agent-loop issue` process for each eligible one, up to `max_concurrent_jobs`
at a time. Each job's JSON report is read from its standard output.

| Situation                                                        | What the controller does                                      |
| ---------------------------------------------------------------- | ------------------------------------------------------------- |
| `agent:ready` and no other `agent:*` label                       | Queues and starts a job                                       |
| `agent:working`, `agent:needs-human` or `agent:done` is also set | Leaves the issue alone                                        |
| `agent:ready` removed while a job is queued or running           | Cancels the job and clears `agent:working`, without a comment |
| A job crashes without a report, or its lease expires             | Labels the issue `agent:needs-human` and comments             |
| An open agent pull request already closes the issue              | Labels it `agent:done` without starting a new run             |

To retry an issue that ended in `agent:needs-human`, remove that label; the
issue is picked up again on the next poll if it still has `agent:ready`. As a
cost guard, an issue is started at most three times per 24 hours.

Job state lives in SQLite at `~/.local/share/agent-loop/jobs.db`: a `jobs` table
(queued, working, pr_open, needs_human, cancelled, failed, lost) and an
append-only `events` table. A partial unique index allows only one active job
per issue, and leases detect jobs a crashed controller lost track of.

Ctrl-C or SIGTERM stops the controller cleanly: running jobs are cancelled,
which kills their Claude Code and cargo processes and clears `agent:working`.
Issues still labelled `agent:ready` are picked up again on the next start.

## Options

Options for `agent-loop run`. Apart from the first four, `agent-loop issue`
accepts them too. Command-line options override the repo configuration.

| Option                 | Default                                   | Description                                                             |
| ---------------------- | ----------------------------------------- | ----------------------------------------------------------------------- |
| `--repo <path>`        | `.`                                       | Git repository to work on                                               |
| `--task <text>`        |                                           | Task description (or use `--task-file`)                                 |
| `--task-file <path>`   |                                           | File containing the task description                                    |
| `--base <ref>`         | `HEAD`                                    | Commit or branch the worktree starts from; the repo config is read here |
| `--check <cmd>`        | `cargo build --all-targets`, `cargo test` | Shell command that must succeed; repeat for several                     |
| `--protect <path>`     | `.agent-loop/`                            | File or directory the agent must not change; repeat for several         |
| `--max-iterations <n>` | `5`                                       | Agent runs before giving up                                             |
| `--max-cost-usd <usd>` | `5.0`                                     | Total spend across all runs                                             |
| `--model <name>`       | Claude Code's default                     | Model, e.g. `sonnet`, `opus`, `haiku`                                   |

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
2. **Settings.** The repo config is read from the base commit and merged with
   the command-line options.
3. **Baseline.** The checks run once before any change, to record how many tests
   ran.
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

| Outcome         | Meaning                                                                          |
| --------------- | -------------------------------------------------------------------------------- |
| `success`       | Checks pass, no violations, changes committed                                    |
| `blocked`       | The agent reported that it needs help from a person                              |
| `no_progress`   | The agent changed nothing, or the diff was the same as in the previous iteration |
| `iteration_cap` | `--max-iterations` reached                                                       |
| `cost_cap`      | `--max-cost-usd` spent                                                           |
| `error`         | Something failed (git, Claude Code, a bad argument)                              |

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
| `src/issue.rs`      | The GitHub issue flow: labels, clone, loop, push, pull request         |
| `src/controller/`   | The controller loop, its config, the SQLite job store and the executor |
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

Next steps are plan and review stages, responding to CI failures, and running
jobs as Kubernetes Jobs. See `docs/architecture.md` for the design.
