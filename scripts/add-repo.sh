#!/usr/bin/env bash
# Onboard a GitHub repository to agent-loop. Safe to run again: every step
# checks first and skips what is already in place.
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/add-repo.sh <owner/repo> [options]

Sets a repository up for agent-loop:
  1. checks that the GitHub App is installed on it (needs the App key)
  2. creates the agent:* labels
  3. opens a pull request that adds .agent-loop/config.toml (if missing)
  4. adds the repository to the controller config

Options:
  --check <cmd>          Check command; repeat for several. Required for
                         repositories without a Cargo.toml.
  --protect <path>       Protected path; repeat for several [default: .github/]
  --model <name>         Model, e.g. haiku, sonnet [default: Claude Code's]
  --max-cost-usd <usd>   Budget per stage run [default: 2.0]
  --max-review-rounds <n>  Fix rounds after review requests changes [default: 2]
  --app-id <id>          GitHub App ID [default: $AGENT_LOOP_APP_ID]
  --private-key <path>   GitHub App key, used to check the installation
                         [default: ~/.config/agent-loop/app.pem]
  --config <path>        Controller config
                         [default: ~/.config/agent-loop/config.toml]
  --dry-run              Show what would change without changing anything
  -h, --help             Show this help

Needs gh (signed in with access to the repository), jq, curl and openssl.
EOF
}

die() { echo "error: $*" >&2; exit 1; }
step() { echo; echo "==> $*"; }
ok() { echo "    ok: $*"; }

DRY_RUN=0
CHECKS=()
PROTECT=()
MODEL=""
MAX_COST="2.0"
MAX_REVIEW_ROUNDS="2"
APP_ID="${AGENT_LOOP_APP_ID:-}"
CONFIG="${AGENT_LOOP_CONFIG:-$HOME/.config/agent-loop/config.toml}"
KEY="${AGENT_LOOP_PRIVATE_KEY:-$HOME/.config/agent-loop/app.pem}"
REPO=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --check) CHECKS+=("${2:?--check needs a value}"); shift 2 ;;
    --protect) PROTECT+=("${2:?--protect needs a value}"); shift 2 ;;
    --model) MODEL="${2:?--model needs a value}"; shift 2 ;;
    --max-cost-usd) MAX_COST="${2:?--max-cost-usd needs a value}"; shift 2 ;;
    --max-review-rounds) MAX_REVIEW_ROUNDS="${2:?--max-review-rounds needs a value}"; shift 2 ;;
    --app-id) APP_ID="${2:?--app-id needs a value}"; shift 2 ;;
    --private-key) KEY="${2:?--private-key needs a value}"; shift 2 ;;
    --config) CONFIG="${2:?--config needs a value}"; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    -*) die "unknown option $1 (see --help)" ;;
    *) [[ -z "$REPO" ]] || die "only one repository at a time"; REPO="$1"; shift ;;
  esac
done

