//! The completion scripts, run by the shells they are for. A test whose shell
//! is not installed passes without checking anything, as the completions gate
//! skips it. The scripts are compiled in rather than read from the source tree
//! at run time, so a test binary built from another copy of the tree (as
//! `cargo mutants` builds into a shared target directory) still checks these.

use std::process::Command;

const BASH: &str = include_str!("../completions/tmux-run.bash");
const FISH: &str = include_str!("../completions/tmux-run.fish");

fn installed(shell: &str) -> bool {
    Command::new(shell)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Bash's candidates when `words` are on the line and the last is the word
/// under the cursor, possibly empty.
fn bash(words: &[&str]) -> Vec<String> {
    let output = Command::new("bash")
        .args([
            "--norc",
            "-c",
            "eval \"$1\"; shift; COMP_WORDS=(\"$@\"); COMP_CWORD=$((${#COMP_WORDS[@]} - 1)); \
             _tmux_run; printf '%s\\n' \"${COMPREPLY[@]}\"",
            "bash",
        ])
        .arg(BASH)
        .args(words)
        .output()
        .expect("failed to run bash");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Fish's candidates for the command line `line`, cursor at its end.
fn fish(line: &str) -> Vec<String> {
    let output = Command::new("fish")
        .args([
            "--no-config",
            "-c",
            "printf '%s\\n' $argv[1] | source; complete -C $argv[2]",
        ])
        .arg(FISH)
        .arg(line)
        .output()
        .expect("failed to run fish");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.split('\t').next().unwrap_or("").to_owned())
        .collect()
}

#[test]
fn bash_completes_subcommands_at_the_first_word() {
    if !installed("bash") {
        return;
    }
    assert_eq!(bash(&["tmux-run", "l"]), ["list"]);
    assert_eq!(bash(&["tmux-run", "--v"]), ["--version"]);
}

#[test]
fn bash_offers_launch_options_after_a_task_name_until_the_separator() {
    if !installed("bash") {
        return;
    }
    assert_eq!(bash(&["tmux-run", "build", "-"]), ["--tag", "--on-exit"]);
    assert_eq!(
        bash(&["tmux-run", "build", "--tag", "x", "--on-exit", "y", "--"]),
        ["--tag", "--on-exit"]
    );
    assert!(bash(&["tmux-run", "build", "--tag", ""]).is_empty());
    assert!(bash(&["tmux-run", "build", "--on-exit", ""]).is_empty());
    assert!(bash(&["tmux-run", "build", "--", "-"]).is_empty());
    assert!(bash(&["tmux-run", "build", "--tag", "x", "--", "cargo", "-"]).is_empty());
}

#[test]
fn bash_does_not_read_a_tag_value_as_a_subcommand() {
    if !installed("bash") {
        return;
    }
    assert_eq!(
        bash(&["tmux-run", "list", "--tag", "clean", "--j"]),
        ["--json"]
    );
    assert_eq!(
        bash(&["tmux-run", "list", "--tag-prefix", "rm", ""]),
        ["--json", "--tag", "--tag-prefix"]
    );
    assert!(bash(&["tmux-run", "list", "--tag-prefix", ""]).is_empty());
}

#[test]
fn fish_completes_subcommands_at_the_first_word() {
    if !installed("fish") {
        return;
    }
    assert_eq!(fish("tmux-run l"), ["list"]);
    assert_eq!(fish("tmux-run completion "), ["bash", "fish", "zsh"]);
    let options = fish("tmux-run completion bash --");
    assert!(
        options.contains(&"--install".to_string()) && options.contains(&"--check".to_string()),
        "{options:?}"
    );
    assert_eq!(fish("tmux-run wait --t"), ["--timeout"]);
}

#[test]
fn fish_offers_launch_options_after_a_task_name_until_the_separator() {
    if !installed("fish") {
        return;
    }
    let options = fish("tmux-run build --");
    assert!(
        options.contains(&"--tag".to_string()) && options.contains(&"--on-exit".to_string()),
        "{options:?}"
    );
    assert!(!options.contains(&"--help".to_string()), "{options:?}");

    let after = fish("tmux-run build --tag x -- --");
    assert!(!after.contains(&"--tag".to_string()), "{after:?}");
    assert!(!after.contains(&"--on-exit".to_string()), "{after:?}");
}

#[test]
fn fish_does_not_read_a_tag_value_as_a_subcommand() {
    if !installed("fish") {
        return;
    }
    let mut options = fish("tmux-run list --tag clean --");
    options.sort();
    assert_eq!(options, ["--json", "--tag", "--tag-prefix"]);
}

#[test]
fn bash_completes_status_with_its_flag() {
    if !installed("bash") {
        return;
    }
    assert_eq!(bash(&["tmux-run", "st"]), ["status"]);
    assert_eq!(bash(&["tmux-run", "status", "--j"]), ["--json"]);
    assert_eq!(bash(&["tmux-run", "status", "--json", "--j"]), ["--json"]);
}

#[test]
fn fish_completes_status_with_its_flag() {
    if !installed("fish") {
        return;
    }
    assert_eq!(fish("tmux-run st"), ["status"]);
    assert_eq!(fish("tmux-run status --j"), ["--json"]);
}

#[test]
fn bash_still_completes_a_task_named_status() {
    if !installed("bash") {
        return;
    }
    assert_eq!(bash(&["tmux-run", "status", "--on"]), ["--on-exit"]);
    assert_eq!(
        bash(&["tmux-run", "status", "--tag", "x", "--"]),
        ["--tag", "--on-exit"]
    );
    assert!(bash(&["tmux-run", "status", "--tag", ""]).is_empty());
    assert!(bash(&["tmux-run", "status", "--on-exit", ""]).is_empty());
    assert!(
        bash(&["tmux-run", "status", "--tag", "x", "--j"]).is_empty(),
        "a launch option makes it a task, which takes no --json"
    );
    assert!(
        bash(&["tmux-run", "status", "--json", "--on"]).is_empty(),
        "--json makes it the subcommand, which takes no launch option"
    );
    assert!(bash(&["tmux-run", "status", "--", "--j"]).is_empty());
    assert!(bash(&["tmux-run", "status", "--tag", "x", "--", "-"]).is_empty());
}

#[test]
fn fish_still_completes_a_task_named_status() {
    if !installed("fish") {
        return;
    }
    let has = |line: &str, word: &str| fish(line).contains(&word.to_string());
    // Before a launch option selects task mode, --json is also valid. Fish
    // may fuzzy-match it against --on, so require the launch option without
    // assuming that the shell returns only prefix matches.
    assert!(has("tmux-run status --on", "--on-exit"));
    assert!(has("tmux-run status --tag x --", "--on-exit"));
    assert!(!has("tmux-run status --tag x --", "--json"));
    assert!(!has("tmux-run status --json --", "--on-exit"));
    assert!(!has("tmux-run status -- --j", "--json"));
    assert!(!has("tmux-run status -- --", "--on-exit"));
}

#[test]
fn bash_completes_run_options_that_name_the_session() {
    if !installed("bash") {
        return;
    }
    assert_eq!(bash(&["tmux-run", "--n"]), ["--name"]);
    assert!(bash(&["tmux-run", "--name", ""]).is_empty());
    assert_eq!(
        bash(&["tmux-run", "--name", "ci", "-"]),
        ["--tag", "--on-exit"]
    );
    assert_eq!(
        bash(&["tmux-run", "--tag", "t", "-"]),
        ["--name", "--tag", "--on-exit"]
    );
    assert!(bash(&["tmux-run", "--tag", ""]).is_empty());
    assert!(bash(&["tmux-run", "--tag", "t", "--name", "ci", "--on-exit", ""]).is_empty());
    assert!(bash(&["tmux-run", "--name", "ci", "--", "-"]).is_empty());
    assert_eq!(
        bash(&["tmux-run", "build", "-"]),
        ["--tag", "--on-exit"],
        "a task name takes no --name"
    );
    assert!(bash(&["tmux-run", "--help", "-"]).is_empty());
}

#[test]
fn fish_completes_run_options_that_name_the_session() {
    if !installed("fish") {
        return;
    }
    let has = |line: &str, word: &str| fish(line).contains(&word.to_string());
    assert!(has("tmux-run --n", "--name"), "{:?}", fish("tmux-run --n"));
    assert!(
        !has("tmux-run --name ", "list"),
        "{:?}",
        fish("tmux-run --name ")
    );
    assert!(has("tmux-run --name ci --", "--tag"));
    assert!(has("tmux-run --name ci --", "--on-exit"));
    assert!(!has("tmux-run --name ci --", "--name"));
    assert!(has("tmux-run --tag t --", "--name"));
    assert!(!has("tmux-run --name ci -- --", "--tag"));
    assert!(
        !has("tmux-run build --", "--name"),
        "a task name takes no --name"
    );
}
