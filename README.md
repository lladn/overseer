# overseer

One manager agent that dispatches worker agents into git worktrees, all inside [herdr](https://herdr.dev). You talk to the manager. It writes a brief per task, picks a model from your dispatch rules, and starts a worker in its own worktree and herdr tab. When a worker reports, the manager is woken.

## Layout

```
herdr workspace (your repo)
  tab 1: manager      you talk here, nothing else
  tab 2..n: <name>    one tab per worker (cwd = its worktree)
```

herdr's agent panel is the live view of every worker. `overseer ctl list` shows the same tasks as a table. The watcher is a headless background process that logs to `watcher.log` and exits once the manager agent is gone: it reconciles tasks against herdr, wakes the manager, purges finished panes, starts validators, polls for merges and starts queued tasks. Wakes and queued tasks only move while it runs.

## Requirements

- herdr, protocol 22 (tested on 0.9.5)
- the `claude` CLI (other harnesses are listed in `dispatch.schema.json`)
- git
- Rust 1.98 to build
- optional: `no-mistakes`, for the validator stage

## Install

```
cargo install --path .
cp -r skill/overseer skill/quiet skill/standup ~/.claude/skills/
```

## Start

There are two entry points. Both must run inside a herdr pane, from the repo root.

- A: run `overseer`. The watcher starts in the background and this pane becomes the manager.
- B: in an existing Claude Code session inside herdr, type `/overseer`. The skill runs `overseer ctl attach-manager`, which makes that session the manager and starts the watcher.

In a manager session, type `/standup` (or "standup") for a recap of what happened since your last message, then a one-at-a-time walk through every open decision, highest impact first. It reads session history plus `ctl decisions` (open decisions persist in the store across restarts and compaction); as your first message it runs `ctl list`, `ctl wakes` and `ctl decisions` instead and gives a digest. The `skill/standup` skill makes the slash command reach the manager, which follows the `## Standup` section of its prompt.

## The flow

1. You ask the manager for something.
2. The manager writes a brief (`# Task`, `## Done when`, `## Delivery`) and runs `ctl spawn`.
3. overseer adds a worktree `.overseer/worktrees/<name>` on branch `ov/<name>`, opens a new tab named `<name>` and starts the worker with the brief.
4. The worker reports with `ctl report`. The watcher turns reports into wakes and prompts the manager when it is idle.
5. The manager reads the wake, tells you, and acks it.

In a manager session, type `/quiet` (or "quiet mode") to stop routine wakes interrupting it, and `/quiet off` to restore them. While quiet, only `needs-decision`, `blocked`, `herdr-blocked`, `failed`, `gone` and `stale` wakes are pushed; `done`, `shipped`, `merged` and the rest queue up and ride along with the next urgent push, or all arrive once quiet is off. Validators and queued launches are unaffected. The `skill/quiet` skill makes the slash command reach the manager.

A task is `ship` (commit on its branch; with no-mistakes set up, a validator then reviews, tests and pushes the branch, opening a PR where it has a CLI for the forge) or `scout` (read-only research, findings come back in the done message).

Task statuses: `queued`, `starting`, `working`, `paused`, `blocked`, `needs-decision`, `handoff`, `done`, `validating`, `shipped`, `merged`, `failed`, `gone`.

When `limits.max_workers` tasks are active, a new spawn is stored as `queued` and the watcher starts it, oldest first, when a slot frees. A queued worktree branches from `HEAD` at launch time.

## Context relay

A claude worker that passes `limits.context_tokens` (default 100000) of context is told, once per session, to write a handoff file (state, done, left, gotchas) under the state dir (`handoffs/t_N.md`, never in the worktree) and run `ctl report handoff "<path>"`. overseer adds this Stop hook to every claude worker through its `--settings` JSON (`ctl stop-hook`, merged with any auth settings). Other harnesses are not relayed.

The watcher then closes that worker's pane and starts a fresh agent with the same profile in the same worktree and branch. Same task id, so `ctl list`, wakes and validation carry on. Its brief is the original brief plus the handoff. The manager gets a `relayed` wake ("relay 2/3").

After `limits.max_relays` relays (default 3) the next handoff moves the task to `needs-decision` and leaves its pane open instead.

Your own global Claude Code hooks also fire in workers. If you have a context-handoff Stop hook that asks the agent to run a handoff skill and to type `/clear`, skip it for workers by adding `[ -n "$OVERSEER_TASK" ] && exit 0` at the top of that script.

## ctl commands

`overseer ctl <command>`. The manager runs these; you can too.

| Command | What it does |
|---------|--------------|
| `dispatch [--path <file>]` | Validate dispatch.json and show what each rule resolves to |
| `spawn --rule <N\|default> --name <slug> --brief <file> [--shape ship\|scout] [--no-validate]` | Queue or start a worker. Prints JSON with the task id and status. Shape defaults to `ship` |
| `report <verb> <msg>` | Worker side. Verbs: `working`, `paused`, `done`, `blocked`, `needs-decision`, `failed`, `shipped`, `handoff`. Task and state come from env |
| `list [--json]` | All tasks as a table (name, status, rule, profile, validation, herdr status) |
| `wakes [--all]` | Events not yet acked, as JSON (`--all` includes acked) |
| `ack <seq>...` | Mark wakes handled |
| `ask [--task <id\|name>] <question>` | Record a question put to the user. Prints the decision id |
| `decisions [--all]` | Open decisions as JSON (`--all` includes answered). `needs-decision`, `blocked` and `herdr-blocked` wakes open one automatically |
| `answer <id> <answer>` | Close a decision with the user's answer |
| `quiet on\|off\|status` | Quiet mode: only urgent wakes interrupt the manager |
| `send <t_N\|name> <text>` | Type text plus Enter into the task's current pane (worker or validator). Errors if no live pane |
| `read <t_N\|name> [--lines N]` | Tail of a worker's pane (default 80 lines), or its reports once the pane is closed |
| `attach-manager` | Make the calling Claude session the manager (entry point B) |

Names are `[a-z0-9][a-z0-9-]*` and unique per project. Task ids look like `t_3`.

## Config

`~/.config/overseer/config.toml`. A missing file means the defaults below. Unknown keys are an error. The watcher reloads the file when it changes.

```toml
[manager]
harness = "claude"
model = "claude-opus-5-5"
effort = "medium"

[dispatch]
# path = "/path/to/dispatch.json"   # default: see below

[limits]
max_workers = 4          # active tasks at once; more are queued
task_timeout_s = 1800    # seconds without a report before a stale wake
context_tokens = 100000  # claude worker context at which it hands off to a fresh agent
max_relays = 3           # relays per task before it goes to needs-decision

[cleanup]
close_done_panes = true  # close the pane of a finished worker
merge_poll_s = 300       # seconds between merge checks of shipped tasks

[validation]
tool = "no-mistakes"     # or "none"
```

The herdr socket comes from `HERDR_SOCKET_PATH`, else `~/.config/herdr/herdr.sock`.

## dispatch.json

Rules that map a kind of task to a harness, model and effort. The format is firstmate's; the schema is `dispatch.schema.json`. The first rule whose `when` fits wins, otherwise `default`.

```json
{
  "rules": [
    {"when": "typo fix, rename, find usages", "use": {"harness": "claude", "model": "claude-haiku-5-5", "effort": "medium"}, "why": "cheap"}
  ],
  "default": {"harness": "claude", "model": "claude-sonnet-5-5", "effort": "medium"}
}
```

Lookup order: `dispatch.path` in config.toml, then `./dispatch.json`, then `~/.config/overseer/dispatch.json`. The first one found is used whole, with no merge. Run `overseer ctl dispatch` to check it. Rule indices come from this list, so the manager re-reads it before each spawn.

Claude profiles can pick their auth with `auth`: `"subscription"` forces the logged-in account, `"api"` uses an API key. For `"api"`, `api_key_helper` is a shell command that prints the key (Claude Code runs it, so the key never lands in dispatch.json or the args); without it, `ANTHROPIC_API_KEY` from the environment is used. Absent `auth` leaves claude's default. See `examples/dispatch.json`. An exported `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` overrides `"subscription"`, so keep it out of your global shell config; overseer warns at spawn when one is set. The manager keeps its current auth, and so does the validator when it falls back to `[manager]`.

To run overseer on a second Claude account, start the manager with `CLAUDE_CONFIG_DIR` set (e.g. `CLAUDE_CONFIG_DIR=$HOME/.claude-vai overseer`, or `/overseer` inside a session launched that way). Workers and the validator inherit it.

An optional top-level `"validator"` profile (same shape as `default`; the first entry if an array) sets the harness, model, effort and auth the validator runs on. Without it the validator uses `[manager]` from config.toml. The watcher picks up changes without a restart.

## Rules overseer holds to

- R1: the manager is read-only. Only workers touch code. (Prompt-level: an attached session keeps its own tools.)
- R2: nothing merges a branch but you. overseer has no merge code and detects merges from git. It works with any git remote (GitHub, Azure Repos, Bitbucket), and merging locally with `git merge` and pushing the default branch is detected the same as a PR merge.
- R3: unlanded work is never torn down. Removing a worktree is refused when it has uncommitted changes or commits that exist on no remote-tracking ref and no other local branch. The refusal is logged and wakes the manager once.
- R4: workers never address you. Questions go to the manager through `ctl report`.
- R5: outcomes are reported faithfully. A failure is a failure.

## State

`~/.local/state/overseer/<repo dir name>/` (or under `$XDG_STATE_HOME`):

```
state.db     tasks, reports, wakes (SQLite)
briefs/      the brief each worker gets, plus its intent copy
reports/     scout findings
drafts/      where the manager writes briefs
manager.md   the manager prompt
lock         held by the running watcher
watcher.log  what the watcher did
```

## Recovery

Stopping or crashing the herdr server ends every pane process, including the manager. The watcher runs in the background, so it may or may not outlive herdr; it exits by itself once the manager agent is gone and logs `manager gone, watcher exiting` to `watcher.log`. After restarting herdr, run `overseer` again in the repo:

- if it says overseer already runs, wait for the watcher to exit (check `watcher.log`), then run `overseer` again
- the manager and the watcher come back
- herdr restores the panes with their old ids. If it resumes the agents (`resume_agents_on_restore`, on by default), the old manager and workers come back and their tasks carry on. If a pane comes back as a fresh shell, its task becomes `gone`; its worktree and branch stay on disk. Which one you get is unverified until a real restart
- the `gone` wake names the worktree and branch, and the new manager runs `ctl list` and `ctl wakes` first
- a task stuck in `starting` for over 90 seconds is also marked `gone`
- the watcher logs `herdr unreachable` once while herdr is down and `herdr back` when it answers

overseer does not resume the old manager session and does not relaunch a gone worker. The manager decides what to do with gone tasks.

## Known limits

- A worktree is not a sandbox. Workers start with your default Claude permissions and can touch anything you can.
- Wakes and the queue drain only while the watcher runs.
- A squash merge whose branch is deleted leaves its commits nowhere else, so R3 keeps that worktree. Remove it by hand.
- Config keys `[ui]`, `herdr.socket` and `manager.system_prompt` were removed in 0.1. A config that sets them no longer loads.

## License

See `LICENSE`.
