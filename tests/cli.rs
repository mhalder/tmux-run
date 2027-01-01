use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT: AtomicU64 = AtomicU64::new(0);

// Both end-to-end tests drive the same global tmux state, and cargo runs tests
// on parallel threads. Per-test `TMUX_TMPDIR` isolates the servers, and this
// lock serializes the tests so one test's session teardown never overlaps
// another's server startup; cargo's parallelism is not part of what they verify.
static TMUX_LOCK: Mutex<()> = Mutex::new(());

fn unique_suffix() -> String {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    // Clock granularity is not a uniqueness guarantee: macOS time has
    // microsecond resolution, so two threads in the same process can observe
    // the same pid and nanos. The counter makes each call unique regardless.
    let counter = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{pid}-{nanos}-{counter}")
}

fn tmux_available() -> bool {
    Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Creates a unique temp directory for `XDG_STATE_HOME`, or returns `None` (and
/// removes the directory) when tmux is unavailable so the test is skipped.
fn prepare_state_dir() -> Option<PathBuf> {
    let dir = std::env::temp_dir().join(format!("tmux-run-cli-test-{}", unique_suffix()));
    std::fs::create_dir_all(&dir).expect("failed to create temp state dir");
    if !tmux_available() {
        eprintln!("skipping: tmux is not on PATH");
        let _ = std::fs::remove_dir_all(&dir);
        return None;
    }
    Some(dir)
}

/// Creates a short-lived tmux socket directory under `/tmp`. tmux appends
/// `/tmux-<uid>/default` to this path, and a unix socket path is limited to
/// 104 bytes on macOS. `std::env::temp_dir()` is `$TMPDIR` there — a long
/// `/var/folders` path — so a socket directory derived from it can overflow
/// that limit; the short, fixed `/tmp` prefix keeps the socket reachable.
fn prepare_socket_dir() -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/tmux-run-sock-{}", unique_suffix()));
    std::fs::create_dir_all(&dir).expect("failed to create tmux socket dir");
    dir
}

fn session_name_from(start_stdout: &[u8]) -> String {
    String::from_utf8_lossy(start_stdout)
        .lines()
        .find_map(|line| line.strip_prefix("session: ").map(str::trim))
        .map(str::to_owned)
        .expect("tmux-run did not print a session line")
}

/// A single diagnostic string appended to the `wait` assertion so a future
/// `Missing` failure explains which process produced what, rather than leaving
/// only the `wait` output to guess from.
fn wait_failure_diagnostics(
    start: &std::process::Output,
    state_dir: &Path,
    socket_dir: &Path,
) -> String {
    let mut parts = String::new();
    parts.push_str(&format!(
        "; start stdout: `{}`; start stderr: `{}`",
        String::from_utf8_lossy(&start.stdout).trim(),
        String::from_utf8_lossy(&start.stderr).trim()
    ));
    parts.push_str(&format!(
        "; state_dir exists: {} contents: {}",
        state_dir.exists(),
        dir_contents(state_dir)
    ));
    parts.push_str(&format!(
        "; socket_dir exists: {} contents: {}",
        socket_dir.exists(),
        dir_contents(socket_dir)
    ));
    let sessions = Command::new("tmux")
        .env("TMUX_TMPDIR", socket_dir)
        .args(["list-sessions"])
        .output();
    let sessions = match sessions {
        Ok(output) => format!(
            "status {}; stdout: `{}`; stderr: `{}`",
            output.status,
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(err) => format!("error: {err}"),
    };
    parts.push_str(&format!("; tmux list-sessions: {sessions}"));
    parts
}

fn dir_contents(dir: &Path) -> String {
    if !dir.exists() {
        return "n/a".to_string();
    }
    let mut entries = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        let read = match std::fs::read_dir(&path) {
            Ok(read) => read,
            Err(err) => {
                entries.push(format!("<unreadable {}: {err}>", path.display()));
                continue;
            }
        };
        for entry in read.flatten() {
            let path = entry.path();
            let kind = match entry.file_type() {
                Ok(file_type) if file_type.is_dir() => 'd',
                Ok(_) => 'f',
                Err(_) => '?',
            };
            entries.push(format!("{kind}:{}", path.display()));
            if entry
                .file_type()
                .map(|file_type| file_type.is_dir())
                .unwrap_or(false)
            {
                stack.push(path);
            }
        }
    }
    if entries.is_empty() {
        "empty".to_string()
    } else {
        entries.join("; ")
    }
}

#[test]
fn wait_reports_recorded_exit_status() {
    let _tmux_guard = TMUX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(state_dir) = prepare_state_dir() else {
        return;
    };
    let socket_dir = prepare_socket_dir();
    let bin = env!("CARGO_BIN_EXE_tmux-run");

    let start = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["cli-e2e", "--", "bash", "-c", "exit 7"])
        .output()
        .expect("failed to run tmux-run");

    assert!(
        start.status.success(),
        "tmux-run start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );

    let session = session_name_from(&start.stdout);
    let start_stdout = String::from_utf8_lossy(&start.stdout);
    assert!(
        start_stdout.contains(&format!("show: tmux-run show '{session}'")),
        "start prints a show hint: {start_stdout}"
    );

    let wait = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["wait", &session, "--timeout", "30"])
        .output()
        .expect("failed to run tmux-run wait");

    let wait_stdout = String::from_utf8_lossy(&wait.stdout);
    let wait_stderr = String::from_utf8_lossy(&wait.stderr);
    assert_eq!(
        wait.status.code(),
        Some(7),
        "expected wait to exit with recorded status 7; stdout: {wait_stdout}; stderr: {wait_stderr}; state: {}{}",
        state_dir.display(),
        wait_failure_diagnostics(&start, &state_dir, &socket_dir)
    );
    assert!(
        wait_stdout.contains("status: 7"),
        "expected `status: 7` in output: {wait_stdout}"
    );

    let _ = Command::new("tmux")
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["kill-session", "-t", &session])
        .output();
    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&socket_dir);
}

#[test]
fn on_exit_runs_once_the_task_is_done() {
    let _tmux_guard = TMUX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(state_dir) = prepare_state_dir() else {
        return;
    };
    let socket_dir = prepare_socket_dir();
    let bin = env!("CARGO_BIN_EXE_tmux-run");
    let notice = state_dir.join("notice");
    let hook = format!(
        "printf '%s %s' \"$TMUX_RUN_STATUS\" \"$TMUX_RUN_SESSION\" > '{}'",
        notice.display()
    );

    let start = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args([
            "cli-e2e-hook",
            "--on-exit",
            &hook,
            "--",
            "bash",
            "-c",
            "exit 5",
        ])
        .output()
        .expect("failed to run tmux-run");
    assert!(
        start.status.success(),
        "tmux-run start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session = session_name_from(&start.stdout);
    let start_stdout = String::from_utf8_lossy(&start.stdout);
    let hook_log = state_dir.join("tmux-run").join(&session).join("hook.log");
    assert!(
        start_stdout.contains(&format!("hook log: '{}'", hook_log.display())),
        "start names the hook log: {start_stdout}"
    );

    let wait = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["wait", &session, "--timeout", "30"])
        .output()
        .expect("failed to run tmux-run wait");
    assert_eq!(
        wait.status.code(),
        Some(5),
        "wait still reports the task's status{}",
        wait_failure_diagnostics(&start, &state_dir, &socket_dir)
    );

    // The hook runs after the marker, so it may land a moment after wait returns.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let written = loop {
        if let Ok(text) = std::fs::read_to_string(&notice)
            && !text.is_empty()
        {
            break text;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the hook never ran; state: {}",
            dir_contents(&state_dir)
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(written, format!("5 {session}"));

    let _ = Command::new("tmux")
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["kill-session", "-t", &session])
        .output();
    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&socket_dir);
}

