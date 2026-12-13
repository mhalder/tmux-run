use std::collections::HashSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DONE_MARKER_PREFIX: &str = "__DONE__:";
/// Only the log tail is scanned for the marker; it is appended last.
const LOG_TAIL_BYTES: u64 = 8 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const SESSION_CHECK_EVERY: u32 = 4;
/// An opaque tag for the task, read once when it starts and stored in its
/// state directory; tmux-run never interprets it.
const TAG_ENV: &str = "TMUX_RUN_TAG";
/// The state root itself, ahead of every other location; lets a harness
/// isolate state without setting `XDG_STATE_HOME` for its children.
const STATE_DIR_ENV: &str = "TMUX_RUN_STATE_DIR";

/// Makes every suffix unique within this process, whatever the clock reports.
static SUFFIX_SEQ: AtomicU64 = AtomicU64::new(0);

const COMPLETION_BASH: &str = include_str!("../completions/tmux-run.bash");
const COMPLETION_ZSH: &str = include_str!("../completions/_tmux-run");
const COMPLETION_FISH: &str = include_str!("../completions/tmux-run.fish");

const HELP: &str =
    "Usage: tmux-run <task-name> [--tag <tag>] [--on-exit <shell-command>] -- <command> [args...]
       tmux-run wait <session-name> [--timeout <seconds>]
       tmux-run list [--json] [--tag <tag> | --tag-prefix <prefix>]
       tmux-run show <session-name> [--lines <n>] [--json]
       tmux-run clean [--older-than <seconds>] [--dry-run]
       tmux-run rm <session-name> [--force]
       tmux-run completion <bash|zsh|fish> [--install] [--check]
       tmux-run --help | -h
       tmux-run --version | -V

Starts <command> in a detached tmux session and writes stdout/stderr to a log
file. `tmux-run wait` blocks until that log records __DONE__:<status> and exits
with that status.

Run arguments:
  <task-name>          Name used to build the tmux session name
  --tag <tag>          Store <tag> with the task for list and show; overrides
                       TMUX_RUN_TAG
  --on-exit <cmd>      Run <cmd> under bash once the marker is written, with
                       TMUX_RUN_STATUS, TMUX_RUN_SESSION and TMUX_RUN_LOG set;
                       its output goes to hook.log beside output.log
  --                   Separates tmux-run arguments from the command
  <command> [args...]  Command and arguments to run under bash

Wait arguments:
  <session-name>       Session name printed by tmux-run
  --timeout <secs>     Give up after this long and exit 124

List subcommand:
  tmux-run list                 List every session's state and log path
  tmux-run list --json          Print the same list as a JSON array
  tmux-run list --tag <tag>     Only tasks whose tag is exactly <tag>
  tmux-run list --tag-prefix <prefix>
                                Only tasks whose tag starts with <prefix>

Show subcommand:
  tmux-run show <session-name>                  Show a session's state and the tail of its log
  tmux-run show <session-name> --lines <n>      Show the last <n> log lines (default 40)
  tmux-run show <session-name> --json           Print the session state and log tail as JSON

Clean subcommand:
  tmux-run clean                        Remove state for every finished task (done or ended)
  tmux-run clean --older-than <secs>    Only remove finished tasks older than this
  tmux-run clean --dry-run              Print what would be removed without removing it

Rm subcommand:
  tmux-run rm <session-name>            Remove one task's state (refuses a running task)
  tmux-run rm <session-name> --force    Kill the task's tmux session, then remove its state

Completion subcommand:
  tmux-run completion <shell>              Print the completion script for <shell>
  tmux-run completion <shell> --install    Install the completion script
  tmux-run completion <shell> --check      Exit 1 if the installed script is missing or differs
  zsh users: add the site-functions directory to $fpath

Environment:
  TMUX_RUN_TAG         Tag for a task started without --tag
  TMUX_RUN_STATE_DIR   State directory, used as-is; otherwise tmux-run/ under
                       $XDG_STATE_HOME, ~/.local/state, or the temp directory

Exit status:
  <status>    status recorded in the completion marker (wait only)
  124         --timeout elapsed
  3           session ended or never existed without a marker, or no log for a session (show);
              rm found no state, or a running task without --force
  2           usage error, or tmux failed (other than no server running)
  1           --check found the installed file missing or stale

Examples:
  tmux-run build -- cargo test
  tmux-run build --on-exit 'notify-send \"build: $TMUX_RUN_STATUS\"' -- cargo test
  tmux-run wait build_1234-5678 --timeout 600
  tmux-run list
  tmux-run list --json
  tmux-run build --tag pi:1234 -- cargo test
  tmux-run list --tag-prefix pi:
  tmux-run show build_1234-5678
  tmux-run show build_1234-5678 --lines 20 --json
  tmux-run clean --dry-run
  tmux-run clean --older-than 86400
  tmux-run rm build_1234-5678 --force
  tmux-run deploy -- bash -lc 'echo start; ./deploy.sh'
  tmux-run completion bash --install
";

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Help,
    Version,
    Run(Cli),
    Wait(WaitCli),
    List(ListCli),
    Show(ShowCli),
    Clean(CleanCli),
    Rm(RmCli),
    Completion(CompletionCli),
    CompleteSessions(Option<OsString>),
}

#[derive(Debug, PartialEq, Eq)]
struct Cli {
    task_name: String,
    command: Vec<OsString>,
    on_exit: Option<OsString>,
    tag: Option<OsString>,
}

/// A shell command run once the task's marker is written, and where its
/// output goes. See `render_script`.
struct Hook<'a> {
    command: &'a OsStr,
    session: &'a str,
    log: &'a Path,
    hook_log: &'a Path,
}

#[derive(Debug, PartialEq, Eq)]
struct WaitCli {
    session_name: String,
    timeout: Option<Duration>,
}

#[derive(Debug, PartialEq, Eq)]
struct ListCli {
    json: bool,
    tag: Option<TagFilter>,
}

/// Which tasks `list` keeps, by the tag shown in its output. An untagged task
/// never matches.
#[derive(Debug, PartialEq, Eq)]
enum TagFilter {
    Exact(String),
    Prefix(String),
}

