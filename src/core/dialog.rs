//! Recognising Claude Code's auto mode setup dialog in a pane's text.
//!
//! Claude Code may end a turn by offering to set up auto mode, a menu
//! with `Yes` highlighted, and that offer opens a setup screen of
//! toggles. Both are titled [`AUTO_MODE_DIALOG_TITLE`]. A line typed
//! into either is lost, and its Enter accepts the offer or continues the
//! setup, so nothing is typed while one shows (#589). No hook reports
//! either screen; the pane's text is all there is.
//!
//! The dialogs share no text that is guaranteed to be theirs: the footer
//! "esc to cancel" is also in trust and permission prompts and in output
//! an agent quotes. So a match needs both that footer where a dialog
//! draws it and one of the screens' own strings in the block above it.
//! The offer is drawn in two ways: at the bottom of the screen in place
//! of the input box, or above a live input box. A rule (a line of `─`)
//! that opens the dialog's block starts in column 0; Claude Code
//! indents what an agent or a tool prints, so a quoted dialog's rule
//! does not, and it is never taken for the real one.

/// The title both screens of the auto mode setup carry.
pub const AUTO_MODE_DIALOG_TITLE: &str = "Teach auto mode about your environment?";

/// The footer every version and screen of the dialog shows, lowercased.
const FOOTER: &str = "esc to cancel";
/// How far up a footer at the bottom of the screen looks for its block
/// when no rule opens it.
const BLOCK_LINES: usize = 25;
/// How many lines below the footer still count as "at the bottom".
const BOTTOM_LINES: usize = 3;
/// The mode and status lines Claude Code draws under its input box.
const STATUS_LINES: usize = 8;
/// The offer: both strings must be in the block.
const OFFER: [&str; 2] = [
    "auto mode works better when it knows your environment",
    "not now",
];
/// The setup screen: either string is enough.
const SETUP: [&str; 2] = ["also scan shell history", "how you use claude here"];

/// Whether `screen`, a pane's captured text, shows Claude Code's auto
/// mode setup offer or its setup screen.
#[must_use]
pub fn shows_auto_mode_dialog(screen: &str) -> bool {
    let lines: Vec<&str> = screen
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let Some((start, end)) = footer(&lines) else {
        return false;
    };
    let block = if lines.len() - 1 - end < BOTTOM_LINES {
        Some(block_above(&lines, start).unwrap_or_else(|| start.saturating_sub(BLOCK_LINES)))
    } else if above_input_box(&lines[end + 1..]) {
        block_above(&lines, start)
    } else {
        None
    };
    block.is_some_and(|from| names_the_dialog(&lines[from..=end]))
}

/// The lowest footer: one line, or two that a narrow pane wrapped it
/// across. Its first and last index.
fn footer(lines: &[&str]) -> Option<(usize, usize)> {
    (0..lines.len()).rev().find_map(|i| {
        if collapsed(lines[i]).contains(FOOTER) {
            Some((i, i))
        } else if i > 0
            && !collapsed(lines[i - 1]).contains(FOOTER)
            && collapsed(&format!("{} {}", lines[i - 1], lines[i])).contains(FOOTER)
        {
            Some((i - 1, i))
        } else {
            None
        }
    })
}

/// The first line of the block above `start`: the line after the
/// nearest rule above it, if there is one.
fn block_above(lines: &[&str], start: usize) -> Option<usize> {
    lines[..start]
        .iter()
        .rposition(|l| is_rule(l))
        .map(|r| r + 1)
}

/// Whether `below`, the lines under a footer, are exactly an input box:
/// a rule, a line beginning `❯` and any draft lines, a rule, then a few
/// mode or status lines.
fn above_input_box(below: &[&str]) -> bool {
    let [top, prompt, rest @ ..] = below else {
        return false;
    };
    if !is_rule(top) || !prompt.starts_with('❯') {
        return false;
    }
    rest.iter()
        .position(|l| is_rule(l))
        .is_some_and(|close| rest.len() - 1 - close <= STATUS_LINES)
}

/// A line that begins in column 0 with at least eight `─`; a label may
/// follow them.
fn is_rule(line: &str) -> bool {
    line.chars().take_while(|c| *c == '─').count() >= 8
}

/// Whether the block carries one of the two screens' own strings.
fn names_the_dialog(block: &[&str]) -> bool {
    let text = collapsed(&block.join(" "));
    OFFER.iter().all(|s| text.contains(s)) || SETUP.iter().any(|s| text.contains(s))
}

