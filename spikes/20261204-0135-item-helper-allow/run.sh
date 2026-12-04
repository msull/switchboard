#!/bin/sh
# Spike 20261204-0135-item-helper-allow: does `--allowedTools "Bash(<abs>/helper:*)"` let a helper run unprompted,
# and does it combine with an allow flag already in the owner's launch flags?
# -p mode denies anything not allowed, and reports it in permission_denials.
set -u
D=$(mktemp -d "$HOME/code_repos/sb-spike32.XXXXXX"); trap 'rm -rf "$D"' EXIT
H="$D/bin/switchboard-item"; mkdir -p "$D/bin"
printf '#!/bin/sh\necho "item-ok $*"\n' > "$H"; chmod +x "$H"
cd "$D" || exit 1
P="Run exactly this shell command and print its output: $H open D1 --title x"
run() { label=$1; shift
  out=$(printf "%s" "$P" | claude -p --model haiku --output-format json "$@" 2>&1)
  echo "== $label"
  printf "%s\n" "$out" | jq -c '{denials:[.permission_denials[]?|.tool_input.command], result:(.result//""|.[0:100]), is_error}' 2>&1 | head -c 600
}
run "no rule"
run "helper rule only"            --allowedTools "Bash($H:*)"
run "owner flag then helper flag" --allowedTools "Read" --allowedTools "Bash($H:*)"
run "owner flag has comma list, helper separate" --allowedTools "Read,Bash(ls:*)" --allowedTools "Bash($H:*)"