impl TagFilter {
    fn matches(&self, tag: Option<&str>) -> bool {
        match (self, tag) {
            (TagFilter::Exact(wanted), Some(tag)) => tag == wanted,
            (TagFilter::Prefix(prefix), Some(tag)) => tag.starts_with(prefix.as_str()),
            (_, None) => false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ShowCli {
    session_name: String,
    lines: u64,
    json: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct CleanCli {
    older_than: Option<Duration>,
    dry_run: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct RmCli {
    session_name: String,
    force: bool,
}

/// A task's current state as derived from its log marker and tmux liveness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionState {
    Running,
    Done(u8),
    Ended,
}

impl SessionState {
    fn state_word(self) -> &'static str {
        match self {
            SessionState::Running => "running",
            SessionState::Done(_) => "done",
            SessionState::Ended => "ended",
        }
    }

    fn status(self) -> Option<u8> {
        match self {
            SessionState::Done(status) => Some(status),
            SessionState::Running | SessionState::Ended => None,
        }
    }

    fn human(self) -> String {
        match self {
            SessionState::Running => "running".to_string(),
            SessionState::Done(status) => format!("done {status}"),
            SessionState::Ended => "ended".to_string(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CompletionCli {
    shell: Shell,
    mode: CompletionMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shell {
    Bash,
    Zsh,
    Fish,
}

impl Shell {
    fn word(self) -> &'static str {
        match self {
            Shell::Bash => "bash",
            Shell::Zsh => "zsh",
            Shell::Fish => "fish",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompletionMode {
    Print,
    Install,
    Check,
}

#[derive(Debug)]
struct RuntimePaths {
    session_name: String,
    script_path: PathBuf,
    log_path: PathBuf,
    hook_log_path: PathBuf,
    tag_path: PathBuf,
}

fn main() {
    match run() {
        Ok(code) => process::exit(code),
        Err(err) => {
            eprintln!("error: {err}");
            eprintln!(
                "usage: tmux-run <task-name> [--tag <tag>] [--on-exit <shell-command>] -- <command> [args...]"
            );
            eprintln!("       tmux-run wait <session-name> [--timeout <seconds>]");
            eprintln!("       tmux-run list [--json] [--tag <tag> | --tag-prefix <prefix>]");
            eprintln!("       tmux-run show <session-name> [--lines <n>] [--json]");
            eprintln!("       tmux-run clean [--older-than <seconds>] [--dry-run]");
            eprintln!("       tmux-run rm <session-name> [--force]");
            process::exit(2);
        }
    }
}

fn run() -> Result<i32, String> {
    match parse_args(env::args_os().skip(1))? {
        CliAction::Help => {
            print!("{HELP}");
            Ok(0)
        }
        CliAction::Version => {
            println!("tmux-run {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        CliAction::Run(cli) => {
            let tag = launch_tag(cli.tag.clone(), env::var_os(TAG_ENV));
            start_task(&cli, tag.as_deref())?;
            Ok(0)
        }
        CliAction::Wait(wait) => run_wait(&wait),
        CliAction::List(list) => run_list(&list),
        CliAction::Show(show) => run_show(&show),
        CliAction::Clean(clean) => run_clean(&clean),
        CliAction::Rm(rm) => run_rm(&rm),
        CliAction::Completion(completion) => run_completion(&completion),
        CliAction::CompleteSessions(prefix) => {
            for name in list_sessions(prefix.as_deref()) {
                println!("{name}");
            }
            Ok(0)
        }
    }
}

/// Block on an already-started task and report the status from its marker.
fn run_wait(wait: &WaitCli) -> Result<i32, String> {
    match wait_for_completion(&wait.session_name, wait.timeout)? {
        WaitOutcome::Completed(status) => {
            println!("session: {}", wait.session_name);
            println!("status: {status}");
            Ok(i32::from(status))
        }
        WaitOutcome::TimedOut => {
            eprintln!("error: timed out waiting for session {}", wait.session_name);
            Ok(124)
        }
        WaitOutcome::EndedWithoutMarker => {
            eprintln!(
                "error: session {} ended without writing a completion marker",
                wait.session_name
            );
            Ok(3)
        }
        WaitOutcome::Missing => {
            eprintln!("error: no running session or log for {}", wait.session_name);
            Ok(3)
        }
    }
}

fn run_list(cli: &ListCli) -> Result<i32, String> {
    let root = state_root();
    let entries = list_entries(
        &root,
        list_sessions_in(&root, None),
        cli.tag.as_ref(),
        live_sessions,
    )?;

    if cli.json {
        let objects: Vec<String> = entries
            .iter()
            .map(|entry| {
                list_json_object(&entry.name, entry.state, &entry.log, entry.tag.as_deref())
            })
            .collect();
        println!("[{}]", objects.join(","));
    } else {
        for entry in &entries {
            println!(
                "{}",
                list_text_row(&entry.name, entry.state, &entry.log, entry.tag.as_deref())
            );
        }
    }

    Ok(0)
}

/// One task as `list` reports it.
#[derive(Debug)]
struct ListEntry {
    name: String,
    state: SessionState,
    log: PathBuf,
    tag: Option<String>,
}

/// The `list` entries for `names` under `root` whose tag passes `filter`.
/// `live` is asked at most once, and only when a kept task has no marker, so
/// listing finished tasks, or filtering down to them, never runs tmux. It is
/// called after `names` was scanned: a scanned task has a log, which exists
/// only once its tmux session has started, so the snapshot cannot predate a
/// session it is asked about. A task removed after the scan (a
/// concurrent `rm` or `clean`) reads as no tag and no marker; it is skipped
/// rather than reported as an untagged `ended` task, whether it went before
/// or while tmux was asked.
fn list_entries(
    root: &Path,
    names: Vec<String>,
    filter: Option<&TagFilter>,
    live: impl FnOnce() -> Result<HashSet<String>, String>,
) -> Result<Vec<ListEntry>, String> {
    let mut found = Vec::with_capacity(names.len());
    for name in names {
        let dir = root.join(&name);
        // The tag is read before the marker, so a removal between the two
        // still leaves the log missing below.
        let tag = read_tag(&dir)?;
        if let Some(filter) = filter
            && !filter.matches(tag.as_deref())
        {
            continue;
        }
        let log = dir.join("output.log");
        let marker = read_done_marker(&log)?;
        if marker.is_none() && !log.is_file() {
            continue;
        }
        found.push((name, log, tag, marker));
    }

    let live = if found.iter().any(|(_, _, _, marker)| marker.is_none()) {
        live()?
    } else {
        HashSet::new()
    };

    let mut entries = Vec::with_capacity(found.len());
    for (name, log, tag, marker) in found {
        let state = match marker {
            Some(status) => SessionState::Done(status),
            None if live.contains(&name) => SessionState::Running,
            // Asking tmux takes time: the task may have finished, or been
            // removed, since its log was read. Read it again before calling
            // it ended.
            None => match read_done_marker(&log)? {
                Some(status) => SessionState::Done(status),
                None if log.is_file() => SessionState::Ended,
                None => continue,
            },
        };
        entries.push(ListEntry {
            name,
            state,
            log,
            tag,
        });
    }
    Ok(entries)
}

fn list_json_object(name: &str, state: SessionState, log: &Path, tag: Option<&str>) -> String {
    format!(
        "{{\"session\":{},\"state\":{},\"status\":{},\"log\":{},\"tag\":{}}}",
        json_string(name),
        json_string(state.state_word()),
        json_status(state.status()),
        json_string(&log.display().to_string()),
        tag.map_or_else(|| "null".to_string(), json_string),
    )
}

/// One `list` line: tab-separated columns, with the tag as a fourth column
/// only when the task has one.
fn list_text_row(name: &str, state: SessionState, log: &Path, tag: Option<&str>) -> String {
    let mut row = format!("{name}\t{}\t{}", state.human(), log.display());
    if let Some(tag) = tag {
        row.push('\t');
        row.push_str(&text_field(tag));
    }
    row
}

fn run_show(cli: &ShowCli) -> Result<i32, String> {
    let log = log_path_for(&cli.session_name);
    if !log.exists() {
        eprintln!("error: no log for {}", cli.session_name);
        return Ok(3);
    }

    let state = session_state(&log, || session_exists(&cli.session_name))?;
    let lines = tail_lines(&log, cli.lines)?;
    let tag = log.parent().map(read_tag).transpose()?.flatten();

    if cli.json {
        println!(
            "{}",
            show_json_object(&cli.session_name, state, &log, tag.as_deref(), &lines)
        );
    } else {
        print!(
            "{}",
            show_text_header(&cli.session_name, state, &log, tag.as_deref())
        );
        println!();
        for line in &lines {
            println!("{line}");
        }
    }

    Ok(0)
}

fn show_json_object(
    name: &str,
    state: SessionState,
    log: &Path,
    tag: Option<&str>,
    lines: &[String],
) -> String {
    let json_lines: Vec<String> = lines.iter().map(|line| json_string(line)).collect();
    format!(
        "{{\"session\":{},\"state\":{},\"status\":{},\"log\":{},\"tag\":{},\"lines\":[{}]}}",
        json_string(name),
        json_string(state.state_word()),
        json_status(state.status()),
        json_string(&log.display().to_string()),
        tag.map_or_else(|| "null".to_string(), json_string),
        json_lines.join(","),
    )
}

/// `show`'s header lines, each ending in a newline; a `tag:` line follows
/// `log:` only when the task has a tag.
fn show_text_header(name: &str, state: SessionState, log: &Path, tag: Option<&str>) -> String {
    let mut header = format!(
        "session: {name}\nstatus: {}\nlog: {}\n",
        state.human(),
        log.display()
    );
    if let Some(tag) = tag {
        header.push_str(&format!("tag: {}\n", text_field(tag)));
    }
    header
}

/// The tag a task starts with: `--tag`, else `TMUX_RUN_TAG`.
fn launch_tag(flag: Option<OsString>, env: Option<OsString>) -> Option<OsString> {
    flag.or_else(|| task_tag(env))
}

/// A task's tag from `TMUX_RUN_TAG`; empty or unset means none.
fn task_tag(value: Option<OsString>) -> Option<OsString> {
    value.filter(|value| !value.is_empty())
}

/// The tag stored in a task's state directory, converted lossily to UTF-8 for
/// display. A missing or empty `tag` file means the task has none.
fn read_tag(dir: &Path) -> Result<Option<String>, String> {
    let path = dir.join("tag");
    match fs::read(&path) {
        Ok(bytes) if bytes.is_empty() => Ok(None),
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("failed to read {}: {err}", path.display())),
    }
}

/// Make a value safe for one tab-separated text column: a backslash, tab,
/// newline, carriage return, or other control character is escaped, so the
/// value can neither split a column nor start a new line.
fn text_field(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            ch if ch.is_control() => escaped.push_str(&format!("\\u{{{:x}}}", u32::from(ch))),
            ch => escaped.push(ch),
        }
    }
    escaped
}

fn run_clean(cli: &CleanCli) -> Result<i32, String> {
    clean_in(&state_root(), cli, SystemTime::now(), live_sessions)
}

/// Remove state for every finished task under `root`. A running task is always
/// kept, whatever `--older-than` says; use `rm --force` to stop and remove one.
/// `live` is asked once, after the scan, as in `list_entries`, and only when
/// there is a task to consider.
fn clean_in(
    root: &Path,
    cli: &CleanCli,
    now: SystemTime,
    live: impl FnOnce() -> Result<HashSet<String>, String>,
) -> Result<i32, String> {
    let names = list_sessions_in(root, None);
    if names.is_empty() {
        return Ok(0);
    }
    let live = live()?;
    for name in names {
        // A marker can precede the hook that keeps the tmux session alive, so
        // a live session is kept whatever its log says.
        if live.contains(&name) {
            continue;
        }
        let dir = root.join(&name);
        let log = dir.join("output.log");
        let state = session_state(&log, || Ok(false))?;
        if let Some(older_than) = cli.older_than
            && !is_older_than(&log, older_than, now)
        {
            continue;
        }

        if cli.dry_run {
            println!("would remove {name} ({})", state.human());
            continue;
        }

        if remove_finished_state(&dir)? {
            println!("removed {name} ({})", state.human());
        }
    }

    Ok(0)
}

/// Remove a finished task's directory. `Ok(false)` means another process
/// removed it first, which already satisfies clean's goal.
fn remove_finished_state(dir: &Path) -> Result<bool, String> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("failed to remove {}: {err}", dir.display())),
    }
}

fn run_rm(cli: &RmCli) -> Result<i32, String> {
    remove_in(&state_root(), cli, live_sessions)
}

/// `live` is asked only when the task has state to remove.
fn remove_in(
    root: &Path,
    cli: &RmCli,
    live: impl FnOnce() -> Result<HashSet<String>, String>,
) -> Result<i32, String> {
    let name = &cli.session_name;
    let dir = root.join(name);
    // The directory is created before tmux starts, so it is the reliable
    // existence check; `output.log` is created once tmux has started.
    if !dir.is_dir() {
        eprintln!("error: no state for {name}");
        return Ok(3);
    }

    let alive = live()?.contains(name);
    if alive && !cli.force {
        eprintln!("error: session {name} is running; pass --force to kill it and remove its state");
        return Ok(3);
    }

    if alive {
        kill_session(name)?;
    }

    match fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("failed to remove {}: {err}", dir.display())),
    }

    if alive {
        println!("removed {name} (killed running session)");
    } else {
        println!("removed {name}");
    }
    Ok(0)
}

fn kill_session(session_name: &str) -> Result<(), String> {
    let output = Command::new("tmux")
        .args(["kill-session", "-t"])
        .arg(format!("={session_name}"))
        .output()
        .map_err(|err| format!("failed to run tmux: {err}"))?;

    // Tolerate a race that ended the session first.
    if output.status.success() || !session_exists(session_name)? {
        return Ok(());
    }

    Err(format!(
        "failed to kill session {session_name}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

/// True when `path`'s mtime is at least `age` in the past. A path that cannot
/// be stat'd, or whose mtime is in the future, is not considered old.
fn is_older_than(path: &Path, age: Duration, now: SystemTime) -> bool {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|elapsed| elapsed >= age)
}

fn start_task(cli: &Cli, tag: Option<&OsStr>) -> Result<(), String> {
    let paths = build_runtime_paths(&cli.task_name)
        .map_err(|err| format!("failed to prepare paths: {err}"))?;
    let hook = cli.on_exit.as_deref().map(|command| Hook {
        command,
        session: &paths.session_name,
        log: &paths.log_path,
        hook_log: &paths.hook_log_path,
    });
    let script = render_script(&cli.command, hook.as_ref());

    if let Err(err) = launch_task(&paths, &script, tag) {
        remove_state_dir(&paths);
        return Err(err);
    }

    println!("session: {}", paths.session_name);
    println!("log: {}", paths.log_path.display());
    println!("wait: tmux-run wait {}", shell_quote(&paths.session_name));
    println!("completion marker: {DONE_MARKER_PREFIX}<status>");
    println!(
        "attach: tmux attach -t {}",
        shell_quote(&paths.session_name)
    );
    println!("follow log: tail -f {}", shell_quote_path(&paths.log_path));
    if hook.is_some() {
        println!("hook log: {}", shell_quote_path(&paths.hook_log_path));
    }

    Ok(())
}

/// The tmux arguments that create a task's detached session.
fn new_session_args(session_name: &str, cwd: &Path, runner: &OsStr) -> Vec<OsString> {
    vec![
        OsString::from("new-session"),
        OsString::from("-d"),
        OsString::from("-s"),
        OsString::from(session_name),
        OsString::from("-c"),
        cwd.as_os_str().to_os_string(),
        runner.to_os_string(),
    ]
}

/// Write the script and the tag, then start the tmux session. The tag is on
/// disk before the session exists, so a running task always has it. Splitting
/// this from `start_task` lets a failure unwind the state directory the caller
/// created.
fn launch_task(paths: &RuntimePaths, script: &[u8], tag: Option<&OsStr>) -> Result<(), String> {
    fs::write(&paths.script_path, script)
        .map_err(|err| format!("failed to write {}: {err}", paths.script_path.display()))?;
    if let Some(tag) = tag {
        fs::write(&paths.tag_path, tag.as_bytes())
            .map_err(|err| format!("failed to write {}: {err}", paths.tag_path.display()))?;
    }

    let mut runner = Vec::new();
    runner.extend_from_slice(b"bash ");
    runner.extend_from_slice(&quote_bytes(paths.script_path.as_os_str().as_bytes()));
    runner.extend_from_slice(b" >");
    runner.extend_from_slice(&quote_bytes(paths.log_path.as_os_str().as_bytes()));
    runner.extend_from_slice(b" 2>&1");
    let runner = OsString::from_vec(runner);

    let cwd =
        env::current_dir().map_err(|err| format!("failed to read the current directory: {err}"))?;

    let output = Command::new("tmux")
        .args(new_session_args(&paths.session_name, &cwd, &runner))
        .output()
        .map_err(|err| format!("failed to start tmux: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "tmux new-session failed with status {}{}{}",
            output.status,
            if stderr.trim().is_empty() { "" } else { ": " },
            if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            }
        ));
    }

    if let Err(err) = ensure_log(&paths.log_path) {
        // Without a log the directory is invisible to list and clean; stop the
        // session we just started rather than leaving both behind.
        let _ = kill_session(&paths.session_name);
        return Err(format!(
            "failed to create {}: {err}",
            paths.log_path.display()
        ));
    }

    Ok(())
}

/// Create `path` if missing without truncating it, so output the shell already
/// wrote is kept. Called once tmux has started so the log exists even if the
/// shell never opened its redirect; `list` and `clean` discover a task by its
/// `output.log`.
fn ensure_log(path: &Path) -> io::Result<()> {
    fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map(|_| ())
}

/// Best-effort removal of a failed start's state directory. The task never ran,
/// so no subcommand should report it: leaving it behind would accumulate state
/// for a task that does not exist.
fn remove_state_dir(paths: &RuntimePaths) {
    if let Some(dir) = paths.script_path.parent() {
        let _ = fs::remove_dir_all(dir);
    }
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<CliAction, String> {
    let mut args = args.into_iter();
    let first = args
        .next()
        .ok_or_else(|| "missing command".to_string())?
        .into_string()
        .map_err(|_| "arguments must be valid UTF-8".to_string())?;

    if first == "--help" || first == "-h" {
        return Ok(CliAction::Help);
    }
    if first == "--version" || first == "-V" {
        return Ok(CliAction::Version);
    }
    if matches!(first.as_str(), "wait" | "list" | "show" | "clean" | "rm") {
        let rest: Vec<OsString> = args.collect();
        if starts_a_task(&rest) {
            return parse_run(first, rest.into_iter());
        }
        let rest = rest.into_iter();
        return match first.as_str() {
            "wait" => parse_wait_subcommand(rest),
            "list" => parse_list(rest),
            "show" => parse_show_subcommand(rest),
            "clean" => parse_clean(rest),
            _ => parse_rm_subcommand(rest),
        };
    }
    if first == "completion" {
        return parse_completion(args);
    }
    if first == "__complete" {
        return parse_complete(args);
    }

    parse_run(first, args)
}

/// Whether the arguments after a subcommand's name start a task named after
/// it instead: zero or more task options (`--on-exit <cmd>`, `--tag <tag>`),
/// then `--`. No subcommand takes `--`, so `list --tag foo -- <cmd>` is a task
/// named `list` while `list --tag foo` filters the list.
fn starts_a_task(rest: &[OsString]) -> bool {
    let mut options = rest.iter().step_by(2);
    options
        .find(|arg| *arg != "--on-exit" && *arg != "--tag")
        .is_some_and(|arg| arg == "--")
}

fn parse_wait_subcommand(mut args: impl Iterator<Item = OsString>) -> Result<CliAction, String> {
    match args.next() {
        Some(session) => {
            let session_name = session
                .into_string()
                .map_err(|_| "session name must be valid UTF-8".to_string())?;
            parse_wait(session_name, args)
        }
        None => Err("missing session name after `wait`".to_string()),
    }
}

fn parse_run(
    task_name: String,
    mut args: impl Iterator<Item = OsString>,
) -> Result<CliAction, String> {
    if task_name.is_empty() {
        return Err("task name must not be empty".to_string());
    }

    let mut on_exit = None;
    let mut tag = None;
    loop {
        match args.next() {
            Some(separator) if separator == "--" => break,
            Some(flag) if flag == "--tag" => {
                let value = args
                    .next()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| "--tag needs a value".to_string())?;
                if tag.replace(value).is_some() {
                    return Err("--tag given more than once".to_string());
                }
            }
            Some(flag) if flag == "--on-exit" => {
                let hook = args
                    .next()
                    .filter(|hook| !hook.is_empty())
                    .ok_or_else(|| "--on-exit needs a command".to_string())?;
                if on_exit.replace(hook).is_some() {
                    return Err("--on-exit given more than once".to_string());
                }
            }
            _ => return Err("missing `--` before command".to_string()),
        }
    }

    parse_command(task_name, on_exit, tag, args)
}

fn parse_command(
    task_name: String,
    on_exit: Option<OsString>,
    tag: Option<OsString>,
    args: impl Iterator<Item = OsString>,
) -> Result<CliAction, String> {
    let command: Vec<OsString> = args.collect();
    if command.is_empty() {
        return Err("missing command after `--`".to_string());
    }

    Ok(CliAction::Run(Cli {
        task_name,
        command,
        on_exit,
        tag,
    }))
}

fn parse_wait(
    session_name: String,
    mut args: impl Iterator<Item = OsString>,
) -> Result<CliAction, String> {
    if session_name == "--help" || session_name == "-h" {
        return Ok(CliAction::Help);
    }

    if !is_valid_session_name(&session_name) {
        return Err(format!("invalid session name: {session_name}"));
    }

    let mut timeout: Option<Duration> = None;
    while let Some(arg) = args.next() {
        let arg = arg
            .into_string()
            .map_err(|_| "arguments must be valid UTF-8".to_string())?;
        match arg.as_str() {
            "--timeout" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--timeout requires a value in seconds".to_string())?
                    .into_string()
                    .map_err(|_| "--timeout value must be valid UTF-8".to_string())?;
                let seconds: u64 = raw
                    .parse()
                    .map_err(|_| format!("invalid --timeout value: {raw}"))?;
                if seconds == 0 {
                    return Err("--timeout must be greater than zero".to_string());
                }
                timeout = Some(Duration::from_secs(seconds));
            }
            other => return Err(format!("unexpected argument for wait: {other}")),
        }
    }

    Ok(CliAction::Wait(WaitCli {
        session_name,
        timeout,
    }))
}

fn parse_list(mut args: impl Iterator<Item = OsString>) -> Result<CliAction, String> {
    let mut json = false;
    let mut tag: Option<TagFilter> = None;

    while let Some(arg) = args.next() {
        let arg = arg
            .into_string()
            .map_err(|_| "arguments must be valid UTF-8".to_string())?;
        let filter: fn(String) -> TagFilter = match arg.as_str() {
            "--json" => {
                json = true;
                continue;
            }
            "--help" | "-h" => return Ok(CliAction::Help),
            "--tag" => TagFilter::Exact,
            "--tag-prefix" => TagFilter::Prefix,
            other => return Err(format!("unexpected argument for list: {other}")),
        };
        let value = args
            .next()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("{arg} needs a value"))?
            .into_string()
            .map_err(|_| format!("{arg} value must be valid UTF-8"))?;
        let filter = filter(value);
        match &tag {
            None => tag = Some(filter),
            Some(previous)
                if std::mem::discriminant(previous) == std::mem::discriminant(&filter) =>
            {
                return Err(format!("{arg} given more than once"));
            }
            Some(_) => return Err("--tag and --tag-prefix are mutually exclusive".to_string()),
        }
    }

    Ok(CliAction::List(ListCli { json, tag }))
}

fn parse_show_subcommand(mut args: impl Iterator<Item = OsString>) -> Result<CliAction, String> {
    match args.next() {
        Some(session) => {
            let session_name = session
                .into_string()
                .map_err(|_| "session name must be valid UTF-8".to_string())?;
            parse_show(session_name, args)
        }
        None => Err("missing session name after `show`".to_string()),
    }
}

fn parse_show(
    session_name: String,
    mut args: impl Iterator<Item = OsString>,
) -> Result<CliAction, String> {
    if session_name == "--help" || session_name == "-h" {
        return Ok(CliAction::Help);
    }

    if !is_valid_session_name(&session_name) {
        return Err(format!("invalid session name: {session_name}"));
    }

    let mut lines: u64 = 40;
    let mut json = false;
    while let Some(arg) = args.next() {
        let arg = arg
            .into_string()
            .map_err(|_| "arguments must be valid UTF-8".to_string())?;
        match arg.as_str() {
            "--json" => json = true,
            "--lines" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--lines requires a value".to_string())?
                    .into_string()
                    .map_err(|_| "--lines value must be valid UTF-8".to_string())?;
                lines = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --lines value: {raw}"))?;
                if lines == 0 {
                    return Err("--lines must be greater than zero".to_string());
                }
            }
            other => return Err(format!("unexpected argument for show: {other}")),
        }
    }

