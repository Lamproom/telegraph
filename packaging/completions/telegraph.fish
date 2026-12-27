# fish completion for telegraph
function __telegraph_apps
    telegraph ls --json --limit 300 2>/dev/null | string match -r -g '"app": *"([^"]*)"' | sort -u
end

set -l commands toggle show hide dnd ls clear status doctor bar daemon restart help
complete -c telegraph -f
complete -c telegraph -n "not __fish_seen_subcommand_from $commands" -l version -d 'print the version'
complete -c telegraph -n "not __fish_seen_subcommand_from $commands" -a toggle -d 'open or close the drawer from the clicked lamp'
complete -c telegraph -n "not __fish_seen_subcommand_from $commands" -a show -d 'open the drawer'
complete -c telegraph -n "not __fish_seen_subcommand_from $commands" -a hide -d 'close the drawer'
complete -c telegraph -n "not __fish_seen_subcommand_from $commands" -a dnd -d 'do not disturb (on, off or toggle)'
complete -c telegraph -n "not __fish_seen_subcommand_from $commands" -a ls -d 'the history, newest first'
complete -c telegraph -n "not __fish_seen_subcommand_from $commands" -a clear -d 'dismiss routine unread notifications'
complete -c telegraph -n "not __fish_seen_subcommand_from $commands" -a status -d 'unread counts and do not disturb'
complete -c telegraph -n "not __fish_seen_subcommand_from $commands" -a doctor -d 'check the config, the daemon and the screen-share watch'
complete -c telegraph -n "not __fish_seen_subcommand_from $commands" -a bar -d 'the waybar module (JSON lines)'
complete -c telegraph -n "not __fish_seen_subcommand_from $commands" -a daemon -d 'run the daemon in the foreground'
complete -c telegraph -n "not __fish_seen_subcommand_from $commands" -a restart -d 'restart the daemon and the drawer'
complete -c telegraph -n "__fish_seen_subcommand_from toggle show" -l center -d 'open centered on the screen'
complete -c telegraph -n "__fish_seen_subcommand_from dnd" -a "on off toggle"
complete -c telegraph -n "__fish_seen_subcommand_from ls" -l app -x -a "(__telegraph_apps)" -d 'only this app'
complete -c telegraph -n "__fish_seen_subcommand_from ls" -l since -x -a "30m 2h 1d 1w" -d 'only this recent'
complete -c telegraph -n "__fish_seen_subcommand_from ls" -l unread -d 'only unread ones'
complete -c telegraph -n "__fish_seen_subcommand_from ls" -l limit -x -d 'at most this many'
complete -c telegraph -n "__fish_seen_subcommand_from clear" -l all -d 'also dismiss waiting and critical notifications'
complete -c telegraph -n "__fish_seen_subcommand_from ls status doctor" -l json -d 'print JSON'
complete -c telegraph -n "__fish_seen_subcommand_from daemon" -l replace -d 'take the name from the running notification daemon'