#[test]
fn wait_reports_status_when_output_lacks_trailing_newline() {
    let _tmux_guard = TMUX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(state_dir) = prepare_state_dir() else {
        return;
    };
    let socket_dir = prepare_socket_dir();
    let bin = env!("CARGO_BIN_EXE_tmux-run");

    let start = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args([
            "cli-e2e-nl",
            "--",
            "bash",
            "-c",
            "printf 'no newline'; exit 7",
        ])
        .output()
        .expect("failed to run tmux-run");

    assert!(
        start.status.success(),
        "tmux-run start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );

    let session = session_name_from(&start.stdout);

    let wait = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["wait", &session, "--timeout", "30"])
        .output()
        .expect("failed to run tmux-run wait");

    let wait_stdout = String::from_utf8_lossy(&wait.stdout);
    let wait_stderr = String::from_utf8_lossy(&wait.stderr);
    assert_eq!(
        wait.status.code(),
        Some(7),
        "expected wait to exit with recorded status 7; stdout: {wait_stdout}; stderr: {wait_stderr}; state: {}{}",
        state_dir.display(),
        wait_failure_diagnostics(&start, &state_dir, &socket_dir)
    );
    assert!(
        wait_stdout.contains("status: 7"),
        "expected `status: 7` in output: {wait_stdout}"
    );

    let _ = Command::new("tmux")
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["kill-session", "-t", &session])
        .output();
    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&socket_dir);
}

#[test]
fn list_and_show_report_a_finished_task() {
    let _tmux_guard = TMUX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(state_dir) = prepare_state_dir() else {
        return;
    };
    let socket_dir = prepare_socket_dir();
    let bin = env!("CARGO_BIN_EXE_tmux-run");

    let start = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args([
            "cli-e2e-ls",
            "--",
            "bash",
            "-c",
            "printf 'hello\\nworld\\n'; exit 3",
        ])
        .output()
        .expect("failed to run tmux-run");

    assert!(
        start.status.success(),
        "tmux-run start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );

    let session = session_name_from(&start.stdout);

    let wait = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["wait", &session, "--timeout", "30"])
        .output()
        .expect("failed to run tmux-run wait");

    let wait_stdout = String::from_utf8_lossy(&wait.stdout);
    let wait_stderr = String::from_utf8_lossy(&wait.stderr);
    assert_eq!(
        wait.status.code(),
        Some(3),
        "expected wait to exit with recorded status 3; stdout: {wait_stdout}; stderr: {wait_stderr}; state: {}{}",
        state_dir.display(),
        wait_failure_diagnostics(&start, &state_dir, &socket_dir)
    );

    let list = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .arg("list")
        .output()
        .expect("failed to run tmux-run list");
    assert!(
        list.status.success(),
        "list failed: {}",
        String::from_utf8_lossy(&list.stderr)
    );
    let list_out = String::from_utf8_lossy(&list.stdout);
    let log = state_dir.join("tmux-run").join(&session).join("output.log");
    assert_eq!(
        list_out,
        format!("{session}\tdone 3\t{}\n", log.display()),
        "an untagged task lists three columns"
    );

    let list_json = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["list", "--json"])
        .output()
        .expect("failed to run tmux-run list --json");
    assert!(list_json.status.success());
    let list_json_out = String::from_utf8_lossy(&list_json.stdout);
    assert!(
        list_json_out.contains(&format!("\"session\":\"{session}\"")),
        "expected session in JSON list output: {list_json_out}"
    );
    assert!(
        list_json_out.contains("\"state\":\"done\"") && list_json_out.contains("\"status\":3"),
        "expected done state with status 3 in JSON list output: {list_json_out}"
    );
    assert!(
        list_json_out.contains(",\"tag\":null}"),
        "an untagged task's tag is null: {list_json_out}"
    );

    let show = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["show", &session])
        .output()
        .expect("failed to run tmux-run show");
    assert!(
        show.status.success(),
        "show failed: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    let show_out = String::from_utf8_lossy(&show.stdout);
    assert!(
        show_out.contains("status: done 3"),
        "expected `status: done 3` in show output: {show_out}"
    );
    assert!(show_out.contains("hello"), "show output: {show_out}");
    assert!(show_out.contains("world"), "show output: {show_out}");
    assert!(!show_out.contains("tag:"), "show output: {show_out}");

    let show_json = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["show", &session, "--json"])
        .output()
        .expect("failed to run tmux-run show --json");
    assert!(
        show_json.status.success(),
        "show --json failed: {}",
        String::from_utf8_lossy(&show_json.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&show_json.stdout),
        format!(
            "{{\"session\":\"{session}\",\"state\":\"done\",\"status\":3,\"log\":\"{}\",\"tag\":null,\"lines\":[\"hello\",\"world\",\"__DONE__:3\"]}}\n",
            log.display()
        ),
        "an untagged task's tag is null"
    );

    let _ = Command::new("tmux")
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["kill-session", "-t", &session])
        .output();
    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&socket_dir);
}

#[test]
fn clean_and_rm_remove_finished_task_state() {
    let _tmux_guard = TMUX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(state_dir) = prepare_state_dir() else {
        return;
    };
    let socket_dir = prepare_socket_dir();
    let bin = env!("CARGO_BIN_EXE_tmux-run");

    let run = |args: &[&str]| {
        Command::new(bin)
            .env_remove("TMUX_RUN_TAG")
            .env_remove("TMUX_RUN_STATE_DIR")
            .env("XDG_STATE_HOME", &state_dir)
            .env("TMUX_TMPDIR", &socket_dir)
            .args(args)
            .output()
            .expect("failed to run tmux-run")
    };
    let state_session_dir = |session: &str| state_dir.join("tmux-run").join(session);

    let start = run(&["cli-e2e-clean", "--", "bash", "-c", "exit 0"]);
    assert!(
        start.status.success(),
        "tmux-run start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session = session_name_from(&start.stdout);

    let wait = run(&["wait", &session, "--timeout", "30"]);
    assert_eq!(
        wait.status.code(),
        Some(0),
        "expected wait to exit 0; stderr: {}",
        String::from_utf8_lossy(&wait.stderr)
    );
    assert!(state_session_dir(&session).exists());

    let dry = run(&["clean", "--dry-run"]);
    assert!(dry.status.success());
    assert!(
        String::from_utf8_lossy(&dry.stdout).contains("would remove"),
        "expected dry-run to report what it would remove: {}",
        String::from_utf8_lossy(&dry.stdout)
    );
    assert!(state_session_dir(&session).exists());

    let clean = run(&["clean"]);
    assert!(clean.status.success());
    assert!(
        !state_session_dir(&session).exists(),
        "clean should have removed {}",
        state_session_dir(&session).display()
    );

    // A second task exercises the single-session form.
    let start = run(&["cli-e2e-rm", "--", "bash", "-c", "exit 0"]);
    assert!(start.status.success());
    let session = session_name_from(&start.stdout);
    assert_eq!(
        run(&["wait", &session, "--timeout", "30"]).status.code(),
        Some(0)
    );

    let rm = run(&["rm", &session]);
    assert!(
        rm.status.success(),
        "rm failed: {}",
        String::from_utf8_lossy(&rm.stderr)
    );
    assert!(!state_session_dir(&session).exists());

    // Removing a session whose state is gone is exit 3, not a crash.
    assert_eq!(run(&["rm", &session]).status.code(), Some(3));

    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&socket_dir);
}

#[test]
fn failed_start_leaves_no_state_behind() {
    let Some(state_dir) = prepare_state_dir() else {
        return;
    };
    let empty_bin = state_dir.join("empty-bin");
    std::fs::create_dir_all(&empty_bin).expect("failed to create empty bin dir");
    let bin = env!("CARGO_BIN_EXE_tmux-run");

    // A PATH without tmux makes `tmux new-session` fail after the state
    // directory is created but before any log exists, the window in which a
    // failed start used to leave state that list and clean could never reach.
    let start = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("PATH", &empty_bin)
        .args(["failed-start", "--", "bash", "-c", "exit 0"])
        .output()
        .expect("failed to run tmux-run");

    assert!(
        !start.status.success(),
        "start should fail without tmux on PATH: {}",
        String::from_utf8_lossy(&start.stderr)
    );

    let leftover = dir_contents(&state_dir.join("tmux-run"));
    assert!(
        !leftover.contains("failed-start"),
        "a failed start must not leave unreachable state: {leftover}"
    );

    let _ = std::fs::remove_dir_all(&state_dir);
}

