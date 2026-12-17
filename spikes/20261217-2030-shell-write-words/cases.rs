fn main() {
    for c in [
        // present test cases
        "cd /w/orchard && cat > plans/a.md <<'EOF'\n# hi\nEOF",
        "cat >plans/a.md <<EOF",
        "echo x >> \"/abs/b.md\"",
        "printf x | tee -a notes.md",
        "cargo test 2>/dev/null",
        "cargo test 2>&1 | head",
        "ls -la",
        // the issue's four
        r#"cd "/Users/me/Library/Application Support/Switchboard/standing/ops" && cat > review.md <<'EOF'"#,
        r#"cat > "my notes.md""#,
        r#"echo x | tee "my notes.md""#,
        r"cat > my\ notes.md",
        // operators, expansions, comments
        r#"echo "a > b""#,
        r#"cd "/a b"; cat > f"#,
        "cd /x; cat > f",
        "cd /x&&cat >f",
        "cat > $OUT/f",
        "cat > ~/f",
        "echo x 1>out",
        "echo x &>out",
        "echo x >|out",
        "ls # > old.md",
        "cat > f # it's",
    ] {
        println!("{:?} -> {:?}", c, shell_write_target(c));
    }
}
