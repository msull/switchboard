#!/bin/sh
# Usage: run.sh <repo checkout> <empty work dir>
# Writes only under the work dir.
set -u
repo=$1
work=$2
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$work/tree" "$work/vectors/src"
export CARGO_TARGET_DIR="$work/target"

echo "== vectors: 0.10 against 0.11"
cp "$here/vectors/Cargo.toml" "$work/vectors/Cargo.toml"
cp "$here/vectors/main.rs" "$work/vectors/src/main.rs"
(cd "$work/vectors" && cargo run -q)
printf 'abc  shasum  '; printf abc | shasum -a 256

# The commit before the bump: a later tree has nothing left to change.
git -C "$repo" archive 1d9be08 | tar x -C "$work/tree"
cd "$work/tree" || exit 1
sed -i '' 's/^sha2 = "0.10"$/sha2 = "0.11"/' Cargo.toml dispatch/Cargo.toml mcp/Cargo.toml
echo "== lock"
cargo update -p sha2 2>&1

echo "== errors before any source change"
cargo check --locked --workspace --all-targets --keep-going --message-format short 2>&1 |
    grep -E '^[a-z/_]+.*: error|could not compile|Finished'

echo "== throwaway fix of updates.rs, then clippy"
python3 -I - src/adapters/updates.rs <<'EOF'
import sys
p = sys.argv[1]
s = open(p).read()
old = '''    std::io::copy(&mut file, &mut hasher).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(format!("{:x}", hasher.finalize()))
'''
new = '''    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = std::io::Read::read(&mut file, &mut buffer).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().iter().fold(String::new(), |mut s, b| {
        let _ = std::fmt::Write::write_fmt(&mut s, format_args!("{b:02x}"));
        s
    }))
'''
assert s.count(old) == 1
open(p, "w").write(s.replace(old, new))
EOF
cargo clippy --locked --workspace --all-targets -- -D warnings 2>&1 | grep -E '^(error|warning)|-->|Finished'
echo "== dispatch for Linux"
cargo clippy --locked -p dispatch --all-targets --target x86_64-unknown-linux-gnu -- -D warnings 2>&1 |
    grep -E '^(error|warning)|-->|Finished'
