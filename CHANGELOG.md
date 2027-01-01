# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.8.0](https://github.com/mhalder/tmux-run/compare/v0.7.0...v0.8.0) - 2027-01-01

### Added

- *(completions)* complete --name for tasks without a task name
- add --name flag and reserve _keeper- session prefix

## [0.7.0](https://github.com/mhalder/tmux-run/compare/v0.6.1...v0.7.0) - 2026-12-15

### Added

- *(completions)* complete tmux-run status and its --json flag
- *(status)* record launch metadata and hook outcome, and add tmux-run status
- filter list by --tag or --tag-prefix
- accept --tag on launch ahead of TMUX_RUN_TAG
- honor TMUX_RUN_STATE_DIR as the state root ahead of XDG_STATE_HOME

### Changed

- *(status)* ask tmux about the one session with has-session
- inject liveness into rm so its unit tests never run tmux

### Fixed

- *(completions)* keep completing a task named status
- *(status)* refuse a meta.json that does not describe its task
- *(status)* never report a running task with a finished hook
- *(wrapper)* keep errexit from BASH_ENV from stopping the completion marker
- *(liveness)* anchor tmux's no-server messages so a socket path cannot fake one
- *(launch)* print tmux-run show hint instead of tmux-run wait
- *(completions)* offer launch options and read only the first word as the subcommand
- recheck an unmarked dead task after asking tmux before listing it ended
- treat a tmux socket permission error as a failure, not no server
- query tmux liveness once and report tmux failures as errors

## [0.6.1](https://github.com/mhalder/tmux-run/compare/v0.6.0...v0.6.1) - 2026-12-13

### Fixed

- keep session suffixes unique when the clock repeats

## [0.6.0](https://github.com/mhalder/tmux-run/compare/v0.5.0...v0.6.0) - 2026-12-10

### Added

- store a task tag from TMUX_RUN_TAG and show it in list and show

## [0.5.0](https://github.com/mhalder/tmux-run/compare/v0.4.1...v0.5.0) - 2026-12-07

### Added

- run an --on-exit hook once a task's marker is written

### Fixed

- address on-exit hook review findings

## [0.4.1](https://github.com/mhalder/tmux-run/compare/v0.4.0...v0.4.1) - 2026-12-05

### Fixed

- start each task in the calling directory

## [0.4.0](https://github.com/mhalder/tmux-run/compare/v0.3.1...v0.4.0) - 2026-10-14

### Changed

- [**breaking**] drop the skill verb and the embedded skill ([#14](https://github.com/mhalder/tmux-run/pull/14))

## [0.3.1](https://github.com/mhalder/tmux-run/compare/v0.3.0...v0.3.1) - 2026-10-09

### Fixed

- state cleanup, marker robustness, and log tail window ([#12](https://github.com/mhalder/tmux-run/pull/12))

## [0.3.0](https://github.com/mhalder/tmux-run/compare/v0.2.0...v0.3.0) - 2026-10-07

### Added

- add clean and rm subcommands for task state

## [0.2.0](https://github.com/mhalder/tmux-run/compare/v0.1.1...v0.2.0) - 2026-10-07

### Added

- add list and show subcommands ([#6](https://github.com/mhalder/tmux-run/pull/6))

## [0.1.1](https://github.com/mhalder/tmux-run/compare/v0.1.0...v0.1.1) - 2026-10-06

### Fixed

- accept --help for the skill and completion subcommands ([#3](https://github.com/mhalder/tmux-run/pull/3))

## [0.1.0] - 2026-10-06

### Added

- Start a command in a detached tmux session with `tmux-run <task-name> -- <command>`, logging combined stdout and stderr and appending a `__DONE__:<status>` completion marker.
- Wait for a session to finish with `tmux-run wait`, including `--timeout`.
- The embedded agent skill, exposed via `tmux-run skill` with `--install` and `--check`.
- Shell completion for bash, zsh, and fish via `tmux-run completion` with `--install` and `--check`.

### Fixed

- Shell quoting doubled the UTF-8 encoding of non-ASCII arguments.
- A command whose output did not end with a newline concatenated with the completion marker, so `tmux-run wait` reported exit 3 instead of the recorded status.