#[test]
fn hook_redirect_failure_preserves_glued_marker_and_wait_status() {
    use std::os::unix::fs::PermissionsExt;

    let _tmux_guard = TMUX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(state_dir) = prepare_state_dir() else {
        return;
    };
    let socket_dir = prepare_socket_dir();
    let bin = env!("CARGO_BIN_EXE_tmux-run");
    let release = state_dir.join("release");
    let task = format!(
        "while [ ! -e '{}' ]; do sleep 0.05; done; printf work; exit 7",
        release.display()
    );

    let start = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args([
            "cli-e2e-hook-redirect",
            "--on-exit",
            "echo hook",
            "--",
            "bash",
            "-c",
        ])
        .arg(&task)
        .output()
        .expect("failed to run tmux-run");
    assert!(start.status.success());
    let session = session_name_from(&start.stdout);
    let session_dir = state_dir.join("tmux-run").join(&session);
    std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o555))
        .expect("failed to forbid hook log creation");
    std::fs::write(&release, b"").expect("failed to release task");

    let wait = Command::new(bin)
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["wait", &session, "--timeout", "30"])
        .output()
        .expect("failed to run tmux-run wait");
    let log = std::fs::read_to_string(session_dir.join("output.log")).unwrap();

    std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _ = Command::new("tmux")
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["kill-session", "-t", &session])
        .output();
    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&socket_dir);

    assert_eq!(
        wait.status.code(),
        Some(7),
        "wait stderr: {}",
        String::from_utf8_lossy(&wait.stderr)
    );
    assert_eq!(log, "work__DONE__:7\n");
}

#[test]
fn clean_preserves_state_while_hook_keeps_session_alive() {
    let _tmux_guard = TMUX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(state_dir) = prepare_state_dir() else {
        return;
    };
    let socket_dir = prepare_socket_dir();
    let bin = env!("CARGO_BIN_EXE_tmux-run");
    let run = |args: &[&str]| {
        Command::new(bin)
            .env_remove("TMUX_RUN_TAG")
            .env_remove("TMUX_RUN_STATE_DIR")
            .env("XDG_STATE_HOME", &state_dir)
            .env("TMUX_TMPDIR", &socket_dir)
            .args(args)
            .output()
            .expect("failed to run tmux-run")
    };

    let start = run(&["cli-e2e-live-hook", "--on-exit", "sleep 30", "--", "true"]);
    assert!(start.status.success());
    let session = session_name_from(&start.stdout);
    assert_eq!(
        run(&["wait", &session, "--timeout", "30"]).status.code(),
        Some(0)
    );
    let session_dir = state_dir.join("tmux-run").join(&session);
    let alive = Command::new("tmux")
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["has-session", "-t", &format!("={session}")])
        .status()
        .expect("failed to check tmux session")
        .success();

    let dry = run(&["clean", "--dry-run"]);
    let clean = run(&["clean"]);
    let exists = session_dir.exists();
    let _ = Command::new("tmux")
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["kill-session", "-t", &session])
        .output();
    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&socket_dir);

    assert!(alive, "the hook should keep the tmux session alive");
    assert!(!String::from_utf8_lossy(&dry.stdout).contains("would remove"));
    assert!(clean.status.success());
    assert!(exists, "clean removed a live hook's state");
}

#[test]
fn readme_hook_example_handles_an_apostrophe_in_the_working_directory() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let _tmux_guard = TMUX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(state_dir) = prepare_state_dir() else {
        return;
    };
    let socket_dir = prepare_socket_dir();
    let home = state_dir.join("home");
    let bin_dir = home.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let work = state_dir.join("it's working");
    std::fs::create_dir_all(&work).unwrap();
    // The shell reports the resolved working directory, so compare against the
    // resolved path: on macOS the temp dir is under /var, a symlink to
    // /private/var, and a symlinked $TMPDIR has the same effect.
    let work = work.canonicalize().unwrap();
    let notice = home.join("notice");
    let notify = bin_dir.join("notify");
    std::fs::write(
        &notify,
        format!(
            "#!/bin/sh\nprintf '%s\\n%s\\n' \"$1\" \"$2\" > '{}'\n",
            notice.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&notify, std::fs::Permissions::from_mode(0o755)).unwrap();
    symlink(env!("CARGO_BIN_EXE_tmux-run"), bin_dir.join("tmux-run")).unwrap();

    let readme = include_str!("../README.md");
    let example = readme
        .split("and use absolute paths:\n\n```sh\n")
        .nth(1)
        .and_then(|rest| rest.split("\n```").next())
        .expect("README hook example not found")
        .replace(" -- cargo test", " -- true");
    let path = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap());
    let start = Command::new("bash")
        .env_remove("TMUX_RUN_TAG")
        .arg("-c")
        .arg(example)
        .current_dir(&work)
        .env("HOME", &home)
        .env("PATH", &path)
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .output()
        .expect("failed to run README example");
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session = session_name_from(&start.stdout);
    let wait = Command::new(env!("CARGO_BIN_EXE_tmux-run"))
        .env_remove("TMUX_RUN_TAG")
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["wait", &session, "--timeout", "30"])
        .output()
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let written = loop {
        if let Ok(text) = std::fs::read_to_string(&notice) {
            break text;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the README hook never ran"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let _ = Command::new("tmux")
        .env("TMUX_TMPDIR", &socket_dir)
        .args(["kill-session", "-t", &session])
        .output();
    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&socket_dir);

    assert_eq!(wait.status.code(), Some(0));
    assert_eq!(written, format!("{}\n0\n", work.display()));
}

/// A stand-in for tmux on `PATH`. `new-session` copies the task's `tag` and
/// `meta.json` files, as they are at that moment, to `$TAG_AT_START` and
/// `$META_AT_START`, and succeeds without running anything; every other tmux
/// command answers as tmux does with no server running, so no session is ever
/// alive.
fn fake_tmux_path(dir: &Path) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;

    let bin_dir = dir.join("fake-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let tmux = bin_dir.join("tmux");
    std::fs::write(
        &tmux,
        "#!/bin/sh\n\
         if [ \"$1\" = new-session ]; then\n\
         \x20 cp \"$XDG_STATE_HOME/tmux-run/$4/tag\" \"$TAG_AT_START\" 2>/dev/null\n\
         \x20 cp \"$XDG_STATE_HOME/tmux-run/$4/meta.json\" \"$META_AT_START\" 2>/dev/null\n\
         \x20 exit 0\n\
         fi\n\
         echo 'no server running on /tmp/fake/default' >&2\n\
         exit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = bin_dir.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    path
}

#[test]
fn a_tag_is_stored_verbatim_before_the_session_starts_and_listed() {
    use std::os::unix::ffi::OsStrExt;

    let state_dir = std::env::temp_dir().join(format!("tmux-run-cli-test-{}", unique_suffix()));
    std::fs::create_dir_all(&state_dir).unwrap();
    let path = fake_tmux_path(&state_dir);
    let at_start = state_dir.join("tag-at-start");
    let tag = std::ffi::OsStr::from_bytes(b"pi:s\tx\ny\\z\xff");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tmux-run"))
            .env_remove("TMUX_RUN_STATE_DIR")
            .env("XDG_STATE_HOME", &state_dir)
            .env("PATH", &path)
            .env("TAG_AT_START", &at_start)
            .env("TMUX_RUN_TAG", tag)
            .args(args)
            .output()
            .expect("failed to run tmux-run")
    };

    let start = run(&["cli-tag", "--", "true"]);
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    let start_out = String::from_utf8_lossy(&start.stdout).into_owned();
    let session = session_name_from(&start.stdout);
    let session_dir = state_dir.join("tmux-run").join(&session);
    let log = session_dir.join("output.log");

    let list = run(&["list"]);
    let list_json = run(&["list", "--json"]);
    let show = run(&["show", &session]);
    let show_json = run(&["show", &session, "--json"]);
    let stored = std::fs::read(session_dir.join("tag"));
    let seen_at_start = std::fs::read(&at_start);
    let _ = std::fs::remove_dir_all(&state_dir);

    assert!(
        !start_out.contains("pi:s"),
        "start output is unchanged: {start_out}"
    );
    assert_eq!(
        seen_at_start.ok().as_deref(),
        Some(tag.as_bytes()),
        "the tag is on disk when tmux creates the session"
    );
    assert_eq!(stored.ok().as_deref(), Some(tag.as_bytes()));
    assert_eq!(
        String::from_utf8_lossy(&list.stdout),
        format!(
            "{session}\tended\t{}\tpi:s\\tx\\ny\\\\z\u{fffd}\n",
            log.display()
        )
    );
    assert_eq!(
        String::from_utf8_lossy(&list_json.stdout),
        format!(
            "[{{\"session\":\"{session}\",\"state\":\"ended\",\"status\":null,\"log\":\"{}\",\"tag\":\"pi:s\\tx\\ny\\\\z\u{fffd}\"}}]\n",
            log.display()
        )
    );
    assert_eq!(
        String::from_utf8_lossy(&show.stdout),
        format!(
            "session: {session}\nstatus: ended\nlog: {}\ntag: pi:s\\tx\\ny\\\\z\u{fffd}\n\n",
            log.display()
        )
    );
    assert_eq!(
        String::from_utf8_lossy(&show_json.stdout),
        format!(
            "{{\"session\":\"{session}\",\"state\":\"ended\",\"status\":null,\"log\":\"{}\",\"tag\":\"pi:s\\tx\\ny\\\\z\u{fffd}\",\"lines\":[]}}\n",
            log.display()
        )
    );
}

