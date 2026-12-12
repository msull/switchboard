#!/bin/sh
# Launch Claude Code twice in a throwaway trusted directory, once with a
# --settings file carrying three hooks and the auto-mode-setup override,
# once without the override, and print whether the init message offers
# /auto-mode-setup and which hooks ran. One haiku turn each.
set -e
W=$HOME/code_repos/spike-amso-$(date -u +%Y%m%d-%H%M%S)
mkdir -p "$W"; cd "$W"; L=$W/hook.log
cat > with.json <<J
{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"echo SessionStart >> $L","timeout":5}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"echo UserPromptSubmit >> $L","timeout":5}]}],"Stop":[{"hooks":[{"type":"command","command":"echo Stop >> $L","timeout":5}]}]},"skillOverrides":{"auto-mode-setup":"off"}}
J
python3 -c "import json;d=json.load(open('with.json'));d.pop('skillOverrides');json.dump(d,open('without.json','w'))"
for v in with without; do
  : > "$L"
  claude -p --model haiku --settings "$W/$v.json" --output-format stream-json \
    --verbose --include-hook-events "Reply with the single word ok." \
    < /dev/null > "$W/$v.out" 2>&1 || true
  echo "== $v"
  python3 - "$W/$v.out" <<'P'
import json, sys
for line in open(sys.argv[1]):
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get('type') == 'system' and m.get('subtype') == 'init':
        sc = m.get('slash_commands', [])
        print('init offers auto-mode-setup:', 'auto-mode-setup' in sc, 'slash commands:', len(sc))
    elif m.get('type') == 'system':
        print('system', m.get('subtype'), m.get('hook_event_name') or m.get('hook_event', ''))
    elif m.get('type') == 'result':
        print('result', m.get('result'))
P
  cat "$L"
done
rm -rf "$W"
