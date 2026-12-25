#!/bin/sh
# codex app-server daemon start reporting the fixture home's control socket.
if [ "$1" = "--help" ]; then
    echo "fork  fork a previous session"
    exit 0
fi
if [ "$1 $2" = "queue --help" ]; then
    echo "--thread --message"
    exit 0
fi
if [ "$3 $4 $6" = "queue --thread --message" ]; then
    echo "$7" >> "$CODEX_HOME/app-server-control/queued"
    exit 0
fi
if [ "$1 $2 $3" = "app-server daemon start" ]; then
    echo "{\"socketPath\":\"$CODEX_HOME/app-server-control/app-server-control.sock\"}"
    exit 0
fi
echo "cones asked for codex $*" >&2
exit 3
