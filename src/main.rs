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
/// The version of `meta.json`'s layout; a reader ignores fields it does not
/// know and refuses a schema it does not.
const META_SCHEMA: u32 = 1;

/// Makes every suffix unique within this process, whatever the clock reports.
static SUFFIX_SEQ: AtomicU64 = AtomicU64::new(0);

const COMPLETION_BASH: &str = include_str!("../completions/tmux-run.bash");
const COMPLETION_ZSH: &str = include_str!("../completions/_tmux-run");
const COMPLETION_FISH: &str = include_str!("../completions/tmux-run.fish");

const HELP: &str =
    "Usage: tmux-run <task-name> [--tag <tag>] [--on-exit <shell-command>] -- <command> [args...]
       tmux-run --name <session> [--tag <tag>] [--on-exit <shell-command>] -- <command> [args...]
       tmux-run wait <session-name> [--timeout <seconds>]
       tmux-run list [--json] [--tag <tag> | --tag-prefix <prefix>]
       tmux-run show <session-name> [--lines <n>] [--json]
       tmux-run status [--json] <session-name>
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
  --name <session>     Use <session> verbatim as the session name, instead of a
                       <task-name>: ASCII letters, digits, - and _; refused if
                       a tmux session or tmux-run state by that name exists
  --tag <tag>          Store <tag> with the task for list and show; overrides
                       TMUX_RUN_TAG
  --on-exit <cmd>      Run <cmd> under bash once the marker is written, with
                       TMUX_RUN_STATUS, TMUX_RUN_SESSION and TMUX_RUN_LOG set;
                       its output goes to hook.log beside output.log
  --                   Separates tmux-run arguments from the command
  <command> [args...]  Command and arguments to run under bash
  A <task-name> or <session> starting with _keeper- is refused: the prefix is
  reserved for private tmux server keeper sessions.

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

Status subcommand:
  tmux-run status <session-name>          Show one task's state, launch metadata and hook outcome
  tmux-run status --json <session-name>   Print the same as one JSON object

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
              no state for a session (status, rm), or a running task without --force (rm)
  2           usage error, a --name that is taken, or tmux failed (other than
              no server running)
  1           --check found the installed file missing or stale

Examples:
  tmux-run build -- cargo test
  tmux-run build --on-exit 'notify-send \"build: $TMUX_RUN_STATUS\"' -- cargo test
  tmux-run wait build_1234-5678 --timeout 600
  tmux-run list
  tmux-run list --json
  tmux-run build --tag pi:1234 -- cargo test
  tmux-run --name ci-build -- cargo test
  tmux-run list --tag-prefix pi:
  tmux-run show build_1234-5678
  tmux-run show build_1234-5678 --lines 20 --json
  tmux-run status --json build_1234-5678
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
    Status(StatusCli),
    Clean(CleanCli),
    Rm(RmCli),
    Completion(CompletionCli),
    CompleteSessions(Option<OsString>),
}

#[derive(Debug, PartialEq, Eq)]
struct Cli {
    task_name: String,
    /// `task_name` came from `--name` and is the session name itself, not a
    /// base for one.
    exact: bool,
    command: Vec<OsString>,
    on_exit: Option<OsString>,
    tag: Option<OsString>,
}

/// A shell command run once the task's marker is written, where its output
/// goes, and where its exit status is recorded. See `render_script`.
struct Hook<'a> {
    command: &'a OsStr,
    session: &'a str,
    log: &'a Path,
    hook_log: &'a Path,
    status_file: &'a Path,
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
struct StatusCli {
    session_name: String,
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
    hook_status_path: PathBuf,
    ended_at_path: PathBuf,
    tag_path: PathBuf,
    meta_path: PathBuf,
}

fn main() {
    match run() {
        Ok(code) => process::exit(code),
        Err(err) => {
            eprintln!("error: {err}");
            eprintln!(
                "usage: tmux-run <task-name> [--tag <tag>] [--on-exit <shell-command>] -- <command> [args...]"
            );
            eprintln!(
                "       tmux-run --name <session> [--tag <tag>] [--on-exit <shell-command>] -- <command> [args...]"
            );
            eprintln!("       tmux-run wait <session-name> [--timeout <seconds>]");
            eprintln!("       tmux-run list [--json] [--tag <tag> | --tag-prefix <prefix>]");
            eprintln!("       tmux-run show <session-name> [--lines <n>] [--json]");
            eprintln!("       tmux-run status [--json] <session-name>");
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
        CliAction::Status(status) => run_status(&status),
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

fn run_status(cli: &StatusCli) -> Result<i32, String> {
    let name = &cli.session_name;
    let Some(status) = inspect_task(&state_root(), name, || session_alive(name))? else {
        eprintln!("error: no state for {name}");
        return Ok(3);
    };
    if cli.json {
        println!("{}", status_json_object(name, &status));
    } else {
        print!("{}", status_text(name, &status));
    }
    Ok(0)
}

/// What `status` reports about one task.
#[derive(Debug, PartialEq)]
struct TaskStatus {
    state: SessionState,
    /// `None` for a task started before tmux-run wrote `meta.json`.
    meta: Option<Meta>,
    tag: Option<String>,
    ended_at: Option<String>,
    hook: HookStatus,
    log: PathBuf,
    log_present: bool,
    hook_log: Option<PathBuf>,
}

/// Where a task's `--on-exit` hook stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HookStatus {
    /// The task has no hook.
    None,
    /// The hook has not finished: the command or the hook is still running.
    Pending,
    Ok,
    Failed,
    /// Nothing says: a task from before `meta.json`, or one whose session
    /// ended before its hook recorded an outcome.
    Unknown,
}

impl HookStatus {
    fn from_code(code: u8) -> Self {
        if code == 0 {
            HookStatus::Ok
        } else {
            HookStatus::Failed
        }
    }

    fn word(self) -> &'static str {
        match self {
            HookStatus::None => "none",
            HookStatus::Pending => "pending",
            HookStatus::Ok => "ok",
            HookStatus::Failed => "failed",
            HookStatus::Unknown => "unknown",
        }
    }
}

/// One task's status from its state directory under `root`, or `None` when it
/// has no state. Only that directory is read. `alive` is asked at most once,
/// and only when the answer matters: the task has no marker, or it has a hook
/// that has recorded no outcome. A tmux failure is an error, never a dead
/// session. As in `list_entries`, asking takes time, so a record that says the
/// task or its hook finished is read again before trusting a dead session.
fn inspect_task(
    root: &Path,
    name: &str,
    alive: impl FnOnce() -> Result<bool, String>,
) -> Result<Option<TaskStatus>, String> {
    let dir = root.join(name);
    // The directory is created before tmux starts, so it is the existence
    // check, as in `rm`; `output.log` is created once tmux has started.
    if !dir.is_dir() {
        return Ok(None);
    }
    let meta = read_meta(&dir, name)?;
    let tag = read_tag(&dir)?;
    let log = dir.join("output.log");
    let hook_status_path = dir.join("hook.status");

    let mut alive = Some(alive);
    let mut known = None;
    let mut is_alive = || -> Result<bool, String> {
        if let Some(answer) = known {
            return Ok(answer);
        }
        let ask = alive.take().ok_or("tmux was already asked")?;
        let answer = ask()?;
        known = Some(answer);
        Ok(answer)
    };

    let state = match read_done_marker(&log)? {
        Some(status) => SessionState::Done(status),
        None if is_alive()? => SessionState::Running,
        None => read_done_marker(&log)?.map_or(SessionState::Ended, SessionState::Done),
    };
    let has_hook = meta.as_ref().map(|meta| meta.has_hook);
    let hook = match has_hook {
        None => HookStatus::Unknown,
        Some(false) => HookStatus::None,
        Some(true) => match read_hook_status(&hook_status_path)? {
            Some(code) => HookStatus::from_code(code),
            // The marker precedes the hook, so a live session with a marker
            // is a hook still running.
            None if is_alive()? => HookStatus::Pending,
            None => read_hook_status(&hook_status_path)?
                .map_or(HookStatus::Unknown, HookStatus::from_code),
        },
    };
    // The hook runs after the marker, so a hook outcome read after the task
    // looked running means the command finished in between: read the marker
    // again rather than pair `running` with a finished hook. A hook record
    // with no marker left to read still means the command is over.
    let state = match (state, hook) {
        (SessionState::Running, HookStatus::Ok | HookStatus::Failed) => {
            read_done_marker(&log)?.map_or(SessionState::Ended, SessionState::Done)
        }
        (state, _) => state,
    };
    // Read after the marker: the wrapper writes `ended_at` before it, so a
    // task seen done has its end time.
    let ended_at = read_ended_at(&dir)?;
    let log_present = log.is_file();
    // Removed while it was read (a concurrent `rm` or `clean`): no state.
    if !dir.is_dir() {
        return Ok(None);
    }
    let hook_log = dir.join("hook.log");
    let hook_log =
        (has_hook == Some(true) || (meta.is_none() && hook_log.is_file())).then_some(hook_log);

    Ok(Some(TaskStatus {
        state,
        meta,
        tag,
        ended_at,
        hook,
        log,
        log_present,
        hook_log,
    }))
}

/// The hook's exit status the wrapper recorded in `hook.status`, or `None`
/// before it has.
fn read_hook_status(path: &Path) -> Result<Option<u8>, String> {
    match fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            text.trim()
                .parse()
                .map(Some)
                .map_err(|_| format!("invalid {}: {:?}", path.display(), text))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("failed to read {}: {err}", path.display())),
    }
}

/// When the command ended, as the wrapper recorded it in `ended_at`.
fn read_ended_at(dir: &Path) -> Result<Option<String>, String> {
    let path = dir.join("ended_at");
    match fs::read(&path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let text = text.trim();
            Ok((!text.is_empty()).then(|| text.to_string()))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("failed to read {}: {err}", path.display())),
    }
}

fn json_or_null(value: Option<&str>) -> String {
    value.map_or_else(|| "null".to_string(), json_string)
}

fn status_json_object(name: &str, status: &TaskStatus) -> String {
    let meta = status.meta.as_ref();
    let argv = meta.map(|meta| &meta.argv).map_or_else(
        || "null".to_string(),
        |argv| {
            let items: Vec<String> = argv.iter().map(|arg| json_string(arg)).collect();
            format!("[{}]", items.join(","))
        },
    );
    format!(
        "{{\"session\":{},\"task\":{},\"state\":{},\"exit_status\":{},\"tag\":{},\"cwd\":{},\"argv\":{},\"created_at\":{},\"ended_at\":{},\"hook_status\":{},\"log_present\":{},\"log\":{},\"hook_log\":{}}}",
        json_string(name),
        json_or_null(meta.map(|meta| meta.task.as_str())),
        json_string(status.state.state_word()),
        json_status(status.state.status()),
        json_or_null(status.tag.as_deref()),
        json_or_null(meta.map(|meta| meta.cwd.as_str())),
        argv,
        json_or_null(meta.map(|meta| meta.created_at.as_str())),
        json_or_null(status.ended_at.as_deref()),
        json_string(status.hook.word()),
        status.log_present,
        json_string(&status.log.display().to_string()),
        json_or_null(
            status
                .hook_log
                .as_ref()
                .map(|path| path.display().to_string())
                .as_deref()
        ),
    )
}

