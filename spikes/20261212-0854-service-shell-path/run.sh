#!/bin/sh
# Run as: sh run.sh   (macOS; needs zsh, bash, dash, tmux, fnm). Writes only under a temp dir.
T=$(mktemp -d /tmp/sb355.XXXXXX); mkdir -p "$T/home" "$T/fnm" "$T/state"
SOCK="switchboard-test-355-$$"
trap 'tmux -L "$SOCK" kill-server 2>/dev/null; rm -rf "$T"' EXIT
for f in zshenv zprofile zshrc zlogin profile bashrc; do
  echo "export SEEN=\"\$SEEN $f\"" > "$T/home/.$f"
done
clean() { env -i HOME="$T/home" PATH=/opt/homebrew/bin:/usr/bin:/bin "$@"; }

echo "== 1. the service's argv: startup files read"
for sh in /bin/zsh /bin/bash; do
  clean $sh -lc 'exec "$@"' dispatch-service env K=V sh -c 'echo "$0 SEEN=$SEEN"' "$sh"
done

echo "== 2. the service's argv with a missing command"
for sh in /bin/zsh /bin/bash /bin/dash; do
  clean $sh -lc 'exec "$@"' dispatch-service env K=V nosuchcmd; echo "$sh exit=$?"
done

echo "== 3. PATH order after a login shell (path_helper)"
clean /bin/zsh -lc 'echo "$PATH"'

echo "== 4. fnm env --shell bash evaluated by other shells"
for sh in bash zsh sh dash; do
  clean FNM_DIR="$T/fnm" XDG_STATE_HOME="$T/state" XDG_RUNTIME_DIR="$T/state" \
    $sh -c 'eval "$(fnm env --shell bash)" && case $PATH in *fnm_multishells*) echo "$0 ok";; *) echo "$0 PATH unchanged";; esac' "$sh"
done
echo "-- same line with fnm itself not on PATH"
env -i HOME="$T/home" PATH=/usr/bin:/bin bash -c 'eval "$(fnm env --shell bash)" && echo "reached the command, exit of eval=0"'; echo "exit=$?"

echo "== 5. a missing command under sandbox-exec (a confined gate)"
/usr/bin/sandbox-exec -p '(version 1)(allow default)' -- nosuchcmd; echo "sandbox-exec exit=$?"
sh -c '"$@"; s=$?; exit $s' sh /usr/bin/sandbox-exec -p '(version 1)(allow default)' -- nosuchcmd 2>/dev/null; echo "under the reporting sh exit=$?"

echo "== 6. SHELL inside a pane of a private tmux server"
env -i HOME="$T/home" PATH=/opt/homebrew/bin:/usr/bin:/bin SHELL=/bin/bash \
  tmux -L "$SOCK" -f /dev/null new-session -d -s a /bin/sh -c "echo \$SHELL > '$T/a'"
sleep 1; echo "server started with SHELL=/bin/bash: pane SHELL=$(cat "$T/a")"
tmux -L "$SOCK" kill-server 2>/dev/null; sleep 1
env -i HOME="$T/home" PATH=/opt/homebrew/bin:/usr/bin:/bin \
  tmux -L "$SOCK" -f /dev/null new-session -d -s b /bin/sh -c "echo \$SHELL > '$T/b'"
sleep 1; echo "server started with no SHELL: pane SHELL=$(cat "$T/b")"

echo "== 7. fnm env under a seatbelt profile that denies writes (a confined command)"
R=$(cd "$T" && pwd -P); S="$R/home/.local/state"; mkdir -p "$R/lane" "$R/tmp"
P='(version 1)(allow default)(deny file-write*)(allow file-write* (subpath (param "W0")) (subpath (param "TMP")) (literal "/dev/null"))'
confined() {
  clean FNM_DIR="$R/fnm" /usr/bin/sandbox-exec -p "$P" -D "W0=$1" -D "TMP=$R/tmp" -- \
    bash -c 'eval "$(fnm env --shell bash)" && echo "reached the command"' 2>&1 |
    sed -e "s|$R|T|g" -e "s|$T|T|g" -e 's|fnm_multishells/[0-9_]*|fnm_multishells/N|'
}
echo "-- folder not listed, parent missing"; confined "$R/lane"
echo "-- folder listed, parent missing"; confined "$S/fnm_multishells"
mkdir -p "$S"
echo "-- folder not listed, parent present"; confined "$R/lane"
echo "-- folder listed, parent present"; confined "$S/fnm_multishells"

echo "== 8. where fnm env writes its link"
link() { env -i HOME="$R/home" PATH=/opt/homebrew/bin:/usr/bin:/bin FNM_DIR="$R/fnm" "$@" fnm env --shell bash |
  grep FNM_MULTISHELL_PATH | sed -e "s|$R|T|g" -e 's|fnm_multishells/[0-9_]*|fnm_multishells/N|'; }
rm -rf "$R/home/.local"
link; echo "-- created in a new HOME:"; ls "$S"
link XDG_STATE_HOME="$R/xdg-state"
link XDG_RUNTIME_DIR="$R/xdg-runtime"
