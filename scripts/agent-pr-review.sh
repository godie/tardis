#!/bin/bash
# PR review tick: one open PR labeled ready-for-agent-review whose head SHA has not
# been reviewed yet gets an open-code-review-delegate pass by a headless
# opencode session, posted as ONE comment-only review under the gh
# account (godie). Never approves, requests changes, merges or pushes.
# Re-review after a push: SHA changes, so it is picked up again while the label stays.
# ponytail: one PR per tick.
set -u
REPO_DIR="$(cd "$(dirname "$0")/.." && pwd)"
RUN_DIR="${REPO_DIR}/output/agent-runs"
STATE="${RUN_DIR}/pr-review-state"      # lines: <pr>:<sha>
LOCK="${RUN_DIR}/pr-review-lock"
log() { echo "$(date -u '+%FT%TZ') pr-review: $*"; }
[ "${1:-}" = "--help" ] && { echo "usage: agent-pr-review.sh [--help]"; exit 0; }
export PATH="/opt/npm/bin:$PATH"
[ -r /run/instabox/secrets/env ] && . /run/instabox/secrets/env
mkdir -p "${RUN_DIR}"; touch "${STATE}"; cd "${REPO_DIR}" || exit 1
mkdir "${LOCK}" 2>/dev/null || { log "previous review active, skipping"; exit 0; }
trap 'rm -rf "${LOCK}"' EXIT

row="$(gh pr list --state open --label ready-for-agent-review --json number,headRefName,headRefOid,baseRefName,isDraft \
  -q '.[] | select(.isDraft|not) | [.number,.headRefName,.headRefOid,.baseRefName]|@tsv' | sort -n |
  while IFS=$'\t' read -r n br sha base; do
    grep -qx "${n}:${sha}" "${STATE}" && continue
    printf '%s\t%s\t%s\n' "$n" "$sha" "$base"; break
  done)"
[ -z "${row}" ] && { log "nothing new to review, idle exit"; exit 0; }
IFS=$'\t' read -r pr sha base <<<"${row}"

wt="${RUN_DIR}/review-wt-${pr}"
git fetch -q origin "pull/${pr}/head" "${base}" || { log "fetch failed #${pr}"; exit 1; }
rm -rf "${wt}"; git worktree prune
git worktree add -q --detach "${wt}" "${sha}" || exit 1
log "reviewing PR #${pr} @ ${sha:0:8} (base ${base})"

out="$(cd "${wt}" && opencode run --auto --title "tar-pr-${pr}-review" \
"Review GitHub PR ${pr} of this repo. Head commit ${sha}, base origin/${base}. You are in a detached worktree of the head.
1. Use the open-code-review-delegate skill: ocr delegate preview --from origin/${base} --to ${sha}, then rules, then diffs; review every reviewable file.
2. Keep only real findings (bug, security, data loss, missing tests, broken repo rules in AGENTS.md); drop style nits and false positives.
3. Post ONE review with gh api repos/{owner}/{repo}/pulls/${pr}/reviews -X POST, event COMMENT, commit_id ${sha}, body = short summary with file coverage (reviewed/skipped), comments = inline findings (path, line on the new side, body prefixed with the severity). If there are no findings post only the summary body.
4. Never approve, request changes, merge, push, or edit files. Leave the worktree untouched.")"
status=$?
printf '%s\n' "${out}" > "${RUN_DIR}/pr-${pr}-review-$(date -u +%Y%m%dT%H%M%SZ).log"
git worktree remove --force "${wt}" 2>/dev/null
if [ "${status}" -eq 0 ]; then echo "${pr}:${sha}" >> "${STATE}"; log "PR #${pr} reviewed"
else log "PR #${pr} review failed (exit ${status}); will retry next tick"; fi
exit 0