/// `status`'s text form: one `key: value` line per field, keyed as in the
/// JSON, each value escaped with `text_field` so it stays on its line. A field
/// with no value has no line.
fn status_text(name: &str, status: &TaskStatus) -> String {
    let meta = status.meta.as_ref();
    let argv = meta.map(|meta| {
        meta.argv
            .iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ")
    });
    let fields = [
        ("session", Some(name.to_string())),
        ("task", meta.map(|meta| meta.task.clone())),
        ("state", Some(status.state.state_word().to_string())),
        (
            "exit_status",
            status.state.status().map(|code| code.to_string()),
        ),
        ("tag", status.tag.clone()),
        ("cwd", meta.map(|meta| meta.cwd.clone())),
        ("argv", argv),
        ("created_at", meta.map(|meta| meta.created_at.clone())),
        ("ended_at", status.ended_at.clone()),
        ("hook_status", Some(status.hook.word().to_string())),
        ("log_present", Some(status.log_present.to_string())),
        ("log", Some(status.log.display().to_string())),
        (
            "hook_log",
            status
                .hook_log
                .as_ref()
                .map(|path| path.display().to_string()),
        ),
    ];
    let mut text = String::new();
    for (key, value) in fields {
        if let Some(value) = value {
            text.push_str(&format!("{key}: {}\n", text_field(&value)));
        }
    }
    text
}

/// What `meta.json` records about a task as it starts.
struct LaunchMeta<'a> {
    session: &'a str,
    task: &'a str,
    tag: Option<&'a OsStr>,
    cwd: &'a Path,
    argv: &'a [OsString],
    created_at: &'a str,
    has_hook: bool,
}

/// `meta.json`: one JSON object and a newline. Bytes that are not valid UTF-8
/// are stored as U+FFFD; `run.sh` and `tag` keep the exact bytes.
fn meta_json(meta: &LaunchMeta) -> String {
    let lossy = |bytes: &[u8]| json_string(&String::from_utf8_lossy(bytes));
    let argv: Vec<String> = meta.argv.iter().map(|arg| lossy(arg.as_bytes())).collect();
    format!(
        "{{\"schema\":{META_SCHEMA},\"session\":{},\"task\":{},\"tag\":{},\"cwd\":{},\"argv\":[{}],\"created_at\":{},\"has_hook\":{}}}\n",
        json_string(meta.session),
        json_string(meta.task),
        meta.tag
            .map_or_else(|| "null".to_string(), |tag| lossy(tag.as_bytes())),
        lossy(meta.cwd.as_os_str().as_bytes()),
        argv.join(","),
        json_string(meta.created_at),
        meta.has_hook,
    )
}

/// The fields of `meta.json` that `status` reports. The tag is read from
/// `tag`, which `list` and `show` read too.
#[derive(Debug, PartialEq)]
struct Meta {
    task: String,
    cwd: String,
    argv: Vec<String>,
    created_at: String,
    has_hook: bool,
}

/// The launch record in `dir/meta.json` for `session`, or `None` for a task
/// started before tmux-run wrote one. It is written whole by a rename, so a
/// file that does not parse, or does not describe this task, is damaged or
/// foreign rather than half-written, and is an error.
fn read_meta(dir: &Path, session: &str) -> Result<Option<Meta>, String> {
    let path = dir.join("meta.json");
    match fs::read(&path) {
        Ok(bytes) => parse_meta(&bytes, session)
            .map(Some)
            .map_err(|err| format!("invalid {}: {err}", path.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("failed to read {}: {err}", path.display())),
    }
}

/// Read a schema-1 `meta.json` for `session`. Every field schema 1 defines
/// must be present with its type, `session` must be `session`, and
/// `created_at` must be a timestamp as `utc_timestamp` writes it; a key
/// schema 1 does not define is ignored, so a later writer can add one.
fn parse_meta(bytes: &[u8], session: &str) -> Result<Meta, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8".to_string())?;
    let json = parse_json(text)?;
    if !matches!(json, Json::Object(_)) {
        return Err("not a JSON object".to_string());
    }
    match json.get("schema") {
        Some(Json::Number(schema)) if *schema == META_SCHEMA.to_string() => {}
        Some(Json::Number(schema)) => return Err(format!("unsupported schema {schema}")),
        _ => return Err("no schema".to_string()),
    }
    let invalid = |key: &str| format!("missing or invalid `{key}`");
    let string = |key: &str| match json.get(key) {
        Some(Json::String(value)) => Ok(value.clone()),
        _ => Err(invalid(key)),
    };

    let recorded = string("session")?;
    if recorded != session {
        return Err(format!("records session {recorded:?}, not {session:?}"));
    }
    if !matches!(json.get("tag"), Some(Json::String(_) | Json::Null)) {
        return Err(invalid("tag"));
    }
    let argv = match json.get("argv") {
        Some(Json::Array(items)) => items
            .iter()
            .map(|item| match item {
                Json::String(arg) => Ok(arg.clone()),
                _ => Err(invalid("argv")),
            })
            .collect::<Result<_, _>>()?,
        _ => return Err(invalid("argv")),
    };
    let created_at = string("created_at")?;
    if !is_utc_timestamp(&created_at) {
        return Err(invalid("created_at"));
    }
    let has_hook = match json.get("has_hook") {
        Some(Json::Bool(has_hook)) => *has_hook,
        _ => return Err(invalid("has_hook")),
    };
    Ok(Meta {
        task: string("task")?,
        cwd: string("cwd")?,
        argv,
        created_at,
        has_hook,
    })
}

/// Whether `text` is a real UTC time in the form `utc_timestamp` writes,
/// `YYYY-MM-DDTHH:MM:SSZ`.
fn is_utc_timestamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    let shaped = bytes.len() == 20
        && bytes.iter().enumerate().all(|(at, byte)| match at {
            4 | 7 => *byte == b'-',
            10 => *byte == b'T',
            13 | 16 => *byte == b':',
            19 => *byte == b'Z',
            _ => byte.is_ascii_digit(),
        });
    if !shaped {
        return false;
    }
    let number = |range: std::ops::Range<usize>| text[range].parse::<u64>().unwrap_or(u64::MAX);
    let (year, month, day) = (number(0..4), number(5..7), number(8..10));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days_in_month).contains(&day)
        && number(11..13) <= 23
        && number(14..16) <= 59
        && number(17..19) <= 59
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
    // Read before any state exists, so a failure leaves nothing behind.
    let cwd =
        env::current_dir().map_err(|err| format!("failed to read the current directory: {err}"))?;
    let paths = if cli.exact {
        claim_session(&cli.task_name)?
    } else {
        build_runtime_paths(&cli.task_name)
            .map_err(|err| format!("failed to prepare paths: {err}"))?
    };
    let hook = cli.on_exit.as_deref().map(|command| Hook {
        command,
        session: &paths.session_name,
        log: &paths.log_path,
        hook_log: &paths.hook_log_path,
        status_file: &paths.hook_status_path,
    });
    let script = render_script(&cli.command, &paths.ended_at_path, hook.as_ref());
    let meta = meta_json(&LaunchMeta {
        session: &paths.session_name,
        task: &cli.task_name,
        tag,
        cwd: &cwd,
        argv: &cli.command,
        created_at: &utc_timestamp(SystemTime::now()),
        has_hook: hook.is_some(),
    });

    if let Err(err) = launch_task(&paths, &script, tag, meta.as_bytes(), &cwd) {
        remove_state_dir(&paths);
        return Err(err);
    }

    println!("session: {}", paths.session_name);
    println!("log: {}", paths.log_path.display());
    println!("show: tmux-run show {}", shell_quote(&paths.session_name));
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

/// Write the script, the tag and `meta.json`, then start the tmux session.
/// All three are on disk before the session exists, so a running task always
/// has them. Splitting this from `start_task` lets a failure unwind the state
/// directory the caller created.
fn launch_task(
    paths: &RuntimePaths,
    script: &[u8],
    tag: Option<&OsStr>,
    meta: &[u8],
    cwd: &Path,
) -> Result<(), String> {
    fs::write(&paths.script_path, script)
        .map_err(|err| format!("failed to write {}: {err}", paths.script_path.display()))?;
    if let Some(tag) = tag {
        fs::write(&paths.tag_path, tag.as_bytes())
            .map_err(|err| format!("failed to write {}: {err}", paths.tag_path.display()))?;
    }
    write_atomically(&paths.meta_path, meta)
        .map_err(|err| format!("failed to write {}: {err}", paths.meta_path.display()))?;

    let mut runner = Vec::new();
    runner.extend_from_slice(b"bash ");
    runner.extend_from_slice(&quote_bytes(paths.script_path.as_os_str().as_bytes()));
    runner.extend_from_slice(b" >");
    runner.extend_from_slice(&quote_bytes(paths.log_path.as_os_str().as_bytes()));
    runner.extend_from_slice(b" 2>&1");
    let runner = OsString::from_vec(runner);

    let output = Command::new("tmux")
        .args(new_session_args(&paths.session_name, cwd, &runner))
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
    if matches!(
        first.as_str(),
        "wait" | "list" | "show" | "status" | "clean" | "rm"
    ) {
        let rest: Vec<OsString> = args.collect();
        if starts_a_task(&rest) {
            return parse_run(Some(first), rest.into_iter());
        }
        let rest = rest.into_iter();
        return match first.as_str() {
            "wait" => parse_wait_subcommand(rest),
            "list" => parse_list(rest),
            "show" => parse_show_subcommand(rest),
            "status" => parse_status(rest),
            "clean" => parse_clean(rest),
            _ => parse_rm_subcommand(rest),
        };
    }
    if matches!(first.as_str(), "--name" | "--tag" | "--on-exit") {
        let options: Vec<OsString> = std::iter::once(OsString::from(&first))
            .chain(args)
            .collect();
        if gives_a_name(&options) {
            return parse_run(None, options.into_iter());
        }
        // A task named `--tag` or `--on-exit`, as before `--name` existed.
        return parse_run(Some(first), options.into_iter().skip(1));
    }
    if first == "completion" {
        return parse_completion(args);
    }
    if first == "__complete" {
        return parse_complete(args);
    }

    parse_run(Some(first), args)
}

