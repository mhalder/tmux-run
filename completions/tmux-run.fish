# tmux-run completions for fish
# Subcommands: list show status wait clean rm completion __complete
# Top-level options: --help --version --name
# Subcommand flags: --json --tag --tag-prefix --lines --older-than --dry-run --force
# Launch options, after a task name: --tag --on-exit
# Without a task name, --name <session> names the session among them

# Only the first word names a subcommand; a later one is an option value
# (`list --tag clean`) or part of a task's command.
function __tmux_run_using
    set -l words (commandline -opc)
    test (count $words) -ge 2; and contains -- $words[2] $argv
end

# Before the first word after `tmux-run completion`: the shell.
function __tmux_run_completion_shell
    __tmux_run_using completion; and test (count (commandline -opc)) -eq 2
end

# `tmux-run status --tag t -- <cmd>` starts a task named status. After
# `status` and before any `--`: succeeds for `launch` while every word so far
# is a launch option with its value, and for `query` while none is.
function __tmux_run_status_as
    __tmux_run_using status; or return 1
    set -l rest (commandline -opc)[3..-1]
    contains -- -- $rest; and return 1
    set -l launching 1
    set -l launched 0
    set -l i 1
    while test $i -le (count $rest)
        if contains -- $rest[$i] --tag --on-exit
            set launched 1
            set i (math $i + 2)
        else
            set launching 0
            set i (math $i + 1)
        end
    end
    switch $argv[1]
        case launch
            test $launching -eq 1
        case query
            test $launched -eq 0
    end
end

# After a task name and before `--`: the launch options.
function __tmux_run_launching
    set -l words (commandline -opc)
    test (count $words) -ge 2; or return 1
    string match -q -- '-*' $words[2]; and return 1
    if test "$words[2]" = status
        __tmux_run_status_as launch
        return
    end
    contains -- $words[2] list show wait clean rm completion __complete; and return 1
    not contains -- -- $words[3..-1]
end

# Launch options with no task name, where `--name` names the session, before
# `--`; with `unnamed`, only while no `--name` is given yet.
function __tmux_run_naming
    set -l words (commandline -opc)
    test (count $words) -ge 2; or return 1
    contains -- $words[2] --name --tag --on-exit; or return 1
    contains -- -- $words[2..-1]; and return 1
    test "$argv[1]" != unnamed; or not contains -- --name $words[2..-1]
end

complete -c tmux-run -n '__fish_use_subcommand' -a list -d 'List all sessions and their state' -f
complete -c tmux-run -n '__fish_use_subcommand' -a show -d 'Show a session and the tail of its log' -f
complete -c tmux-run -n '__fish_use_subcommand' -a status -d 'Show one task\'s state, metadata and hook outcome' -f
complete -c tmux-run -n '__fish_use_subcommand' -a wait -d 'Wait for a running task' -f
complete -c tmux-run -n '__fish_use_subcommand' -a clean -d 'Remove state for finished tasks' -f
complete -c tmux-run -n '__fish_use_subcommand' -a rm -d 'Remove one task and its state' -f
complete -c tmux-run -n '__fish_use_subcommand' -a completion -d 'Print or install shell completions' -f
complete -c tmux-run -n '__fish_use_subcommand' -a __complete -d 'Internal completion helper' -f
complete -c tmux-run -n '__fish_use_subcommand' -a '--help' -d 'Print help and exit' -f
complete -c tmux-run -n '__fish_use_subcommand' -a '--version' -d 'Print version and exit' -f

complete -c tmux-run -n '__tmux_run_launching' -l tag -r -d 'Tag the task for list and show' -f
complete -c tmux-run -n '__tmux_run_launching' -l on-exit -r -d 'Run a shell command once the task is done' -f

complete -c tmux-run -n '__fish_use_subcommand; or __tmux_run_naming unnamed' -l name -r -d 'Use this session name verbatim' -f
complete -c tmux-run -n '__tmux_run_naming' -l tag -r -d 'Tag the task for list and show' -f
complete -c tmux-run -n '__tmux_run_naming' -l on-exit -r -d 'Run a shell command once the task is done' -f

complete -c tmux-run -n '__tmux_run_using wait' -l timeout -r -d 'Give up after this many seconds' -f
complete -c tmux-run -n '__tmux_run_using wait' -a '(tmux-run __complete sessions (commandline -ct))' -d 'Session name' -f

complete -c tmux-run -n '__tmux_run_using list' -l json -d 'Print the list as JSON' -f
complete -c tmux-run -n '__tmux_run_using list' -l tag -r -d 'Only tasks with exactly this tag' -f
complete -c tmux-run -n '__tmux_run_using list' -l tag-prefix -r -d 'Only tasks whose tag starts with this' -f

complete -c tmux-run -n '__tmux_run_using show' -l lines -r -d 'Show the last N log lines' -f
complete -c tmux-run -n '__tmux_run_using show' -l json -d 'Print as JSON' -f
complete -c tmux-run -n '__tmux_run_using show' -a '(tmux-run __complete sessions (commandline -ct))' -d 'Session name' -f

complete -c tmux-run -n '__tmux_run_status_as query' -l json -d 'Print as one JSON object' -f
complete -c tmux-run -n '__tmux_run_status_as query' -a '(tmux-run __complete sessions (commandline -ct))' -d 'Session name' -f

complete -c tmux-run -n '__tmux_run_using clean' -l older-than -r -d 'Only remove tasks older than this many seconds' -f
complete -c tmux-run -n '__tmux_run_using clean' -l dry-run -d 'Print what would be removed' -f

complete -c tmux-run -n '__tmux_run_using rm' -l force -d 'Kill a running session first' -f
complete -c tmux-run -n '__tmux_run_using rm' -a '(tmux-run __complete sessions (commandline -ct))' -d 'Session name' -f

complete -c tmux-run -n '__tmux_run_completion_shell' -a 'bash zsh fish' -d 'Shell' -f
complete -c tmux-run -n '__tmux_run_using completion; and not __tmux_run_completion_shell' -a '--install' -d 'Install the completion' -f
complete -c tmux-run -n '__tmux_run_using completion; and not __tmux_run_completion_shell' -a '--check' -d 'Check the installed completion' -f

complete -c tmux-run -n '__tmux_run_using __complete' -a sessions -d 'Subcommand' -f
