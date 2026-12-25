#!/bin/sh
# Answers stop the way the installed CLI does — idempotently — and records the id and native
# home it was given. Every other subcommand fails, so a stop that reached for rm cannot pass
# quietly; an allow-rm marker in the home lets cones rm reach it. A refuse marker in the
# home turns the next stop into a native failure.
if [ "$1" = stop ] && [ "$2" = --help ]; then
    echo "Usage: claude stop <id>"
    exit 0
fi
# The default home is the one `claude rm` gets with no override, as the installed CLI reads it.
if [ "$1" = rm ] && [ -e "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/allow-rm" ]; then
    home=${CLAUDE_CONFIG_DIR:-$HOME/.claude}
    printf '%s\n' "$* $home" >> "$home/calls.log"
    echo "removed $2"
    exit 0
fi
if [ "$1" = attach ]; then
    exec /usr/bin/python3 -u "$(dirname "$0")/fake-attach.py" "$2"
fi
if [ "$1" = stop ]; then
    home=${CLAUDE_CONFIG_DIR:?a stop must name the native home of its session}
else
    home=${CLAUDE_CONFIG_DIR:-$HOME/.claude}
fi
printf '%s\n' "$* $home" >> "$home/calls.log"
if [ "$1" != stop ]; then
    echo "cones asked for claude $1, which is not a stop" >&2
    exit 3
fi
if [ -e "$home/refuse" ]; then
    echo "background session $2 could not be stopped" >&2
    exit 1
fi
echo "stopped $2"