#[test]
fn an_empty_or_unset_tag_stores_nothing() {
    for tag in [None, Some("")] {
        let state_dir = std::env::temp_dir().join(format!("tmux-run-cli-test-{}", unique_suffix()));
        std::fs::create_dir_all(&state_dir).unwrap();
        let path = fake_tmux_path(&state_dir);
        let mut command = Command::new(env!("CARGO_BIN_EXE_tmux-run"));
        command
            .env_remove("TMUX_RUN_STATE_DIR")
            .env("XDG_STATE_HOME", &state_dir)
            .env("PATH", &path)
            .env("TAG_AT_START", state_dir.join("tag-at-start"))
            .args(["cli-untagged", "--", "true"]);
        match tag {
            Some(tag) => command.env("TMUX_RUN_TAG", tag),
            None => command.env_remove("TMUX_RUN_TAG"),
        };
        let start = command.output().expect("failed to run tmux-run");
        let session = session_name_from(&start.stdout);
        let leftover = dir_contents(&state_dir);
        let _ = std::fs::remove_dir_all(&state_dir);

        assert!(start.status.success(), "{tag:?}");
        assert!(
            !leftover.contains(&format!("{session}/tag")) && !leftover.contains("tag-at-start"),
            "{tag:?} stores no tag: {leftover}"
        );
    }
}

#[test]
fn unique_suffix_is_unique_across_threads() {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use std::thread;

    const THREADS: usize = 16;
    const PER_THREAD: usize = 64;

    let seen = Arc::new(Mutex::new(HashSet::new()));
    thread::scope(|scope| {
        for _ in 0..THREADS {
            let seen = Arc::clone(&seen);
            scope.spawn(move || {
                for _ in 0..PER_THREAD {
                    let suffix = unique_suffix();
                    let mut seen = seen.lock().unwrap();
                    assert!(seen.insert(suffix.clone()), "duplicate suffix: {suffix}");
                }
            });
        }
    });

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), THREADS * PER_THREAD);
    let sample: Vec<String> = seen.iter().take(3).cloned().collect();
    println!(
        "generated {} unique suffixes across {} threads (sample: {})",
        seen.len(),
        THREADS,
        sample.join(", ")
    );
}

/// A scripted stand-in for tmux on `PATH`. Every call appends its arguments as
/// one line to `$FAKE_TMUX_CALLS`. `new-session` succeeds without running
/// anything. `kill-session` follows the file `$FAKE_TMUX_KILL`: `fail` fails
/// and leaves the live sessions alone, `gone` fails because the session already
/// exited (it empties `$FAKE_TMUX_LIVE`), and anything else succeeds without
/// changing `$FAKE_TMUX_LIVE`. `list-sessions` follows `$FAKE_TMUX_LIST`: `none`
/// answers as tmux does with no server running, `fail` as an unexpected tmux
/// error, and anything else prints the file `$FAKE_TMUX_LIVE` (one session
/// name per line) as the live sessions. `has-session -t =<name>` follows
/// `$FAKE_TMUX_LIST` the same way, succeeding when `<name>` is a line of
/// `$FAKE_TMUX_LIVE` and failing as tmux does for a missing session otherwise.
fn scripted_tmux_path(dir: &Path) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;

    let bin_dir = dir.join("scripted-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let tmux = bin_dir.join("tmux");
    std::fs::write(
        &tmux,
        "#!/bin/sh\n\
         printf '%s\\n' \"$*\" >> \"$FAKE_TMUX_CALLS\"\n\
         case \"$1\" in\n\
         \x20 new-session) exit 0 ;;\n\
         \x20 kill-session)\n\
         \x20   case \"$(cat \"$FAKE_TMUX_KILL\" 2>/dev/null)\" in\n\
         \x20     fail) echo 'fake kill failed' >&2; exit 1 ;;\n\
         \x20     gone) : > \"$FAKE_TMUX_LIVE\"; echo \"can't find session: $3\" >&2; exit 1 ;;\n\
         \x20     *) exit 0 ;;\n\
         \x20   esac ;;\n\
         \x20 list-sessions)\n\
         \x20   case \"$FAKE_TMUX_LIST\" in\n\
         \x20     none) echo 'no server running on /tmp/fake/default' >&2; exit 1 ;;\n\
         \x20     fail) echo 'fake tmux exploded' >&2; exit 1 ;;\n\
         \x20     *) cat \"$FAKE_TMUX_LIVE\" 2>/dev/null; exit 0 ;;\n\
         \x20   esac ;;\n\
         \x20 has-session)\n\
         \x20   case \"$FAKE_TMUX_LIST\" in\n\
         \x20     none) echo 'no server running on /tmp/fake/default' >&2; exit 1 ;;\n\
         \x20     fail) echo 'fake tmux exploded' >&2; exit 1 ;;\n\
         \x20   esac\n\
         \x20   name=\"${3#=}\"\n\
         \x20   grep -qxF -- \"$name\" \"$FAKE_TMUX_LIVE\" 2>/dev/null && exit 0\n\
         \x20   echo \"can't find session: $name\" >&2; exit 1 ;;\n\
         esac\n\
         echo \"unknown command: $1\" >&2\n\
         exit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = bin_dir.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    path
}

/// A temp directory holding an isolated `TMUX_RUN_STATE_DIR` (`state/`) and
/// the scripted tmux's files.
struct Scripted {
    dir: PathBuf,
    path: std::ffi::OsString,
}

impl Scripted {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("tmux-run-cli-test-{}", unique_suffix()));
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let path = scripted_tmux_path(&dir);
        Scripted { dir, path }
    }

    fn state(&self) -> PathBuf {
        self.dir.join("state")
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// A task directory as tmux-run leaves it: `output.log` with `log`, and a
    /// `tag` file when `tag` is given.
    fn task(&self, name: &str, log: &str, tag: Option<&str>) {
        let dir = self.state().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("output.log"), log).unwrap();
        if let Some(tag) = tag {
            std::fs::write(dir.join("tag"), tag).unwrap();
        }
    }

    fn run(&self, list_mode: &str, args: &[&str]) -> std::process::Output {
        self.run_from(Path::new(env!("CARGO_MANIFEST_DIR")), list_mode, args)
    }

    /// `run`, with `cwd` as the working directory.
    fn run_from(&self, cwd: &Path, list_mode: &str, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_tmux-run"))
            .current_dir(cwd)
            .env_remove("TMUX_RUN_TAG")
            .env("TMUX_RUN_STATE_DIR", self.state())
            .env("XDG_STATE_HOME", self.dir.join("xdg-must-stay-empty"))
            .env("PATH", &self.path)
            .env("FAKE_TMUX_CALLS", self.dir.join("calls"))
            .env("FAKE_TMUX_LIST", list_mode)
            .env("FAKE_TMUX_LIVE", self.dir.join("live"))
            .env("FAKE_TMUX_KILL", self.dir.join("kill"))
            .args(args)
            .output()
            .expect("failed to run tmux-run")
    }
}

impl Drop for Scripted {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn tmux_run_state_dir_holds_the_state_instead_of_xdg_state_home() {
    let fake = Scripted::new();