[[ -n "$REPO" ]] || { usage >&2; exit 1; }
[[ "$REPO" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || die "expected owner/repo, got '$REPO'"
[[ -n "$APP_ID" ]] || die "set --app-id or AGENT_LOOP_APP_ID"
[[ "$APP_ID" =~ ^[0-9]+$ ]] || die "--app-id must be a number"
[[ "$MAX_REVIEW_ROUNDS" =~ ^[0-9]+$ ]] || die "--max-review-rounds must be a whole number"
[[ "$MAX_COST" =~ ^[0-9]+(\.[0-9]+)?$ ]] || die "--max-cost-usd must be a number"
command -v gh >/dev/null || die "gh is not installed"
command -v jq >/dev/null || die "jq is not installed"
gh auth status >/dev/null 2>&1 || die "gh is not signed in (run: gh auth login)"
[[ ${#PROTECT[@]} -gt 0 ]] || PROTECT=(".github/")

# Runs a command that changes something, or only prints it in a dry run.
change() {
  if [[ $DRY_RUN -eq 1 ]]; then
    echo "    would run: $*"
  else
    "$@"
  fi
}

toml_list() {
  local first=1 item
  printf '['
  for item in "$@"; do
    [[ $first -eq 1 ]] || printf ', '
    first=0
    printf '"%s"' "$(sed 's/[\\"]/\\&/g' <<<"$item")"
  done
  printf ']'
}

[[ $DRY_RUN -eq 1 ]] && echo "Dry run: nothing will be changed."

step "Repository $REPO"
DEFAULT_BRANCH=$(gh repo view "$REPO" --json defaultBranchRef --jq .defaultBranchRef.name) \
  || die "cannot read $REPO with gh"
ok "default branch is $DEFAULT_BRANCH"

step "GitHub App $APP_ID"
b64url() { base64 -w0 | tr '+/' '-_' | tr -d '='; }
app_jwt() {
  local now header payload
  now=$(date +%s)
  header=$(printf '{"alg":"RS256","typ":"JWT"}' | b64url)
  payload=$(printf '{"iat":%d,"exp":%d,"iss":"%s"}' $((now - 60)) $((now + 540)) "$APP_ID" | b64url)
  printf '%s.%s.%s' "$header" "$payload" \
    "$(printf '%s.%s' "$header" "$payload" | openssl dgst -sha256 -sign "$KEY" | b64url)"
}
app_api() {
  curl -sS -o "$1" -w '%{http_code}' \
    -H "Authorization: Bearer $JWT" \
    -H "Accept: application/vnd.github+json" \
    -H "X-GitHub-Api-Version: 2022-11-28" \
    "https://api.github.com$2"
}
if [[ ! -f "$KEY" ]]; then
  echo "    warning: no App private key at $KEY, so the installation is not checked"
  echo "    (pass --private-key, or see README, GitHub App setup)"
else
  command -v openssl >/dev/null || die "openssl is needed to check the App installation"
  JWT=$(app_jwt)
  RESPONSE=$(mktemp)
  trap 'rm -f "$RESPONSE"' EXIT
  [[ $(app_api "$RESPONSE" /app) == 200 ]] \
    || die "GitHub rejected the App key for App $APP_ID: $(cat "$RESPONSE")"
  APP_SLUG=$(jq -r .slug "$RESPONSE")
  case $(app_api "$RESPONSE" "/repos/$REPO/installation") in
    200) ok "$APP_SLUG is installed on $REPO" ;;
    404) die "$APP_SLUG is not installed on $REPO. Add it at \
https://github.com/apps/$APP_SLUG/installations/new and run this again." ;;
    *) die "could not check the installation: $(cat "$RESPONSE")" ;;
  esac
fi

step "Labels"
EXISTING_LABELS=$(gh label list -R "$REPO" --limit 500 --json name --jq '.[].name')
while IFS='|' read -r name color description; do
  if grep -qxF "$name" <<<"$EXISTING_LABELS"; then
    ok "$name exists"
  else
    change gh label create "$name" -R "$REPO" --color "$color" --description "$description"
    [[ $DRY_RUN -eq 1 ]] || ok "created $name"
  fi
done <<'EOF'
agent:ready|0e8a16|Agents may work on this issue (set by a person)
agent:working|fbca04|An agent-loop job is working on this issue
agent:needs-human|d93f0b|agent-loop stopped; the reason is in a comment
agent:done|5319e7|agent-loop's reviewer approved the pull request
EOF

step "Repo config .agent-loop/config.toml"
SETUP_BRANCH="agent-loop-setup"
if gh api "repos/$REPO/contents/.agent-loop/config.toml?ref=$DEFAULT_BRANCH" >/dev/null 2>&1; then
  ok "already on $DEFAULT_BRANCH; leaving it as it is"
elif OPEN_PR=$(gh pr list -R "$REPO" --head "$SETUP_BRANCH" --state open --json url --jq '.[0].url') \
  && [[ -n "$OPEN_PR" ]]; then
  ok "waiting to be merged: $OPEN_PR"
else
  if [[ ${#CHECKS[@]} -eq 0 ]]; then
    gh api "repos/$REPO/contents/Cargo.toml?ref=$DEFAULT_BRANCH" >/dev/null 2>&1 \
      || die "$REPO has no Cargo.toml at its root, so the default cargo checks would \
fail. Pass the checks with --check."
    CHECKS=("cargo build --all-targets" "cargo test")
  fi

  CONFIG_TOML="# How agent-loop works on this repository.
# It is always read from $DEFAULT_BRANCH, and agents can never change it.
"
  [[ -n "$MODEL" ]] && CONFIG_TOML+="model = \"$MODEL\"
"
  CONFIG_TOML+="checks = $(toml_list "${CHECKS[@]}")
protect = $(toml_list "${PROTECT[@]}")

[budget]
max_cost_usd = $MAX_COST
max_iterations = 5
max_review_rounds = $MAX_REVIEW_ROUNDS
"
  echo "$CONFIG_TOML" | sed 's/^/    | /'

  BASE_SHA=$(gh api "repos/$REPO/git/ref/heads/$DEFAULT_BRANCH" --jq .object.sha)
  if ! gh api "repos/$REPO/git/ref/heads/$SETUP_BRANCH" >/dev/null 2>&1; then
    change gh api -X POST "repos/$REPO/git/refs" \
      -f "ref=refs/heads/$SETUP_BRANCH" -f "sha=$BASE_SHA" --silent
  fi
  change gh api -X PUT "repos/$REPO/contents/.agent-loop/config.toml" \
    -f "message=Add agent-loop configuration" \
    -f "content=$(printf '%s' "$CONFIG_TOML" | base64 -w0)" \
    -f "branch=$SETUP_BRANCH" --silent
  change gh pr create -R "$REPO" --base "$DEFAULT_BRANCH" --head "$SETUP_BRANCH" \
    --title "Add agent-loop configuration" \
    --body "Adds \`.agent-loop/config.toml\`, which tells agent-loop which checks must pass, \
which paths agents must not change, and its budget. Review the checks before merging: \
until this is merged, agent-loop uses its defaults."
fi

step "Controller config $CONFIG"
if [[ ! -f "$CONFIG" ]]; then
  NEW_CONFIG="poll_interval_secs = 60
max_concurrent_jobs = 1

[github_app]
app_id = $APP_ID

[[repo]]
name = \"$REPO\"
"
  if [[ $DRY_RUN -eq 1 ]]; then
    echo "    would create it with:"
    echo "$NEW_CONFIG" | sed 's/^/    | /'
  else
    mkdir -p "$(dirname "$CONFIG")"
    printf '%s' "$NEW_CONFIG" >"$CONFIG"
    ok "created it with $REPO"
  fi
elif grep -qE "^[[:space:]]*name[[:space:]]*=[[:space:]]*\"$REPO\"" "$CONFIG"; then
  ok "$REPO is already listed"
else
  grep -qE "^[[:space:]]*app_id[[:space:]]*=[[:space:]]*$APP_ID[[:space:]]*$" "$CONFIG" \
    || echo "    warning: $CONFIG uses a different app_id than $APP_ID"
  if [[ $DRY_RUN -eq 1 ]]; then
    echo "    would append: [[repo]] name = \"$REPO\""
  else
    printf '\n[[repo]]\nname = "%s"\n' "$REPO" >>"$CONFIG"
    ok "added $REPO"
  fi
fi

step "Done"
echo "    Restart the controller so it picks up $REPO; it reads its config only at start."
echo "    Then label an issue agent:ready to start a job."