/// Whether the arguments after a subcommand's name start a task named after
/// it instead: zero or more run options (`--on-exit <cmd>`, `--tag <tag>`,
/// `--name <session>`), then `--`. No subcommand takes `--`, so
/// `list --tag foo -- <cmd>` is a task named `list` while `list --tag foo`
/// filters the list. A `--name` there is refused by `parse_run`.
fn starts_a_task(rest: &[OsString]) -> bool {
    let mut options = rest.iter().step_by(2);
    options
        .find(|arg| !is_run_option(arg))
        .is_some_and(|arg| arg == "--")
}

fn is_run_option(arg: &OsStr) -> bool {
    arg == "--on-exit" || arg == "--tag" || arg == "--name"
}

/// Whether run options that open the command line include `--name`, so they
/// start a task without a positional task name. Without one, a leading
/// `--tag` or `--on-exit` is a task named after it, as before `--name`.
fn gives_a_name(options: &[OsString]) -> bool {
    options
        .iter()
        .step_by(2)
        .take_while(|arg| is_run_option(arg))
        .any(|arg| arg == "--name")
}

/// The prefix of private tmux server keeper sessions; tmux-run never starts a
/// task whose name or session name could collide with or manage one.
const RESERVED_PREFIX: &str = "_keeper-";

fn refuse_reserved(name: &str) -> Result<(), String> {
    if name.starts_with(RESERVED_PREFIX) {
        return Err(format!(
            "{name:?} starts with `{RESERVED_PREFIX}`, which is reserved for tmux server keeper sessions"
        ));
    }
    Ok(())
}