    let start = fake.run("none", &["cli-state-dir", "--", "true"]);
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session = session_name_from(&start.stdout);
    let log = fake.state().join(&session).join("output.log");

    assert!(log.is_file(), "state: {}", dir_contents(&fake.dir));
    assert!(
        !fake.dir.join("xdg-must-stay-empty").exists(),
        "XDG_STATE_HOME was used: {}",
        dir_contents(&fake.dir)
    );
    let list = fake.run("none", &["list"]);
    assert_eq!(
        String::from_utf8_lossy(&list.stdout),
        format!("{session}\tended\t{}\n", log.display())
    );
}

#[test]
fn list_asks_tmux_once_for_every_unfinished_task() {
    let fake = Scripted::new();
    fake.task("a_1-1", "work\n", None);
    fake.task("b_2-2", "work\n", None);
    fake.task("c_3-3", "work\n", None);
    fake.task("d_4-4", "ok\n__DONE__:0\n", None);
    std::fs::write(fake.dir.join("live"), "b_2-2\nunrelated\n").unwrap();

    let list = fake.run("live", &["list"]);
    let calls = fake.calls();

    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let states: Vec<String> = String::from_utf8_lossy(&list.stdout)
        .lines()
        .map(|line| line.split('\t').take(2).collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(
        states,
        [
            "a_1-1 ended",
            "b_2-2 running",
            "c_3-3 ended",
            "d_4-4 done 0"
        ]
    );
    assert_eq!(
        calls,
        ["list-sessions -F #{session_name}"],
        "one batched query, nothing per session"
    );
}

#[test]
fn list_does_not_ask_tmux_when_every_task_has_a_marker() {
    let fake = Scripted::new();
    fake.task("a_1-1", "__DONE__:0\n", None);
    fake.task("b_2-2", "__DONE__:4\n", None);

    let list = fake.run("fail", &["list", "--json"]);

    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    assert_eq!(fake.calls(), Vec::<String>::new());
}

#[test]
fn no_tmux_server_means_no_task_is_running() {
    let fake = Scripted::new();
    fake.task("a_1-1", "work\n", None);

    let list = fake.run("none", &["list"]);
    let show = fake.run("none", &["show", "a_1-1"]);

    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    assert!(String::from_utf8_lossy(&list.stdout).starts_with("a_1-1\tended\t"));
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    assert!(String::from_utf8_lossy(&show.stdout).contains("status: ended\n"));
}

#[test]
fn a_tmux_failure_is_an_error_not_an_ended_task() {
    let fake = Scripted::new();
    fake.task("a_1-1", "work\n", None);

    for args in [
        &["list"][..],
        &["list", "--json"],
        &["show", "a_1-1"],
        &["status", "a_1-1"],
        &["status", "--json", "a_1-1"],
        &["clean"],
        &["clean", "--dry-run"],
        &["rm", "a_1-1"],
        &["wait", "a_1-1", "--timeout", "5"],
    ] {
        let output = fake.run("fail", args);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stdout} {stderr}");
        assert!(
            stderr.contains("fake tmux exploded"),
            "{args:?} names tmux's error: {stderr}"
        );
        assert!(!stdout.contains("ended"), "{args:?}: {stdout}");
    }
    assert!(
        fake.state().join("a_1-1").join("output.log").is_file(),
        "nothing was removed"
    );
}

#[test]
fn a_missing_tmux_binary_is_an_error_not_an_ended_task() {
    let fake = Scripted::new();
    fake.task("a_1-1", "work\n", None);
    let empty_bin = fake.dir.join("empty-bin");
    std::fs::create_dir_all(&empty_bin).unwrap();

    for args in [
        &["list"][..],
        &["show", "a_1-1"],
        &["status", "a_1-1", "--json"],
        &["clean"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_tmux-run"))
            .env("TMUX_RUN_STATE_DIR", fake.state())
            .env("PATH", &empty_bin)
            .args(args)
            .output()
            .expect("failed to run tmux-run");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains("failed to run tmux"), "{args:?}: {stderr}");
    }
    assert!(fake.state().join("a_1-1").is_dir(), "nothing was removed");
}

#[test]
fn the_tag_flag_is_stored_ahead_of_tmux_run_tag() {
    let fake = Scripted::new();
    let start = Command::new(env!("CARGO_BIN_EXE_tmux-run"))
        .env("TMUX_RUN_TAG", "from-env")
        .env("TMUX_RUN_STATE_DIR", fake.state())
        .env("PATH", &fake.path)
        .env("FAKE_TMUX_CALLS", fake.dir.join("calls"))
        .args(["list", "--tag", "from-flag", "--", "true"])
        .output()
        .expect("failed to run tmux-run");
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session = session_name_from(&start.stdout);

    assert!(session.starts_with("list_"), "a task named list: {session}");
    assert_eq!(
        std::fs::read_to_string(fake.state().join(&session).join("tag")).ok(),
        Some("from-flag".to_string())
    );
}

#[test]
fn an_empty_tag_flag_is_a_usage_error() {
    let fake = Scripted::new();
    let start = fake.run("none", &["build", "--tag", "", "--", "true"]);

    assert_eq!(start.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&start.stderr).contains("--tag needs a value"));
    assert_eq!(fake.calls(), Vec::<String>::new(), "nothing started");
}

#[test]
fn list_filters_by_exact_tag_or_prefix_without_probing_other_tasks() {
    let fake = Scripted::new();
    fake.task("a_1-1", "work\n", Some("pi:1"));
    fake.task("b_2-2", "__DONE__:0\n", Some("pi:12"));
    fake.task("c_3-3", "work\n", Some("other"));
    fake.task("d_4-4", "work\n", None);
    std::fs::write(fake.dir.join("live"), "a_1-1\n").unwrap();

    let exact = fake.run("live", &["list", "--tag", "pi:12"]);
    let exact_calls = fake.calls();
    let prefix = fake.run("live", &["list", "--json", "--tag-prefix", "pi:"]);

    assert!(
        exact.status.success(),
        "{}",
        String::from_utf8_lossy(&exact.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&exact.stdout),
        format!(
            "b_2-2\tdone 0\t{}\tpi:12\n",
            fake.state().join("b_2-2/output.log").display()
        )
    );
    assert_eq!(
        exact_calls,
        Vec::<String>::new(),
        "unrelated unfinished tasks are never probed"
    );
    let prefix_out = String::from_utf8_lossy(&prefix.stdout);
    assert!(prefix.status.success());
    assert!(
        prefix_out.starts_with("[{\"session\":\"a_1-1\",\"state\":\"running\""),
        "{prefix_out}"
    );
    assert!(prefix_out.contains("\"session\":\"b_2-2\""), "{prefix_out}");
    assert!(!prefix_out.contains("c_3-3"), "{prefix_out}");
    assert!(!prefix_out.contains("d_4-4"), "{prefix_out}");
}

#[test]
fn list_tag_filter_usage_errors_exit_2() {
    let fake = Scripted::new();
    for args in [
        &["list", "--tag", ""][..],
        &["list", "--tag-prefix", ""],
        &["list", "--tag", "a", "--tag-prefix", "a"],
    ] {
        let output = fake.run("none", args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
}

/// `rm --force` on a task tmux lists as live, with `kill-session` behaving as
/// `kill_mode` says (see `scripted_tmux_path`). Returns the output, the tmux
/// calls, and whether the task's state is still there.
fn rm_force_with(kill_mode: &str) -> (std::process::Output, Vec<String>, bool) {
    let fake = Scripted::new();
    fake.task("run_1-1", "work\n", None);
    std::fs::write(fake.dir.join("live"), "run_1-1\n").unwrap();
    std::fs::write(fake.dir.join("kill"), kill_mode).unwrap();

    let rm = fake.run("live", &["rm", "run_1-1", "--force"]);
    (rm, fake.calls(), fake.state().join("run_1-1").exists())
}

#[test]
fn rm_force_kills_the_session_then_removes_the_state() {
    // The fake leaves the session listed after a successful kill, so success
    // alone must be enough; no second look at tmux is needed.
    let (rm, calls, kept) = rm_force_with("ok");

    assert_eq!(
        rm.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&rm.stderr)
    );
    assert_eq!(
        calls,
        [
            "list-sessions -F #{session_name}",
            "kill-session -t =run_1-1"
        ]
    );
    assert_eq!(
        String::from_utf8_lossy(&rm.stdout),
        "removed run_1-1 (killed running session)\n"
    );
    assert!(!kept);
}

#[test]
fn rm_force_fails_when_the_session_survives_a_failed_kill() {
    let (rm, calls, kept) = rm_force_with("fail");
    let stderr = String::from_utf8_lossy(&rm.stderr);

    assert_eq!(rm.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("failed to kill session run_1-1: fake kill failed"),
        "{stderr}"
    );
    assert_eq!(
        calls,
        [
            "list-sessions -F #{session_name}",
            "kill-session -t =run_1-1",
            "list-sessions -F #{session_name}"
        ]
    );
    assert!(kept, "a task whose session survived keeps its state");
}

#[test]
fn rm_force_tolerates_a_session_that_exited_before_the_kill() {
    let (rm, calls, kept) = rm_force_with("gone");

    assert_eq!(
        rm.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&rm.stderr)
    );
    assert_eq!(
        calls,
        [
            "list-sessions -F #{session_name}",
            "kill-session -t =run_1-1",
            "list-sessions -F #{session_name}"
        ]
    );
    assert!(!kept);
}

