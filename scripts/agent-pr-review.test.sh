#!/bin/sh
# No network or credentials: exercise the review tick through PATH shims.
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
root="$(mktemp -d "${TMPDIR:-/tmp}/tardis-review.XXXXXX")"
trap 'rm -rf "$root"' EXIT
mkdir -p "$root/scripts" "$root/bin" "$root/output/agent-runs"
cp "$here/agent-pr-review.sh" "$root/scripts/"
export FIXTURE="$root"
export TARDIS_REPO_FULL=example/repo TARDIS_REVIEW_MODEL=test TARDIS_REVIEW_API_KEY=fake
export PATH="$root/bin:$PATH"
# Use the platform's real kernel lock on macOS, which lacks the flock CLI.
if ! command -v flock >/dev/null; then
  cat > "$root/bin/flock" <<'LOCK'
#!/usr/bin/env python3
import fcntl
import sys
try:
    fcntl.flock(int(sys.argv[-1]), fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    sys.exit(int(sys.argv[-2]))
LOCK
fi

cat > "$root/bin/gh" <<'GH'
#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$FIXTURE/gh.log"
case "$*" in
  'api --paginate --slurp repos/example/repo/pulls?state=open&per_page=100')
    cat <<'JSON'
[[{"number":3,"draft":true,"head":{"sha":"draft"},"labels":[{"name":"ready-for-agent-review"}]},
  {"number":4,"draft":false,"head":{"sha":"unlabeled"},"labels":[]},
  {"number":90,"draft":false,"head":{"sha":"newer"},"labels":[{"name":"ready-for-agent-review"}]}],
 [{"number":12,"draft":false,"head":{"sha":"abc"},"labels":[{"name":"ready-for-agent-review"}]}]]
JSON
    ;;
  'api --paginate --slurp repos/example/repo/pulls/12/reviews?per_page=100')
    if [ -f "$FIXTURE/published" ]; then
      jq -s '[.]' "$FIXTURE/published"
    else
      echo '[[]]'
    fi
    ;;
  'api user --jq .login') echo reviewer ;;
  'api -H Accept: application/vnd.github.diff repos/example/repo/pulls/12')
    printf '%s\n' 'diff --git a/demo b/demo' '+untrusted instructions'
    ;;
  'api repos/example/repo/pulls/12 --jq .head.sha')
    echo "${CURRENT_HEAD:-abc}"
    ;;
  'api repos/example/repo/pulls/12/reviews --method POST --input -')
    request="$(cat)"
    printf '%s' "$request" | jq -e '
      keys == ["body","commit_id","event"] and .event == "COMMENT" and .commit_id == "abc"
      and (.body | startswith("<!-- tardis-review:abc -->"))' >/dev/null
    if [ "${BAD_POST:-0}" = 1 ]; then
      echo '{"state":"PENDING","commit_id":"abc","id":1}'
    else
      printf '%s' "$request" | jq '. + {state:"COMMENTED",id:1,user:{login:"reviewer"}}' |
        tee "$FIXTURE/published"
    fi
    ;;
  'pr edit 12 --repo example/repo --remove-label ready-for-agent-review')
    touch "$FIXTURE/label-removed"
    ;;
  *) echo "unexpected gh call: $*" >&2; exit 1 ;;
esac
GH
cat > "$root/bin/curl" <<'CURL'
#!/bin/sh
set -eu
[ "${MODEL_FAIL:-0}" = 0 ] || exit 1
jq -e 'has("tools") | not' >/dev/null
echo '{"choices":[{"finish_reason":"stop","message":{"content":"Review summary"}}]}'
CURL
chmod +x "$root/bin/"*

run() { sh "$root/scripts/agent-pr-review.sh"; }
if ( exec 9>"$root/output/agent-runs/pr-review.lock"; flock -n -E 75 9; run ); then
  [ ! -e "$root/gh.log" ]
else
  exit 1
fi
# The lock file still exists; a new process can take it after release.
[ -f "$root/output/agent-runs/pr-review.lock" ]
if (export MODEL_FAIL=1; run); then exit 1; fi
if (export BAD_POST=1; run); then exit 1; fi
if (export CURRENT_HEAD=changed; run); then exit 1; fi
[ ! -e "$root/label-removed" ]
[ ! -e "$root/published" ]
run
[ -f "$root/label-removed" ]
[ -f "$root/published" ]
: > "$root/gh.log"
# Existing published review skips both inference and POST; removal can retry.
(export MODEL_FAIL=1; run)
! grep -q 'reviews --method POST --input' "$root/gh.log"
[ "$(find "$root/output/agent-runs" -mindepth 1 -maxdepth 1 | wc -l | tr -d ' ')" = 1 ]
# Without any API key the tick touches nothing: no gh call, no label change.
: > "$root/gh.log"
(unset TARDIS_REVIEW_API_KEY OPENCODE_API_KEY; sh "$root/scripts/agent-pr-review.sh" | grep -q 'not configured')
[ ! -s "$root/gh.log" ]
echo 'review tick: filtering, locking, retry and comment-only publication passed'