    Ok(CliAction::Show(ShowCli {
        session_name,
        lines,
        json,
    }))
}

fn parse_clean(mut args: impl Iterator<Item = OsString>) -> Result<CliAction, String> {
    let mut older_than: Option<Duration> = None;
    let mut dry_run = false;

    while let Some(arg) = args.next() {
        let arg = arg
            .into_string()
            .map_err(|_| "arguments must be valid UTF-8".to_string())?;
        match arg.as_str() {
            "--older-than" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--older-than requires a value in seconds".to_string())?
                    .into_string()
                    .map_err(|_| "--older-than value must be valid UTF-8".to_string())?;
                let seconds: u64 = raw
                    .parse()
                    .map_err(|_| format!("invalid --older-than value: {raw}"))?;
                if seconds == 0 {
                    return Err("--older-than must be greater than zero".to_string());
                }
                older_than = Some(Duration::from_secs(seconds));
            }
            "--dry-run" => dry_run = true,
            "--help" | "-h" => return Ok(CliAction::Help),
            other => return Err(format!("unexpected argument for clean: {other}")),
        }
    }

    Ok(CliAction::Clean(CleanCli {
        older_than,
        dry_run,
    }))
}

fn parse_rm_subcommand(mut args: impl Iterator<Item = OsString>) -> Result<CliAction, String> {
    match args.next() {
        Some(session) => {
            let session_name = session
                .into_string()
                .map_err(|_| "session name must be valid UTF-8".to_string())?;
            parse_rm(session_name, args)
        }
        None => Err("missing session name after `rm`".to_string()),
    }
}

fn parse_rm(
    session_name: String,
    args: impl Iterator<Item = OsString>,
) -> Result<CliAction, String> {
    if session_name == "--help" || session_name == "-h" {
        return Ok(CliAction::Help);
    }

    if !is_valid_session_name(&session_name) {
        return Err(format!("invalid session name: {session_name}"));
    }

    let mut force = false;
    for arg in args {
        let arg = arg
            .into_string()
            .map_err(|_| "arguments must be valid UTF-8".to_string())?;
        match arg.as_str() {
            "--force" => force = true,
            other => return Err(format!("unexpected argument for rm: {other}")),
        }
    }

    Ok(CliAction::Rm(RmCli {
        session_name,
        force,
    }))
}

fn parse_completion(mut args: impl Iterator<Item = OsString>) -> Result<CliAction, String> {
    let shell_arg = args
        .next()
        .ok_or_else(|| "completion requires a shell: bash, zsh, or fish".to_string())?
        .into_string()
        .map_err(|_| "shell must be valid UTF-8".to_string())?;

    if shell_arg == "--help" || shell_arg == "-h" {
        return Ok(CliAction::Help);
    }

    let shell = match shell_arg.as_str() {
        "bash" => Shell::Bash,
        "zsh" => Shell::Zsh,
        "fish" => Shell::Fish,
        other => return Err(format!("unknown shell: {other}")),
    };

    let mut mode: Option<CompletionMode> = None;
    for arg in args {
        let arg = arg
            .into_string()
            .map_err(|_| "arguments must be valid UTF-8".to_string())?;
        let wanted = match arg.as_str() {
            "--install" => CompletionMode::Install,
            "--check" => CompletionMode::Check,
            other => return Err(format!("unexpected argument for completion: {other}")),
        };
        if mode.is_some() {
            return Err("--install and --check are mutually exclusive".to_string());
        }
        mode = Some(wanted);
    }

    Ok(CliAction::Completion(CompletionCli {
        shell,
        mode: mode.unwrap_or(CompletionMode::Print),
    }))
}

fn parse_complete(mut args: impl Iterator<Item = OsString>) -> Result<CliAction, String> {
    let what = args
        .next()
        .ok_or_else(|| "__complete requires a subcommand".to_string())?
        .into_string()
        .map_err(|_| "arguments must be valid UTF-8".to_string())?;

    if what != "sessions" {
        return Err(format!("unknown __complete subcommand: {what}"));
    }

    let prefix = args.next();
    if args.next().is_some() {
        return Err("too many arguments for __complete sessions".to_string());
    }

    Ok(CliAction::CompleteSessions(prefix))
}

/// A session name is `normalize_task_name` output plus a pid and timestamp, so
/// anything outside this alphabet was not printed by tmux-run. Rejecting it
/// also keeps the name from escaping the state directory as a path.
fn is_valid_session_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn build_runtime_paths(task_name: &str) -> io::Result<RuntimePaths> {
    build_runtime_paths_in(&state_root(), task_name)
}

/// Create the session directory under `root` and return the paths into it.
/// `output.log` is created later, once tmux has started, so a starting task has
/// no log yet and `list` and `clean` cannot mistake it for a finished one.
fn build_runtime_paths_in(root: &Path, task_name: &str) -> io::Result<RuntimePaths> {
    let unique = unique_suffix();
    let normalized = normalize_task_name(task_name);
    let session_name = format!("{normalized}_{unique}");
    let dir = root.join(&session_name);
    fs::create_dir_all(&dir)?;

    Ok(RuntimePaths {
        session_name,
        script_path: dir.join("run.sh"),
        log_path: dir.join("output.log"),
        hook_log_path: dir.join("hook.log"),
        tag_path: dir.join("tag"),
    })
}

/// Where task state lives: `TMUX_RUN_STATE_DIR` as-is, then `tmux-run` under
/// `XDG_STATE_HOME`, then `~/.local/state`, then the system temp directory.
/// Temp is the last resort so a temp sweep cannot take the completion marker,
/// and with it the exit status, before it is read.
fn state_root() -> PathBuf {
    state_root_from(
        env::var_os(STATE_DIR_ENV),
        env::var_os("XDG_STATE_HOME"),
        env::var_os("HOME"),
    )
}

fn state_root_from(
    state_dir: Option<OsString>,
    xdg_state_home: Option<OsString>,
    home: Option<OsString>,
) -> PathBuf {
    if let Some(dir) = state_dir.filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = xdg_state_home.filter(|value| !value.is_empty()) {
        return PathBuf::from(dir).join("tmux-run");
    }
    if let Some(home) = home.filter(|value| !value.is_empty()) {
        return PathBuf::from(home).join(".local/state/tmux-run");
    }
    env::temp_dir().join("tmux-run")
}

fn log_path_for(session_name: &str) -> PathBuf {
    state_root().join(session_name).join("output.log")
}

#[derive(Debug, PartialEq, Eq)]
enum WaitOutcome {
    Completed(u8),
    TimedOut,
    EndedWithoutMarker,
    Missing,
}

fn wait_for_completion(
    session_name: &str,
    timeout: Option<Duration>,
) -> Result<WaitOutcome, String> {
    poll_until_done(
        &log_path_for(session_name),
        || session_exists(session_name),
        timeout,
    )
}

fn poll_until_done<F>(
    log_path: &Path,
    mut session_alive: F,
    timeout: Option<Duration>,
) -> Result<WaitOutcome, String>
where
    F: FnMut() -> Result<bool, String>,
{
    let started = Instant::now();
    let mut tick: u32 = 0;

    loop {
        if let Some(status) = read_done_marker(log_path)? {
            return Ok(WaitOutcome::Completed(status));
        }

        if tick.is_multiple_of(SESSION_CHECK_EVERY) && !session_alive()? {
            // The session is gone. Give a final write a moment to land before
            // concluding that no marker will ever arrive.
            thread::sleep(POLL_INTERVAL);
            if let Some(status) = read_done_marker(log_path)? {
                return Ok(WaitOutcome::Completed(status));
            }
            if !session_alive()? {
                return Ok(if log_path.exists() {
                    WaitOutcome::EndedWithoutMarker
                } else {
                    WaitOutcome::Missing
                });
            }
        }

        if let Some(limit) = timeout
            && started.elapsed() >= limit
        {
            return Ok(WaitOutcome::TimedOut);
        }

        thread::sleep(POLL_INTERVAL);
        tick = tick.wrapping_add(1);
    }
}

/// Whether tmux has a session named exactly `session_name`. A tmux failure is
/// an error, never a dead session: reporting a live task as ended would let
/// `clean` remove it.
fn session_exists(session_name: &str) -> Result<bool, String> {
    Ok(live_sessions()?.contains(session_name))
}

/// Whether tmux's stderr, from an exit 1, says no server is running, so no
/// session is alive. `failed to connect` is older tmux. `error connecting`
/// counts only for a socket that is missing or refuses connections: any other
/// reason, such as `Permission denied`, can hide a running server.
fn means_no_server(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        line.contains("no server running")
            || line.contains("failed to connect")
            || (line.contains("error connecting")
                && (line.contains("(No such file or directory)")
                    || line.contains("(Connection refused)")))
    })
}

/// The names of every live tmux session, from one `tmux list-sessions` call.
fn live_sessions() -> Result<HashSet<String>, String> {
    let output = Command::new("tmux")
        .args(["list-sessions", "-F", "#{session_name}"])
        .output()
        .map_err(|err| format!("failed to run tmux: {err}"))?;
    parse_live_sessions(output.status.code(), &output.stdout, &output.stderr)
}

/// Read `tmux list-sessions -F '#{session_name}'`'s result: its lines on
/// success, nothing when no server is running, and an error for any other
/// failure. `code` is `None` when tmux was killed by a signal.
fn parse_live_sessions(
    code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<HashSet<String>, String> {
    if code == Some(0) {
        return Ok(String::from_utf8_lossy(stdout)
            .lines()
            .map(str::to_owned)
            .collect());
    }
    let stderr = String::from_utf8_lossy(stderr);
    if code == Some(1) && means_no_server(&stderr) {
        return Ok(HashSet::new());
    }
    let status = code.map_or_else(
        || "killed by a signal".to_string(),
        |code| format!("exit {code}"),
    );
    Err(format!(
        "tmux list-sessions failed ({status}): {}",
        stderr.trim()
    ))
}

/// Read `__DONE__:<status>` from the tail of the log. Only the tail is read:
/// the marker is appended last and the log can be large. The marker is accepted
/// either at the start of the last complete line (`__DONE__:0`), or concatenated
/// onto the end of it when the command's output had no trailing newline
/// (`no trailing newline__DONE__:0`). A complete line that starts with the
/// reserved prefix but whose remainder is not a `u8` status is the command's
/// own output, or a late writer that inherited the log fd; it is skipped so an
/// earlier real marker is still found, and it never fails the wrapper. A
/// trailing partial line is ignored so a torn read is a retry rather than a
/// wrong status.
fn read_done_marker(log_path: &Path) -> Result<Option<u8>, String> {
    let mut file = match fs::File::open(log_path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("failed to read {}: {err}", log_path.display())),
    };

    let len = file
        .metadata()
        .map_err(|err| format!("failed to stat {}: {err}", log_path.display()))?
        .len();
    if len > LOG_TAIL_BYTES {
        file.seek(SeekFrom::Start(len - LOG_TAIL_BYTES))
            .map_err(|err| format!("failed to seek {}: {err}", log_path.display()))?;
    }

    let mut tail = Vec::new();
    file.read_to_end(&mut tail)
        .map_err(|err| format!("failed to read {}: {err}", log_path.display()))?;

    // Ignore a trailing partial line: the marker is only trusted once its
    // newline has landed, which makes a torn read a retry rather than a wrong
    // status.
    let complete = tail
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |position| position + 1);
    let text = String::from_utf8_lossy(&tail[..complete]);

    // The marker is appended last, so inspect the last complete line first: it
    // either starts with the marker, or the marker is concatenated onto the end
    // of output that did not end with a newline.
    if let Some(last_line) = text.lines().next_back() {
        let line = last_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix(DONE_MARKER_PREFIX)
            && let Ok(status) = rest.trim().parse::<u8>()
        {
            return Ok(Some(status));
        }
        if let Some(at) = line.rfind(DONE_MARKER_PREFIX) {
            let rest = line[at + DONE_MARKER_PREFIX.len()..].trim();
            if !rest.is_empty()
                && let Ok(status) = rest.parse::<u8>()
            {
                return Ok(Some(status));
            }
        }
    }

    for line in text.lines().rev() {
        if let Some(rest) = line.strip_prefix(DONE_MARKER_PREFIX)
            && let Ok(status) = rest.trim().parse::<u8>()
        {
            return Ok(Some(status));
        }
    }

    Ok(None)
}

