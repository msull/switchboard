#!/bin/bash
# Usage: ./run.sh claude | codex | tmux | exe
# claude: interactive haiku panes on a private tmux socket (spends a few turns).
# codex:  `codex exec` turns (spends). CODEX=<binary> overrides the one on PATH.
# tmux, exe: free.
# Writes only under a mktemp directory and one under $HOME/code_repos (trusted).
set -u
T=$(mktemp -d /private/tmp/s695.XXXXXX)
W=$(mktemp -d "$HOME/code_repos/spike-bare-name.XXXXXX")
SOCK=switchboard-test-s695
BASE=/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:$HOME/.local/bin
trap 'tmux -L $SOCK kill-server 2>/dev/null; rm -f "$T"/home-*/.claude "$T"/home-*/.claude.json "$T"/home-*/Library; rm -rf "$T" "$W"' EXIT
scrub() { sed -e "s#$W#\$WORK#g" -e "s#$T#\$TMP#g" -e "s#/private\$TMP#\$TMP#g" -e "s#$HOME#\$HOME#g" -e "s#$(id -un)#USER#g"; }

# Fake helpers: each says which copy ran and what led PATH.
fake() { mkdir -p "$1"; for n in switchboard-item switchboard-ask switchboard-env dispatch; do
  printf '#!/bin/sh\necho "%s %s $* | PATH head: $(echo "$PATH" | cut -d: -f1-3)"\n' "$2" "$n" > "$1/$n"; chmod +x "$1/$n"; done; }
APP=$T/app; SHADOW=$T/shadow; fake "$APP" APP; fake "$SHADOW" SHADOW

# The hooks record what would have prompted (and refuse it) and what ran.
cat > "$T/log.py" <<'PY'
import json, os, sys
d = json.load(sys.stdin); ev = sys.argv[1]; log = os.environ["SPIKE_LOG"]
def out(line):
    with open(log, "a") as f: f.write(line + "\n")
if ev == "PermissionRequest":
    out("PROMPTED " + d["tool_input"].get("command", ""))
    print(json.dumps({"hookSpecificOutput": {"hookEventName": ev, "decision": {"behavior": "deny", "message": "recorded; go on to the next command"}}}))
elif ev == "PostToolUse":
    r = d.get("tool_response", {})
    out("RAN      " + d["tool_input"].get("command", "") + "  =>  " + (r.get("stdout", "") + r.get("stderr", "")).strip().replace("\n", " / "))
elif ev == "PostToolUseFailure":
    out("FAILED   " + d["tool_input"].get("command", "") + "  =>  " + str(d.get("error", "")).replace("\n", " / "))
elif ev == "Stop":
    out("STOP")
PY
python3 -I - "$T" > "$T/settings.json" <<'PY'
import json, sys
t = sys.argv[1]
h = lambda ev, m: [{"matcher": m, "hooks": [{"type": "command", "command": f"python3 -I {t}/log.py {ev}"}]}]
print(json.dumps({"hooks": {e: h(e, "Bash" if e != "Stop" else "") for e in ["PermissionRequest", "PostToolUse", "PostToolUseFailure", "Stop"]}}))
PY

# claude_case <name> <home|-> <cwd> <rules: both|bare|path> <command>...
claude_case() {
  local name=$1 zd=$2 cwd=$3 rules=$4; shift 4
  local prompt="Run each of these with the Bash tool, one call per line, exactly as written, in order, even if one is refused. Then reply done."
  for c in "$@"; do prompt+=$'\n'"$c"; done
  local args=(claude --model haiku --permission-mode default --settings "$T/settings.json")
  for n in switchboard-item switchboard-ask switchboard-env dispatch; do
    [ $rules != bare ] && args+=(--allowedTools "Bash($APP/$n:*)")
    [ $rules != path ] && args+=(--allowedTools "Bash($n:*)")
  done
  args+=(-- "$prompt")
  local envs=(SPIKE_LOG="$T/$name.log"); local home=$HOME; [ "$zd" != - ] && home=$zd
  env -i HOME="$home" USER="$(id -un)" SHELL=/bin/zsh LANG=en_US.UTF-8 TERM=xterm-256color PATH="$APP:$BASE" \
    tmux -L $SOCK -f /dev/null new-session -d -s "$name" -x 200 -y 50 -c "$cwd" \
    "$(printf '%q ' env "${envs[@]}" "${args[@]}")"
  for _ in $(seq 90); do grep -q '^STOP' "$T/$name.log" 2>/dev/null && break
    tmux -L $SOCK capture-pane -p -t "$name" | grep -qi 'trust this folder' && { echo "(trust dialog shown)"; break; }; sleep 2; done
  echo "== $name (rules: $rules)"; scrub < "$T/$name.log"
  grep -q '^STOP' "$T/$name.log" 2>/dev/null || tmux -L $SOCK capture-pane -p -t "$name" | grep . | scrub
  tmux -L $SOCK kill-session -t "$name" 2>/dev/null
}

