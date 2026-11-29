#!/usr/bin/env bash
# Start a virtual display. Yosoi owns the only browser process in this container.
set -euo pipefail

if [[ $(id -u) == 0 ]]; then
    echo "Run Search as a non-root user" >&2
    exit 64
fi
umask 077
export HOME="$RUNTIME_DIR/home"
export XDG_SESSION_TYPE=x11
mkdir -p "$HOME" "$XDG_RUNTIME_DIR" "$RUNTIME_DIR/logs"
unset WAYLAND_DISPLAY
exec xvfb-run -a --server-args="-screen 0 1920x1080x24 -nolisten tcp" \
    /run/yosoi-search/yosoi "$@"
