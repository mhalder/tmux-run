# bash completion for tmux-run
# Subcommands: list show status wait clean rm completion __complete
# Top-level options: --help --version
# Launch options, after a task name: --tag --on-exit

_tmux_run() {
    local cur prev
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"

    local subcommands="list show status wait clean rm completion __complete"
    local top_options="--help --version"
    local completion_options="--install --check"
    local launch_options="--tag --on-exit"
    local shells="bash zsh fish"

    # Only the first word names a subcommand; a later one is an option value
    # (`list --tag clean`) or part of a task's command.
    local i cmd=""
    if ((COMP_CWORD > 1)); then
        cmd="${COMP_WORDS[1]}"
    fi

    case "$cmd" in
        "")
            COMPREPLY=( $(compgen -W "$subcommands $top_options" -- "$cur") )
            ;;
        list)
            if [[ "$prev" == "--tag" || "$prev" == "--tag-prefix" ]]; then
                COMPREPLY=()
                return
            fi
            COMPREPLY=( $(compgen -W "--json --tag --tag-prefix" -- "$cur") )
            ;;
        show)
            if [[ "$prev" == "--lines" ]]; then
                COMPREPLY=()
                return
            fi
            local sessions
            sessions="$(tmux-run __complete sessions "$cur" 2>/dev/null)"
            COMPREPLY=( $(compgen -W "--lines --json $sessions" -- "$cur") )
            ;;
        status)
            local sessions
            sessions="$(tmux-run __complete sessions "$cur" 2>/dev/null)"
            COMPREPLY=( $(compgen -W "--json $sessions" -- "$cur") )
            ;;
        wait)
            if [[ "$prev" == "--timeout" ]]; then
                COMPREPLY=()
                return
            fi
            local sessions
            sessions="$(tmux-run __complete sessions "$cur" 2>/dev/null)"
            COMPREPLY=( $(compgen -W "--timeout $sessions" -- "$cur") )
            ;;
        clean)
            if [[ "$prev" == "--older-than" ]]; then
                COMPREPLY=()
                return
            fi
            COMPREPLY=( $(compgen -W "--older-than --dry-run" -- "$cur") )
            ;;
        rm)
            local sessions
            sessions="$(tmux-run __complete sessions "$cur" 2>/dev/null)"
            COMPREPLY=( $(compgen -W "--force $sessions" -- "$cur") )
            ;;
        completion)
            if [[ "$prev" == "completion" ]]; then
                COMPREPLY=( $(compgen -W "$shells" -- "$cur") )
            else
                COMPREPLY=( $(compgen -W "$completion_options" -- "$cur") )
            fi
            ;;
        __complete)
            COMPREPLY=( $(compgen -W "sessions" -- "$cur") )
            ;;
        -*)
            COMPREPLY=()
            ;;
        *)
            # A task name: launch options until `--`, after which the words are
            # the task's command.
            for ((i = 2; i < COMP_CWORD; i++)); do
                if [[ "${COMP_WORDS[i]}" == "--" ]]; then
                    COMPREPLY=()
                    return
                fi
            done
            if [[ "$prev" == "--tag" || "$prev" == "--on-exit" ]]; then
                COMPREPLY=()
                return
            fi
            COMPREPLY=( $(compgen -W "$launch_options" -- "$cur") )
            ;;
    esac
}

complete -F _tmux_run tmux-run