/// Derive a session's state from its log marker, falling back to tmux liveness.
/// Liveness is injected so unit tests can avoid shelling out to tmux.
fn session_state(
    log_path: &Path,
    alive: impl FnOnce() -> Result<bool, String>,
) -> Result<SessionState, String> {
    if let Some(status) = read_done_marker(log_path)? {
        return Ok(SessionState::Done(status));
    }
    if alive()? {
        Ok(SessionState::Running)
    } else {
        Ok(SessionState::Ended)
    }
}

/// The last `max_lines` lines of `log_path`. The read window starts at
/// `LOG_TAIL_BYTES` and grows until it holds `max_lines` complete lines or the
/// whole file, so `--lines N` is not silently capped by the window. A trailing
/// partial line (no final newline) is kept as a line for display, unlike marker
/// detection which ignores it. When the window starts mid-line because the log
/// exceeds the window, that leading fragment is dropped so only complete lines
/// are shown.
fn tail_lines(log_path: &Path, max_lines: u64) -> Result<Vec<String>, String> {
    let mut file = fs::File::open(log_path)
        .map_err(|err| format!("failed to read {}: {err}", log_path.display()))?;

    let len = file
        .metadata()
        .map_err(|err| format!("failed to stat {}: {err}", log_path.display()))?
        .len();

    // `usize` is narrower than `u64` on 32-bit targets; clamp before the cast
    // so a huge `--lines` value means "every line" instead of wrapping.
    let max_lines = usize::try_from(max_lines).unwrap_or(usize::MAX);

    let mut window = LOG_TAIL_BYTES.min(len);
    loop {
        file.seek(SeekFrom::Start(len - window))
            .map_err(|err| format!("failed to seek {}: {err}", log_path.display()))?;

        let mut tail = Vec::new();
        file.read_to_end(&mut tail)
            .map_err(|err| format!("failed to read {}: {err}", log_path.display()))?;

        let text = String::from_utf8_lossy(&tail);
        if text.is_empty() {
            return Ok(Vec::new());
        }

        let mut lines: Vec<&str> = text.split('\n').collect();
        if text.ends_with('\n') {
            lines.pop();
        }
        // The window started mid-line, so the first element is a fragment of a
        // line cut by the seek; drop it so only complete lines are shown.
        if window < len && !lines.is_empty() {
            lines.remove(0);
        }
        // A trailing partial line is kept for display but is not a complete
        // line, so it does not count toward the window being big enough.
        let complete_lines = if text.ends_with('\n') {
            lines.len()
        } else {
            lines.len().saturating_sub(1)
        };

        if window == len || complete_lines >= max_lines {
            let start = lines.len().saturating_sub(max_lines);
            return Ok(lines[start..]
                .iter()
                .map(|line| (*line).to_string())
                .collect());
        }

        window = window.saturating_mul(2).min(len);
    }
}

fn unique_suffix() -> String {
    let pid = process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let seq = SUFFIX_SEQ.fetch_add(1, Ordering::Relaxed);
    suffix_from(pid, nanos, seq)
}

/// Format one suffix from a clock reading and a sequence number. The sequence
/// is what keeps two calls apart: clock granularity is not a uniqueness
/// guarantee and macOS time has microsecond resolution, so two calls can
/// observe the same pid and nanos, and two tasks that share a suffix share one
/// session name and one state directory.
fn suffix_from(pid: u32, nanos: u128, seq: u64) -> String {
    format!("{pid}-{nanos}-{seq}")
}

fn normalize_task_name(task_name: &str) -> String {
    let mut normalized = String::with_capacity(task_name.len());
    let mut previous_was_separator = false;

    for ch in task_name.chars() {
        let replacement = if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            ch
        } else {
            '_'
        };

        if replacement == '_' {
            if !previous_was_separator {
                normalized.push(replacement);
            }
            previous_was_separator = true;
        } else {
            normalized.push(replacement);
            previous_was_separator = false;
        }

        if normalized.len() >= 80 {
            break;
        }
    }

    let normalized = normalized.trim_matches('_');
    if normalized.is_empty() {
        "task".to_string()
    } else {
        normalized.to_string()
    }
}

/// The task's wrapper: run the command, append the marker, run the hook if
/// there is one, and exit with the command's status. The hook comes after the
/// marker, so `wait` returns as soon as the command ends and a slow or failing
/// hook neither delays it nor changes the status. Its output goes to its own
/// log, because the marker must stay the last line of `output.log`.
fn render_script(command: &[OsString], hook: Option<&Hook>) -> Vec<u8> {
    let mut script = Vec::new();
    script.extend_from_slice(b"#!/usr/bin/env bash\nset -uo pipefail\ncmd=(");
    for arg in command {
        script.push(b' ');
        script.extend_from_slice(&quote_bytes(arg.as_os_str().as_bytes()));
    }
    script
        .extend_from_slice(b" )\n\"${cmd[@]}\"\nstatus=$?\nprintf '__DONE__:%s\\n' \"$status\"\n");
    if let Some(hook) = hook {
        script.extend_from_slice(b"exec >/dev/null 2>&1\n");
        script.extend_from_slice(b"TMUX_RUN_STATUS=\"$status\" TMUX_RUN_SESSION=");
        script.extend_from_slice(&quote_bytes(hook.session.as_bytes()));
        script.extend_from_slice(b" TMUX_RUN_LOG=");
        script.extend_from_slice(&quote_bytes(hook.log.as_os_str().as_bytes()));
        script.extend_from_slice(b" bash -c -- ");
        script.extend_from_slice(&quote_bytes(hook.command.as_bytes()));
        script.extend_from_slice(b" </dev/null >");
        script.extend_from_slice(&quote_bytes(hook.hook_log.as_os_str().as_bytes()));
        script.extend_from_slice(b" 2>&1\n");
    }
    script.extend_from_slice(b"exit \"$status\"\n");
    script
}

/// POSIX single-quote a byte string, preserving every byte exactly. `'` inside
/// becomes `'\''` and the whole value is wrapped in single quotes.
fn quote_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut quoted = Vec::with_capacity(bytes.len() + 2);
    quoted.push(b'\'');
    for &byte in bytes {
        if byte == b'\'' {
            quoted.extend_from_slice(b"'\\''");
        } else {
            quoted.push(byte);
        }
    }
    quoted.push(b'\'');
    quoted
}

/// Human-readable, single-quoted form of a string. For display only; never
/// feed this back to a shell.
fn shell_quote(value: &str) -> String {
    String::from_utf8_lossy(&quote_bytes(value.as_bytes())).into_owned()
}

fn shell_quote_path(path: &Path) -> String {
    String::from_utf8_lossy(&quote_bytes(path.as_os_str().as_bytes())).into_owned()
}

/// Escape a string for a JSON string literal: `"`, `\\`, and control characters
/// below 0x20 (named escapes for the common ones, `\u00XX` for the rest).
fn json_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for ch in value.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            ch if (ch as u32) < 0x20 => escaped.push_str(&format!("\\u{:04X}", ch as u32)),
            ch => escaped.push(ch),
        }
    }
    escaped.push('"');
    escaped
}

fn json_status(status: Option<u8>) -> String {
    match status {
        Some(status) => status.to_string(),
        None => "null".to_string(),
    }
}

fn run_completion(cli: &CompletionCli) -> Result<i32, String> {
    let contents = completion_script(cli.shell);
    match cli.mode {
        CompletionMode::Print => {
            print!("{contents}");
            Ok(0)
        }
        CompletionMode::Install => {
            let path = completion_install_path(cli.shell)?;
            install_bytes(&path, contents.as_bytes())
        }
        CompletionMode::Check => {
            let path = completion_install_path(cli.shell)?;
            let hint = format!("tmux-run completion {} --install", cli.shell.word());
            check_file(&path, contents.as_bytes(), &hint)
        }
    }
}

fn completion_script(shell: Shell) -> &'static str {
    match shell {
        Shell::Bash => COMPLETION_BASH,
        Shell::Zsh => COMPLETION_ZSH,
        Shell::Fish => COMPLETION_FISH,
    }
}

fn completion_install_path(shell: Shell) -> Result<PathBuf, String> {
    completion_install_path_from(
        shell,
        env::var_os("XDG_DATA_HOME"),
        env::var_os("XDG_CONFIG_HOME"),
        env::var_os("HOME"),
    )
}

fn completion_install_path_from(
    shell: Shell,
    xdg_data_home: Option<OsString>,
    xdg_config_home: Option<OsString>,
    home: Option<OsString>,
) -> Result<PathBuf, String> {
    let home = home.as_deref();
    match shell {
        Shell::Bash => {
            Ok(xdg_data_dir(xdg_data_home, home)?.join("bash-completion/completions/tmux-run"))
        }
        Shell::Zsh => Ok(xdg_data_dir(xdg_data_home, home)?.join("zsh/site-functions/_tmux-run")),
        Shell::Fish => {
            Ok(xdg_config_dir(xdg_config_home, home)?.join("fish/completions/tmux-run.fish"))
        }
    }
}

fn xdg_data_dir(xdg: Option<OsString>, home: Option<&OsStr>) -> Result<PathBuf, String> {
    if let Some(dir) = xdg.filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let home = home
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home).join(".local/share"))
}

fn xdg_config_dir(xdg: Option<OsString>, home: Option<&OsStr>) -> Result<PathBuf, String> {
    if let Some(dir) = xdg.filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let home = home
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home).join(".config"))
}

enum WriteOutcome {
    Created,
    Updated,
    UpToDate,
}

fn install_bytes(path: &Path, contents: &[u8]) -> Result<i32, String> {
    match write_if_changed(path, contents)? {
        WriteOutcome::Created => println!("created {}", path.display()),
        WriteOutcome::Updated => println!("updated {}", path.display()),
        WriteOutcome::UpToDate => println!("up to date {}", path.display()),
    }
    Ok(0)
}

fn write_if_changed(path: &Path, contents: &[u8]) -> Result<WriteOutcome, String> {
    match fs::read(path) {
        Ok(existing) if existing == contents => Ok(WriteOutcome::UpToDate),
        Ok(_) => {
            fs::write(path, contents)
                .map_err(|err| format!("failed to write {}: {err}", path.display()))?;
            Ok(WriteOutcome::Updated)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
            }
            fs::write(path, contents)
                .map_err(|err| format!("failed to write {}: {err}", path.display()))?;
            Ok(WriteOutcome::Created)
        }
        Err(err) => Err(format!("failed to read {}: {err}", path.display())),
    }
}

fn check_file(path: &Path, contents: &[u8], install_hint: &str) -> Result<i32, String> {
    match fs::read(path) {
        Ok(existing) if existing == contents => {
            println!("up to date {}", path.display());
            Ok(0)
        }
        _ => {
            eprintln!("error: {} is missing or out of date", path.display());
            eprintln!("       run: {install_hint}");
            Ok(1)
        }
    }
}

fn list_sessions(prefix: Option<&OsStr>) -> Vec<String> {
    list_sessions_in(&state_root(), prefix)
}

