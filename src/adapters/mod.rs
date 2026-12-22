//! Concrete implementations of the ports, plus `fakes`: one per port,
//! for tests, and the secret store off macOS.

pub mod agents;
pub mod artifacts;
pub mod bonjour;
pub(crate) mod codex_status;
pub mod control;
pub mod controller;
pub mod diff;
pub mod dispatch;
pub mod displays;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod dnssd;
pub mod dock;
pub mod dotenv;
pub mod evidence;
pub mod fakes;
pub mod files;
pub mod ghostty;
pub mod git;
pub mod helpers;
pub mod hooks;
pub mod items;
#[cfg(target_os = "macos")]
pub mod keychain;
pub mod logfile;
pub mod owed;
pub mod paired_hosts;
pub mod project_config;
pub mod remote;
pub mod round_files;
pub mod scrollback;
pub mod standing;
pub mod store;
pub mod tmux;
pub mod transcript;
pub mod updates;
pub mod web;

use std::path::{Path, PathBuf};

/// A JSON error without its message, which can quote a string from the
/// file: its kind, line and column only.
pub(crate) fn json_error(e: &serde_json::Error) -> String {
    let kind = match e.classify() {
        serde_json::error::Category::Io => "an I/O error",
        serde_json::error::Category::Syntax => "a syntax error",
        serde_json::error::Category::Data => "a data error",
        serde_json::error::Category::Eof => "an early end",
    };
    format!("{kind} at line {} column {}", e.line(), e.column())
}

/// `$HOME`, or `/` when it is unset.
fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

/// The directories on `PATH`, in order.
fn path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default()
}

/// The first `<dir>/<name>` that is a file, trying `dirs` in order.
fn find_in(dirs: impl IntoIterator<Item = PathBuf>, name: impl AsRef<Path>) -> Option<PathBuf> {
    dirs.into_iter()
        .map(|d| d.join(name.as_ref()))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_json_error_quotes_nothing_from_the_text() {
        #[derive(serde::Deserialize, Debug)]
        #[allow(dead_code)]
        struct Line {
            n: u64,
        }
        for text in [r#"{"n": "private words"}"#, r#"{"private words": 1"#] {
            let e = serde_json::from_str::<Line>(text).unwrap_err();
            let out = super::json_error(&e);
            assert!(!out.contains("private"), "{out}");
            assert!(out.contains("line 1 column"), "{out}");
        }
    }
}
