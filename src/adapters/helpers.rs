//! The directory of helper commands agent sessions get on their `PATH`,
//! so an agent types `switchboard-item` and not its full path. The
//! directory the binaries live in is not used itself: it also holds
//! `switchboard`, which starts the app, and the hook and MCP binaries.

use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

/// The commands an agent may type by name.
pub const HELPERS: [&str; 4] = [
    "switchboard-item",
    "switchboard-ask",
    "switchboard-env",
    "dispatch",
];

/// Where the directories live under the data directory.
const BIN_DIR: &str = "bin";

/// Write the helper directory for the binaries in `exe_dir` and return
/// it: `<data dir>/bin/<hash of exe_dir>`, so another build sharing the
/// data directory gets its own and neither repoints the other's
/// sessions. A helper missing from `exe_dir` gets no entry.
///
/// Each entry is a script that `exec`s the binary, not a symlink:
/// started through a symlink, `current_exe` answers the symlink's path on
/// macOS, and `dispatch` looks beside its own executable for the others
/// (`spikes/20261221-2202-bare-name-allow`).
pub fn write_helper_dir(data_dir: &Path, exe_dir: &Path) -> io::Result<PathBuf> {
    let dir = std::path::absolute(data_dir)?
        .join(BIN_DIR)
        .join(install_key(exe_dir));
    // A `PATH` entry cannot hold its separator.
    if dir.to_string_lossy().contains(':') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} cannot go on PATH: it holds a `:`", dir.display()),
        ));
    }
    std::fs::create_dir_all(&dir)?;
    for name in HELPERS {
        let target = exe_dir.join(name);
        let entry = dir.join(name);
        if target.is_file() {
            write_script(&entry, &target)?;
        } else if let Err(e) = std::fs::remove_file(&entry)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
    }
    Ok(dir)
}

/// The first 16 hex digits of the SHA-256 of `exe_dir`.
fn install_key(exe_dir: &Path) -> String {
    use std::fmt::Write as _;
    use std::os::unix::ffi::OsStrExt as _;
    Sha256::digest(exe_dir.as_os_str().as_bytes())
        .iter()
        .take(8)
        .fold(String::new(), |mut hex, b| {
            let _ = write!(hex, "{b:02x}");
            hex
        })
}

/// Replaced by rename, since a running session may start it at any time.
fn write_script(entry: &Path, target: &Path) -> io::Result<()> {
    let target = target.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not UTF-8", target.display()),
        )
    })?;
    let quoted = target.replace('\'', "'\\''");
    let temp = entry.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&temp, format!("#!/bin/sh\nexec '{quoted}' \"$@\"\n"))?;
    std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&temp, entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// A stand-in binary that prints its own path, then each argument in
    /// brackets.
    fn stub(dir: &Path, name: &str) {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\necho \"$0\"\nprintf '[%s]' \"$@\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_script_runs_the_real_binary_with_its_arguments_intact() {
        let tmp = tempfile::tempdir().unwrap();
        let exe_dir = tmp.path().join("My App's $HOME");
        std::fs::create_dir_all(&exe_dir).unwrap();
        stub(&exe_dir, "switchboard-item");
        let dir = write_helper_dir(&tmp.path().join("data dir"), &exe_dir).unwrap();
        // Twice: every app start rewrites it.
        assert_eq!(
            write_helper_dir(&tmp.path().join("data dir"), &exe_dir).unwrap(),
            dir
        );
        let out = Command::new(dir.join("switchboard-item"))
            .args(["open", "a \"b\" $c 'd'", "", "*"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!(
                "{}\n[open][a \"b\" $c 'd'][][*]",
                exe_dir.join("switchboard-item").display()
            )
        );
    }

    #[test]
    fn only_the_four_helpers_that_exist_get_a_script() {
        let tmp = tempfile::tempdir().unwrap();
        let exe_dir = tmp.path().join("MacOS");
        std::fs::create_dir_all(&exe_dir).unwrap();
        for name in [
            "switchboard",
            "switchboard-hook",
            "switchboard-mcp",
            "switchboard-item",
            "switchboard-ask",
            "switchboard-env",
            "dispatch",
        ] {
            stub(&exe_dir, name);
        }
        let dir = write_helper_dir(tmp.path(), &exe_dir).unwrap();
        assert_eq!(
            entries(&dir),
            [
                "dispatch",
                "switchboard-ask",
                "switchboard-env",
                "switchboard-item"
            ]
        );
        // One that is gone at the next start loses its script.
        std::fs::remove_file(exe_dir.join("switchboard-ask")).unwrap();
        write_helper_dir(tmp.path(), &exe_dir).unwrap();
        assert_eq!(
            entries(&dir),
            ["dispatch", "switchboard-env", "switchboard-item"]
        );
    }

    #[test]
    fn two_installs_sharing_a_data_directory_get_two_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        for dir in [&a, &b] {
            std::fs::create_dir_all(dir).unwrap();
            stub(dir, "dispatch");
        }
        let first = write_helper_dir(tmp.path(), &a).unwrap();
        let second = write_helper_dir(tmp.path(), &b).unwrap();
        assert_ne!(first, second);
        for (dir, exe_dir) in [(&first, &a), (&second, &b)] {
            assert_eq!(dir.parent(), Some(tmp.path().join("bin").as_path()));
            let key = dir.file_name().unwrap().to_str().unwrap();
            assert!(
                key.len() == 16 && key.bytes().all(|c| c.is_ascii_hexdigit()),
                "{key}"
            );
            let script = std::fs::read_to_string(dir.join("dispatch")).unwrap();
            assert!(
                script.contains(&exe_dir.join("dispatch").display().to_string()),
                "{script}"
            );
        }
    }

    #[test]
    fn a_data_directory_path_cannot_hold_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(write_helper_dir(&tmp.path().join("a:b"), tmp.path()).is_err());
    }
}