fn list_sessions_in(root: &Path, prefix: Option<&OsStr>) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return names;
    };

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        if !entry.path().join("output.log").is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if let Some(prefix) = prefix
            && !name.as_bytes().starts_with(prefix.as_bytes())
        {
            continue;
        }
        names.push(name);
    }

    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    /// Two calls that read the same clock tick must still differ: macOS time has
    /// microsecond resolution, so pid and nanos alone are not unique, and two
    /// tasks sharing a suffix share one session name and one state directory.
    #[test]
    fn two_suffixes_differ_when_the_clock_reading_repeats() {
        let (pid, nanos) = (process::id(), 1_700_000_000_000_000_000);
        assert_ne!(
            suffix_from(pid, nanos, 0),
            suffix_from(pid, nanos, 1),
            "suffixes sharing a clock reading must still differ"
        );
    }

    #[test]
    fn a_session_starts_in_the_callers_directory() {
        // Without `-c` a session takes the directory of whichever client
        // created the tmux server, so a task started while a server runs
        // elsewhere executes in an unrelated directory.
        let args = new_session_args(
            "demo",
            Path::new("/tmp/work"),
            OsStr::new("bash /tmp/run.sh"),
        );
        let rendered: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rendered,
            [
                "new-session",
                "-d",
                "-s",
                "demo",
                "-c",
                "/tmp/work",
                "bash /tmp/run.sh"
            ]
        );
    }

    #[test]
    fn parses_expected_cli_shape() {
        let CliAction::Run(cli) = parse_args(
            ["build", "--", "cargo", "test --all"]
                .into_iter()
                .map(OsString::from),
        )
        .unwrap() else {
            panic!("expected run action");
        };

        assert_eq!(cli.task_name, "build");
        assert_eq!(
            cli.command,
            vec![OsString::from("cargo"), OsString::from("test --all")]
        );
    }

    #[test]
    fn parses_help_and_version_flags() {
        assert_eq!(
            parse_args(["--help"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_args(["-h"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_args(["--version"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Version
        );
        assert_eq!(
            parse_args(["-V"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Version
        );
    }

    #[test]
    fn rejects_missing_separator_and_command() {
        assert!(parse_args(["build", "cargo"].into_iter().map(OsString::from)).is_err());
        assert!(parse_args(["build", "--"].into_iter().map(OsString::from)).is_err());
        assert!(parse_args(Vec::<OsString>::new()).is_err());
    }

    #[test]
    fn normalizes_task_name_for_tmux_session() {
        assert_eq!(normalize_task_name("deploy: prod/eu"), "deploy_prod_eu");
        assert_eq!(normalize_task_name("!!!"), "task");
    }

    #[test]
    fn renders_script_preserving_argument_boundaries() {
        let script = String::from_utf8(render_script(
            &[
                OsString::from("printf"),
                OsString::from("%s\\n"),
                OsString::from("hello world"),
                OsString::from("it's ok"),
            ],
            None,
        ))
        .unwrap();

        assert!(script.contains("cmd=( 'printf' '%s\\n' 'hello world' 'it'\\''s ok' )"));
        assert!(script.contains("printf '__DONE__:%s\\n' \"$status\""));
    }

    #[test]
    fn renders_script_byte_for_byte_for_non_ascii_and_quotes() {
        let script = String::from_utf8(render_script(
            &[
                OsString::from("printf"),
                OsString::from("café"),
                OsString::from(""),
                OsString::from("a'b"),
            ],
            None,
        ))
        .unwrap();

        assert!(script.contains("'café'"));
        assert!(script.contains("''"));
        assert!(script.contains("'a'\\''b'"));
        assert!(!script.contains("cafÃ©"));
    }

    #[test]
    fn quote_bytes_preserves_bytes_and_escapes_single_quotes() {
        assert_eq!(quote_bytes(b""), b"''");
        assert_eq!(quote_bytes(b"caf\xc3\xa9"), b"'caf\xc3\xa9'");
        assert_eq!(quote_bytes(b"a'b"), b"'a'\\''b'");
    }

    #[test]
    fn shell_quote_for_display_handles_empty_and_quotes() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(
            shell_quote_path(Path::new(OsStr::new("/tmp/a b"))),
            "'/tmp/a b'"
        );
    }

    #[test]
    fn generated_script_runs_command_and_appends_status_marker() {
        let dir = env::temp_dir().join(format!("tmux-run-test-{}", unique_suffix()));
        fs::create_dir_all(&dir).unwrap();
        let script_path = dir.join("run.sh");
        fs::write(
            &script_path,
            render_script(
                &[
                    OsString::from("bash"),
                    OsString::from("-c"),
                    OsString::from("printf '<%s>\\n' \"$1\"; exit 7"),
                    OsString::from("shim"),
                    OsString::from("hello world"),
                ],
                None,
            ),
        )
        .unwrap();

        let output = Command::new("bash").arg(&script_path).output().unwrap();

        assert_eq!(output.status.code(), Some(7));
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "<hello world>\n__DONE__:7\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    fn run_args(args: &[&str]) -> Result<Cli, String> {
        match parse_args(args.iter().map(OsString::from))? {
            CliAction::Run(cli) => Ok(cli),
            other => panic!("expected run action, got {other:?}"),
        }
    }

    #[test]
    fn parses_on_exit_between_task_name_and_separator() {
        let cli = run_args(&[
            "build",
            "--on-exit",
            "echo \"$TMUX_RUN_STATUS\"",
            "--",
            "cargo",
        ])
        .unwrap();
        assert_eq!(cli.task_name, "build");
        assert_eq!(
            cli.on_exit,
            Some(OsString::from("echo \"$TMUX_RUN_STATUS\""))
        );
        assert_eq!(cli.command, vec![OsString::from("cargo")]);
        assert_eq!(run_args(&["build", "--", "cargo"]).unwrap().on_exit, None);
    }

    #[test]
    fn on_exit_after_the_separator_belongs_to_the_command() {
        let cli = run_args(&["build", "--", "echo", "--on-exit", "x"]).unwrap();
        assert_eq!(cli.on_exit, None);
        assert_eq!(
            cli.command,
            ["echo", "--on-exit", "x"].map(OsString::from).to_vec()
        );
    }

    #[test]
    fn rejects_a_missing_empty_or_repeated_on_exit() {
        assert_eq!(
            run_args(&["build", "--on-exit"]).unwrap_err(),
            "--on-exit needs a command"
        );
        assert_eq!(
            run_args(&["build", "--on-exit", "", "--", "true"]).unwrap_err(),
            "--on-exit needs a command"
        );
        assert_eq!(
            run_args(&["build", "--on-exit", "a", "--on-exit", "b", "--", "true"]).unwrap_err(),
            "--on-exit given more than once"
        );
        assert_eq!(
            run_args(&["build", "--on-exit", "a", "true"]).unwrap_err(),
            "missing `--` before command"
        );
        assert_eq!(
            run_args(&["build", "--other", "--", "true"]).unwrap_err(),
            "missing `--` before command"
        );
    }

    /// Run a rendered script the way tmux-run does, with stdout and stderr
    /// in `output.log`, and return (exit code, output.log, hook.log).
    fn run_rendered(command: &[&str], hook: Option<&str>) -> (Option<i32>, String, Option<String>) {
        let dir = env::temp_dir().join(format!("tmux-run-test-{}", unique_suffix()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("output.log");
        let hook_log = dir.join("hook.log");
        let hook = hook.map(|command| Hook {
            command: OsStr::new(command),
            session: "demo_1-2",
            log: &log,
            hook_log: &hook_log,
        });
        let command: Vec<OsString> = command.iter().map(OsString::from).collect();
        let script_path = dir.join("run.sh");
        fs::write(&script_path, render_script(&command, hook.as_ref())).unwrap();
        let status = Command::new("bash")
            .arg(&script_path)
            .stdout(fs::File::create(&log).unwrap())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        let output = fs::read_to_string(&log).unwrap();
        let hook_output = fs::read_to_string(&hook_log).ok();
        fs::remove_dir_all(dir).unwrap();
        (status.code(), output, hook_output)
    }

    #[test]
    fn the_hook_runs_after_the_marker_with_the_status_session_and_log() {
        let (code, output, hook_output) = run_rendered(
            &["bash", "-c", "echo work; exit 7"],
            Some(
                "printf '%s|%s|%s|' \"$TMUX_RUN_STATUS\" \"$TMUX_RUN_SESSION\" \"${TMUX_RUN_LOG##*/}\"; grep -c __DONE__:7 \"$TMUX_RUN_LOG\"; echo to-stderr >&2",
            ),
        );
        assert_eq!(code, Some(7), "the task's status, not the hook's");
        assert_eq!(
            output, "work\n__DONE__:7\n",
            "the marker stays the log's last line"
        );
        assert_eq!(
            hook_output.as_deref(),
            Some("7|demo_1-2|output.log|1\nto-stderr\n"),
            "the hook sees the marker already written, and its output goes to hook.log"
        );
    }

    #[test]
    fn a_failing_hook_changes_nothing_and_reads_no_stdin() {
        let (code, output, hook_output) =
            run_rendered(&["true"], Some("cat; echo hook-failed; exit 3"));
        assert_eq!(code, Some(0));
        assert_eq!(output, "__DONE__:0\n");
        assert_eq!(hook_output.as_deref(), Some("hook-failed\n"));
    }

    #[test]
    fn a_hook_starting_with_dash_is_a_shell_command() {
        let (code, output, hook_output) =
            run_rendered(&["true"], Some("-c() { printf 'hook-ok\\n'; }; -c"));

        assert_eq!(code, Some(0));
        assert_eq!(output, "__DONE__:0\n");
        assert_eq!(hook_output.as_deref(), Some("hook-ok\n"));
    }

    #[test]
    fn keeps_reserved_task_names_with_an_on_exit_hook() {
        for name in ["wait", "list", "show", "clean", "rm"] {
            let cli = run_args(&[name, "--on-exit", "echo done", "--", "true"]).unwrap();
            assert_eq!(cli.task_name, name);
            assert_eq!(cli.on_exit, Some(OsString::from("echo done")));
            assert_eq!(cli.command, vec![OsString::from("true")]);
        }
    }

    #[test]
    fn parses_a_tag_before_the_separator() {
        let cli = run_args(&["build", "--tag", "pi:1", "--", "cargo"]).unwrap();
        assert_eq!(cli.task_name, "build");
        assert_eq!(cli.tag, Some(OsString::from("pi:1")));
        assert_eq!(cli.on_exit, None);
        assert_eq!(cli.command, vec![OsString::from("cargo")]);

        let cli = run_args(&["build", "--on-exit", "echo", "--tag", "t", "--", "x"]).unwrap();
        assert_eq!(cli.tag, Some(OsString::from("t")));
        assert_eq!(cli.on_exit, Some(OsString::from("echo")));
        let cli = run_args(&["build", "--tag", "t", "--on-exit", "echo", "--", "x"]).unwrap();
        assert_eq!(cli.tag, Some(OsString::from("t")));
        assert_eq!(cli.on_exit, Some(OsString::from("echo")));

        assert_eq!(run_args(&["build", "--", "x"]).unwrap().tag, None);
        let cli = run_args(&["build", "--", "echo", "--tag", "t"]).unwrap();
        assert_eq!(cli.tag, None, "after `--` it belongs to the command");
    }

    #[test]
    fn rejects_a_missing_empty_or_repeated_tag() {
        assert_eq!(
            run_args(&["build", "--tag"]).unwrap_err(),
            "--tag needs a value"
        );
        assert_eq!(
            run_args(&["build", "--tag", "", "--", "true"]).unwrap_err(),
            "--tag needs a value"
        );
        assert_eq!(
            run_args(&["build", "--tag", "a", "--tag", "b", "--", "true"]).unwrap_err(),
            "--tag given more than once"
        );
        assert_eq!(
            run_args(&["list", "--tag", "", "--", "true"]).unwrap_err(),
            "--tag needs a value"
        );
    }

    #[test]
    fn keeps_reserved_task_names_with_a_tag() {
        for name in ["wait", "list", "show", "clean", "rm"] {
            let cli = run_args(&[name, "--tag", "foo", "--", "true"]).unwrap();
            assert_eq!(cli.task_name, name);
            assert_eq!(cli.tag, Some(OsString::from("foo")));
            assert_eq!(cli.command, vec![OsString::from("true")]);

            let cli = run_args(&[name, "--tag", "foo", "--on-exit", "e", "--", "true"]).unwrap();
            assert_eq!(cli.task_name, name);
            assert_eq!(cli.tag, Some(OsString::from("foo")));
            assert_eq!(cli.on_exit, Some(OsString::from("e")));

            let cli = run_args(&[name, "--", "true"]).unwrap();
            assert_eq!(cli.task_name, name);
            assert_eq!(cli.tag, None);
        }
    }

    #[test]
    fn the_tag_flag_wins_over_the_environment() {
        assert_eq!(
            launch_tag(Some(OsString::from("flag")), Some(OsString::from("env"))),
            Some(OsString::from("flag"))
        );
        assert_eq!(
            launch_tag(None, Some(OsString::from("env"))),
            Some(OsString::from("env"))
        );
        assert_eq!(launch_tag(None, Some(OsString::new())), None);
        assert_eq!(
            launch_tag(Some(OsString::from("flag")), None),
            Some(OsString::from("flag"))
        );
        assert_eq!(launch_tag(None, None), None);
    }

    #[test]
    fn without_a_hook_the_script_is_unchanged() {
        let command = [OsString::from("true")];
        let script = String::from_utf8(render_script(&command, None)).unwrap();
        assert!(script.ends_with(
            "\"${cmd[@]}\"\nstatus=$?\nprintf '__DONE__:%s\\n' \"$status\"\nexit \"$status\"\n"
        ));
        assert!(!script.contains("TMUX_RUN_"));
    }

    #[test]
    fn parses_wait_subcommand() {
        let CliAction::Wait(wait) = parse_args(
            ["wait", "build_1-2", "--timeout", "30"]
                .into_iter()
                .map(OsString::from),
        )
        .unwrap() else {
            panic!("expected wait action");
        };

        assert_eq!(wait.session_name, "build_1-2");
        assert_eq!(wait.timeout, Some(Duration::from_secs(30)));
    }

    #[test]
    fn keeps_a_task_named_wait() {
        let CliAction::Run(cli) =
            parse_args(["wait", "--", "true"].into_iter().map(OsString::from)).unwrap()
        else {
            panic!("expected run action");
        };

        assert_eq!(cli.task_name, "wait");
    }

    #[test]
    fn keeps_a_task_named_list() {
        let CliAction::Run(cli) =
            parse_args(["list", "--", "true"].into_iter().map(OsString::from)).unwrap()
        else {
            panic!("expected run action");
        };

        assert_eq!(cli.task_name, "list");
    }

    #[test]
    fn keeps_a_task_named_show() {
        let CliAction::Run(cli) =
            parse_args(["show", "--", "true"].into_iter().map(OsString::from)).unwrap()
        else {
            panic!("expected run action");
        };

        assert_eq!(cli.task_name, "show");
    }

    #[test]
    fn list_flag_and_show_session_still_parse_alongside_task_fallback() {
        assert_eq!(
            parse_args(["list", "--json"].into_iter().map(OsString::from)).unwrap(),
            CliAction::List(ListCli {
                json: true,
                tag: None
            })
        );

        let CliAction::Show(show) =
            parse_args(["show", "build_1-2"].into_iter().map(OsString::from)).unwrap()
        else {
            panic!("expected show action");
        };
        assert_eq!(show.session_name, "build_1-2");
        assert_eq!(show.lines, 40);
    }

    #[test]
    fn rejects_invalid_wait_arguments() {
        assert!(parse_args(["wait"].into_iter().map(OsString::from)).is_err());
        assert!(parse_args(["wait", "../evil"].into_iter().map(OsString::from)).is_err());
        assert!(
            parse_args(
                ["wait", "s", "--timeout", "0"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_err()
        );
        assert!(
            parse_args(
                ["wait", "s", "--timeout", "soon"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_err()
        );
        assert!(parse_args(["wait", "s", "extra"].into_iter().map(OsString::from)).is_err());
        assert_eq!(
            parse_args(["wait", "--help"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Help
        );
    }

    #[test]
    fn parses_completion_subcommand() {
        assert_eq!(
            parse_args(["completion", "bash"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Completion(CompletionCli {
                shell: Shell::Bash,
                mode: CompletionMode::Print
            })
        );
        assert_eq!(
            parse_args(
                ["completion", "fish", "--install"]
                    .into_iter()
                    .map(OsString::from)
            )
            .unwrap(),
            CliAction::Completion(CompletionCli {
                shell: Shell::Fish,
                mode: CompletionMode::Install
            })
        );
        assert_eq!(
            parse_args(
                ["completion", "zsh", "--check"]
                    .into_iter()
                    .map(OsString::from)
            )
            .unwrap(),
            CliAction::Completion(CompletionCli {
                shell: Shell::Zsh,
                mode: CompletionMode::Check
            })
        );
    }

    #[test]
    fn rejects_usage_errors() {
        assert!(parse_args(["completion"].into_iter().map(OsString::from)).is_err());
        assert!(parse_args(["completion", "nope"].into_iter().map(OsString::from)).is_err());
        assert!(
            parse_args(
                ["completion", "bash", "--install", "--check"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_err()
        );
        assert!(
            parse_args(
                ["completion", "bash", "--help"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_err()
        );
        assert!(parse_args(["__complete"].into_iter().map(OsString::from)).is_err());
        assert!(parse_args(["__complete", "other"].into_iter().map(OsString::from)).is_err());
        assert!(
            parse_args(
                ["__complete", "sessions", "a", "b"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_err()
        );
    }

    #[test]
    fn subcommands_accept_a_leading_help_flag() {
        for args in [
            vec!["wait", "--help"],
            vec!["wait", "-h"],
            vec!["completion", "--help"],
            vec!["completion", "-h"],
        ] {
            let label = format!("{args:?}");
            assert_eq!(
                parse_args(args.into_iter().map(OsString::from)).unwrap(),
                CliAction::Help,
                "expected help for {label}"
            );
        }
    }

    #[test]
    fn resolves_completion_install_paths() {
        assert_eq!(
            completion_install_path_from(
                Shell::Bash,
                Some(OsString::from("/data")),
                Some(OsString::from("/cfg")),
                Some(OsString::from("/home/u")),
            )
            .unwrap(),
            PathBuf::from("/data/bash-completion/completions/tmux-run")
        );
        assert_eq!(
            completion_install_path_from(Shell::Zsh, None, None, Some(OsString::from("/home/u")),)
                .unwrap(),
            PathBuf::from("/home/u/.local/share/zsh/site-functions/_tmux-run")
        );
        assert_eq!(
            completion_install_path_from(
                Shell::Fish,
                None,
                Some(OsString::from("/cfg")),
                Some(OsString::from("/home/u")),
            )
            .unwrap(),
            PathBuf::from("/cfg/fish/completions/tmux-run.fish")
        );
        assert!(completion_install_path_from(Shell::Bash, None, None, None).is_err());
    }

    #[test]
    fn completion_install_then_check_cycle() {
        let dir = test_dir("completion");
        let path = dir.join("tmux-run.bash");
        let contents = COMPLETION_BASH.as_bytes();

        assert_eq!(install_bytes(&path, contents).unwrap(), 0);
        assert_eq!(fs::read(&path).unwrap(), contents);
        assert_eq!(
            check_file(&path, contents, "tmux-run completion bash --install").unwrap(),
            0
        );

        let mut edited = contents.to_vec();
        edited[0] ^= 0xff;
        fs::write(&path, &edited).unwrap();
        assert_eq!(
            check_file(&path, contents, "tmux-run completion bash --install").unwrap(),
            1
        );

        fs::remove_file(&path).unwrap();
        assert_eq!(
            check_file(&path, contents, "tmux-run completion bash --install").unwrap(),
            1
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn skill_declares_matching_name() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/tmux-run/SKILL.md");
        let skill = fs::read_to_string(path).expect("read the skill");
        let frontmatter = skill
            .split("---")
            .nth(1)
            .expect("skill must have YAML frontmatter");
        assert!(
            frontmatter
                .lines()
                .any(|line| line.trim() == "name: tmux-run"),
            "skill frontmatter must declare `name: tmux-run`"
        );
    }

    // Fails when a subcommand or flag is added without updating the completion scripts.
    #[test]
    fn completion_scripts_contain_required_tokens() {
        for (label, script) in [
            ("bash", COMPLETION_BASH),
            ("zsh", COMPLETION_ZSH),
            ("fish", COMPLETION_FISH),
        ] {
            for token in [
                "list",
                "show",
                "wait",
                "clean",
                "rm",
                "completion",
                "__complete",
                "--help",
                "--version",
            ] {
                assert!(
                    script.contains(token),
                    "{label} script must contain `{token}`"
                );
            }
        }

        // bash and zsh spell flags literally; fish spells them `-l <flag>`.
        for (label, script) in [("bash", COMPLETION_BASH), ("zsh", COMPLETION_ZSH)] {
            for token in [
                "--json",
                "--lines",
                "--older-than",
                "--dry-run",
                "--force",
                "--tag",
                "--tag-prefix",
                "--on-exit",
            ] {
                assert!(
                    script.contains(token),
                    "{label} script must contain `{token}`"
                );
            }
        }
        for token in [
            "-l json",
            "-l lines",
            "-l older-than",
            "-l dry-run",
            "-l force",
            "-l tag",
            "-l tag-prefix",
            "-l on-exit",
        ] {
            assert!(
                COMPLETION_FISH.contains(token),
                "fish script must contain `{token}`"
            );
        }
    }

    #[test]
    fn lists_sessions_with_prefix_filtering() {
        let root = test_dir("complete");
        let make = |name: &str, log: bool| {
            let dir = root.join(name);
            fs::create_dir_all(&dir).unwrap();
            if log {
                fs::write(dir.join("output.log"), "x").unwrap();
            }
        };
        make("build_1", true);
        make("deploy_2", true);
        make("no-log_3", false);
        make("build_2", true);

        assert_eq!(
            list_sessions_in(&root, None),
            vec![
                "build_1".to_string(),
                "build_2".to_string(),
                "deploy_2".to_string()
            ]
        );
        assert_eq!(
            list_sessions_in(&root, Some(OsStr::new("build"))),
            vec!["build_1".to_string(), "build_2".to_string()]
        );
        assert_eq!(
            list_sessions_in(&root, Some(OsStr::new("nope"))),
            Vec::<String>::new()
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resolves_state_root_from_environment_values() {
        assert_eq!(
            state_root_from(
                None,
                Some(OsString::from("/state")),
                Some(OsString::from("/home/u"))
            ),
            PathBuf::from("/state/tmux-run")
        );
        assert_eq!(
            state_root_from(None, None, Some(OsString::from("/home/u"))),
            PathBuf::from("/home/u/.local/state/tmux-run")
        );
        assert_eq!(
            state_root_from(None, Some(OsString::new()), Some(OsString::from("/home/u"))),
            PathBuf::from("/home/u/.local/state/tmux-run")
        );
        assert_eq!(
            state_root_from(None, None, None),
            env::temp_dir().join("tmux-run")
        );
    }

    #[test]
    fn tmux_run_state_dir_is_the_root_ahead_of_every_other_location() {
        assert_eq!(
            state_root_from(
                Some(OsString::from("/iso")),
                Some(OsString::from("/state")),
                Some(OsString::from("/home/u"))
            ),
            PathBuf::from("/iso"),
            "used as-is, with no tmux-run component appended"
        );
        assert_eq!(
            state_root_from(Some(OsString::from("/iso")), None, None),
            PathBuf::from("/iso")
        );
        assert_eq!(
            state_root_from(
                Some(OsString::new()),
                Some(OsString::from("/state")),
                Some(OsString::from("/home/u"))
            ),
            PathBuf::from("/state/tmux-run"),
            "empty means unset"
        );
    }

    #[test]
    fn build_runtime_paths_defers_the_log_until_tmux_starts() {
        let root = test_dir("paths");
        let paths = build_runtime_paths_in(&root, "build").unwrap();

        let session_dir = paths.script_path.parent().unwrap();
        assert!(session_dir.is_dir());
        assert!(!paths.log_path.exists());
        assert!(!paths.script_path.exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ensure_log_creates_without_truncating() {
        let dir = test_dir("ensure-log");
        let log = dir.join("output.log");

        ensure_log(&log).unwrap();
        assert!(log.is_file());
        assert!(fs::read(&log).unwrap().is_empty());

        fs::write(&log, "already written").unwrap();
        ensure_log(&log).unwrap();
        assert_eq!(fs::read(&log).unwrap(), "already written".as_bytes());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_done_marker_from_log_tail() {
        let dir = test_dir("marker");
        let log = dir.join("output.log");

        assert_eq!(read_done_marker(&log).unwrap(), None);
        fs::write(&log, "working\n").unwrap();
        assert_eq!(read_done_marker(&log).unwrap(), None);
        fs::write(&log, "working\n__DONE__:7\n").unwrap();
        assert_eq!(read_done_marker(&log).unwrap(), Some(7));
        fs::write(&log, "__DONE__:1\nmore\n__DONE__:2\n").unwrap();
        assert_eq!(read_done_marker(&log).unwrap(), Some(2));
        fs::write(&log, "no trailing newline__DONE__:0\n").unwrap();
        assert_eq!(read_done_marker(&log).unwrap(), Some(0));
        fs::write(&log, "x__DONE__:7\n").unwrap();
        assert_eq!(read_done_marker(&log).unwrap(), Some(7));
        // A torn write is a retry, not a status.
        fs::write(&log, "__DONE__:1").unwrap();
        assert_eq!(read_done_marker(&log).unwrap(), None);
        fs::write(&log, "__DONE__:oops\n").unwrap();
        assert_eq!(read_done_marker(&log).unwrap(), None);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reserved_prefix_in_command_output_is_not_a_marker() {
        let dir = test_dir("marker-prefix");
        let log = dir.join("output.log");

        // A command's own output can contain the reserved prefix; a line whose
        // remainder is not a u8 status is output, not a completion marker.
        fs::write(&log, "__DONE__:oops\n").unwrap();
        assert_eq!(read_done_marker(&log).unwrap(), None);
        fs::write(&log, "note __DONE__:x\n").unwrap();
        assert_eq!(read_done_marker(&log).unwrap(), None);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn late_output_does_not_hide_an_earlier_marker() {
        let dir = test_dir("marker-late");
        let log = dir.join("output.log");

        // A daemonized child that inherited the log fd can write a
        // reserved-prefix line after the real marker; it must not hide the
        // marker written earlier.
        fs::write(&log, "done\n__DONE__:0\n__DONE__:oops\n").unwrap();
        assert_eq!(read_done_marker(&log).unwrap(), Some(0));
        fs::write(&log, "done\n__DONE__:7\n__DONE__:\n").unwrap();
        assert_eq!(read_done_marker(&log).unwrap(), Some(7));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn polls_until_marker_or_session_end() {
        let dir = test_dir("wait");
        let log = dir.join("output.log");

        assert_eq!(
            poll_until_done(&log, || Ok(false), None).unwrap(),
            WaitOutcome::Missing
        );

        fs::write(&log, "still running\n").unwrap();
        assert_eq!(
            poll_until_done(&log, || Ok(false), None).unwrap(),
            WaitOutcome::EndedWithoutMarker
        );

        assert_eq!(
            poll_until_done(&log, || Ok(true), Some(Duration::from_millis(200))).unwrap(),
            WaitOutcome::TimedOut
        );

        fs::write(&log, "done\n__DONE__:0\n").unwrap();
        assert_eq!(
            poll_until_done(&log, || Ok(true), None).unwrap(),
            WaitOutcome::Completed(0)
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_live_session_is_asked_once_every_few_ticks() {
        let dir = test_dir("wait-cadence");
        let log = dir.join("output.log");
        fs::write(&log, "still running\n").unwrap();

        // Ticks 0 to 3 run before a 600 ms timeout; only tick 0 is a multiple
        // of SESSION_CHECK_EVERY, and a live answer needs no second look.
        let mut calls = 0;
        let outcome = poll_until_done(
            &log,
            || {
                calls += 1;
                Ok(true)
            },
            Some(Duration::from_millis(600)),
        )
        .unwrap();
        assert_eq!(outcome, WaitOutcome::TimedOut);
        assert_eq!(calls, 1);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_live_answer_skips_the_ended_double_check() {
        let dir = test_dir("wait-live");
        let log = dir.join("output.log");
        fs::write(&log, "still running\n").unwrap();

        // Alive at the first check; a second check, which only the ended path
        // makes, would see the session gone.
        let mut calls = 0;
        let outcome = poll_until_done(
            &log,
            || {
                calls += 1;
                Ok(calls == 1)
            },
            Some(Duration::ZERO),
        )
        .unwrap();
        assert_eq!(outcome, WaitOutcome::TimedOut);
        assert_eq!(calls, 1);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_list_subcommand() {
        assert_eq!(
            parse_args(["list"].into_iter().map(OsString::from)).unwrap(),
            CliAction::List(ListCli {
                json: false,
                tag: None
            })
        );
        assert_eq!(
            parse_args(["list", "--json"].into_iter().map(OsString::from)).unwrap(),
            CliAction::List(ListCli {
                json: true,
                tag: None
            })
        );
        assert_eq!(
            parse_args(["list", "--help"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_args(["list", "-h"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Help
        );
        assert!(parse_args(["list", "--bogus"].into_iter().map(OsString::from)).is_err());
    }

    #[test]
    fn parses_show_subcommand() {
        let CliAction::Show(show) =
            parse_args(["show", "build_1-2"].into_iter().map(OsString::from)).unwrap()
        else {
            panic!("expected show action");
        };
        assert_eq!(show.session_name, "build_1-2");
        assert_eq!(show.lines, 40);
        assert!(!show.json);

        let CliAction::Show(show) = parse_args(
            ["show", "build_1-2", "--lines", "5"]
                .into_iter()
                .map(OsString::from),
        )
        .unwrap() else {
            panic!("expected show action");
        };
        assert_eq!(show.lines, 5);
        assert!(!show.json);

        let CliAction::Show(show) = parse_args(
            ["show", "build_1-2", "--json"]
                .into_iter()
                .map(OsString::from),
        )
        .unwrap() else {
            panic!("expected show action");
        };
        assert!(show.json);

        assert!(
            parse_args(
                ["show", "build", "--lines", "0"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_err()
        );
        assert!(
            parse_args(
                ["show", "build", "--lines", "x"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_err()
        );
        assert!(parse_args(["show", "build", "extra"].into_iter().map(OsString::from)).is_err());
        assert!(parse_args(["show", "../evil"].into_iter().map(OsString::from)).is_err());
        assert!(parse_args(["show"].into_iter().map(OsString::from)).is_err());
        assert_eq!(
            parse_args(["show", "--help"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Help
        );
    }

    #[test]
    fn parses_clean_subcommand() {
        assert_eq!(
            parse_args(["clean"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Clean(CleanCli {
                older_than: None,
                dry_run: false,
            })
        );
        assert_eq!(
            parse_args(
                ["clean", "--older-than", "60"]
                    .into_iter()
                    .map(OsString::from)
            )
            .unwrap(),
            CliAction::Clean(CleanCli {
                older_than: Some(Duration::from_secs(60)),
                dry_run: false,
            })
        );
        assert_eq!(
            parse_args(["clean", "--dry-run"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Clean(CleanCli {
                older_than: None,
                dry_run: true,
            })
        );
        assert_eq!(
            parse_args(["clean", "--help"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Help
        );
        assert!(
            parse_args(
                ["clean", "--older-than", "0"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_err()
        );
        assert!(parse_args(["clean", "--older-than"].into_iter().map(OsString::from)).is_err());
        assert!(
            parse_args(
                ["clean", "--older-than", "soon"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_err()
        );
        assert!(parse_args(["clean", "--bogus"].into_iter().map(OsString::from)).is_err());
    }

    #[test]
    fn parses_rm_subcommand() {
        assert_eq!(
            parse_args(["rm", "build_1-2"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Rm(RmCli {
                session_name: "build_1-2".to_string(),
                force: false,
            })
        );
        assert_eq!(
            parse_args(
                ["rm", "build_1-2", "--force"]
                    .into_iter()
                    .map(OsString::from)
            )
            .unwrap(),
            CliAction::Rm(RmCli {
                session_name: "build_1-2".to_string(),
                force: true,
            })
        );
        assert_eq!(
            parse_args(["rm", "--help"].into_iter().map(OsString::from)).unwrap(),
            CliAction::Help
        );
        assert!(parse_args(["rm"].into_iter().map(OsString::from)).is_err());
        assert!(parse_args(["rm", "../evil"].into_iter().map(OsString::from)).is_err());
        assert!(
            parse_args(
                ["rm", "build_1-2", "--bogus"]
                    .into_iter()
                    .map(OsString::from)
            )
            .is_err()
        );
    }

    #[test]
    fn keeps_tasks_named_clean_and_rm() {
        for name in ["clean", "rm"] {
            let CliAction::Run(cli) =
                parse_args([name, "--", "true"].into_iter().map(OsString::from)).unwrap()
            else {
                panic!("expected run action for {name}");
            };
            assert_eq!(cli.task_name, name);
        }
    }

    #[test]
    fn json_string_escapes_quotes_backslashes_and_control_chars() {
        assert_eq!(json_string(""), "\"\"");
        assert_eq!(json_string("plain"), "\"plain\"");
        assert_eq!(json_string("a\"b"), "\"a\\\"b\"");
        assert_eq!(json_string("a\\b"), "\"a\\\\b\"");
        assert_eq!(json_string("a\nb"), "\"a\\nb\"");
        assert_eq!(json_string("a\rb"), "\"a\\rb\"");
        assert_eq!(json_string("a\tb"), "\"a\\tb\"");
        assert_eq!(json_string("\u{1}"), "\"\\u0001\"");
        assert_eq!(json_string("\u{1f}"), "\"\\u001F\"");
        assert_eq!(json_string("café"), "\"café\"");
    }

    #[test]
    fn derives_session_state_from_marker_and_liveness() {
        let dir = test_dir("state");
        let log = dir.join("output.log");

        // No marker yet: liveness decides.
        assert_eq!(
            session_state(&log, || Ok(true)).unwrap(),
            SessionState::Running
        );
        assert_eq!(
            session_state(&log, || Ok(false)).unwrap(),
            SessionState::Ended
        );

        fs::write(&log, "working\n").unwrap();
        assert_eq!(
            session_state(&log, || Ok(true)).unwrap(),
            SessionState::Running
        );
        assert_eq!(
            session_state(&log, || Ok(false)).unwrap(),
            SessionState::Ended
        );

        // A marker wins regardless of liveness.
        fs::write(&log, "done\n__DONE__:7\n").unwrap();
        assert_eq!(
            session_state(&log, || Ok(false)).unwrap(),
            SessionState::Done(7)
        );

        fs::write(&log, "__DONE__:oops\n").unwrap();
        assert_eq!(
            session_state(&log, || Ok(false)).unwrap(),
            SessionState::Ended
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tail_lines_keeps_last_lines_and_trailing_partial_line() {
        let dir = test_dir("tail");
        let log = dir.join("output.log");

        fs::write(&log, "one\ntwo\nthree\n").unwrap();
        assert_eq!(
            tail_lines(&log, 2).unwrap(),
            vec!["two".to_string(), "three".to_string()]
        );

        // A trailing partial line (no final newline) is kept for display.
        fs::write(&log, "one\ntwo").unwrap();
        assert_eq!(
            tail_lines(&log, 2).unwrap(),
            vec!["one".to_string(), "two".to_string()]
        );
        assert_eq!(tail_lines(&log, 1).unwrap(), vec!["two".to_string()]);

        fs::write(&log, "a\nb\nc\nd\n").unwrap();
        assert_eq!(
            tail_lines(&log, 3).unwrap(),
            vec!["b".to_string(), "c".to_string(), "d".to_string()]
        );

        fs::write(&log, "").unwrap();
        assert_eq!(tail_lines(&log, 5).unwrap(), Vec::<String>::new());

        fs::write(&log, "\n").unwrap();
        assert_eq!(tail_lines(&log, 5).unwrap(), vec!["".to_string()]);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tail_lines_drops_leading_fragment_when_log_exceeds_tail_window() {
        let dir = test_dir("tail-truncate");
        let log = dir.join("output.log");

        // 20 lines of 999 'a's plus a newline each (~20000 bytes) exceed
        // LOG_TAIL_BYTES (8 KiB), so the seek lands mid-line.
        let line = "a".repeat(999);
        let mut contents = String::new();
        for _ in 0..20 {
            contents.push_str(&line);
            contents.push('\n');
        }
        fs::write(&log, &contents).unwrap();

        let lines = tail_lines(&log, 5).unwrap();
        assert_eq!(lines.len(), 5);
        for returned in &lines {
            assert_eq!(
                returned.len(),
                999,
                "expected a complete line, not a seek fragment: {returned:?}"
            );
        }

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tail_lines_reads_beyond_the_tail_window() {
        let dir = test_dir("tail-large");
        let log = dir.join("output.log");

        // 2000 lines are more than LOG_TAIL_BYTES (8 KiB), so reading the
        // whole requested 1500 lines needs a window larger than one read.
        let mut contents = String::new();
        for n in 0..2000 {
            contents.push_str(&format!("line {n}\n"));
        }
        fs::write(&log, &contents).unwrap();

        let lines = tail_lines(&log, 1500).unwrap();
        assert_eq!(lines.len(), 1500);
        assert_eq!(lines[0], "line 500");
        assert_eq!(lines[1499], "line 1999");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tail_lines_accepts_a_very_large_line_count() {
        let dir = test_dir("tail-max");
        let log = dir.join("output.log");

        // A line count larger than usize on a 32-bit target must clamp to
        // "every line" rather than truncating through the cast.
        fs::write(&log, "one\ntwo\nthree\n").unwrap();
        assert_eq!(
            tail_lines(&log, u64::MAX).unwrap(),
            vec!["one".to_string(), "two".to_string(), "three".to_string()]
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clean_removes_only_finished_sessions() {
        let root = test_dir("clean");
        let write = |name: &str, log: &str| {
            let dir = root.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("output.log"), log).unwrap();
        };
        write("done_1-1", "ok\n__DONE__:0\n");
        write("ended_2-2", "partial\n");

        let dry = CleanCli {
            older_than: None,
            dry_run: true,
        };
        assert_eq!(
            clean_in(&root, &dry, SystemTime::now(), no_live).unwrap(),
            0
        );
        assert!(root.join("done_1-1").exists());
        assert!(root.join("ended_2-2").exists());

        let real = CleanCli {
            older_than: None,
            dry_run: false,
        };
        assert_eq!(
            clean_in(&root, &real, SystemTime::now(), no_live).unwrap(),
            0
        );
        assert!(!root.join("done_1-1").exists());
        assert!(!root.join("ended_2-2").exists());

        // Removing again is a no-op, not an error.
        assert_eq!(
            clean_in(&root, &real, SystemTime::now(), no_live).unwrap(),
            0
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn removing_finished_state_distinguishes_missing_from_other_errors() {
        let root = test_dir("clean-remove");
        let dir = root.join("done_1-1");

        assert!(!remove_finished_state(&dir).unwrap());

        fs::create_dir_all(&dir).unwrap();
        assert!(remove_finished_state(&dir).unwrap());
        assert!(!dir.exists());

        let not_a_dir = root.join("not-a-dir");
        fs::write(&not_a_dir, "x").unwrap();
        let error = remove_finished_state(&not_a_dir).unwrap_err();
        assert!(error.contains("failed to remove"));
        assert!(not_a_dir.exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clean_older_than_skips_recent_sessions() {
        let root = test_dir("clean-age");
        let dir = root.join("done_1-1");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("output.log"), "ok\n__DONE__:0\n").unwrap();

        let cli = CleanCli {
            older_than: Some(Duration::from_secs(3600)),
            dry_run: false,
        };
        // Fresh mtime: too recent to remove.
        assert_eq!(
            clean_in(&root, &cli, SystemTime::now(), no_live).unwrap(),
            0
        );
        assert!(dir.exists());

        // An hour later the same session is old enough.
        let later = SystemTime::now() + Duration::from_secs(3601);
        assert_eq!(clean_in(&root, &cli, later, no_live).unwrap(), 0);
        assert!(!dir.exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rm_removes_state_and_reports_a_missing_session() {
        let root = test_dir("rm");
        // Unique name so no real tmux session can be mistaken for a running one.
        let name = format!("rmtest_{}", unique_suffix());
        let dir = root.join(&name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("output.log"), "ok\n__DONE__:0\n").unwrap();
        fs::write(dir.join("run.sh"), "#!/usr/bin/env bash\n").unwrap();

        let cli = RmCli {
            session_name: name.clone(),
            force: false,
        };
        assert_eq!(remove_in(&root, &cli, no_live).unwrap(), 0);
        assert!(!dir.exists());

        // A session with no state is exit 3, not a hard error.
        assert_eq!(remove_in(&root, &cli, no_live).unwrap(), 3);

        // A state directory whose log never appeared (tmux killed early) is
        // still removable; the directory is created before tmux starts.
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("run.sh"), "#!/usr/bin/env bash\n").unwrap();
        assert_eq!(remove_in(&root, &cli, no_live).unwrap(), 0);
        assert!(!dir.exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rm_refuses_a_live_task_and_propagates_a_tmux_failure() {
        let root = test_dir("rm-live");
        let dir = root.join("run_1-1");
        fs::create_dir_all(&dir).unwrap();
        let cli = RmCli {
            session_name: "run_1-1".to_string(),
            force: false,
        };

        assert_eq!(
            remove_in(&root, &cli, || Ok(names(&["run_1-1"]))).unwrap(),
            3
        );
        assert!(dir.exists());
        assert_eq!(
            remove_in(&root, &cli, || Err("tmux broke".to_string())).unwrap_err(),
            "tmux broke"
        );
        assert!(dir.exists());

        let missing = RmCli {
            session_name: "gone_2-2".to_string(),
            force: false,
        };
        assert_eq!(
            remove_in(&root, &missing, || panic!(
                "no state, so tmux is never asked"
            ))
            .unwrap(),
            3
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn is_older_than_compares_mtime() {
        let dir = test_dir("age");
        let log = dir.join("output.log");
        fs::write(&log, "x").unwrap();

        assert!(!is_older_than(
            &log,
            Duration::from_secs(60),
            SystemTime::now()
        ));
        assert!(is_older_than(
            &log,
            Duration::from_secs(60),
            SystemTime::now() + Duration::from_secs(61)
        ));
        // A path that cannot be stat'd is never old.
        assert!(!is_older_than(
            &dir.join("missing"),
            Duration::from_secs(1),
            SystemTime::now()
        ));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_empty_or_unset_tag_is_no_tag() {
        assert_eq!(task_tag(None), None);
        assert_eq!(task_tag(Some(OsString::new())), None);
        assert_eq!(
            task_tag(Some(OsString::from("pi:abc"))),
            Some(OsString::from("pi:abc"))
        );
    }

    #[test]
    fn read_tag_returns_the_stored_tag_or_none() {
        let dir = test_dir("tag");
        assert_eq!(read_tag(&dir).unwrap(), None, "no tag file");

        fs::write(dir.join("tag"), "").unwrap();
        assert_eq!(read_tag(&dir).unwrap(), None, "an empty tag file");

        fs::write(dir.join("tag"), "pi:s\tx\n").unwrap();
        assert_eq!(read_tag(&dir).unwrap().as_deref(), Some("pi:s\tx\n"));

        fs::write(dir.join("tag"), b"a\xffb").unwrap();
        assert_eq!(read_tag(&dir).unwrap().as_deref(), Some("a\u{fffd}b"));

        fs::remove_file(dir.join("tag")).unwrap();
        fs::create_dir(dir.join("tag")).unwrap();
        assert!(read_tag(&dir).unwrap_err().contains("failed to read"));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn text_field_escapes_what_would_break_a_column_or_a_line() {
        assert_eq!(text_field("pi:abc-123 café"), "pi:abc-123 café");
        assert_eq!(text_field("a\tb"), "a\\tb");
        assert_eq!(text_field("a\nb"), "a\\nb");
        assert_eq!(text_field("a\rb"), "a\\rb");
        assert_eq!(text_field("a\\b"), "a\\\\b");
        assert_eq!(text_field("\u{1b}[0m"), "\\u{1b}[0m");
        assert_eq!(text_field("\u{7f}\u{85}"), "\\u{7f}\\u{85}");
    }

    #[test]
    fn list_rows_append_a_tag_only_when_there_is_one() {
        let log = Path::new("/s/t/output.log");
        assert_eq!(
            list_text_row("t_1-2", SessionState::Done(3), log, None),
            "t_1-2\tdone 3\t/s/t/output.log"
        );
        assert_eq!(
            list_text_row("t_1-2", SessionState::Running, log, Some("pi:a\tb\nc")),
            "t_1-2\trunning\t/s/t/output.log\tpi:a\\tb\\nc"
        );
        assert_eq!(
            list_json_object("t_1-2", SessionState::Running, log, None),
            r#"{"session":"t_1-2","state":"running","status":null,"log":"/s/t/output.log","tag":null}"#
        );
        assert_eq!(
            list_json_object("t_1-2", SessionState::Done(0), log, Some("pi:\"a\"\tb")),
            r#"{"session":"t_1-2","state":"done","status":0,"log":"/s/t/output.log","tag":"pi:\"a\"\tb"}"#
        );
    }

    #[test]
    fn show_header_adds_a_tag_line_only_when_there_is_one() {
        let log = Path::new("/s/t/output.log");
        assert_eq!(
            show_text_header("t_1-2", SessionState::Ended, log, None),
            "session: t_1-2\nstatus: ended\nlog: /s/t/output.log\n"
        );
        assert_eq!(
            show_text_header("t_1-2", SessionState::Ended, log, Some("pi:a\nb")),
            "session: t_1-2\nstatus: ended\nlog: /s/t/output.log\ntag: pi:a\\nb\n"
        );
    }

    #[test]
    fn show_json_carries_the_tag_or_null_before_the_lines() {
        let log = Path::new("/s/t/output.log");
        let lines = ["a\"b".to_string(), "c".to_string()];
        assert_eq!(
            show_json_object("t_1-2", SessionState::Done(3), log, None, &lines),
            r#"{"session":"t_1-2","state":"done","status":3,"log":"/s/t/output.log","tag":null,"lines":["a\"b","c"]}"#
        );
        assert_eq!(
            show_json_object("t_1-2", SessionState::Ended, log, Some("pi:\"a\"\tb"), &[]),
            r#"{"session":"t_1-2","state":"ended","status":null,"log":"/s/t/output.log","tag":"pi:\"a\"\tb","lines":[]}"#
        );
    }

    #[test]
    fn build_runtime_paths_puts_the_tag_beside_the_script() {
        let root = test_dir("tag-path");
        let paths = build_runtime_paths_in(&root, "build").unwrap();
        assert_eq!(paths.tag_path, paths.script_path.with_file_name("tag"));
        fs::remove_dir_all(root).unwrap();
    }

    fn no_live() -> Result<HashSet<String>, String> {
        Ok(HashSet::new())
    }

    fn names(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn list_sessions_output_is_the_live_set() {
        assert_eq!(
            parse_live_sessions(Some(0), b"a_1-1\nb_2-2\n", b"").unwrap(),
            names(&["a_1-1", "b_2-2"])
        );
        assert_eq!(
            parse_live_sessions(Some(0), b"", b"").unwrap(),
            HashSet::new()
        );
    }

    #[test]
    fn no_tmux_server_is_an_empty_live_set() {
        for stderr in [
            "no server running on /tmp/tmux-1000/default\n",
            "error connecting to /tmp/tmux-1000/default (No such file or directory)\n",
            "error connecting to /tmp/tmux-1000/default (Connection refused)\n",
            "failed to connect to server\n",
        ] {
            assert_eq!(
                parse_live_sessions(Some(1), b"", stderr.as_bytes()).unwrap(),
                HashSet::new(),
                "{stderr}"
            );
        }
    }

    #[test]
    fn any_other_tmux_failure_is_an_error() {
        let error = parse_live_sessions(Some(1), b"", b"unknown option -F\n").unwrap_err();
        assert!(error.contains("unknown option -F"), "{error}");
        assert!(error.contains("exit 1"), "{error}");

        // A server may be running behind a socket this user cannot reach;
        // only a missing or refusing socket means there is none.
        for stderr in [
            "error connecting to /tmp/tmux-1000/default (Permission denied)\n",
            "error connecting to /tmp/tmux-1000/default (Too many open files)\n",
            "error connecting to /tmp/tmux-1000/default\n",
        ] {
            let error = parse_live_sessions(Some(1), b"", stderr.as_bytes()).unwrap_err();
            assert!(error.contains(stderr.trim()), "{error}");
        }

        let error = parse_live_sessions(Some(2), b"", b"no server running on /x\n").unwrap_err();
        assert!(
            error.contains("exit 2"),
            "only exit 1 means no server: {error}"
        );

        let error = parse_live_sessions(None, b"a_1-1\n", b"").unwrap_err();
        assert!(error.contains("signal"), "{error}");
    }

    fn write_task(root: &Path, name: &str, log: &str) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("output.log"), log).unwrap();
    }

    fn entry_states(entries: &[ListEntry]) -> Vec<(String, SessionState)> {
        entries
            .iter()
            .map(|entry| (entry.name.clone(), entry.state))
            .collect()
    }

    #[test]
    fn list_entries_query_liveness_once_and_only_for_unfinished_tasks() {
        let root = test_dir("entries");
        write_task(&root, "a_1-1", "work\n");
        write_task(&root, "b_2-2", "__DONE__:3\n");
        write_task(&root, "c_3-3", "work\n");

        let mut calls = 0;
        let entries = list_entries(&root, list_sessions_in(&root, None), None, || {
            calls += 1;
            Ok(names(&["c_3-3"]))
        })
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(
            entry_states(&entries),
            [
                ("a_1-1".to_string(), SessionState::Ended),
                ("b_2-2".to_string(), SessionState::Done(3)),
                ("c_3-3".to_string(), SessionState::Running),
            ]
        );
        assert_eq!(entries[1].log, root.join("b_2-2").join("output.log"));

        let finished = list_entries(&root, vec!["b_2-2".to_string()], None, || {
            panic!("no unfinished task, so tmux is never asked")
        })
        .unwrap();
        assert_eq!(
            entry_states(&finished),
            [("b_2-2".to_string(), SessionState::Done(3))]
        );

        let error = list_entries(&root, list_sessions_in(&root, None), None, || {
            Err("tmux broke".to_string())
        })
        .unwrap_err();
        assert_eq!(error, "tmux broke");

        fs::remove_dir_all(root).unwrap();
    }

    fn list_args(args: &[&str]) -> Result<ListCli, String> {
        let mut all = vec!["list"];
        all.extend_from_slice(args);
        match parse_args(all.into_iter().map(OsString::from))? {
            CliAction::List(list) => Ok(list),
            other => panic!("expected list action, got {other:?}"),
        }
    }

    #[test]
    fn parses_list_tag_filters() {
        assert_eq!(
            list_args(&["--tag", "pi:1"]).unwrap(),
            ListCli {
                json: false,
                tag: Some(TagFilter::Exact("pi:1".to_string()))
            }
        );
        assert_eq!(
            list_args(&["--tag-prefix", "pi:", "--json"]).unwrap(),
            ListCli {
                json: true,
                tag: Some(TagFilter::Prefix("pi:".to_string()))
            }
        );
        assert_eq!(
            list_args(&["--json", "--tag", "--"]).unwrap().tag,
            Some(TagFilter::Exact("--".to_string())),
            "with no `--` after it, a value of `--` is a tag"
        );
    }

    #[test]
    fn rejects_empty_missing_repeated_or_combined_list_tag_filters() {
        for (args, error) in [
            (&["--tag", ""][..], "--tag needs a value"),
            (&["--tag"], "--tag needs a value"),
            (&["--tag-prefix", ""], "--tag-prefix needs a value"),
            (&["--tag-prefix"], "--tag-prefix needs a value"),
            (
                &["--tag", "a", "--tag-prefix", "b"],
                "--tag and --tag-prefix are mutually exclusive",
            ),
            (
                &["--tag-prefix", "a", "--tag", "b"],
                "--tag and --tag-prefix are mutually exclusive",
            ),
            (&["--tag", "a", "--tag", "b"], "--tag given more than once"),
            (
                &["--tag-prefix", "a", "--tag-prefix", "b"],
                "--tag-prefix given more than once",
            ),
        ] {
            assert_eq!(list_args(args).unwrap_err(), error, "{args:?}");
        }
    }

    #[test]
    fn tag_filters_match_exactly_or_by_prefix_and_never_an_untagged_task() {
        let exact = TagFilter::Exact("pi:1".to_string());
        assert!(exact.matches(Some("pi:1")));
        assert!(!exact.matches(Some("pi:12")));
        assert!(!exact.matches(Some("pi:")));
        assert!(!exact.matches(None));

        let prefix = TagFilter::Prefix("pi:".to_string());
        assert!(prefix.matches(Some("pi:")));
        assert!(prefix.matches(Some("pi:12")));
        assert!(!prefix.matches(Some("p")));
        assert!(!prefix.matches(Some("xpi:1")));
        assert!(!prefix.matches(None));
    }

    #[test]
    fn list_entries_filter_by_tag_before_asking_tmux() {
        let root = test_dir("entries-tag");
        write_task(&root, "a_1-1", "work\n");
        write_task(&root, "b_2-2", "__DONE__:0\n");
        write_task(&root, "c_3-3", "work\n");
        write_task(&root, "d_4-4", "work\n");
        fs::write(root.join("b_2-2").join("tag"), "pi:1").unwrap();
        fs::write(root.join("c_3-3").join("tag"), "pi:12").unwrap();
        fs::write(root.join("d_4-4").join("tag"), "other").unwrap();

        let exact = TagFilter::Exact("pi:1".to_string());
        let entries = list_entries(&root, list_sessions_in(&root, None), Some(&exact), || {
            panic!("the only matching task is done, so tmux is never asked")
        })
        .unwrap();
        assert_eq!(
            entry_states(&entries),
            [("b_2-2".to_string(), SessionState::Done(0))]
        );
        assert_eq!(entries[0].tag.as_deref(), Some("pi:1"));

        let prefix = TagFilter::Prefix("pi:".to_string());
        let entries = list_entries(&root, list_sessions_in(&root, None), Some(&prefix), || {
            Ok(names(&["c_3-3"]))
        })
        .unwrap();
        assert_eq!(
            entry_states(&entries),
            [
                ("b_2-2".to_string(), SessionState::Done(0)),
                ("c_3-3".to_string(), SessionState::Running),
            ]
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn list_entries_recheck_a_dead_task_after_asking_tmux() {
        let root = test_dir("entries-probe");
        write_task(&root, "a_1-1", "work\n");
        write_task(&root, "b_2-2", "work\n");
        write_task(&root, "c_3-3", "work\n");

        let entries = list_entries(&root, list_sessions_in(&root, None), None, || {
            // While tmux is asked: rm removes a, and b finishes.
            fs::remove_dir_all(root.join("a_1-1")).unwrap();
            fs::write(root.join("b_2-2").join("output.log"), "work\n__DONE__:4\n").unwrap();
            Ok(HashSet::new())
        })
        .unwrap();
        assert_eq!(
            entry_states(&entries),
            [
                ("b_2-2".to_string(), SessionState::Done(4)),
                ("c_3-3".to_string(), SessionState::Ended),
            ]
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn list_entries_skip_a_task_removed_after_the_scan() {
        let root = test_dir("entries-gone");
        write_task(&root, "a_1-1", "work\n");
        fs::write(root.join("a_1-1").join("tag"), "pi:x").unwrap();
        let scanned = list_sessions_in(&root, None);
        write_task(&root, "b_2-2", "__DONE__:0\n");
        let mut scanned_with_b = scanned.clone();
        scanned_with_b.push("b_2-2".to_string());
        // rm or clean removed both between the scan and the reads.
        fs::remove_dir_all(root.join("a_1-1")).unwrap();
        fs::remove_dir_all(root.join("b_2-2")).unwrap();

        let entries = list_entries(&root, scanned_with_b, None, || {
            panic!("a removed task needs no liveness")
        })
        .unwrap();
        assert!(entries.is_empty(), "{:?}", entry_states(&entries));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clean_keeps_a_live_session_and_propagates_a_tmux_failure() {
        let root = test_dir("clean-live");
        write_task(&root, "done_1-1", "ok\n__DONE__:0\n");
        write_task(&root, "run_2-2", "work\n");
        let real = CleanCli {
            older_than: None,
            dry_run: false,
        };

        let error = clean_in(&root, &real, SystemTime::now(), || {
            Err("tmux broke".to_string())
        })
        .unwrap_err();
        assert_eq!(error, "tmux broke");
        assert!(root.join("done_1-1").exists());
        assert!(root.join("run_2-2").exists());

        // A marker can precede the hook that keeps the session alive.
        let mut calls = 0;
        let live = || {
            calls += 1;
            Ok(names(&["done_1-1", "run_2-2"]))
        };
        assert_eq!(clean_in(&root, &real, SystemTime::now(), live).unwrap(), 0);
        assert_eq!(calls, 1);
        assert!(root.join("done_1-1").exists());
        assert!(root.join("run_2-2").exists());

        fs::remove_dir_all(root.join("done_1-1")).unwrap();
        fs::remove_dir_all(root.join("run_2-2")).unwrap();
        clean_in(&root, &real, SystemTime::now(), || {
            panic!("nothing to clean, so tmux is never asked")
        })
        .unwrap();

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_liveness_error_fails_state_and_wait() {
        let dir = test_dir("alive-error");
        let log = dir.join("output.log");
        fs::write(&log, "work\n").unwrap();

        assert_eq!(
            session_state(&log, || Err("tmux broke".to_string())).unwrap_err(),
            "tmux broke"
        );
        assert_eq!(
            poll_until_done(&log, || Err("tmux broke".to_string()), None).unwrap_err(),
            "tmux broke"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    fn test_dir(label: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("tmux-run-test-{label}-{}", unique_suffix()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
