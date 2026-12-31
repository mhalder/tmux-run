---
name: tmux-run
description: Run long-running, interactive, streaming, or uncertain-duration shell commands in detached tmux sessions with the tmux-run helper, which logs combined output to a file, appends an exit-status marker, and waits for that marker on request or runs a notify hook once it lands. Use when a command should keep running outside the tool call, when waiting on it directly could time out or block, or when its exit status must outlive the session as a file.
---

# tmux-run

`tmux-run` starts a command in a detached tmux session, writes its combined stdout and stderr to a log file, and appends `__DONE__:<status>` to the log when the command exits. Starting returns immediately; `tmux-run wait` later blocks on the same session and exits with the recorded status. It needs `tmux` and `bash` on `PATH`.

Use it for long-running, interactive, streaming, or uncertain-duration commands where a direct `bash` tool call is likely to time out or block. Do not use it for fast commands such as `pwd`, `ls`, a tight `find` or `rg`, `git status`, or ordinary validation expected to finish promptly.

## Start a task

```sh
tmux-run <task-name> -- <command> [args...]
```

Examples:

```sh
tmux-run build -- cargo test
tmux-run dev-server -- npm run dev
tmux-run smoke -- bash -lc 'set -euo pipefail; cd ~/src/app && ./scripts/smoke.sh'
```

On success it prints:

```text
session: <session-name>
log: <log-path>
show: tmux-run show '<session-name>'
completion marker: __DONE__:<status>
attach: tmux attach -t '<session-name>'
follow log: tail -f '<log-path>'
```

Report the session name, log path, and `tmux-run show` command to the user when starting a background task.

- The session name is the task name with every character other than ASCII letters, digits, `-`, and `_` replaced by `_`, followed by the process id and a timestamp, so every run gets a new session. Use the printed name; never reconstruct it.
- To choose the session name yourself, pass `--name <session>` instead of a task name: `tmux-run --name <session> [--tag <tag>] [--on-exit <cmd>] -- <command>`. It is used verbatim (ASCII letters, digits, `-` and `_`, at most 128 bytes), and refused with exit 2, touching nothing, while a tmux session or tmux-run state by that name exists; `tmux-run rm <session>` frees a finished one.
- Names starting with `_keeper-` are reserved for private tmux server keeper sessions; tmux-run refuses a task name or `--name` that starts with it.
- The log is `output.log` in a `<session-name>` directory, next to the generated `run.sh`. That directory is under `$TMUX_RUN_STATE_DIR` when it is set and non-empty, otherwise under `tmux-run/` in `$XDG_STATE_HOME`, then `~/.local/state`, then the system temp directory. Nothing is deleted until you remove it with `tmux-run clean` or `tmux-run rm`.
- A usage error (no task name, no `--`, or nothing after it; `--name` beside a task name, given twice, empty, invalid or reserved; `--on-exit` without a command or given twice; `--tag` empty or given twice; no session name, a session name that is not one tmux-run printed, or a bad `--timeout`) prints `error: ...` and exits 2 without starting or waiting on anything. A tmux failure other than no server running (for example `tmux` missing from `PATH`) also exits 2 with `error: ...` from `wait`, `list`, `show`, `status`, `clean` and `rm`, instead of reporting a live task as ended.

## Monitor and finish

Check progress by reading the printed log path, for example:

```sh
tail -n 80 <log-path>
```

The log appears a moment after `tmux-run` returns, once tmux has started the task; retry a read that finds no file.

How you learn that a task finished depends on whether anything resumes you after your turn ends.

In an interactive session, where a harness inbox or a notification can resume you, do not wait on the task: start it with a hook, end your turn, and let the hook's notice resume you. A tool call that waits holds your turn, and a message the user types lands only once it ends. However short its `--timeout`, a `wait` holds the turn, and a short `wait` run again is a long one.

```sh
tmux-run build --on-exit "<notify-command> build \$TMUX_RUN_STATUS" -- cargo test
```

The hook runs under `bash -c` once the marker is written, with `TMUX_RUN_STATUS`, `TMUX_RUN_SESSION` and `TMUX_RUN_LOG` set; its output goes to `hook.log` beside the log, and it cannot change the recorded status. It runs in the tmux server's environment, not your shell's, so double-quote the hook to expand your own variables and paths now, and escape the `TMUX_RUN_*` ones so the hook expands them. Point it at whatever reaches you without a poll — your harness's event inbox, a desktop notification. Never wait by sleeping and re-reading the log or `show` in a loop: each round costs a turn and its output, and a `wait` that timed out and is run again is the same loop.

When the notice arrives, read the result with `tmux-run show <session-name>`, which does not block.

Where nothing resumes you (a non-interactive agent run such as `pi -p` or `claude -p`, a script, cron, CI), block on the session instead of polling:

```sh
tmux-run wait <session-name> --timeout 600
```

