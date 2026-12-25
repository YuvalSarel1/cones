#!/bin/bash
# Keep the command and arguments that scripts/check passed to the fixture.
case ${0##*/} in
    node) set -- reporting "$@" ;;
    rustc) echo 'rustc 1.0'; exit ;;
esac
source "$TMPDIR/stage.sh"