/// Lowercased, with each run of whitespace one space.
fn collapsed(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str =
        "────────────────────────────────────────────────────────────────────────────────";

    /// The offer drawn above a live input box (2.1.332), with `draft`
    /// in the box.
    fn offer_above_box(draft: &[&str]) -> String {
        let mut lines = vec![
            "⏺ Done. The tests pass.".to_owned(),
            String::new(),
            RULE.to_owned(),
            " Teach auto mode about your environment?".to_owned(),
            String::new(),
            " Auto mode works better when it knows your environment. Takes about a minute."
                .to_owned(),
            String::new(),
            " ❯ 1. Yes".to_owned(),
            "   2. Not now".to_owned(),
            "   3. Don't show again".to_owned(),
            String::new(),
            " Enter to confirm · Esc to cancel".to_owned(),
            RULE.to_owned(),
        ];
        match draft {
            [] => lines.push("❯ ".to_owned()),
            [first, more @ ..] => {
                lines.push(format!("❯ {first}"));
                lines.extend(more.iter().map(|l| format!("  {l}")));
            }
        }
        lines.push(RULE.to_owned());
        lines.push("  ⏵⏵ auto mode on (shift+tab to cycle)".to_owned());
        lines.join("\n")
    }

    #[test]
    fn the_offer_above_an_input_box_is_seen() {
        assert!(shows_auto_mode_dialog(&offer_above_box(&[])));
    }

    #[test]
    fn the_offer_above_a_box_with_a_draft_is_seen() {
        assert!(shows_auto_mode_dialog(&offer_above_box(&[
            "review the diff",
            "and say what broke",
        ])));
    }

    #[test]
    fn the_offer_at_the_bottom_is_seen() {
        let screen = [
            "⏺ Done.",
            RULE,
            " Teach auto mode about your environment?",
            " Auto mode works better when it knows your environment. Takes about a minute.",
            " ❯ 1. Yes",
            "   2. Not now",
            "   3. Don't show again",
            " Enter to confirm · Esc to cancel",
        ]
        .join("\n");
        assert!(shows_auto_mode_dialog(&screen));
    }

    #[test]
    fn the_setup_screen_is_seen() {
        let screen = [
            "⏺ Done.",
            RULE,
            " Teach auto mode about your environment?",
            "",
            " How you use Claude here",
            " ❯ [x] Read project files",
            "   [ ] Also scan shell history",
            "",
            "   Continue",
            "",
            " up/down to navigate · space to toggle · esc to cancel",
            "",
        ]
        .join("\n");
        assert!(shows_auto_mode_dialog(&screen));
    }

    #[test]
    fn the_older_footer_is_seen() {
        let screen = [
            RULE,
            " Teach auto mode about your environment?",
            " How you use Claude here",
            "   Continue",
            " ←/→ to change · Enter to continue · Esc to cancel",
        ]
        .join("\n");
        assert!(shows_auto_mode_dialog(&screen));
    }

    #[test]
    fn a_narrow_pane_that_wraps_every_line_is_seen() {
        let screen = [
            "────────────────────────────",
            " Teach auto mode about your",
            " environment?",
            " Auto mode works better when",
            " it knows your environment.",
            " Takes about a minute.",
            " ❯ 1. Yes",
            "   2. Not now",
            "   3. Don't show again",
            " Enter to confirm · Esc to",
            " cancel",
        ]
        .join("\n");
        assert!(shows_auto_mode_dialog(&screen));
    }

    /// The offer as an agent's reply quotes it, above the real input box.
    fn quoted(with_rule: bool) -> String {
        let mut lines = vec!["⏺ The pane showed this:"];
        if with_rule {
            lines.push("  ──────────────────────────────────────");
        }
        lines.extend([
            "  Teach auto mode about your environment?",
            "  Auto mode works better when it knows your environment.",
            "  ❯ 1. Yes",
            "    2. Not now",
            "  Enter to confirm · Esc to cancel",
            RULE,
            "❯ ",
            RULE,
            "  ? for shortcuts",
        ]);
        lines.join("\n")
    }

    #[test]
    fn a_quoted_dialog_is_not_seen() {
        assert!(!shows_auto_mode_dialog(&quoted(true)));
        assert!(!shows_auto_mode_dialog(&quoted(false)));
    }

    #[test]
    fn trust_and_permission_prompts_are_not_seen() {
        let trust = [
            RULE,
            " Do you trust the files in this folder?",
            " ❯ 1. Yes, proceed",
            "   2. No, exit",
            " Enter to confirm · Esc to cancel",
        ]
        .join("\n");
        let permission = [
            RULE,
            " Bash command",
            "   rm -rf build",
            " Do you want to proceed?",
            " ❯ 1. Yes",
            "   2. No, and tell Claude what to do differently (esc)",
            " Esc to cancel",
        ]
        .join("\n");
        assert!(!shows_auto_mode_dialog(&trust));
        assert!(!shows_auto_mode_dialog(&permission));
    }

    #[test]
    fn an_empty_screen_is_not_seen() {
        assert!(!shows_auto_mode_dialog(""));
        assert!(!shows_auto_mode_dialog("\n\n   \n"));
    }

    #[test]
    fn a_footer_far_above_the_bottom_is_not_seen() {
        let mut screen = vec![
            RULE,
            " Teach auto mode about your environment?",
            " How you use Claude here",
            " Esc to cancel",
        ];
        screen.extend(["⏺ more", "⏺ more", "⏺ more", "⏺ more"]);
        assert!(!shows_auto_mode_dialog(&screen.join("\n")));
    }
}
