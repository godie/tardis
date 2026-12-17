# Autonomous backlog trigger

The trigger that lets the agent pick up a small backlog ticket without a
human opening a session. Built from tools the repo already has: GitHub
Issues as the queue, the `gh` CLI as the connection, `opencode run
--auto` as the headless agent, launchd as the schedule.

## The loop

```
gh issue label ready-for-agent
  -> launchd fires scripts/agent-backlog-pickup.sh every 1800 s
     -> claims the lowest-numbered labeled ticket (ready-for-agent -> agent-wip)
     -> opencode run --auto: ticket + AGENTS.md rules -> branch -> matrix -> PR
     -> PR labeled ready-for-agent-review (scripts/agent-pr-review.sh comments later)
     -> exit non-zero: agent-wip -> agent-stuck, human comment on the ticket
```

The review cap is three rounds because PR #57 reached it: rounds 2 and 3
re-raised findings that were already fixed, so the loop stopped at the cap
with a full disposition table. The number a run obeys is the one in
`scripts/agent-backlog-pickup.sh`; this page repeats it.

Guarantees, in order of importance:

1. **Everything is a label.** `ready-for-agent` is the only way a run
   starts; `agent-wip` means claimed; `agent-stuck` means the retry cap
   hit. No cron black box: the ticket itself is the state machine.
2. **Nothing merges.** The agent stops at an open PR; merge is a human
   decision, always.
3. **One at a time.** A pid-checked lock in `output/agent-runs/` (a
   stale lock from a dead pid is reaped automatically) and the label
   claim that happens before any work starts.
4. **Retry cap.** Two attempts per blocked step inside the session;
   a non-zero exit re-labels the ticket and posts a path-specific
   blocker comment. The only way a stuck ticket runs again is a human
   re-applying `ready-for-agent`.

## Setup (once)

```bash
gh label create ready-for-agent --description "small ticket the agent may pick up autonomously" -C 0E8A16
gh label create agent-wip          --description "an agent session currently claimed this ticket" -C F9D0C4
gh label create agent-stuck        --description "agent run stoped at the retry cap; human input needed" -C FBCA04
scripts/install-agent-trigger.sh
```

The installer does not fire a run: `RunAtLoad` is off on purpose.

## Manual run an assert

```bash
gh issue edit 3 --add-label ready-for-agent   # or launchctl kickstart
launchctl kickstart gui/$(id -u)/dev.tardis.agent-pickup
tail -f output/agent-runs/trigger.log
```

Session transcripts land in `output/agent-runs/issue-<n>-*.log`
(gitignored, like everything under `/output`).

## What the agent promises on each run

Read the ticket and both rule files before touching code · branch off
`origin/master` (never commit / force-push to master) · implement only
what the ticket names · validation matrix with counts in the PR body ·
PR with `Closes #N` (never closes the ticket directly unless merged) ·
label the PR `ready-for-agent-review` and stop (no review polling; the
review agent comments on its own tick) · stop with a specific blocker
comment instead of inventing scope · leave no mess behind.

## Removing the trigger

```bash
scripts/install-agent-trigger.sh remove
```


## Optional PR review tick

The remote dispatcher also invokes `scripts/agent-pr-review.sh`. It uses the
box's `OPENCODE_API_KEY` (or `TARDIS_REVIEW_API_KEY`); without a key it does
nothing. `TARDIS_REVIEW_MODEL` (default `deepseek-v4.1-flash`) and
`TARDIS_REVIEW_URL` are optional. The box needs `gh`, `jq`, `curl` and Linux
`flock`. The PR diff is sent to OpenCode Go.

The tick selects the oldest open, non-draft PR labeled
`ready-for-agent-review` and sends its diff to the OpenCode Go API without tools.
The script posts the result as a single comment review for the selected
commit. It removes the label only after confirming publication and
skips a repeat post for the same commit. Errors leave the label in place.
Empty diffs or diffs over 90 KB need manual review: remove the label to
unblock the queue.
