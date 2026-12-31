# bash completion for tmux-run
# Subcommands: list show status wait clean rm completion __complete
# Top-level options: --help --version --name
# Launch options, after a task name: --tag --on-exit
# Without a task name, --name <session> names the session among them

_tmux_run() {
    local cur prev
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"

    local subcommands="list show status wait clean rm completion __complete"
    local top_options="--help --version --name"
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
            # `status --tag t -- <cmd>` starts a task named status: launch
            # options while every word so far is one with its value, the
            # subcommand's words while none is, and nothing after `--`.
            local launching=1 launched=0
            for ((i = 2; i < COMP_CWORD; i++)); do
                case "${COMP_WORDS[i]}" in
                    --)
                        COMPREPLY=()
                        return
                        ;;
                    --tag|--on-exit)
                        launched=1
                        ((i++))
                        ;;
                    *)
                        launching=0
                        ;;
                esac
            done
            if [[ "$prev" == "--tag" || "$prev" == "--on-exit" ]]; then
                COMPREPLY=()
                return
            fi
            local words=""
            if ((launching)); then
                words="$launch_options"
            fi
            if ((!launched)); then
                local sessions
                sessions="$(tmux-run __complete sessions "$cur" 2>/dev/null)"
                words="$words --json $sessions"
            fi
            COMPREPLY=( $(compgen -W "$words" -- "$cur") )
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
        --name|--tag|--on-exit)
            # Launch options with no task name, where `--name` names the
            # session: offered once, and nothing after `--`.
            local named=0
            for ((i = 1; i < COMP_CWORD; i++)); do
                case "${COMP_WORDS[i]}" in
                    --)
                        COMPREPLY=()
                        return
                        ;;
                    --name)
                        named=1
                        ((i++))
                        ;;
                    --tag|--on-exit)
                        ((i++))
                        ;;
                esac
            done
            if [[ "$prev" == "--name" || "$prev" == "--tag" || "$prev" == "--on-exit" ]]; then
                COMPREPLY=()
                return
            fi
            local words="$launch_options"
            if ((!named)); then
                words="--name $words"
            fi
            COMPREPLY=( $(compgen -W "$words" -- "$cur") )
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