/// `value` as a JSON string literal, for the characters these tests use.
fn jstr(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Whether `value` is an RFC 3339 UTC timestamp to the second, as tmux-run
/// writes them: `YYYY-MM-DDTHH:MM:SSZ`.
fn is_utc_timestamp(value: &[u8]) -> bool {
    value.len() == 20
        && value.iter().enumerate().all(|(at, byte)| match at {
            4 | 7 => *byte == b'-',
            10 => *byte == b'T',
            13 | 16 => *byte == b':',
            19 => *byte == b'Z',
            _ => byte.is_ascii_digit(),
        })
}

/// `text` with the timestamp after each of `needles` checked and replaced by
/// `<ts>`, so output that carries the current time compares exactly.
fn mask_timestamps(text: &str, needles: &[&str]) -> String {
    let mut out = text.to_string();
    for needle in needles {
        let start = out
            .find(needle)
            .unwrap_or_else(|| panic!("no `{needle}` in {text}"))
            + needle.len();
        let value = out.as_bytes().get(start..start + 20).unwrap_or_default();
        assert!(is_utc_timestamp(value), "`{needle}` in {text}");
        out.replace_range(start..start + 20, "<ts>");
    }
    out
}

fn stdout_of(output: &std::process::Output) -> String {
    assert!(
        output.status.success(),
        "exit {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn meta_json_is_written_atomically_before_the_session_starts() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let state_dir = std::env::temp_dir().join(format!("tmux-run-cli-test-{}", unique_suffix()));
    std::fs::create_dir_all(&state_dir).unwrap();
    let path = fake_tmux_path(&state_dir);
    let at_start = state_dir.join("meta-at-start");
    let cwd = state_dir.join("it's \"q\" \\ dir\nx");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let bin = env!("CARGO_BIN_EXE_tmux-run");

    let start = Command::new(bin)
        .current_dir(&cwd)
        .env_remove("TMUX_RUN_STATE_DIR")
        .env_remove("TAG_AT_START")
        .env("XDG_STATE_HOME", &state_dir)
        .env("PATH", &path)
        .env("META_AT_START", &at_start)
        .env("TMUX_RUN_TAG", OsStr::from_bytes(b"pi:\"q\"\t\\\xff"))
        .args([
            "cli meta",
            "--on-exit",
            "true",
            "--",
            "printf",
            "a\"b\\c\nd",
        ])
        .arg(OsStr::from_bytes(b"\xfe'"))
        .output()
        .expect("failed to run tmux-run");
    let session = session_name_from(&start.stdout);
    let dir = state_dir.join("tmux-run").join(&session);
    let seen_at_start = std::fs::read_to_string(&at_start);
    let stored = std::fs::read_to_string(dir.join("meta.json"));
    let leftover = dir_contents(&dir);
    let status = Command::new(bin)
        .env_remove("TMUX_RUN_STATE_DIR")
        .env("XDG_STATE_HOME", &state_dir)
        .env("PATH", &path)
        .args(["status", "--json", &session])
        .output()
        .expect("failed to run tmux-run status");
    let _ = std::fs::remove_dir_all(&state_dir);

    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    let expected = format!(
        "{{\"schema\":1,\"session\":\"{session}\",\"task\":\"cli meta\",\"tag\":\"pi:\\\"q\\\"\\t\\\\\u{fffd}\",\"cwd\":{},\"argv\":[\"printf\",\"a\\\"b\\\\c\\nd\",\"\u{fffd}'\"],\"created_at\":\"<ts>\",\"has_hook\":true}}\n",
        jstr(&cwd.display().to_string()),
    );
    let seen_at_start = seen_at_start.expect("meta.json exists when tmux creates the session");
    assert_eq!(
        mask_timestamps(&seen_at_start, &["\"created_at\":\""]),
        expected
    );
    assert_eq!(stored.ok().as_deref(), Some(seen_at_start.as_str()));
    assert!(!leftover.contains("meta.json.tmp"), "{leftover}");

    let log = dir.join("output.log");
    let hook_log = dir.join("hook.log");
    assert_eq!(
        mask_timestamps(&stdout_of(&status), &["\"created_at\":\""]),
        format!(
            "{{\"session\":\"{session}\",\"task\":\"cli meta\",\"state\":\"ended\",\"exit_status\":null,\"tag\":\"pi:\\\"q\\\"\\t\\\\\u{fffd}\",\"cwd\":{},\"argv\":[\"printf\",\"a\\\"b\\\\c\\nd\",\"\u{fffd}'\"],\"created_at\":\"<ts>\",\"ended_at\":null,\"hook_status\":\"unknown\",\"log_present\":true,\"log\":{},\"hook_log\":{}}}\n",
            jstr(&cwd.display().to_string()),
            jstr(&log.display().to_string()),
            jstr(&hook_log.display().to_string()),
        ),
        "the session died before its hook recorded anything"
    );
}

#[test]
fn status_follows_a_task_from_running_through_its_hook() {
    let fake = Scripted::new();
    let start = fake.run(
        "live",
        &[
            "cli-status",
            "--tag",
            "pi:1",
            "--on-exit",
            "notify",
            "--",
            "bash",
            "-c",
            "exit 3",
        ],
    );
    let session = session_name_from(&stdout_of(&start).into_bytes());
    let dir = fake.state().join(&session);
    let log = dir.join("output.log");
    let cwd = jstr(env!("CARGO_MANIFEST_DIR"));
    let expect = |state: &str, exit_status: &str, ended_at: &str, hook: &str| {
        format!(
            "{{\"session\":\"{session}\",\"task\":\"cli-status\",\"state\":\"{state}\",\"exit_status\":{exit_status},\"tag\":\"pi:1\",\"cwd\":{cwd},\"argv\":[\"bash\",\"-c\",\"exit 3\"],\"created_at\":\"<ts>\",\"ended_at\":{ended_at},\"hook_status\":\"{hook}\",\"log_present\":true,\"log\":{},\"hook_log\":{}}}\n",
            jstr(&log.display().to_string()),
            jstr(&dir.join("hook.log").display().to_string()),
        )
    };
    let status = |mode: &str| {
        mask_timestamps(
            &stdout_of(&fake.run(mode, &["status", "--json", &session])),
            &["\"created_at\":\""],
        )
    };
    let ended_at = "\"2026-12-13T17:50:00Z\"";

    std::fs::write(fake.dir.join("live"), format!("{session}\n")).unwrap();
    assert_eq!(status("live"), expect("running", "null", "null", "pending"));

    // The marker is written while the hook still runs in the live session.
    std::fs::write(&log, "work\n__DONE__:3\n").unwrap();
    std::fs::write(dir.join("ended_at"), "2026-12-13T17:50:00Z\n").unwrap();
    assert_eq!(status("live"), expect("done", "3", ended_at, "pending"));

    // Telling a pending hook from a dead one needs tmux; a tmux failure is an
    // error, not a guess.
    let failed = fake.run("fail", &["status", "--json", &session]);
    assert_eq!(failed.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&failed.stderr).contains("fake tmux exploded"));
    assert!(failed.stdout.is_empty());

    std::fs::write(fake.dir.join("live"), "").unwrap();
    assert_eq!(status("live"), expect("done", "3", ended_at, "unknown"));

    let calls_before = fake.calls().len();
    std::fs::write(dir.join("hook.status"), "0\n").unwrap();
    assert_eq!(status("fail"), expect("done", "3", ended_at, "ok"));
    std::fs::write(dir.join("hook.status"), "4\n").unwrap();
    assert_eq!(status("fail"), expect("done", "3", ended_at, "failed"));
    assert_eq!(
        fake.calls().len(),
        calls_before,
        "a recorded hook outcome needs no tmux"
    );

    let human = stdout_of(&fake.run("fail", &["status", &session]));
    assert_eq!(
        mask_timestamps(&human, &["created_at: "]),
        format!(
            "session: {session}\ntask: cli-status\nstate: done\nexit_status: 3\ntag: pi:1\ncwd: {}\nargv: 'bash' '-c' 'exit 3'\ncreated_at: <ts>\nended_at: 2026-12-13T17:50:00Z\nhook_status: failed\nlog_present: true\nlog: {}\nhook_log: {}\n",
            env!("CARGO_MANIFEST_DIR"),
            log.display(),
            dir.join("hook.log").display(),
        )
    );
}

#[test]
fn status_reports_no_hook_an_ended_task_and_a_missing_log() {
    let fake = Scripted::new();
    let start = fake.run("none", &["cli-plain", "--", "true"]);
    let session = session_name_from(&stdout_of(&start).into_bytes());
    let dir = fake.state().join(&session);
    let log = dir.join("output.log");
    let expect = |log_present: bool| {
        format!(
            "{{\"session\":\"{session}\",\"task\":\"cli-plain\",\"state\":\"ended\",\"exit_status\":null,\"tag\":null,\"cwd\":{},\"argv\":[\"true\"],\"created_at\":\"<ts>\",\"ended_at\":null,\"hook_status\":\"none\",\"log_present\":{log_present},\"log\":{},\"hook_log\":null}}\n",
            jstr(env!("CARGO_MANIFEST_DIR")),
            jstr(&log.display().to_string()),
        )
    };
    let status = |args: &[&str], needle: &str| {
        mask_timestamps(&stdout_of(&fake.run("none", args)), &[needle])
    };

    assert_eq!(
        status(&["status", "--json", &session], "\"created_at\":\""),
        expect(true)
    );
    assert_eq!(
        status(&["status", &session], "created_at: "),
        format!(
            "session: {session}\ntask: cli-plain\nstate: ended\ncwd: {}\nargv: 'true'\ncreated_at: <ts>\nhook_status: none\nlog_present: true\nlog: {}\n",
            env!("CARGO_MANIFEST_DIR"),
            log.display(),
        )
    );

    std::fs::remove_file(&log).unwrap();
    assert_eq!(
        status(&["status", &session, "--json"], "\"created_at\":\""),
        expect(false)
    );
}

#[test]
fn status_reads_a_legacy_task_without_meta_json() {
    let fake = Scripted::new();
    fake.task("old_1-1", "work\n__DONE__:2\n", Some("t\tx"));
    fake.task("old_2-2", "work\n", None);
    std::fs::write(fake.dir.join("live"), "old_2-2\n").unwrap();
    let log = |name: &str| fake.state().join(name).join("output.log");

    let done = fake.run("fail", &["status", "--json", "old_1-1"]);
    assert_eq!(
        stdout_of(&done),
        format!(
            "{{\"session\":\"old_1-1\",\"task\":null,\"state\":\"done\",\"exit_status\":2,\"tag\":\"t\\tx\",\"cwd\":null,\"argv\":null,\"created_at\":null,\"ended_at\":null,\"hook_status\":\"unknown\",\"log_present\":true,\"log\":{},\"hook_log\":null}}\n",
            jstr(&log("old_1-1").display().to_string()),
        )
    );
    assert_eq!(fake.calls(), Vec::<String>::new(), "a marker needs no tmux");
    assert_eq!(
        stdout_of(&fake.run("fail", &["status", "old_1-1"])),
        format!(
            "session: old_1-1\nstate: done\nexit_status: 2\ntag: t\\tx\nhook_status: unknown\nlog_present: true\nlog: {}\n",
            log("old_1-1").display()
        )
    );

    assert_eq!(
        stdout_of(&fake.run("live", &["status", "--json", "old_2-2"])),
        format!(
            "{{\"session\":\"old_2-2\",\"task\":null,\"state\":\"running\",\"exit_status\":null,\"tag\":null,\"cwd\":null,\"argv\":null,\"created_at\":null,\"ended_at\":null,\"hook_status\":\"unknown\",\"log_present\":true,\"log\":{},\"hook_log\":null}}\n",
            jstr(&log("old_2-2").display().to_string()),
        )
    );
    assert_eq!(
        fake.calls(),
        ["has-session -t =old_2-2"],
        "one liveness query, for that session only"
    );
}

#[test]
fn status_refuses_a_missing_session_and_an_invalid_name() {
    let fake = Scripted::new();
    fake.task("a_1-1", "__DONE__:0\n", None);

    let missing = fake.run("fail", &["status", "gone_1-1"]);
    assert_eq!(missing.status.code(), Some(3));
    assert!(missing.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("error: no state for gone_1-1"),
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );

    for args in [
        &["status", "../a_1-1"][..],
        &["status", "--json", ".."],
        &["status", "a_1-1/../a_1-1"],
        &["status"],
        &["status", "--json"],
        &["status", "a_1-1", "a_1-1"],
        &["status", "a_1-1", "--bogus"],
    ] {
        let output = fake.run("fail", args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    assert!(
        String::from_utf8_lossy(&fake.run("fail", &["status", "../a_1-1"]).stderr)
            .contains("invalid session name: ../a_1-1")
    );
    assert_eq!(fake.calls(), Vec::<String>::new(), "nothing asked tmux");
}

#[test]
fn status_reports_hook_outcomes_from_real_sessions() {
    let _tmux_guard = TMUX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(state_dir) = prepare_state_dir() else {
        return;
    };
    let socket_dir = prepare_socket_dir();
    let release = state_dir.join("release");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tmux-run"))
            .env_remove("TMUX_RUN_TAG")
            .env_remove("TMUX_RUN_STATE_DIR")
            .env("XDG_STATE_HOME", &state_dir)
            .env("TMUX_TMPDIR", &socket_dir)
            .args(args)
            .output()
            .expect("failed to run tmux-run")
    };
    let field = |json: &str, key: &str| -> String {
        let needle = format!("\"{key}\":");
        let start = json.find(&needle).expect(key) + needle.len();
        json[start..]
            .split([',', '}'])
            .next()
            .unwrap_or_default()
            .to_string()
    };
    // The hook runs after the marker, so its outcome may land after wait.
    let settled = |session: &str| -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let json = stdout_of(&run(&["status", "--json", session]));
            if field(&json, "hook_status") != "\"pending\"" {
                break json;
            }
            assert!(std::time::Instant::now() < deadline, "{json}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };

    let blocked = format!(
        "while [ ! -e '{}' ]; do sleep 0.05; done; exit 6",
        release.display()
    );
    let mut sessions = Vec::new();
    for (hook, command) in [
        (Some("true"), "exit 0"),
        (Some("exit 4"), "exit 1"),
        (None, "exit 2"),
        (Some("true"), blocked.as_str()),
    ] {
        let mut args = vec!["cli-e2e-status"];
        if let Some(hook) = hook {
            args.extend(["--on-exit", hook]);
        }
        args.extend(["--", "bash", "-c", command]);
        sessions.push(session_name_from(&stdout_of(&run(&args)).into_bytes()));
    }

    let running = stdout_of(&run(&["status", "--json", &sessions[3]]));
    std::fs::write(&release, b"").unwrap();
    let mut settled_json = Vec::new();
    for session in &sessions {
        let wait = run(&["wait", session, "--timeout", "30"]);
        assert!(wait.status.code().is_some(), "{session}");
        settled_json.push(settled(session));
    }

    for session in &sessions {
        let _ = Command::new("tmux")
            .env("TMUX_TMPDIR", &socket_dir)
            .args(["kill-session", "-t", session])
            .output();
    }
    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&socket_dir);

    assert_eq!(field(&running, "state"), "\"running\"", "{running}");
    assert_eq!(field(&running, "hook_status"), "\"pending\"", "{running}");
    assert_eq!(field(&running, "ended_at"), "null", "{running}");
    for (json, (exit_status, hook)) in settled_json.iter().zip([
        ("0", "\"ok\""),
        ("1", "\"failed\""),
        ("2", "\"none\""),
        ("6", "\"ok\""),
    ]) {
        assert_eq!(field(json, "state"), "\"done\"", "{json}");
        assert_eq!(field(json, "exit_status"), exit_status, "{json}");
        assert_eq!(field(json, "hook_status"), hook, "{json}");
        mask_timestamps(json, &["\"created_at\":\"", "\"ended_at\":\""]);
    }
}

#[test]
fn status_refuses_a_meta_json_that_does_not_describe_the_task() {
    let fake = Scripted::new();
    let valid = |session: &str| -> String {
        format!(
            r#"{{"schema":1,"session":"{session}","task":"t","tag":null,"cwd":"/w","argv":["true"],"created_at":"2026-12-13T17:50:00Z","has_hook":false,"added_later":[1]}}"#
        )
    };
    let cases = [
        ("ok_1-1", valid("ok_1-1")),
        ("other_2-2", valid("ok_1-1")),
        (
            "hook_3-3",
            valid("hook_3-3").replace(r#""has_hook":false"#, r#""has_hook":"false""#),
        ),
        (
            "task_4-4",
            valid("task_4-4").replace(r#""task":"t""#, r#""task":7"#),
        ),
        (
            "argv_5-5",
            valid("argv_5-5").replace(r#"["true"]"#, r#"["true",1]"#),
        ),
        (
            "tag_6-6",
            valid("tag_6-6").replace(r#""tag":null"#, r#""tag":false"#),
        ),
        (
            "when_7-7",
            valid("when_7-7").replace("2026-12-13T17:50:00Z", "2026-02-30T17:50:00Z"),
        ),
        ("cwd_8-8", valid("cwd_8-8").replace(r#""cwd":"/w","#, "")),
    ];
    for (name, meta) in &cases {
        fake.task(name, "__DONE__:0\n", None);
        std::fs::write(fake.state().join(name).join("meta.json"), meta).unwrap();
    }

    let ok = fake.run("none", &["status", "--json", "ok_1-1"]);
    assert!(
        stdout_of(&ok).contains("\"hook_status\":\"none\""),
        "unknown keys are ignored"
    );
    for (name, _) in &cases[1..] {
        let output = fake.run("none", &["status", "--json", name]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{name}: {stderr}");
        assert!(output.stdout.is_empty(), "{name}");
        assert!(stderr.contains("meta.json"), "{name}: {stderr}");
    }
}

#[test]
fn a_name_is_the_session_name_verbatim() {
    let fake = Scripted::new();

    let start = fake.run("none", &["--tag", "t", "--name", "exact-1", "--", "true"]);
    let stdout = String::from_utf8_lossy(&start.stdout);

    assert_eq!(
        start.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    assert_eq!(session_name_from(&start.stdout), "exact-1");
    assert!(stdout.contains("show: tmux-run show 'exact-1'"), "{stdout}");
    let calls = fake.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0], "has-session -t =exact-1");
    assert!(
        calls[1].starts_with("new-session -d -s exact-1 -c "),
        "{calls:?}"
    );
    let dir = fake.state().join("exact-1");
    assert_eq!(std::fs::read_to_string(dir.join("tag")).unwrap(), "t");
    assert!(dir.join("output.log").is_file());
    let meta = std::fs::read_to_string(dir.join("meta.json")).unwrap();
    assert!(
        meta.contains("\"session\":\"exact-1\",\"task\":\"exact-1\","),
        "{meta}"
    );
}

#[test]
fn a_name_held_by_a_live_tmux_session_is_refused() {
    let fake = Scripted::new();
    std::fs::write(fake.dir.join("live"), "exact-2\n").unwrap();

    let start = fake.run("live", &["--name", "exact-2", "--", "true"]);
    let stderr = String::from_utf8_lossy(&start.stderr);

    assert_eq!(start.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("error: session exact-2 is taken: a tmux session with that name exists"),
        "{stderr}"
    );
    assert_eq!(fake.calls(), ["has-session -t =exact-2"]);
    assert!(!fake.state().join("exact-2").exists());
    assert!(start.stdout.is_empty());
}

#[test]
fn a_name_held_by_existing_state_is_refused_and_the_state_kept() {
    let fake = Scripted::new();
    fake.task("exact-3", "earlier\n__DONE__:0\n", Some("old"));

    let start = fake.run("none", &["--name", "exact-3", "--tag", "new", "--", "true"]);
    let stderr = String::from_utf8_lossy(&start.stderr);

    assert_eq!(start.status.code(), Some(2), "{stderr}");
    let dir = fake.state().join("exact-3");
    assert!(
        stderr.contains(&format!(
            "error: session exact-3 is taken: tmux-run state exists at {}",
            dir.display()
        )),
        "{stderr}"
    );
    assert_eq!(fake.calls(), ["has-session -t =exact-3"]);
    assert_eq!(
        std::fs::read_to_string(dir.join("output.log")).unwrap(),
        "earlier\n__DONE__:0\n"
    );
    assert_eq!(std::fs::read_to_string(dir.join("tag")).unwrap(), "old");
    assert!(!dir.join("run.sh").exists() && !dir.join("meta.json").exists());
}

#[test]
fn a_reserved_keeper_name_is_refused_before_tmux_is_asked() {
    let fake = Scripted::new();

    let both: [&[&str]; 2] = [
        &["--name", "_keeper-1", "--", "true"],
        &["_keeper-1", "--tag", "t", "--", "true"],
    ];
    for args in both {
        let start = fake.run("none", args);
        let stderr = String::from_utf8_lossy(&start.stderr);
        assert_eq!(start.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(
            stderr.contains("reserved for tmux server keeper sessions"),
            "{args:?}: {stderr}"
        );
    }
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert_eq!(dir_contents(&fake.state()), "empty");
}

#[test]
fn a_name_never_takes_over_a_real_tmux_session() {
    let _tmux_guard = TMUX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(state_dir) = prepare_state_dir() else {
        return;
    };
    let socket_dir = prepare_socket_dir();
    let session = format!("cli-exact-{}", std::process::id());
    // `$TMUX` would point tmux at the enclosing server, which `kill-server`
    // below would then kill: only `TMUX_TMPDIR` may pick the server.
    let tmux = |args: &[&str]| {
        Command::new("tmux")
            .env_remove("TMUX")
            .env("TMUX_TMPDIR", &socket_dir)
            .args(args)
            .output()
            .expect("failed to run tmux")
    };
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tmux-run"))
            .env_remove("TMUX")
            .env_remove("TMUX_RUN_TAG")
            .env("TMUX_RUN_STATE_DIR", state_dir.join("state"))
            .env("TMUX_TMPDIR", &socket_dir)
            .args(args)
            .output()
            .expect("failed to run tmux-run")
    };

    let held = tmux(&["new-session", "-d", "-s", &session, "sleep 60"]);
    assert!(held.status.success(), "{held:?}");
    let refused = run(&["--name", &session, "--", "true"]);
    let alive = tmux(&["has-session", "-t", &format!("={session}")]);
    // Free the name without shutting down the server: kill-server can return
    // before the server exits, racing the next command on the same socket.
    let renamed = tmux(&[
        "rename-session",
        "-t",
        &format!("={session}"),
        &format!("{session}-held"),
    ]);

    let free = run(&["--name", &session, "--", "bash", "-c", "exit 4"]);
    let wait = run(&["wait", &session, "--timeout", "30"]);
    let _ = tmux(&["kill-server"]);
    let leftover = dir_contents(&state_dir);
    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&socket_dir);

    assert_eq!(
        refused.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(alive.status.success(), "the held session survives");
    assert!(renamed.status.success(), "{renamed:?}");
    assert_eq!(
        free.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&free.stderr)
    );
    assert_eq!(session_name_from(&free.stdout), session);
    assert_eq!(wait.status.code(), Some(4), "{wait:?}; state: {leftover}");
}
