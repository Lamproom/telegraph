# bash completion for telegraph
_telegraph_apps() {
    telegraph ls --json --limit 300 2>/dev/null | grep -o '"app": *"[^"]*"' | sed 's/.*"\([^"]*\)"$/\1/' | sort -u
}

_telegraph() {
    local cur=${COMP_WORDS[COMP_CWORD]}
    local prev=${COMP_WORDS[COMP_CWORD-1]}
    local commands="toggle show hide dnd ls clear status doctor bar daemon restart help --version"
    if [[ $COMP_CWORD -eq 1 ]]; then
        COMPREPLY=($(compgen -W "$commands" -- "$cur"))
        return
    fi
    case $prev in
        --app) COMPREPLY=($(compgen -W "$(_telegraph_apps)" -- "$cur")); return ;;
        --since) COMPREPLY=($(compgen -W "30m 2h 1d 1w" -- "$cur")); return ;;
        --limit) return ;;
    esac
    case ${COMP_WORDS[1]} in
        toggle | show) COMPREPLY=($(compgen -W "--center" -- "$cur")) ;;
        dnd) COMPREPLY=($(compgen -W "on off toggle" -- "$cur")) ;;
        ls | list) COMPREPLY=($(compgen -W "--app --since --unread --limit --json" -- "$cur")) ;;
        clear) COMPREPLY=($(compgen -W "--all" -- "$cur")) ;;
        status | doctor) COMPREPLY=($(compgen -W "--json" -- "$cur")) ;;
        daemon) COMPREPLY=($(compgen -W "--replace" -- "$cur")) ;;
    esac
}

complete -F _telegraph telegraph