`tmux-run wait` returns as soon as the marker lands and exits with the recorded status. `--timeout` bounds the wait and exits `124`; a session that ended without a marker exits `3`. Always pass an explicit `--timeout`. Never run `tail -f` on the log from a tool call; it does not return.

To inventory tasks and their states, use:

```sh
tmux-run list
```

It prints one tab-separated line per task: session name, state (`running`, `done <n>`, or `ended`), log path, and, for a tagged task, its tag. `--json` prints the same as JSON objects with the recorded status where available and a `tag` that is a string or `null`.

A task is tagged when it starts with `--tag <tag>` before `--` (`tmux-run <task-name> --tag <tag> -- <command>`), or with `TMUX_RUN_TAG` set and non-empty in its environment; `--tag` wins over the variable. tmux-run stores the tag beside the log before the session starts and never interprets it; your harness may set it to find its own tasks. Text output escapes tabs, newlines and other control characters in it.

To list only your own tasks, filter by tag: `tmux-run list --tag <tag>` keeps tasks tagged exactly `<tag>`, and `tmux-run list --tag-prefix <prefix>` those whose tag starts with `<prefix>`. Pass one or the other, not both. Other tasks are not inspected in tmux at all.

To read a task's tail and status without blocking or needing the log path, use:

```sh
tmux-run show <session-name>
```

It prints the session name, its state, the log path, a `tag:` line for a tagged task, and the last 40 log lines. `--lines N` changes the count; `--json` prints the same as JSON, with a `tag` that is a string or `null`. `show` exits 3 when there is no log for that session name.

To check one task's state and whether its hook ran, without its log tail, use:

```sh
tmux-run status --json <session-name>
```

It prints one JSON object: `state` and `exit_status` as in `list --json`, the `task`, `cwd`, `argv` and `created_at` recorded at start, `ended_at` once the command exits, `hook_status`, `log_present`, `log` and `hook_log`. `hook_status` is `none` (no `--on-exit`), `pending` (the command or hook is still running), `ok` or `failed` (the hook's exit status), or `unknown` (the session ended before the hook recorded one, or the task predates this record). Fields with no value are `null`; a task started by an older tmux-run has `null` metadata and an `unknown` hook. Without `--json` it prints the same as `key: value` lines. `status` exits 3 when the session has no state.

Without waiting, a finished task's last log line is `__DONE__:<status>`, the command's exit status. Until it appears, the command is still running, or its session was killed before the command could exit, in which case no marker is written. `tmux-run status <session-name>` tells the two apart: `running` while the session is alive, `ended` once it is gone without a marker.

If a completed session is still present and its state is no longer needed, remove it with tmux-run rather than a bare `tmux kill-session`:

```sh
tmux-run rm <session-name>
```

`rm` refuses a running task; pass `--force` to kill its tmux session and remove its state in one step. To sweep every finished task's state, run `tmux-run clean` (add `--dry-run` first to see what it would remove).

Before you report a task finished, delete the stale sessions and state directories your own runs left behind: `tmux-run rm <session-name>` for each one you started, or `tmux-run clean` to sweep every finished task at once. Do not leave idle shells, completed sessions, or `tail -f` panes running.

## Inside Herdr

When `HERDR_ENV=1`, the agent is running inside [Herdr](https://herdr.dev), and the herdr skill's pane workflow is preferred for background commands: split a pane, `herdr pane run`, `herdr pane wait-output`, `herdr pane read`, then `herdr pane close`. Those runs stay visible in the user's layout and use stable pane IDs.

Use tmux-run instead when the result must outlive the session as a file. A Herdr pane keeps no combined log on disk, and the `__DONE__:<status>` marker records the command's exact exit status. tmux-run also works where no Herdr server exists, such as cron, plain SSH, and CI.

## Safety

- Put the command and its arguments after `--`. tmux-run writes them into a script as a quoted array, so argument boundaries survive and the task's shell does not re-parse them.
- Shell syntax on the tmux-run command line belongs to the calling shell: a pipe or redirect there applies to tmux-run's own output, not to the task. When the task needs pipes, redirects, or `&&`, wrap it in `bash -lc '...'`. Otherwise prefer direct arguments over nested quoting.
- The task starts in the calling shell's working directory, whatever tmux server it uses: tmux-run passes that directory explicitly instead of leaving tmux to pick one. Environment is separate — an already running server may not pass exported variables on, so pass the ones the task needs explicitly, as `env NAME=value <command>` or inside `bash -lc '...'`.
- Never print secret values into commands or logs; the log stays on disk. Check a secret's presence only as `<set>` or `<unset>`.

## Updating

This skill is one file in the tool's repository. The skills CLI installs it
(`skills add mhalder/tmux-run -g -a pi -a claude-code -y`) and `skills update`
refreshes it from the repository's default branch.
