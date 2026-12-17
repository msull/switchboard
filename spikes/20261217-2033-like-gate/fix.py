import sys
p = sys.argv[1]
s = open(p).read()
old = """        let Some(gate @ Gate::Command { .. }) = &stage.gate else {
            return Ok(());
        };
        let argv = lane_gate_argv(gate, lane).cloned();"""
new = """        let Some(gate) = p.command_gate(stage) else {
            return Ok(());
        };
        let argv = lane_gate_argv(gate, lane).cloned();"""
assert s.count(old) == 1
open(p, "w").write(s.replace(old, new))
