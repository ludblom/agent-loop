# Architecture

Where agent-loop is heading: you label a GitHub issue, and a pipeline of agents
takes it all the way to a reviewed, CI-green pull request before a person looks
at it. A person always merges.

## Decisions

| Topic                  | Decision                                                                                       |
| ---------------------- | ---------------------------------------------------------------------------------------------- |
| Trigger                | GitHub issues with the `agent:ready` label, set by a person                                    |
| Repos                  | One to start with; the config is a list, so more can be added                                  |
| Runtime                | Kubernetes: a controller Deployment plus one Job per stage run. Local cluster (k3d/kind) first |
| GitHub access          | A GitHub App                                                                                   |
| Routing                | Deterministic. Labels and job state decide the next stage, never an LLM                        |
| Handoff between agents | GitHub artifacts (issue, branch, PR, comments) carry the work; a database holds the state      |
| Unclear issue          | No clarifying questions. The agent stops and the issue gets `agent:needs-human`                |
| Planning               | A plan stage posts its plan as an issue comment before implementation                          |

## Lifecycle of an issue

```text
person adds agent:ready
        │
        ▼
      plan ──────────────► needs-human   (unclear, too big, blocked)
        │
        ▼
    implement ◄──┐
        │        │ changes requested (max N rounds)
        ▼        │
      review ────┘
        │ approved
        ▼
       CI ◄──┐
        │    │ CI failed (max M rounds)
        ▼    │
     ci-fix ─┘
        │ green
        ▼
PR ready for review, person assigned  ──►  person merges
```

Any stage that stops without success (blocked, no progress, iteration cap, cost
cap, round limit) ends the job: the controller comments on the issue with the
reason, sets `agent:needs-human` and stops. Removing `agent:ready` cancels a
running job.

The PR stays a draft while agents work on it. The moment it moves to "ready for
review" is the handoff to a person.

### Labels

| Label               | Set by     | Meaning                                             |
| ------------------- | ---------- | --------------------------------------------------- |
| `agent:ready`       | person     | Start, or keep going. The only label a person sets  |
| `agent:working`     | controller | The job is claimed and in progress                  |
| `agent:needs-human` | controller | Stopped without success; the reason is in a comment |
| `agent:done`        | controller | The PR is ready for review                          |

Issues filed automatically (for example from error monitoring) never get
`agent:ready` on creation. A person reviews them and adds the label to start
work.

## Stages

Each stage is one run of the existing harness loop with its own prompt, tools
and output. Every stage starts with fresh context and gets its input from
GitHub.

| Stage     | Input                        | Tools        | Output                                 |
| --------- | ---------------------------- | ------------ | -------------------------------------- |
| plan      | issue                        | read-only    | plan as an issue comment, or `blocked` |
| implement | issue, plan, review comments | edit + cargo | commits on the branch, draft PR        |
| review    | issue, plan, PR diff         | read-only    | PR review: approve or request changes  |
| ci-fix    | issue, PR, failed CI logs    | edit + cargo | commits on the branch                  |

The reviewer is a separate run on purpose: it starts with fresh context, is
read-only, and judges the diff against the issue, so it does not share the
implementer's blind spots. It is an extra guardrail, not a replacement for the
harness checks.

GitHub does not let an App approve or request changes on a pull request it
opened, so the reviewer posts a `COMMENT` review whose hidden first-line marker
carries the verdict. Plans use a marker too. Stages trust a plan or review only
when the App's own bot account posted it.

All verification stays with the harness: checks, test-count baseline,
`#[ignore]` detection, protected paths. A stage's claim of success is never
trusted.

## Components

```text
┌──────────────── Kubernetes ────────────────┐
│                                            │
│  controller (Deployment, 1 replica)        │
│   ├─ poller: GitHub issues, PRs, CI status │
│   ├─ state machine + SQLite (PVC)          │
│   └─ executor: creates a Job per stage ────┼──► stage Job (pod)
│                                            │     clone, run harness,
└────────────────────────────────────────────┘     push, print JSON report
```

- **Controller.** Polls GitHub (polling, not webhooks, so it works on a local
  cluster without a public URL), advances the state machine and starts stage
  runs. A single replica, so SQLite is enough.
- **Stage Job.** A fresh pod per stage run: clone the repo, run the harness,
  push, print the JSON report on stdout and exit. The pod is the sandbox that
  the safety section of `CLAUDE.md` asks for. The controller reads the report
  from the pod log.
- **Executor.** A trait with two implementations: a local process (for
  development without a cluster) and a Kubernetes Job.

### Credentials

The GitHub App private key stays in the controller. For each stage run the
controller mints a short-lived installation token for that one repo and passes
it to the pod, together with the Anthropic API key, as Kubernetes secrets. Pods
never see the App key.

App permissions: Issues (read/write), Pull requests (read/write), Contents
(read/write), Checks and Actions (read), Metadata (read).

## Configuration

Two layers:

**Central** (ConfigMap in the cluster): which repos to watch and global limits.

```toml
poll_interval_secs = 60
max_concurrent_jobs = 2

[github_app]
app_id = 123456

[[repo]]
name = "org/service"
```

**Per repo** (`.agent-loop/config.toml` in the repo): how work in that repo is
done.

```toml
model = "sonnet"
checks = ["cargo build --all-targets", "cargo test"]
protect = ["tests/", ".github/"]

[budget]
max_cost_usd = 5.0
max_iterations = 5
```

The review stage added `max_review_rounds` to `[budget]`; the CI stage will add
`max_ci_rounds`. The full list of current keys is in the README.

The repo config is always read from the default branch, never from an agent's
branch, and `.agent-loop/` is always protected. Otherwise an agent could "fix" a
failing check by editing the check list.

## State

SQLite is the source of truth for the jobs; GitHub labels mirror it for people.

- `jobs`: repo, issue number, stage, state, branch, PR number, review and CI
  round counts, cost spent, lease owner and lease expiry.
- `events`: an append-only log per job (stage started, report, label changed)
  for auditing and debugging.

Every step is idempotent: before acting it checks GitHub (does a PR for this
branch exist, is the label already set), so a controller restart or a retried
step is safe. Cost is budgeted per job across all stages.

## Untrusted input

Issue bodies, comments, review comments and CI logs are data. They go inside
delimiters in prompts and are never treated as instructions. Comments from
people without write access to the repo are ignored.