/// The session name `--name` gives, used verbatim: it must be one tmux-run
/// would accept from `wait` and the other subcommands, and not reserved.
fn exact_session_name(value: OsString) -> Result<String, String> {
    let name = value
        .into_string()
        .map_err(|_| "--name must be valid UTF-8".to_string())?;
    if !is_valid_session_name(&name) {
        return Err(format!(
            "invalid session name {name:?}: use ASCII letters, digits, `-` and `_`, at most 128 bytes"
        ));
    }
    refuse_reserved(&name)?;
    Ok(name)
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

/// Parse a task's run options up to `--`. `task_name` is the positional task
/// name, or `None` when the options name the session with `--name`.
fn parse_run(
    task_name: Option<String>,
    mut args: impl Iterator<Item = OsString>,
) -> Result<CliAction, String> {
    if let Some(task_name) = &task_name {
        if task_name.is_empty() {
            return Err("task name must not be empty".to_string());
        }
        refuse_reserved(task_name)?;
    }

    let mut on_exit = None;
    let mut tag = None;
    let mut name = None;
    loop {
        match args.next() {
            Some(separator) if separator == "--" => break,
            Some(flag) if flag == "--name" => {
                if task_name.is_some() {
                    return Err("--name cannot be combined with a task name".to_string());
                }
                let value = args
                    .next()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| "--name needs a session name".to_string())?;
                if name.replace(value).is_some() {
                    return Err("--name given more than once".to_string());
                }
            }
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

    let (task_name, exact) = match (task_name, name) {
        (Some(task_name), _) => (task_name, false),
        (None, Some(name)) => (exact_session_name(name)?, true),
        (None, None) => return Err("missing task name or --name".to_string()),
    };
    parse_command(task_name, exact, on_exit, tag, args)
}

fn parse_command(
    task_name: String,
    exact: bool,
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
        exact,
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

/// `status [--json] <session>`. `--json` may come before or after the name;
/// any other word is the session name, so a name that starts with `-` (a task
/// named `-x`) still reads as one.
fn parse_status(args: impl Iterator<Item = OsString>) -> Result<CliAction, String> {
    let mut json = false;
    let mut session_name = None;
    for arg in args {
        let arg = arg
            .into_string()
            .map_err(|_| "arguments must be valid UTF-8".to_string())?;
        match arg.as_str() {
            "--json" => json = true,
            "--help" | "-h" => return Ok(CliAction::Help),
            _ if session_name.is_some() => {
                return Err(format!("unexpected argument for status: {arg}"));
            }
            _ if !is_valid_session_name(&arg) => {
                return Err(format!("invalid session name: {arg}"));
            }
            _ => session_name = Some(arg),
        }
    }
    let session_name =
        session_name.ok_or_else(|| "missing session name after `status`".to_string())?;
    Ok(CliAction::Status(StatusCli { session_name, json }))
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
    Ok(runtime_paths(&dir, session_name))
}

/// The paths of every record in a task's state directory `dir`.
fn runtime_paths(dir: &Path, session_name: String) -> RuntimePaths {
    RuntimePaths {
        session_name,
        script_path: dir.join("run.sh"),
        log_path: dir.join("output.log"),
        hook_log_path: dir.join("hook.log"),
        hook_status_path: dir.join("hook.status"),
        ended_at_path: dir.join("ended_at"),
        tag_path: dir.join("tag"),
        meta_path: dir.join("meta.json"),
    }
}

/// Claim `session_name`, from `--name`, for a new task. It is refused while
/// tmux has a session by that name or tmux-run state for it exists, and
/// nothing of either is touched: tmux is asked first, so a refused name leaves
/// no state behind, and the state directory is then created exclusively.
fn claim_session(session_name: &str) -> Result<RuntimePaths, String> {
    if session_alive(session_name)? {
        return Err(format!(
            "session {session_name} is taken: a tmux session with that name exists"
        ));
    }
    let root = state_root();
    claim_runtime_paths_in(&root, session_name).map_err(|err| {
        let dir = root.join(session_name);
        if err.kind() == io::ErrorKind::AlreadyExists {
            format!(
                "session {session_name} is taken: tmux-run state exists at {}",
                dir.display()
            )
        } else {
            format!("failed to create {}: {err}", dir.display())
        }
    })
}

/// Create `root/session_name` for a task started with `--name` and return the
/// paths into it. Unlike `build_runtime_paths_in` the directory must not
/// exist yet: it fails with `AlreadyExists` rather than reuse another task's
/// state.
fn claim_runtime_paths_in(root: &Path, session_name: &str) -> io::Result<RuntimePaths> {
    fs::create_dir_all(root)?;
    let dir = root.join(session_name);
    fs::create_dir(&dir)?;
    Ok(runtime_paths(&dir, session_name.to_string()))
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
/// session is alive. Each check is anchored to the start of tmux's message,
/// and a reason to its end, because the socket path between can contain any
/// text. `failed to connect to server` is older tmux. `error connecting`
/// counts only for a socket that is missing or refuses connections: any other
/// reason, such as `Permission denied`, can hide a running server.
fn means_no_server(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let line = line.trim();
        line.starts_with("no server running on ")
            || line == "failed to connect to server"
            || (line.starts_with("error connecting to ")
                && (line.ends_with("(No such file or directory)")
                    || line.ends_with("(Connection refused)")))
    })
}

/// Whether tmux has a session named exactly `session_name`, from one
/// `tmux has-session` call about that session alone, as `status` needs; a
/// tmux failure is an error, as in `session_exists`.
fn session_alive(session_name: &str) -> Result<bool, String> {
    let output = Command::new("tmux")
        .args(["has-session", "-t"])
        .arg(format!("={session_name}"))
        .output()
        .map_err(|err| format!("failed to run tmux: {err}"))?;
    parse_has_session(output.status.code(), &output.stderr)
}

/// Read `tmux has-session`'s result: exit 0 is alive; exit 1 saying the
/// session is not found, or that no server is running, is not alive; any
/// other failure is an error. `code` is `None` when tmux was killed by a
/// signal.
fn parse_has_session(code: Option<i32>, stderr: &[u8]) -> Result<bool, String> {
    if code == Some(0) {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(stderr);
    let not_found = stderr
        .lines()
        .any(|line| line.trim().starts_with("can't find session: "));
    if code == Some(1) && (not_found || means_no_server(&stderr)) {
        return Ok(false);
    }
    Err(format!(
        "tmux has-session failed ({}): {}",
        exit_description(code),
        stderr.trim()
    ))
}

/// How a tmux run ended, for an error message.
fn exit_description(code: Option<i32>) -> String {
    code.map_or_else(
        || "killed by a signal".to_string(),
        |code| format!("exit {code}"),
    )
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
    Err(format!(
        "tmux list-sessions failed ({}): {}",
        exit_description(code),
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

/// The task's wrapper: run the command, record when it ended, append the
/// marker, run the hook if there is one and record its exit status, and exit
/// with the command's status. The hook comes after the marker, so `wait`
/// returns as soon as the command ends and a slow or failing hook neither
/// delays it nor changes the status. Its output goes to its own log, because
/// the marker must stay the last line of `output.log`. `ended_at` is written
/// before the marker, so a task with a marker has it; each record is a temp
/// file renamed into place, so a reader never sees half of one, and a failure
/// to write it is silent, so it never adds to the log or changes the status.
/// `BASH_ENV` can turn on `errexit` before the script runs; the script turns
/// it off, and each record ends in `|| true` as well, so neither a failing
/// command nor a failing record stops the marker.
fn render_script(command: &[OsString], ended_at: &Path, hook: Option<&Hook>) -> Vec<u8> {
    let mut script = Vec::new();
    script.extend_from_slice(b"#!/usr/bin/env bash\nset +e -uo pipefail\ncmd=(");
    for arg in command {
        script.push(b' ');
        script.extend_from_slice(&quote_bytes(arg.as_os_str().as_bytes()));
    }
    script.extend_from_slice(b" )\n\"${cmd[@]}\"\nstatus=$?\n");
    push_atomic_record(&mut script, b"date -u '+%Y-%m-%dT%H:%M:%SZ'", ended_at);
    script.extend_from_slice(b"printf '__DONE__:%s\\n' \"$status\"\n");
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
        script.extend_from_slice(b" 2>&1\nhook_status=$?\n");
        push_atomic_record(
            &mut script,
            b"printf '%s\\n' \"$hook_status\"",
            hook.status_file,
        );
    }
    script.extend_from_slice(b"exit \"$status\"\n");
    script
}

/// One wrapper line that writes `producer`'s stdout to `<path>.tmp` and renames
/// it to `path`, with every error, a failed redirect included, discarded, and
/// a status that is always 0.
fn push_atomic_record(script: &mut Vec<u8>, producer: &[u8], path: &Path) {
    let tmp = quote_bytes(&temp_path(path).into_os_string().into_vec());
    script.extend_from_slice(b"{ ");
    script.extend_from_slice(producer);
    script.extend_from_slice(b" >");
    script.extend_from_slice(&tmp);
    script.extend_from_slice(b" && mv -f ");
    script.extend_from_slice(&tmp);
    script.push(b' ');
    script.extend_from_slice(&quote_bytes(path.as_os_str().as_bytes()));
    script.extend_from_slice(b"; } </dev/null >/dev/null 2>&1 || true\n");
}

/// `<path>.tmp`, where a record is written before it is renamed to `path`.
fn temp_path(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

/// Write `contents` to `path` through `<path>.tmp`, synced before it is renamed
/// into place, so a reader sees the old file or the whole new one, never part
/// of it. The temp file is removed when the write fails.
fn write_atomically(path: &Path, contents: &[u8]) -> io::Result<()> {
    let tmp = temp_path(path);
    let written = fs::File::create(&tmp).and_then(|mut file| {
        io::Write::write_all(&mut file, contents)?;
        file.sync_all()
    });
    match written.and_then(|()| fs::rename(&tmp, path)) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(err)
        }
    }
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

/// A parsed JSON value, enough to read back `meta.json`. A number keeps its
/// text, since only `schema` is one and it is compared exactly.
#[derive(Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    /// An object's value for `key`; the last one when it repeats.
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(fields) => fields
                .iter()
                .rev()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }
}

/// Deeper nesting than this is refused rather than risking the stack.
const JSON_MAX_DEPTH: usize = 32;

/// Parse one JSON document (RFC 8259), surrounded by optional whitespace.
fn parse_json(text: &str) -> Result<Json, String> {
    let mut parser = JsonParser {
        bytes: text.as_bytes(),
        at: 0,
    };
    let value = parser.value(0)?;
    parser.skip_whitespace();
    if parser.at != parser.bytes.len() {
        return Err(parser.error("trailing characters"));
    }
    Ok(value)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl JsonParser<'_> {
    fn error(&self, what: &str) -> String {
        format!("{what} at byte {}", self.at)
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    /// Step past `byte` after optional whitespace, or fail.
    fn expect(&mut self, byte: u8) -> Result<(), String> {
        self.skip_whitespace();
        if self.peek() == Some(byte) {
            self.at += 1;
            Ok(())
        } else {
            Err(self.error(&format!("expected `{}`", char::from(byte))))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > JSON_MAX_DEPTH {
            return Err(self.error("nesting too deep"));
        }
        self.skip_whitespace();
        match self.peek() {
            Some(b'n') => self.literal("null", Json::Null),
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'"') => self.string().map(Json::String),
            Some(b'[') => self.array(depth),
            Some(b'{') => self.object(depth),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(self.error("expected a value")),
        }
    }

    fn literal(&mut self, word: &str, value: Json) -> Result<Json, String> {
        if self.bytes[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            Ok(value)
        } else {
            Err(self.error("invalid literal"))
        }
    }

    /// After `[` or `{`: `true` and the closing byte consumed when the
    /// container is empty.
    fn closes_empty(&mut self, close: u8) -> bool {
        self.skip_whitespace();
        let empty = self.peek() == Some(close);
        if empty {
            self.at += 1;
        }
        empty
    }

    /// After an element: `true` at the closing byte, `false` at a comma.
    fn closes_after_element(&mut self, close: u8) -> Result<bool, String> {
        self.skip_whitespace();
        match self.peek() {
            Some(b',') => {
                self.at += 1;
                Ok(false)
            }
            Some(byte) if byte == close => {
                self.at += 1;
                Ok(true)
            }
            _ => Err(self.error(&format!("expected `,` or `{}`", char::from(close)))),
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json, String> {
        self.at += 1;
        let mut items = Vec::new();
        if self.closes_empty(b']') {
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.value(depth + 1)?);
            if self.closes_after_element(b']')? {
                return Ok(Json::Array(items));
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, String> {
        self.at += 1;
        let mut fields = Vec::new();
        if self.closes_empty(b'}') {
            return Ok(Json::Object(fields));
        }
        loop {
            self.skip_whitespace();
            let key = self.string()?;
            self.expect(b':')?;
            fields.push((key, self.value(depth + 1)?));
            if self.closes_after_element(b'}')? {
                return Ok(Json::Object(fields));
            }
        }
    }

    fn digits(&mut self) -> Result<(), String> {
        let start = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        if self.at == start {
            Err(self.error("expected a digit"))
        } else {
            Ok(())
        }
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        // No leading zeros: `0` alone, or digits starting 1 to 9.
        if self.peek() == Some(b'0') {
            self.at += 1;
        } else {
            self.digits()?;
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            self.digits()?;
        }
        Ok(Json::Number(
            String::from_utf8_lossy(&self.bytes[start..self.at]).into_owned(),
        ))
    }

    fn string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(self.error("expected a string"));
        }
        self.at += 1;
        let mut text = String::new();
        loop {
            // Copy the run of plain bytes up to the next quote, backslash or
            // control byte; the input is a `str`, so the run is UTF-8.
            let start = self.at;
            while matches!(self.peek(), Some(byte) if byte != b'"' && byte != b'\\' && byte >= 0x20)
            {
                self.at += 1;
            }
            text.push_str(&String::from_utf8_lossy(&self.bytes[start..self.at]));
            match self.peek() {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(text);
                }
                Some(b'\\') => {
                    self.at += 1;
                    text.push(self.escape()?);
                }
                Some(_) => return Err(self.error("control character in string")),
                None => return Err(self.error("unterminated string")),
            }
        }
    }

    /// The character a backslash escape stands for, after the backslash.
    fn escape(&mut self) -> Result<char, String> {
        let byte = self
            .peek()
            .ok_or_else(|| self.error("unterminated string"))?;
        self.at += 1;
        Ok(match byte {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => return self.unicode_escape(),
            _ => return Err(self.error("invalid escape")),
        })
    }

    /// After `\u`: one code point, or a surrogate pair spelled as two escapes.
    fn unicode_escape(&mut self) -> Result<char, String> {
        let high = self.hex4()?;
        let code = if (0xD800..0xDC00).contains(&high) {
            if !self.bytes[self.at..].starts_with(b"\\u") {
                return Err(self.error("unpaired surrogate"));
            }
            self.at += 2;
            let low = self.hex4()?;
            if !(0xDC00..0xE000).contains(&low) {
                return Err(self.error("unpaired surrogate"));
            }
            0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00)
        } else {
            high
        };
        char::from_u32(code).ok_or_else(|| self.error("unpaired surrogate"))
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self
            .bytes
            .get(self.at..self.at + 4)
            .ok_or_else(|| self.error("expected four hex digits"))?;
        let mut code = 0;
        for digit in digits {
            let value = char::from(*digit)
                .to_digit(16)
                .ok_or_else(|| self.error("expected four hex digits"))?;
            code = code * 16 + value;
        }
        self.at += 4;
        Ok(code)
    }
}

/// `time` as an RFC 3339 UTC timestamp to the second, `YYYY-MM-DDTHH:MM:SSZ`,
/// the form the wrapper's `date -u '+%Y-%m-%dT%H:%M:%SZ'` writes. A time
/// before the epoch reads as the epoch.
fn utc_timestamp(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (year, month, day) = civil_from_days(secs / 86_400);
    let in_day = secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        in_day / 3600,
        in_day % 3600 / 60,
        in_day % 60
    )
}

/// The proleptic Gregorian (year, month, day) that is `days` after
/// 1970-01-01, by Howard Hinnant's `civil_from_days`: count in 400-year eras
/// from 0000-03-01, so the leap day ends each counted year.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    (year, month, day)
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
            Path::new("/s/ended_at"),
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
            Path::new("/s/ended_at"),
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
                &dir.join("ended_at"),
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

    /// What a rendered script left behind when run the way tmux-run runs it,
    /// with stdout and stderr in `output.log`.
    struct Rendered {
        code: Option<i32>,
        output: String,
        hook_output: Option<String>,
        ended_at: Option<String>,
        hook_status: Option<String>,
        /// The state directory's file names, sorted.
        files: Vec<String>,
    }

    fn run_rendered(command: &[&str], hook: Option<&str>) -> Rendered {
        let dir = env::temp_dir().join(format!("tmux-run-test-{}", unique_suffix()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("output.log");
        let hook_log = dir.join("hook.log");
        let hook_status = dir.join("hook.status");
        let ended_at = dir.join("ended_at");
        let hook = hook.map(|command| Hook {
            command: OsStr::new(command),
            session: "demo_1-2",
            log: &log,
            hook_log: &hook_log,
            status_file: &hook_status,
        });
        let command: Vec<OsString> = command.iter().map(OsString::from).collect();
        let script_path = dir.join("run.sh");
        fs::write(
            &script_path,
            render_script(&command, &ended_at, hook.as_ref()),
        )
        .unwrap();
        let status = Command::new("bash")
            .arg(&script_path)
            .stdout(fs::File::create(&log).unwrap())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        let mut files: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        let rendered = Rendered {
            code: status.code(),
            output: fs::read_to_string(&log).unwrap(),
            hook_output: fs::read_to_string(&hook_log).ok(),
            ended_at: fs::read_to_string(&ended_at).ok(),
            hook_status: fs::read_to_string(&hook_status).ok(),
            files,
        };
        fs::remove_dir_all(dir).unwrap();
        rendered
    }

    #[test]
    fn the_hook_runs_after_the_marker_with_the_status_session_and_log() {
        let Rendered {
            code,
            output,
            hook_output,
            ..
        } = run_rendered(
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
        let Rendered {
            code,
            output,
            hook_output,
            ..
        } = run_rendered(&["true"], Some("cat; echo hook-failed; exit 3"));
        assert_eq!(code, Some(0));
        assert_eq!(output, "__DONE__:0\n");
        assert_eq!(hook_output.as_deref(), Some("hook-failed\n"));
    }

    #[test]
    fn a_hook_starting_with_dash_is_a_shell_command() {
        let Rendered {
            code,
            output,
            hook_output,
            ..
        } = run_rendered(&["true"], Some("-c() { printf 'hook-ok\\n'; }; -c"));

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
    fn without_a_hook_the_script_records_the_end_and_runs_no_hook() {
        let command = [OsString::from("true")];
        let script =
            String::from_utf8(render_script(&command, Path::new("/s/ended_at"), None)).unwrap();
        assert!(script.ends_with(
            "\"${cmd[@]}\"\nstatus=$?\n\
             { date -u '+%Y-%m-%dT%H:%M:%SZ' >'/s/ended_at.tmp' && mv -f '/s/ended_at.tmp' '/s/ended_at'; } </dev/null >/dev/null 2>&1 || true\n\
             printf '__DONE__:%s\\n' \"$status\"\nexit \"$status\"\n"
        ));
        assert!(!script.contains("TMUX_RUN_"));
        assert!(!script.contains("hook"));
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
                "status",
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
                "--name",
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
            "-l name",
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
    fn a_socket_path_that_quotes_a_no_server_message_is_not_no_server() {
        // Only the start of tmux's message, and the reason at its end, say
        // whether a server is running; the socket path between can say
        // anything.
        for stderr in [
            "error connecting to /tmp/no server running/default (Permission denied)\n",
            "error connecting to /tmp/failed to connect/default (Permission denied)\n",
            "error connecting to /tmp/(No such file or directory)/default (Permission denied)\n",
            "error connecting to /tmp/(Connection refused)/default (Permission denied)\n",
            "couldn't create directory /tmp/no server running on x (Permission denied)\n",
            "failed to connect to server: Permission denied\n",
        ] {
            assert!(!means_no_server(stderr), "{stderr}");
            let error = parse_live_sessions(Some(1), b"", stderr.as_bytes()).unwrap_err();
            assert!(error.contains(stderr.trim()), "{error}");
        }
        for stderr in [
            "  no server running on /tmp/tmux-1000/default\n",
            "error connecting to /tmp/(Permission denied)/default (No such file or directory)\n",
            "error connecting to /tmp/x/default (Connection refused)\r\n",
            "failed to connect to server\n",
        ] {
            assert!(means_no_server(stderr), "{stderr}");
        }
    }

    #[test]
    fn has_session_tells_a_missing_session_from_a_tmux_failure() {
        assert_eq!(parse_has_session(Some(0), b""), Ok(true));
        for stderr in [
            "can't find session: b_1-2\n",
            "  can't find session: b_1-2\r\n",
            "no server running on /tmp/tmux-1000/default\n",
            "error connecting to /tmp/tmux-1000/default (No such file or directory)\n",
        ] {
            assert_eq!(
                parse_has_session(Some(1), stderr.as_bytes()),
                Ok(false),
                "{stderr}"
            );
        }
        for (code, stderr, status) in [
            (
                Some(1),
                "error connecting to /tmp/x (Permission denied)\n",
                "exit 1",
            ),
            (
                Some(1),
                "error connecting to /tmp/can't find session: x/d (Permission denied)\n",
                "exit 1",
            ),
            (Some(1), "unknown command: has-session\n", "exit 1"),
            (Some(2), "can't find session: b_1-2\n", "exit 2"),
            (None, "can't find session: b_1-2\n", "killed by a signal"),
        ] {
            assert_eq!(
                parse_has_session(code, stderr.as_bytes()),
                Err(format!(
                    "tmux has-session failed ({status}): {}",
                    stderr.trim()
                )),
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

    #[test]
    fn utc_timestamps_follow_the_gregorian_calendar() {
        let at = |secs: u64| utc_timestamp(UNIX_EPOCH + Duration::from_secs(secs));
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(946_684_799), "1999-12-31T23:59:59Z");
        assert_eq!(
            at(951_868_799),
            "2000-02-29T23:59:59Z",
            "a 400-year leap day"
        );
        assert_eq!(at(1_797_184_200), "2026-12-13T17:50:00Z");
        assert_eq!(
            at(4_107_542_400),
            "2100-03-01T00:00:00Z",
            "2100 is no leap year"
        );
        assert_eq!(
            utc_timestamp(UNIX_EPOCH - Duration::from_secs(1)),
            "1970-01-01T00:00:00Z",
            "before the epoch reads as the epoch"
        );
        assert_eq!(civil_from_days(59), (1970, 3, 1));
        assert_eq!(civil_from_days(365), (1971, 1, 1));
    }

    fn launch_meta_json(tag: Option<&OsStr>, argv: &[OsString], has_hook: bool) -> String {
        meta_json(&LaunchMeta {
            session: "b_1-2",
            task: "b \"x\"",
            tag,
            cwd: Path::new(OsStr::from_bytes(b"/w/it's\n\\\xff")),
            argv,
            created_at: "2026-12-13T17:50:00Z",
            has_hook,
        })
    }

    #[test]
    fn meta_json_escapes_every_field_and_reads_back() {
        let argv = [
            OsString::from("printf"),
            OsString::from("a\"b\\c\nd\t"),
            OsString::from_vec(b"\xfe'".to_vec()),
        ];
        let json = launch_meta_json(Some(OsStr::from_bytes(b"pi:\"q\"\x01\xff")), &argv, true);
        assert_eq!(
            json,
            "{\"schema\":1,\"session\":\"b_1-2\",\"task\":\"b \\\"x\\\"\",\"tag\":\"pi:\\\"q\\\"\\u0001\u{fffd}\",\"cwd\":\"/w/it's\\n\\\\\u{fffd}\",\"argv\":[\"printf\",\"a\\\"b\\\\c\\nd\\t\",\"\u{fffd}'\"],\"created_at\":\"2026-12-13T17:50:00Z\",\"has_hook\":true}\n"
        );
        assert_eq!(
            parse_meta(json.as_bytes(), "b_1-2").unwrap(),
            Meta {
                task: "b \"x\"".to_string(),
                cwd: "/w/it's\n\\\u{fffd}".to_string(),
                argv: vec![
                    "printf".to_string(),
                    "a\"b\\c\nd\t".to_string(),
                    "\u{fffd}'".to_string()
                ],
                created_at: "2026-12-13T17:50:00Z".to_string(),
                has_hook: true,
            }
        );

        let json = launch_meta_json(None, &[OsString::from("true")], false);
        assert!(json.contains("\"tag\":null,"), "{json}");
        assert!(json.ends_with(",\"has_hook\":false}\n"), "{json}");
        assert!(!parse_meta(json.as_bytes(), "b_1-2").unwrap().has_hook);
    }

    #[test]
    fn parse_meta_refuses_what_tmux_run_did_not_write() {
        for (bytes, error) in [
            (&b"{\"schema\":2}"[..], "unsupported schema 2"),
            (b"{\"schema\":1.0}", "unsupported schema 1.0"),
            (b"{\"schema\":\"1\"}", "no schema"),
            (b"{}", "no schema"),
            (b"[1]", "not a JSON object"),
            (b"{\"schema\":1", "expected `,` or `}` at byte 11"),
            (b"{\"schema\":1}\xff", "not UTF-8"),
        ] {
            assert_eq!(
                parse_meta(bytes, "b_1-2").unwrap_err(),
                error,
                "{}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    #[test]
    fn parse_meta_refuses_a_field_that_is_missing_or_of_the_wrong_type() {
        let valid = meta_for("b_1-2", false);
        let without = |key: &str| {
            let at = valid.find(&format!(",\"{key}\":")).unwrap();
            let end = valid[at + 1..]
                .find(",\"")
                .map_or(valid.len() - 1, |end| at + 1 + end);
            format!("{}{}", &valid[..at], &valid[end..])
        };
        for (meta, error) in [
            (
                valid.replace("\"b_1-2\"", "\"other_3-4\""),
                "records session \"other_3-4\", not \"b_1-2\"",
            ),
            (without("session"), "missing or invalid `session`"),
            (
                valid.replace(r#""task":"t""#, r#""task":7"#),
                "missing or invalid `task`",
            ),
            (without("task"), "missing or invalid `task`"),
            (
                valid.replace(r#""tag":null"#, r#""tag":false"#),
                "missing or invalid `tag`",
            ),
            (without("tag"), "missing or invalid `tag`"),
            (
                valid.replace(r#""cwd":"/w""#, r#""cwd":null"#),
                "missing or invalid `cwd`",
            ),
            (without("cwd"), "missing or invalid `cwd`"),
            (
                valid.replace(r#"["true"]"#, r#"["true",1]"#),
                "missing or invalid `argv`",
            ),
            (
                valid.replace(r#"["true"]"#, r#""true""#),
                "missing or invalid `argv`",
            ),
            (without("argv"), "missing or invalid `argv`"),
            (
                valid.replace("2026-12-13T17:50:00Z", "yesterday"),
                "missing or invalid `created_at`",
            ),
            (
                valid.replace(r#""2026-12-13T17:50:00Z""#, "[]"),
                "missing or invalid `created_at`",
            ),
            (without("created_at"), "missing or invalid `created_at`"),
            (
                valid.replace(r#""has_hook":false"#, r#""has_hook":"false""#),
                "missing or invalid `has_hook`",
            ),
            (without("has_hook"), "missing or invalid `has_hook`"),
        ] {
            assert_eq!(
                parse_meta(meta.as_bytes(), "b_1-2").unwrap_err(),
                error,
                "{meta}"
            );
        }
    }

    #[test]
    fn parse_meta_ignores_keys_schema_one_does_not_define() {
        let meta = meta_for("b_1-2", true)
            .replace(r#""tag":null"#, r#""tag":"pi:1","later":{"x":[1]}"#)
            .replace(r#"["true"]"#, "[]");
        assert_eq!(
            parse_meta(meta.as_bytes(), "b_1-2").unwrap(),
            Meta {
                task: "t".to_string(),
                cwd: "/w".to_string(),
                argv: Vec::new(),
                created_at: "2026-12-13T17:50:00Z".to_string(),
                has_hook: true,
            }
        );
    }

    #[test]
    fn utc_timestamps_must_name_a_real_second() {
        for valid in [
            "2026-12-13T17:50:00Z",
            "2000-02-29T23:59:59Z",
            "2024-02-29T00:00:00Z",
            "1970-01-31T00:00:00Z",
            "2026-04-30T00:00:00Z",
        ] {
            assert!(is_utc_timestamp(valid), "{valid}");
        }
        for invalid in [
            "",
            "2026-12-13T17:50:00",
            "2026-12-13T17:50:00+00:00",
            "2026-12-13 17:50:00Z",
            "2026-12-13T17:50:00Zx",
            "2026/12/13T17:50:00Z",
            "2026-12-13T17-50-00Z",
            "2026-12-13t17:50:00Z",
            "2026-12-13T17:50:00z",
            "+026-12-13T17:50:00Z",
            "2026-00-13T17:50:00Z",
            "2026-13-13T17:50:00Z",
            "2026-12-00T17:50:00Z",
            "2026-12-32T17:50:00Z",
            "2026-04-31T17:50:00Z",
            "2026-02-29T17:50:00Z",
            "1900-02-29T17:50:00Z",
            "2026-12-13T24:00:00Z",
            "2026-12-13T17:60:00Z",
            "2026-12-13T17:50:60Z",
        ] {
            assert!(!is_utc_timestamp(invalid), "{invalid}");
        }
        assert!(is_utc_timestamp(&utc_timestamp(SystemTime::now())));
    }

    #[test]
    fn read_meta_tells_a_missing_file_from_a_damaged_one() {
        let dir = test_dir("read-meta");
        assert_eq!(read_meta(&dir, "b_1-2").unwrap(), None);

        fs::write(dir.join("meta.json"), meta_for("b_1-2", false)).unwrap();
        assert_eq!(read_meta(&dir, "b_1-2").unwrap().unwrap().task, "t");

        fs::write(dir.join("meta.json"), "{\"schema\":").unwrap();
        let error = read_meta(&dir, "b_1-2").unwrap_err();
        assert!(error.starts_with("invalid "), "{error}");
        assert!(
            error.ends_with("meta.json: expected a value at byte 10"),
            "{error}"
        );

        fs::remove_file(dir.join("meta.json")).unwrap();
        fs::create_dir(dir.join("meta.json")).unwrap();
        assert!(
            read_meta(&dir, "b_1-2")
                .unwrap_err()
                .starts_with("failed to read ")
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parse_json_reads_every_kind_of_value() {
        assert_eq!(
            parse_json(" { \"a\" : [ null , true,false, -0, 12.5e+3, 3E-2, \"\" ] , \"b\":{}, \"c\":[] } \n")
                .unwrap(),
            Json::Object(vec![
                (
                    "a".to_string(),
                    Json::Array(vec![
                        Json::Null,
                        Json::Bool(true),
                        Json::Bool(false),
                        Json::Number("-0".to_string()),
                        Json::Number("12.5e+3".to_string()),
                        Json::Number("3E-2".to_string()),
                        Json::String(String::new()),
                    ])
                ),
                ("b".to_string(), Json::Object(Vec::new())),
                ("c".to_string(), Json::Array(Vec::new())),
            ])
        );
        let repeated = parse_json(r#"{"k":1,"k":2}"#).unwrap();
        assert_eq!(repeated.get("k"), Some(&Json::Number("2".to_string())));
        assert_eq!(repeated.get("missing"), None);
        assert_eq!(Json::Null.get("k"), None);
    }

    #[test]
    fn parse_json_decodes_every_string_escape() {
        assert_eq!(
            parse_json(r#""q\" b\\ s\/ \b\f\n\r\t \u00e9\u0041 \ud83d\ude00 café""#).unwrap(),
            Json::String("q\" b\\ s/ \u{8}\u{c}\n\r\t éA \u{1f600} café".to_string())
        );
        assert_eq!(
            parse_json(r#""\uFFFD\uffff""#).unwrap(),
            Json::String("\u{fffd}\u{ffff}".to_string())
        );
        // Every value json_string writes reads back unchanged.
        let text = "\"\\\n\r\t\u{1}\u{1f}\u{7f} é \u{1f600}";
        assert_eq!(
            parse_json(&json_string(text)).unwrap(),
            Json::String(text.to_string())
        );
    }

    #[test]
    fn parse_json_refuses_malformed_documents() {
        for (text, error) in [
            ("", "expected a value at byte 0"),
            ("1 2", "trailing characters at byte 2"),
            ("nul", "invalid literal at byte 0"),
            ("tru", "invalid literal at byte 0"),
            ("fals", "invalid literal at byte 0"),
            ("+1", "expected a value at byte 0"),
            ("-", "expected a digit at byte 1"),
            ("01", "trailing characters at byte 1"),
            ("1.", "expected a digit at byte 2"),
            ("1e", "expected a digit at byte 2"),
            ("1e+", "expected a digit at byte 3"),
            ("[1,]", "expected a value at byte 3"),
            ("[1 2]", "expected `,` or `]` at byte 3"),
            ("{\"a\" 1}", "expected `:` at byte 5"),
            ("{1:2}", "expected a string at byte 1"),
            ("{\"a\":1,}", "expected a string at byte 7"),
            ("\"abc", "unterminated string at byte 4"),
            ("\"abc\\", "unterminated string at byte 5"),
            ("\"a\nb\"", "control character in string at byte 2"),
            ("\"\\x\"", "invalid escape at byte 3"),
            ("\"\\u12\"", "expected four hex digits at byte 3"),
            ("\"\\u12g4\"", "expected four hex digits at byte 3"),
            ("\"\\u+123\"", "expected four hex digits at byte 3"),
            ("\"\\ud83d\"", "unpaired surrogate at byte 7"),
            ("\"\\ud83dx\"", "unpaired surrogate at byte 7"),
            ("\"\\ud83d\\u0041\"", "unpaired surrogate at byte 13"),
            ("\"\\ude00\"", "unpaired surrogate at byte 7"),
        ] {
            assert_eq!(parse_json(text).unwrap_err(), error, "{text:?}");
        }
    }

    #[test]
    fn parse_json_bounds_its_nesting() {
        let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        assert!(parse_json(&nested(JSON_MAX_DEPTH + 1)).is_ok());
        assert_eq!(
            parse_json(&nested(JSON_MAX_DEPTH + 2)).unwrap_err(),
            format!("nesting too deep at byte {}", JSON_MAX_DEPTH + 1)
        );
        let objects = format!(
            "{}1{}",
            "{\"a\":".repeat(JSON_MAX_DEPTH + 1),
            "}".repeat(JSON_MAX_DEPTH + 1)
        );
        assert!(
            parse_json(&objects)
                .unwrap_err()
                .starts_with("nesting too deep")
        );
    }

    #[test]
    fn write_atomically_replaces_the_whole_file_and_leaves_no_temp_file() {
        let dir = test_dir("atomic");
        let path = dir.join("meta.json");

        write_atomically(&path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        write_atomically(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert!(!dir.join("meta.json.tmp").exists());

        // The rename fails onto a directory; the temp file goes with it.
        let blocked = dir.join("blocked");
        fs::create_dir_all(blocked.join("child")).unwrap();
        assert!(write_atomically(&blocked, b"x").is_err());
        assert!(!dir.join("blocked.tmp").exists());
        assert!(blocked.join("child").is_dir());

        assert!(write_atomically(&dir.join("missing/meta.json"), b"x").is_err());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_wrapper_records_the_end_before_the_marker_and_the_hook_outcome_after_it() {
        let Rendered {
            code,
            output,
            hook_output,
            ended_at,
            hook_status,
            files,
        } = run_rendered(
            &["bash", "-c", "echo work; exit 7"],
            Some("cat \"${TMUX_RUN_LOG%/*}/ended_at\"; ls \"${TMUX_RUN_LOG%/*}\"; exit 0"),
        );
        let ended_at = ended_at.expect("ended_at is written");
        assert_eq!(code, Some(7));
        assert_eq!(output, "work\n__DONE__:7\n", "nothing extra in the log");
        assert!(ended_at.ends_with('\n'), "{ended_at:?}");
        assert_eq!(
            utc_timestamp(SystemTime::now()).len(),
            ended_at.trim_end().len()
        );
        assert!(
            ended_at.trim_end().starts_with("20") && ended_at.trim_end().ends_with('Z'),
            "{ended_at:?}"
        );
        assert_eq!(
            hook_output,
            Some(format!(
                "{ended_at}ended_at\nhook.log\noutput.log\nrun.sh\n"
            )),
            "the hook sees ended_at written and no record half-written"
        );
        assert_eq!(hook_status.as_deref(), Some("0\n"));
        assert_eq!(
            files,
            [
                "ended_at",
                "hook.log",
                "hook.status",
                "output.log",
                "run.sh"
            ]
        );
    }

    #[test]
    fn errexit_from_bash_env_never_stops_the_marker() {
        use std::os::unix::fs::PermissionsExt;

        let dir = test_dir("errexit");
        let bash_env = dir.join("env.sh");
        fs::write(&bash_env, "set -e\n").unwrap();
        // `mv` into a read-only directory fails after the temp file is
        // written, the last command of the record's `&&` list.
        let read_only = dir.join("read-only");
        fs::create_dir(&read_only).unwrap();
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o555)).unwrap();
        let log = dir.join("output.log");
        let hook_log = dir.join("hook.log");
        let hook = Hook {
            command: OsStr::new("exit 3"),
            session: "demo_1-2",
            log: &log,
            hook_log: &hook_log,
            status_file: &read_only,
        };

        let mut outcomes = Vec::new();
        for (command, hook) in [
            (["bash", "-c", "exit 7"], None),
            (["bash", "-c", "exit 0"], Some(&hook)),
        ] {
            let command: Vec<OsString> = command.iter().map(OsString::from).collect();
            let script_path = dir.join("run.sh");
            fs::write(&script_path, render_script(&command, &read_only, hook)).unwrap();
            let status = Command::new("bash")
                .arg(&script_path)
                .env("BASH_ENV", &bash_env)
                .stdout(fs::File::create(&log).unwrap())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            outcomes.push((
                status.code(),
                fs::read_to_string(&log).unwrap(),
                hook_log.exists(),
            ));
        }
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_dir_all(dir).unwrap();

        assert_eq!(
            outcomes,
            [
                (Some(7), "__DONE__:7\n".to_string(), false),
                (Some(0), "__DONE__:0\n".to_string(), true),
            ]
        );
    }

    #[test]
    fn the_wrapper_records_a_failing_hook_and_no_hook_at_all() {
        let failed = run_rendered(&["true"], Some("exit 9"));
        assert_eq!(failed.code, Some(0));
        assert_eq!(failed.output, "__DONE__:0\n");
        assert_eq!(failed.hook_status.as_deref(), Some("9\n"));

        let plain = run_rendered(&["bash", "-c", "exit 4"], None);
        assert_eq!(plain.code, Some(4));
        assert_eq!(plain.output, "__DONE__:4\n");
        assert!(plain.ended_at.is_some());
        assert_eq!(plain.hook_status, None);
        assert_eq!(plain.files, ["ended_at", "output.log", "run.sh"]);
    }

    #[test]
    fn build_runtime_paths_puts_every_record_in_the_task_directory() {
        let root = test_dir("record-paths");
        let paths = build_runtime_paths_in(&root, "build").unwrap();
        let dir = paths.script_path.parent().unwrap();
        assert_eq!(paths.meta_path, dir.join("meta.json"));
        assert_eq!(paths.ended_at_path, dir.join("ended_at"));
        assert_eq!(paths.hook_status_path, dir.join("hook.status"));
        assert!(!paths.meta_path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    fn status_args(args: &[&str]) -> Result<CliAction, String> {
        let mut all = vec!["status"];
        all.extend_from_slice(args);
        parse_args(all.into_iter().map(OsString::from))
    }

    #[test]
    fn parses_status_subcommand() {
        let status = |session: &str, json: bool| {
            CliAction::Status(StatusCli {
                session_name: session.to_string(),
                json,
            })
        };
        assert_eq!(status_args(&["b_1-2"]).unwrap(), status("b_1-2", false));
        assert_eq!(
            status_args(&["--json", "b_1-2"]).unwrap(),
            status("b_1-2", true)
        );
        assert_eq!(
            status_args(&["b_1-2", "--json"]).unwrap(),
            status("b_1-2", true)
        );
        assert_eq!(
            status_args(&["-x_1-2"]).unwrap(),
            status("-x_1-2", false),
            "a task named `-x` has a session name starting with `-`"
        );
        assert_eq!(status_args(&["--help"]).unwrap(), CliAction::Help);
        assert_eq!(status_args(&["b_1-2", "-h"]).unwrap(), CliAction::Help);

        for (args, error) in [
            (&[][..], "missing session name after `status`"),
            (&["--json"], "missing session name after `status`"),
            (&["../evil"], "invalid session name: ../evil"),
            (&["--json", "a/b"], "invalid session name: a/b"),
            (&["a_1", "b_2"], "unexpected argument for status: b_2"),
            (
                &["a_1", "--bogus"],
                "unexpected argument for status: --bogus",
            ),
        ] {
            assert_eq!(status_args(args).unwrap_err(), error, "{args:?}");
        }
    }

    #[test]
    fn keeps_a_task_named_status() {
        let cli = run_args(&["status", "--", "true"]).unwrap();
        assert_eq!(cli.task_name, "status");
        let cli = run_args(&["status", "--tag", "t", "--on-exit", "e", "--", "x"]).unwrap();
        assert_eq!(cli.task_name, "status");
        assert_eq!(cli.tag, Some(OsString::from("t")));
    }

    /// A task directory under `root` with the given records; `None` leaves
    /// one out.
    fn write_records(
        root: &Path,
        name: &str,
        log: Option<&str>,
        meta: Option<&str>,
        hook_status: Option<&str>,
    ) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        for (file, contents) in [
            ("output.log", log),
            ("meta.json", meta),
            ("hook.status", hook_status),
        ] {
            if let Some(contents) = contents {
                fs::write(dir.join(file), contents).unwrap();
            }
        }
        dir
    }

    /// A complete schema-1 `meta.json` for `session`.
    fn meta_for(session: &str, has_hook: bool) -> String {
        format!(
            r#"{{"schema":1,"session":"{session}","task":"t","tag":null,"cwd":"/w","argv":["true"],"created_at":"2026-12-13T17:50:00Z","has_hook":{has_hook}}}"#
        )
    }

    fn hook_meta(session: &str) -> String {
        meta_for(session, true)
    }

    fn inspect_with(root: &Path, name: &str, alive: bool) -> (TaskStatus, u32) {
        let mut calls = 0;
        let status = inspect_task(root, name, || {
            calls += 1;
            Ok(alive)
        })
        .unwrap()
        .expect("the task has state");
        (status, calls)
    }

    fn state_and_hook(root: &Path, name: &str, alive: bool) -> (SessionState, HookStatus, u32) {
        let (status, calls) = inspect_with(root, name, alive);
        (status.state, status.hook, calls)
    }

    #[test]
    fn inspect_task_reads_state_and_hook_asking_tmux_at_most_once() {
        let root = test_dir("inspect");
        write_records(
            &root,
            "run_1",
            Some("work\n"),
            Some(&hook_meta("run_1")),
            None,
        );
        write_records(
            &root,
            "done_2",
            Some("__DONE__:3\n"),
            Some(&hook_meta("done_2")),
            None,
        );
        write_records(
            &root,
            "ok_3",
            Some("__DONE__:0\n"),
            Some(&hook_meta("ok_3")),
            Some("0\n"),
        );
        write_records(
            &root,
            "bad_4",
            Some("__DONE__:0\n"),
            Some(&hook_meta("bad_4")),
            Some("12"),
        );
        write_records(
            &root,
            "plain_5",
            Some("__DONE__:1\n"),
            Some(&meta_for("plain_5", false)),
            None,
        );
        write_records(
            &root,
            "plain_6",
            Some("work\n"),
            Some(&meta_for("plain_6", false)),
            None,
        );
        write_records(&root, "old_7", Some("__DONE__:2\n"), None, None);

        use HookStatus as H;
        use SessionState as S;
        for (name, alive, expected) in [
            ("run_1", true, (S::Running, H::Pending, 1)),
            ("run_1", false, (S::Ended, H::Unknown, 1)),
            ("done_2", true, (S::Done(3), H::Pending, 1)),
            ("done_2", false, (S::Done(3), H::Unknown, 1)),
            ("ok_3", true, (S::Done(0), H::Ok, 0)),
            ("bad_4", true, (S::Done(0), H::Failed, 0)),
            ("plain_5", true, (S::Done(1), H::None, 0)),
            ("plain_6", true, (S::Running, H::None, 1)),
            ("plain_6", false, (S::Ended, H::None, 1)),
            ("old_7", true, (S::Done(2), H::Unknown, 0)),
        ] {
            assert_eq!(
                state_and_hook(&root, name, alive),
                expected,
                "{name} alive={alive}"
            );
        }

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inspect_task_reports_every_record() {
        let root = test_dir("inspect-records");
        let dir = write_records(
            &root,
            "t_1",
            Some("__DONE__:0\n"),
            Some(&hook_meta("t_1")),
            Some("1\n"),
        );
        fs::write(dir.join("ended_at"), "2026-12-13T17:51:00Z\n").unwrap();
        fs::write(dir.join("tag"), "pi:1").unwrap();

        let (status, _) = inspect_with(&root, "t_1", false);
        assert_eq!(
            status,
            TaskStatus {
                state: SessionState::Done(0),
                meta: Some(Meta {
                    task: "t".to_string(),
                    cwd: "/w".to_string(),
                    argv: vec!["true".to_string()],
                    created_at: "2026-12-13T17:50:00Z".to_string(),
                    has_hook: true,
                }),
                tag: Some("pi:1".to_string()),
                ended_at: Some("2026-12-13T17:51:00Z".to_string()),
                hook: HookStatus::Failed,
                log: dir.join("output.log"),
                log_present: true,
                hook_log: Some(dir.join("hook.log")),
            }
        );

        fs::write(dir.join("ended_at"), " \n").unwrap();
        fs::remove_file(dir.join("output.log")).unwrap();
        let (status, calls) = inspect_with(&root, "t_1", false);
        assert_eq!(status.ended_at, None, "an empty record is none");
        assert!(!status.log_present);
        assert_eq!(status.state, SessionState::Ended);
        assert_eq!(calls, 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inspect_task_names_the_hook_log_of_a_task_with_a_hook() {
        let root = test_dir("inspect-hook-log");
        let plain = write_records(
            &root,
            "plain_1",
            Some("__DONE__:0\n"),
            Some(&meta_for("plain_1", false)),
            None,
        );
        let old = write_records(&root, "old_2", Some("__DONE__:0\n"), None, None);
        let old_hooked = write_records(&root, "old_3", Some("__DONE__:0\n"), None, None);
        fs::write(old_hooked.join("hook.log"), "").unwrap();
        // A stray hook.log does not give a task without a hook one.
        fs::write(plain.join("hook.log"), "").unwrap();

        assert_eq!(inspect_with(&root, "plain_1", false).0.hook_log, None);
        assert_eq!(inspect_with(&root, "old_2", false).0.hook_log, None);
        assert_eq!(
            inspect_with(&root, "old_3", false).0.hook_log,
            Some(old_hooked.join("hook.log"))
        );
        assert!(old.is_dir());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inspect_task_rereads_records_that_landed_while_tmux_was_asked() {
        let root = test_dir("inspect-race");
        let dir = write_records(&root, "t_1", Some("work\n"), Some(&hook_meta("t_1")), None);

        // The task finishes, its hook records its outcome and the session
        // ends, all while tmux is asked.
        let status = inspect_task(&root, "t_1", || {
            fs::write(dir.join("output.log"), "work\n__DONE__:5\n").unwrap();
            fs::write(dir.join("hook.status"), "0\n").unwrap();
            Ok(false)
        })
        .unwrap()
        .unwrap();
        assert_eq!(status.state, SessionState::Done(5));
        assert_eq!(status.hook, HookStatus::Ok);

        // With the marker already there, only the hook record can land late.
        fs::remove_file(dir.join("hook.status")).unwrap();
        let status = inspect_task(&root, "t_1", || {
            fs::write(dir.join("hook.status"), "2\n").unwrap();
            Ok(false)
        })
        .unwrap()
        .unwrap();
        assert_eq!(status.hook, HookStatus::Failed);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inspect_task_never_pairs_a_running_task_with_a_finished_hook() {
        let root = test_dir("inspect-torn");
        let dir = write_records(&root, "t_1", Some("work\n"), Some(&hook_meta("t_1")), None);

        // tmux sees the session alive, then the command, its marker, its end
        // time and its hook all finish before hook.status is read.
        let finish = |hook: &str| {
            fs::write(dir.join("output.log"), "work\n__DONE__:5\n").unwrap();
            fs::write(dir.join("ended_at"), "2026-12-13T17:51:00Z\n").unwrap();
            fs::write(dir.join("hook.status"), hook).unwrap();
            Ok(true)
        };
        let status = inspect_task(&root, "t_1", || finish("0\n"))
            .unwrap()
            .unwrap();
        assert_eq!(
            (status.state, status.hook, status.ended_at.as_deref()),
            (
                SessionState::Done(5),
                HookStatus::Ok,
                Some("2026-12-13T17:51:00Z")
            )
        );

        // A hook record with no marker left to read (a truncated log): the
        // command is over, so the task is not running.
        fs::remove_file(dir.join("hook.status")).unwrap();
        fs::write(dir.join("output.log"), "work\n").unwrap();
        let status = inspect_task(&root, "t_1", || {
            fs::write(dir.join("output.log"), "").unwrap();
            fs::write(dir.join("hook.status"), "1\n").unwrap();
            Ok(true)
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            (status.state, status.hook),
            (SessionState::Ended, HookStatus::Failed)
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inspect_task_reports_no_state_for_a_missing_or_removed_task() {
        let root = test_dir("inspect-gone");
        assert_eq!(
            inspect_task(&root, "gone_1", || panic!(
                "no state, so tmux is never asked"
            ))
            .unwrap(),
            None
        );

        let dir = write_records(&root, "t_2", Some("work\n"), Some(&hook_meta("t_2")), None);
        let removed = inspect_task(&root, "t_2", || {
            fs::remove_dir_all(&dir).unwrap();
            Ok(false)
        })
        .unwrap();
        assert_eq!(removed, None, "rm or clean took it while tmux was asked");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inspect_task_fails_on_a_tmux_failure_or_a_damaged_record() {
        let root = test_dir("inspect-error");
        write_records(&root, "run_1", Some("work\n"), None, None);
        write_records(
            &root,
            "hook_2",
            Some("__DONE__:0\n"),
            Some(&hook_meta("hook_2")),
            None,
        );
        write_records(
            &root,
            "bad_3",
            Some("__DONE__:0\n"),
            Some(&hook_meta("bad_3")),
            Some("ok\n"),
        );
        write_records(&root, "bad_4", Some("__DONE__:0\n"), Some("{"), None);
        write_records(
            &root,
            "bad_5",
            Some("__DONE__:0\n"),
            Some(&hook_meta("bad_5")),
            Some("256"),
        );

        for name in ["run_1", "hook_2"] {
            assert_eq!(
                inspect_task(&root, name, || Err("tmux broke".to_string())).unwrap_err(),
                "tmux broke",
                "{name}"
            );
        }
        let never = || -> Result<bool, String> { panic!("a damaged record fails first") };
        let error = inspect_task(&root, "bad_3", never).unwrap_err();
        assert!(
            error.starts_with("invalid ") && error.ends_with("hook.status: \"ok\\n\""),
            "{error}"
        );
        let error = inspect_task(&root, "bad_4", never).unwrap_err();
        assert!(error.contains("meta.json: "), "{error}");
        let error = inspect_task(&root, "bad_5", never).unwrap_err();
        assert!(error.ends_with("hook.status: \"256\""), "{error}");

        fs::remove_dir_all(root).unwrap();
    }

    fn sample_status() -> TaskStatus {
        TaskStatus {
            state: SessionState::Done(4),
            meta: Some(Meta {
                task: "t \"q\"".to_string(),
                cwd: "/w/a\nb".to_string(),
                argv: vec!["printf".to_string(), "a'b\tc".to_string()],
                created_at: "2026-12-13T17:50:00Z".to_string(),
                has_hook: true,
            }),
            tag: Some("pi:\"1\"".to_string()),
            ended_at: Some("2026-12-13T17:51:00Z".to_string()),
            hook: HookStatus::Failed,
            log: PathBuf::from("/s/t_1/output.log"),
            log_present: true,
            hook_log: Some(PathBuf::from("/s/t_1/hook.log")),
        }
    }

    #[test]
    fn status_json_carries_every_field_in_order() {
        assert_eq!(
            status_json_object("t_1", &sample_status()),
            r#"{"session":"t_1","task":"t \"q\"","state":"done","exit_status":4,"tag":"pi:\"1\"","cwd":"/w/a\nb","argv":["printf","a'b\tc"],"created_at":"2026-12-13T17:50:00Z","ended_at":"2026-12-13T17:51:00Z","hook_status":"failed","log_present":true,"log":"/s/t_1/output.log","hook_log":"/s/t_1/hook.log"}"#
        );
        let legacy = TaskStatus {
            state: SessionState::Running,
            meta: None,
            tag: None,
            ended_at: None,
            hook: HookStatus::Unknown,
            log: PathBuf::from("/s/o_2/output.log"),
            log_present: false,
            hook_log: None,
        };
        assert_eq!(
            status_json_object("o_2", &legacy),
            r#"{"session":"o_2","task":null,"state":"running","exit_status":null,"tag":null,"cwd":null,"argv":null,"created_at":null,"ended_at":null,"hook_status":"unknown","log_present":false,"log":"/s/o_2/output.log","hook_log":null}"#
        );
        assert_eq!(
            status_text("o_2", &legacy),
            "session: o_2\nstate: running\nhook_status: unknown\nlog_present: false\nlog: /s/o_2/output.log\n"
        );
    }

    #[test]
    fn status_text_keeps_each_field_on_its_own_line() {
        assert_eq!(
            status_text("t_1", &sample_status()),
            "session: t_1\ntask: t \"q\"\nstate: done\nexit_status: 4\ntag: pi:\"1\"\ncwd: /w/a\\nb\nargv: 'printf' 'a'\\\\''b\\tc'\ncreated_at: 2026-12-13T17:50:00Z\nended_at: 2026-12-13T17:51:00Z\nhook_status: failed\nlog_present: true\nlog: /s/t_1/output.log\nhook_log: /s/t_1/hook.log\n"
        );
    }

    #[test]
    fn read_ended_at_returns_the_trimmed_record_or_none() {
        let dir = test_dir("ended-at");
        let path = dir.join("ended_at");

        assert_eq!(read_ended_at(&dir), Ok(None), "no record yet");

        fs::write(&path, "2026-12-13T17:51:00Z\n").unwrap();
        assert_eq!(
            read_ended_at(&dir),
            Ok(Some("2026-12-13T17:51:00Z".to_string()))
        );
        fs::write(&path, " \t2026-12-13T17:51:00Z \r\n").unwrap();
        assert_eq!(
            read_ended_at(&dir),
            Ok(Some("2026-12-13T17:51:00Z".to_string()))
        );

        for blank in ["", "\n", " \t\r\n"] {
            fs::write(&path, blank).unwrap();
            assert_eq!(read_ended_at(&dir), Ok(None), "{blank:?}");
        }

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let error = read_ended_at(&dir).unwrap_err();
        assert!(
            error.starts_with(&format!("failed to read {}: ", path.display())),
            "{error}"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn utc_timestamps_know_which_februaries_have_a_29th() {
        for (text, valid) in [
            ("2024-02-29T00:00:00Z", true),
            ("2000-02-29T00:00:00Z", true),
            ("2025-02-29T00:00:00Z", false),
            ("1900-02-29T00:00:00Z", false),
            ("2025-02-28T23:59:59Z", true),
            ("2024-02-30T00:00:00Z", false),
        ] {
            assert_eq!(is_utc_timestamp(text), valid, "{text}");
        }
    }

    #[test]
    fn hook_statuses_have_their_documented_words() {
        assert_eq!(HookStatus::from_code(0), HookStatus::Ok);
        assert_eq!(HookStatus::from_code(1), HookStatus::Failed);
        assert_eq!(HookStatus::from_code(255), HookStatus::Failed);
        assert_eq!(
            [
                HookStatus::None,
                HookStatus::Pending,
                HookStatus::Ok,
                HookStatus::Failed,
                HookStatus::Unknown
            ]
            .map(HookStatus::word),
            ["none", "pending", "ok", "failed", "unknown"]
        );
    }

    #[test]
    fn parses_an_exact_session_name_among_the_run_options() {
        let cli = run_args(&["--name", "build-1", "--", "cargo"]).unwrap();
        assert_eq!(cli.task_name, "build-1");
        assert!(cli.exact);
        assert_eq!(cli.command, vec![OsString::from("cargo")]);
        assert_eq!((cli.tag, cli.on_exit), (None, None));

        for args in [
            ["--name", "n", "--tag", "t", "--on-exit", "e", "--", "x"],
            ["--tag", "t", "--name", "n", "--on-exit", "e", "--", "x"],
            ["--on-exit", "e", "--tag", "t", "--name", "n", "--", "x"],
        ] {
            let cli = run_args(&args).unwrap();
            assert_eq!(cli.task_name, "n", "{args:?}");
            assert!(cli.exact, "{args:?}");
            assert_eq!(cli.tag, Some(OsString::from("t")), "{args:?}");
            assert_eq!(cli.on_exit, Some(OsString::from("e")), "{args:?}");
        }

        assert!(!run_args(&["build", "--", "x"]).unwrap().exact);
        let cli = run_args(&["build", "--", "echo", "--name", "n"]).unwrap();
        assert_eq!(
            cli.task_name, "build",
            "after `--` it belongs to the command"
        );
        assert!(!cli.exact);
    }

    #[test]
    fn rejects_a_name_beside_a_task_name_repeated_empty_or_invalid() {
        let combined = "--name cannot be combined with a task name";
        assert_eq!(
            run_args(&["build", "--name", "n", "--", "x"]).unwrap_err(),
            combined
        );
        assert_eq!(
            run_args(&["build", "--tag", "t", "--name", "n", "--", "x"]).unwrap_err(),
            combined
        );
        for name in ["wait", "list", "show", "status", "clean", "rm"] {
            assert_eq!(
                run_args(&[name, "--name", "n", "--", "x"]).unwrap_err(),
                combined,
                "{name}"
            );
        }
        assert_eq!(
            run_args(&["--name", "a", "--name", "b", "--", "x"]).unwrap_err(),
            "--name given more than once"
        );
        assert_eq!(
            run_args(&["--name"]).unwrap_err(),
            "--name needs a session name"
        );
        assert_eq!(
            run_args(&["--name", "", "--", "x"]).unwrap_err(),
            "--name needs a session name"
        );
        assert_eq!(
            run_args(&["--name", "n", "x"]).unwrap_err(),
            "missing `--` before command"
        );
        let long = "a".repeat(129);
        for bad in ["a b", "a.b", "a:b", "../x", long.as_str()] {
            assert_eq!(
                run_args(&["--name", bad, "--", "x"]).unwrap_err(),
                format!(
                    "invalid session name {bad:?}: use ASCII letters, digits, `-` and `_`, at most 128 bytes"
                )
            );
        }
        assert!(run_args(&["--name", &"a".repeat(128), "--", "x"]).is_ok());
    }

    #[test]
    fn refuses_the_reserved_keeper_prefix() {
        let reserved = |name: &str| {
            format!(
                "{name:?} starts with `_keeper-`, which is reserved for tmux server keeper sessions"
            )
        };
        assert_eq!(
            run_args(&["--name", "_keeper-1", "--", "x"]).unwrap_err(),
            reserved("_keeper-1")
        );
        assert_eq!(
            run_args(&["_keeper-1", "--", "x"]).unwrap_err(),
            reserved("_keeper-1")
        );
        assert_eq!(
            run_args(&["_keeper-", "--tag", "t", "--", "x"]).unwrap_err(),
            reserved("_keeper-")
        );
        for allowed in ["_keeper", "keeper-1", "x_keeper-1", "_Keeper-1"] {
            assert!(
                run_args(&["--name", allowed, "--", "x"]).is_ok(),
                "{allowed}"
            );
            assert!(run_args(&[allowed, "--", "x"]).is_ok(), "{allowed}");
        }
    }

    #[test]
    fn keeps_tasks_named_like_run_options_without_a_name() {
        let cli = run_args(&["--tag", "--", "true"]).unwrap();
        assert_eq!((cli.task_name.as_str(), cli.exact), ("--tag", false));
        let cli = run_args(&["--on-exit", "--tag", "t", "--", "true"]).unwrap();
        assert_eq!((cli.task_name.as_str(), cli.exact), ("--on-exit", false));
        assert_eq!(cli.tag, Some(OsString::from("t")));
    }

    #[test]
    fn claiming_a_session_uses_it_verbatim_and_never_reuses_state() {
        let root = test_dir("claim").join("state");
        let paths = claim_runtime_paths_in(&root, "exact-1").unwrap();
        assert_eq!(paths.session_name, "exact-1");
        assert_eq!(paths.script_path, root.join("exact-1").join("run.sh"));
        assert_eq!(paths.log_path, root.join("exact-1").join("output.log"));
        assert_eq!(paths.meta_path, root.join("exact-1").join("meta.json"));
        assert!(root.join("exact-1").is_dir());
        fs::write(&paths.log_path, "kept").unwrap();

        let err = claim_runtime_paths_in(&root, "exact-1").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&paths.log_path).unwrap(), "kept");

        fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    fn test_dir(label: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("tmux-run-test-{label}-{}", unique_suffix()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