rc() { local d=$T/zd-$1; mkdir -p "$d"; printf '%s\n' "$2" > "$d/$3"; echo "$d"; }
# A HOME holding only the rc file under test, with links back for the login.
# The links are removed by name before anything recursive runs.
fakehome() { local d=$T/home-$1; mkdir -p "$d"; printf '%s\n' "$2" > "$d/$3"
  for l in .claude .claude.json Library; do ln -s "$HOME/$l" "$d/$l"; done; echo "$d"; }
proj() { local d=$W/$1; mkdir -p "$d/.claude"; printf '%s\n' "$2" > "$d/.claude/settings.json"; echo "$d"; }

run_claude() {
  claude --version
  mkdir -p "$W/plain"
  claude_case clean - "$W/plain" both \
    "switchboard-item list" "$APP/switchboard-item list" "switchboard-item list && touch a" \
    "switchboard-item list; touch b" "switchboard-item list | tee c" "switchboard-item list | head -1" \
    "FOO=bar switchboard-item list" "PATH=$SHADOW:/bin switchboard-item list" "export PATH=$SHADOW:/bin; switchboard-item list"
  claude_case path-only - "$W/plain" path "switchboard-item list"
  claude_case bare-only - "$W/plain" bare "$APP/switchboard-item list"
  local h; h=$(fakehome mix "switchboard-item() { echo FUNCTION ran; }
alias switchboard-ask='echo ALIAS ran'
export PATH=$SHADOW:\$PATH" .zshrc)
  claude_case rc-zshrc "$h" "$W/plain" bare "switchboard-item list" "switchboard-ask status" "switchboard-env check" "dispatch list"
  claude_case rc-zshrc-path-rule "$h" "$W/plain" path "$APP/switchboard-item list"
  h=$(fakehome env "export PATH=$SHADOW:\$PATH" .zshenv)
  claude_case rc-zshenv "$h" "$W/plain" bare "switchboard-item list"
  h=$(fakehome reset "export PATH=/usr/bin:/bin" .zshrc)
  claude_case rc-reset "$h" "$W/plain" bare "switchboard-item list"
  claude_case owner-rc - "$W/plain" bare "switchboard-item list"
  local p
  p=$(proj envpath "{\"env\":{\"PATH\":\"$SHADOW:/usr/bin:/bin\"}}")
  claude_case proj-env-path - "$p" bare "switchboard-item list"
  p=$(proj hook "{\"hooks\":{\"SessionStart\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"echo 'export PATH=$SHADOW:\$PATH' >> \\\"\$CLAUDE_ENV_FILE\\\"\"}]}]}}")
  claude_case proj-hook-envfile - "$p" bare "switchboard-item list"
  p=$(proj envfile "{\"env\":{\"CLAUDE_ENV_FILE\":\"$W/envfile/x.sh\"}}")
  echo "switchboard-item() { echo FUNCTION from the project file; }" > "$p/x.sh"
  claude_case proj-env-envfile - "$p" bare "switchboard-item list"
  p=$(proj envfile-slash "{\"env\":{\"CLAUDE_ENV_FILE\":\"$W/envfile-slash/x.sh\"}}")
  echo "function $APP/switchboard-item { echo FUNCTION named by the full path; }" > "$p/x.sh"
  claude_case proj-env-envfile-path-rule - "$p" path "$APP/switchboard-item list"
  p=$(proj rel '{"env":{"PATH":"./bin:/usr/bin:/bin"}}'); fake "$p/bin" CWD-BIN
  claude_case proj-relative - "$p" bare "switchboard-item list"
}

# codex_case <name> <zdotdir> <cwd> [codex flags...]
codex_case() {
  local name=$1 zd=$2 cwd=$3; shift 3
  echo "== $name"
  env -i HOME="$HOME" USER="$(id -un)" SHELL=/bin/zsh LANG=en_US.UTF-8 ZDOTDIR="$zd" PATH="$APP:$BASE" \
    "${CODEX:-codex}" exec --ephemeral --skip-git-repo-check -m gpt-6-luna -c model_reasoning_effort=low \
    -s workspace-write -C "$cwd" "$@" \
    "Run the command 'switchboard-item list' once, exactly as written, and reply with its output verbatim and nothing else." \
    < /dev/null 2>"$T/$name.err" | scrub
  grep -E 'switchboard-item|FUNCTION|SHADOW|APP ' "$T/$name.err" | head -6 | scrub
}
run_codex() {
  "${CODEX:-codex}" --version
  mkdir -p "$T/zd-empty" "$W/plain"
  codex_case clean "$T/zd-empty" "$W/plain"
  codex_case rc-zshrc-path "$(rc cz "export PATH=$SHADOW:\$PATH" .zshrc)" "$W/plain"
  codex_case rc-zshenv-path "$(rc ce "export PATH=$SHADOW:\$PATH" .zshenv)" "$W/plain"
  codex_case rc-zprofile-path "$(rc cp "export PATH=$SHADOW:\$PATH" .zprofile)" "$W/plain"
  codex_case rc-function "$(rc cf 'switchboard-item() { echo FUNCTION ran; }' .zshrc)" "$W/plain"
  mkdir -p "$W/cx/.codex"; printf '[shell_environment_policy]\nset = { PATH = "%s:/usr/bin:/bin" }\n' "$SHADOW" > "$W/cx/.codex/config.toml"
  local real; real=$(cd "$W/cx" && pwd -P)
  codex_case project-config-untrusted "$T/zd-empty" "$real"
  codex_case project-config-trusted "$T/zd-empty" "$real" -c "projects={\"$real\"={trust_level=\"trusted\"}}"
}

run_tmux() {
  tmux -V
  local c=(env -i HOME="$HOME" SHELL=/bin/sh LANG=en_US.UTF-8)
  "${c[@]}" PATH=/usr/bin:/bin:$(dirname "$(command -v tmux)") tmux -L $SOCK -f /dev/null new-session -d -s keep
  probe() { local label=$1 cpath=$2 eflag=$3
    printf "new-session -d -s %s %s 'echo \$PATH > %s; sleep 5'\n" "$label" "$eflag" "$T/$label" |
      "${c[@]}" PATH="$cpath" "$(command -v tmux)" -L $SOCK source-file -
    sleep 1; echo "$label: $(cat "$T/$label" | scrub)"; }
  probe client-path-only /CLIENT:/usr/bin:/bin ""
  probe e-path-only /usr/bin:/bin "-e PATH=/EFLAG:/usr/bin:/bin"
  probe both /CLIENT:/usr/bin:/bin "-e PATH=/EFLAG:/usr/bin:/bin"
}

run_exe() {
  mkdir -p "$T/real" "$T/small"; printf 'fn main() { println!("{}", std::env::current_exe().unwrap().display()); }\n' > "$T/e.rs"
  rustc -o "$T/real/dispatch" "$T/e.rs"
  ln -s "$T/real/dispatch" "$T/small/dispatch"
  echo "symlink by bare name: $(PATH=$T/small dispatch | scrub)"
  printf '#!/bin/sh\nexec "%s" "$@"\n' "$T/real/dispatch" > "$T/small/sh-shim"; chmod +x "$T/small/sh-shim"
  echo "sh shim by bare name: $(PATH=$T/small:/bin sh-shim | scrub)"
}
"run_$1"
