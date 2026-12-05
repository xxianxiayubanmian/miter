#!/usr/bin/env bash
# Verify the packaged executable can start a real shell through the GUI.
# The fixture has an empty isolated profile and never connects to a host.
set -euo pipefail
[[ $# == 2 ]] || { echo 'Usage: smoke-unix.sh APP_EXECUTABLE VERSION' >&2; exit 2; }
app=$1
version=$2
work=$(mktemp -d /tmp/miter-smoke.XXXXXXXX)
child=
cleanup() {
    if [[ -n $child ]]; then
        kill "$child" 2>/dev/null || true
        wait "$child" 2>/dev/null || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT
mkdir -p "$work"/{home,config,cache,data,run}
chmod 700 "$work/run"
export HOME="$work/home" XDG_CONFIG_HOME="$work/config" XDG_CACHE_HOME="$work/cache"
export XDG_DATA_HOME="$work/data" XDG_RUNTIME_DIR="$work/run"
export GSETTINGS_BACKEND=memory GIO_USE_VFS=local NO_AT_BRIDGE=1
export MISAKI_NATIVE_PROFILE="$work/profile.json"
unset SSH_AUTH_SOCK ENV BASH_ENV
cat > "$MISAKI_NATIVE_PROFILE" <<EOF
{"autoLocal":true,"shell":"/bin/sh","shellArgs":["-c","printf '%s' ready > '$work/terminal-ready'; exec /bin/sh"],"localDirectory":"$HOME"}
EOF
[[ $("$app" --version) == "Miter $version" ]]
"$app" >"$work/stdout" 2>"$work/stderr" &
child=$!
for attempt in {1..80}; do
    if [[ -f $work/terminal-ready && $(<"$work/terminal-ready") == ready ]] && kill -0 "$child" 2>/dev/null; then
        if awk '/(Gtk-CRITICAL|Gdk-CRITICAL|cannot open display|panicked at)/{print; failed=1} END{exit failed}' "$work/stderr"; then
            printf 'PASS: packaged Miter %s opens a local terminal\n' "$version"
            exit 0
        fi
        exit 1
    fi
    kill -0 "$child" 2>/dev/null || break
    sleep 0.25
done
printf 'Packaged Miter did not launch its terminal.\n' >&2
cat "$work/stdout" "$work/stderr" >&2
exit 1
