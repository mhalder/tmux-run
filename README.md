# tmux-run

[![CI](https://github.com/mhalder/tmux-run/actions/workflows/ci.yml/badge.svg)](https://github.com/mhalder/tmux-run/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/tmux-run)](https://crates.io/crates/tmux-run)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](https://github.com/mhalder/tmux-run#license)

`tmux-run` is a small, dependency-free wrapper around the usual hand-written tmux-and-logging boilerplate.

- Starts a command in a detached tmux session.
- Writes combined stdout and stderr to a log file.
- Appends a `__DONE__:<status>` completion marker when the command exits.
- Starting returns immediately; `tmux-run wait` blocks on the same session later and exits with the recorded status.
- `--on-exit` runs a command of your own once the task is done, so a caller can be told instead of waiting.

It optimizes for predictable behaviour rather than session management.

## Requirements

- `tmux` installed and on `PATH`
- `bash` (the command runs under bash)
- a Unix-like system

## Install

```sh
cargo install tmux-run
```

Prebuilt binaries are published on [GitHub Releases](https://github.com/mhalder/tmux-run/releases) for:

- Linux x86_64 and aarch64, static musl builds
- macOS x86_64 and aarch64

## Usage

```text
tmux-run <task-name> [--on-exit <shell-command>] -- <command> [args...]
tmux-run wait <session-name> [--timeout <seconds>]
tmux-run list [--json]
tmux-run show <session-name> [--lines N] [--json]
tmux-run clean [--older-than <seconds>] [--dry-run]
tmux-run rm <session-name> [--force]
tmux-run completion <bash|zsh|fish> [--install] [--check]
tmux-run --help | -h
tmux-run --version | -V
```

Start a task, then wait for it:

```sh
tmux-run build -- cargo test
tmux-run wait build_1234-5678 --timeout 600
```

`--` separates tmux-run's own arguments from the command and its arguments. The command runs under `bash`; stdout and stderr are combined into the log.

## Wait for completion

`tmux-run wait` blocks until the log records the completion marker, then exits with the recorded status. `--timeout <seconds>` bounds the wait.

| Exit code | Meaning |
| --------- | ------- |
| 0 | ok |
| 1 | a `--check` found the file missing or stale |
| 2 | usage error |
| 3 | `wait` found the session ended with no marker; `show` found no log for the session; `rm` found no state or a running task without `--force` |
| 124 | `wait` timed out |

When `wait` finds the marker it exits with the command's recorded exit status rather than one of the codes above.

## Run a command when it finishes

`wait` blocks its caller. To be told instead, give the task a hook:

```sh
tmux-run build --on-exit 'notify-send "build exited $TMUX_RUN_STATUS"' -- cargo test
```

Once the command exits and the marker is written, the hook runs under `bash -c` with:

| Variable | Value |
| --- | --- |
| `TMUX_RUN_STATUS` | the command's exit status, as in the marker |
| `TMUX_RUN_SESSION` | the session name |
| `TMUX_RUN_LOG` | the path of `output.log` |

The hook comes after the marker, so `wait` returns as soon as the command ends, and a slow or failing hook neither delays it nor changes the recorded status. Its stdin is `/dev/null`, and its stdout and stderr go to `hook.log` beside `output.log`, so the marker stays the log's last line. A task takes at most one hook.

The hook runs in the task's tmux session, whose environment is the tmux server's rather than the shell that started the task. Expand what it needs when you start the task instead of relying on your shell's variables being set when it runs: double-quote the hook so your shell expands its own variables now, escape the `TMUX_RUN_*` ones so the hook expands them later, and use absolute paths:

```sh
tmux-run build --on-exit "$HOME/bin/notify $(printf %q "$PWD") \$TMUX_RUN_STATUS" -- cargo test
```

## Tag a task

Set `TMUX_RUN_TAG` to label a task, for example with the id of the session that started it, so that caller can find its own tasks in `list`:

```sh
TMUX_RUN_TAG=pi:1234 tmux-run build -- cargo test
```

tmux-run reads the variable only when it starts a task; empty or unset means no tag. It never interprets the value: it stores it verbatim in `tag` beside `output.log` before the tmux session is created, so a running task always has its tag on disk, and `list` and `show` print it.

## List and show

`tmux-run list` inventories every task with a log, sorted by session name: running now, done with a recorded status, or ended without a marker. Each line is tab-separated, with a fourth column only for a tagged task:

```text
<session-name>	<state>	<log-path>
<session-name>	<state>	<log-path>	<tag>
```

`<state>` is `running`, `done <n>`, or `ended`: a task is `done <n>` when the log's `__DONE__:<n>` marker is present, `running` when its tmux session is alive, and `ended` otherwise. `--json` prints a JSON array of `{"session","state","status","log","tag"}` objects; `status` is the recorded exit status for `done`, otherwise `null`, and `tag` is the task's tag as a string, or `null` when it has none.

`tmux-run show <session-name>` prints the tail of a task's log without blocking, plus its state. `--lines N` defaults to 40. The `tag:` line appears only for a tagged task.

```text
session: <session-name>
status: <state>
log: <log-path>
tag: <tag>

<last N log lines>
```

`--json` prints `{"session","state","status","log","tag","lines"}`, where `tag` is a string or `null` as in `list --json`, and `lines` is an array of strings.

In text output a tag's backslashes, tabs, newlines, carriage returns and other control characters are escaped (`\\`, `\t`, `\n`, `\r`, `\u{1b}`), so a task stays on one line with intact columns; JSON carries the tag as a JSON string. Bytes that are not valid UTF-8 are shown as U+FFFD in both.

Both commands are read-only. `list` exits 0 (including when there are no tasks) and `show` exits 0 whenever the log exists; both exit 2 on a usage error.

## Cleanup

State is never removed automatically, so finished tasks accumulate under the state root. `tmux-run clean` removes the state directory of every finished task (state `done` or `ended`); a `running` task is always kept.

```sh
tmux-run clean --dry-run
tmux-run clean --older-than 86400
```

`--dry-run` prints what would go without removing it. `--older-than <seconds>` limits removal to tasks whose log has not changed for that long. `clean` exits 0 even when there is nothing to remove.

`tmux-run rm <session-name>` removes one task's state. A running task is refused with exit 3; pass `--force` to kill its tmux session first and then remove the state.

```sh
tmux-run rm build_1234-5678
tmux-run rm build_1234-5678 --force
```

## Output and state

`tmux-run` starts the session and exits immediately; it does not wait for the command to finish. On startup it prints:

```text
session: <session-name>
log: <log-path>
wait: tmux-run wait '<session-name>'
completion marker: __DONE__:<status>
attach: tmux attach -t '<session-name>'
follow log: tail -f '<log-path>'
hook log: '<hook-log-path>'          (only with --on-exit)
```

The marker is appended to the log when the command exits, with the command's exit status.

The task name is normalized for tmux (every character outside ASCII letters, digits, `-`, and `_` becomes `_`) and combined with the process id and a timestamp to make the session name unique. State lives in `tmux-run/<session>/` under `$XDG_STATE_HOME`, then `~/.local/state`, then the system temp directory, holding `run.sh` and `output.log`, `hook.log` for a task with a hook, and `tag` for a tagged task. The command and its arguments are written into `run.sh` with argument boundaries preserved, rather than interpolated directly into the tmux command line. Nothing is removed until `tmux-run clean` or `tmux-run rm` deletes it.

## Agent skill

The skill is [`skills/tmux-run/SKILL.md`](skills/tmux-run/SKILL.md) in this repository, installed with the [skills CLI](https://github.com/vercel-labs/skills):

```sh
skills add mhalder/tmux-run -g -a pi -a claude-code -y
```

That writes the canonical file at `~/.agents/skills/tmux-run`, the directory Pi reads, and makes `~/.claude/skills/tmux-run` a symlink to it. `skills update` refreshes it from the repository's default branch.

## Shell completion

`tmux-run completion <shell>` prints the completion script for `bash`, `zsh`, or `fish`. `--install` writes it to the per-shell path, and `--check` byte-compares the installed file against the embedded copy.

| Shell | Install path |
| ----- | ------------ |
| bash | `~/.local/share/bash-completion/completions/tmux-run` |
| zsh | `~/.local/share/zsh/site-functions/_tmux-run` |
| fish | `~/.config/fish/completions/tmux-run.fish` |

zsh users need the `site-functions` directory on `$fpath` for the completion to load:

```sh
fpath=(~/.local/share/zsh/site-functions $fpath)
```

## License

Licensed under MIT OR Apache-2.0. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).

Contributions are welcome; see [CONTRIBUTING.md](CONTRIBUTING.md). To report a vulnerability, see [SECURITY.md](SECURITY.md).
