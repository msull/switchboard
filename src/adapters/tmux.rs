//! tmux process host on a private socket (`-L switchboard`) with the app's
//! own config file, so it never sees the user's sessions or `~/.tmux.conf`.
//! Every method is one `std::process::Command` running the tmux client.
//! The server process keeps the argv of the client that started it for
//! as long as it runs, so a spawn starts it with a bare `start-server`
//! and sends `new-session` (with its `-e` values and pane command) on
//! the client's stdin through `source-file -` (spike 18). The same
//! script then removes the launch token and the secret values from the
//! session environment and keeps the line out of the server's message
//! log, where any client of the socket could read them
//! (`spikes/20261217-2336-token-scrub`). The command mapping and the
//! measured quirks come from spike 02.

use std::fmt::Write as _;
use std::io;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use crate::core::RECORD_TOKEN_ENV;
use crate::ports::host::{
    HostId, HostInfo, HostList, HostStatus, Liveness, PipeStart, ProcessHost, SpawnSpec,
};

/// Oldest tmux that has `new-session -e`, `pane_dead_status` and
/// `source-file -`.
const MIN_VERSION: (u32, u32) = (3, 2);

/// The tmux client's argv for every spawn. The `";"` is its own element
/// because no shell is involved: that is how tmux separates commands.
/// `start-server` does nothing when a server runs already, and
/// `source-file` cannot start one on its own. Everything taken from a
/// `SpawnSpec` goes on stdin (`spawn_script`), never here.
const SPAWN_ARGS: [&str; 4] = ["start-server", ";", "source-file", "-"];

/// Set only in the environment of a spawning client that has a
/// `path_prefix`. A server takes its global environment from the client
/// that starts it, so the name is there exactly when this client did,
/// and `GLOBAL_PATH_MARK`'s line takes it out again.
const GLOBAL_PATH_MARK: &str = "SWITCHBOARD_STARTED_SERVER";

/// The first line of every script that hands values over. tmux keeps
/// each command it runs, `-e` values included, in a server message log
/// that any client can print with `show-messages`; a limit of 0 keeps
/// nothing and empties what was kept. It is a server option, which the
/// config file sets only when a server starts, so it is said every time.
const NO_MESSAGE_LOG: &str = "set-option -s message-limit 0\n";

/// One line per pane, tab separated, in the order `parse_status` expects.
const STATUS_FORMAT: &str = "#{session_name}\t#{pane_dead}\t#{pane_dead_status}\t#{pane_pid}\t\
                             #{pane_current_command}\t#{pane_current_path}\t#{window_activity}\t\
                             #{pane_title}";

/// The tmux config the private server runs with. `remain-on-exit` keeps
/// dead panes around so exit codes are observable; `set-titles` passes
/// OSC titles (Claude Code sets them) through to `pane_title`;
/// `window-size latest` lets a window follow whichever client attached
/// last (the embedded terminal, a Ghostty window), while a detached
/// window keeps the size it was created with.
const DEFAULT_CONFIG: &str = "\
set -g remain-on-exit on
set -g history-limit 50000
set -g default-terminal \"tmux-256color\"
set -g mouse on
set -g status off
set -g window-size latest
set -g allow-passthrough on
set -g escape-time 10
set -g focus-events on
set -g set-titles on
set -g set-titles-string \"#{pane_title}\"
";

/// How long `shut_down` waits for the old server to exit. A client that
/// did not answer held a killed server for 22 s in the kill-server spike.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(30);

/// Gap between typed text and the Enter that submits it.
const ENTER_DELAY: std::time::Duration = std::time::Duration::from_millis(150);

/// Bytes per `send-keys` call. Each byte is one hex argument, and tmux
/// refuses a command past a few thousand arguments ("command too
/// long"), so a long message goes over in pieces.
const SEND_CHUNK: usize = 512;

/// A handle to one private tmux server, addressed by socket name or path.
#[derive(Debug, Clone)]
pub struct TmuxHost {
    socket: String,
    config: PathBuf,
    bin: PathBuf,
}

impl TmuxHost {
    /// `socket` is a name under tmux's default directory (`-L`) or, when it
    /// contains `/`, a socket path (`-S`). A relative path is made absolute
    /// here, because the attach command runs in the session's working
    /// directory. `config_path` is passed as `-f`; `None` means `/dev/null`,
    /// which keeps the user's `~/.tmux.conf` out. The binary is
    /// `SWITCHBOARD_TMUX` when set (a bundled copy, say), otherwise `tmux`
    /// from `PATH`.
    #[must_use]
    pub fn new(socket: &str, config_path: Option<PathBuf>) -> Self {
        let absolute = socket
            .contains('/')
            .then(|| std::path::absolute(socket).ok())
            .flatten()
            .and_then(|path| path.into_os_string().into_string().ok());
        Self {
            socket: absolute.unwrap_or_else(|| socket.to_owned()),
            config: config_path.unwrap_or_else(|| PathBuf::from("/dev/null")),
            bin: std::env::var_os("SWITCHBOARD_TMUX").map_or_else(locate_tmux, PathBuf::from),
        }
    }

    /// The socket the app's server lives on.
    #[must_use]
    pub fn default_socket() -> &'static str {
        "switchboard"
    }

    /// Write the app's tmux config to `path` (parent directories created).
    pub fn write_default_config(path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, DEFAULT_CONFIG)
    }

    /// Stop `pipe-pane` on the session and start it again on `new_path`.
    /// A bare rename of the old file is not enough: the old `cat` keeps its
    /// descriptor, so the pipe has to be restarted (design: scrollback
    /// rotation).
    pub fn rotate_scrollback(&self, id: &HostId, new_path: &Path) -> io::Result<()> {
        // `pipe-pane` with no command turns the pipe off.
        self.run(&["pipe-pane", "-t", &pane_target(id)])?;
        self.pipe_to(id, new_path)
    }

    /// Start and kill a throwaway session, to learn whether this tmux
    /// can host one at all. A version check is not enough: Ubuntu's
    /// tmux 3.4 dies at window spawn under `window-size manual` on
    /// GitHub's runners (a plain container is fine), so the tests call
    /// this to skip cleanly there.
    pub fn smoke_test(&self) -> io::Result<()> {
        // The same path `spawn` takes, so a tmux that cannot read
        // commands from stdin is skipped here rather than failing every
        // spawn test.
        let smoke = SpawnSpec {
            id: HostId("smoke".into()),
            cwd: PathBuf::from("/"),
            command: None,
            env: Vec::new(),
            hidden: Vec::new(),
            path_prefix: None,
            scrollback: None,
        };
        let started = self.run_spawn(&smoke);
        let _ = self.run(&["kill-session", "-t", "=smoke"]);
        // Killing the last session makes the server exit on its own
        // time; a `new-session` that reaches it first is answered
        // "server exited unexpectedly". Wait until it is gone.
        for _ in 0..40 {
            match self.run(&["list-sessions"]) {
                Err(e) if is_no_server(&e) => break,
                _ => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
        started.map(|_| ())
    }

    /// Kill the whole server on this socket, ending every session. Its
    /// return proves nothing about the server's exit: the app restarts
    /// the server through `shut_down`, which waits for that, and tests
    /// call this to clean up.
    pub fn kill_server(&self) -> io::Result<()> {
        match self.run(&["kill-server"]) {
            Ok(_) => Ok(()),
            Err(e) if is_no_server(&e) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The running server's pid, as the server answers it. With none
    /// there the error is tmux's own, for the caller to read.
    fn read_server_pid(&self) -> io::Result<u32> {
        let out = self.run(&["display-message", "-p", "#{pid}"])?;
        out.trim()
            .parse()
            .map_err(|_| io::Error::other(format!("unreadable server pid {:?}", out.trim())))
    }

    /// Wait until `done` holds, up to `SHUTDOWN_WAIT`.
    fn wait_for(mut done: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + SHUTDOWN_WAIT;
        while !done() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    /// Re-apply the options a running server may have started without.
    /// The server outlives the app, so a config change only reaches an
    /// old server this way. No server is fine: the next spawn starts one
    /// from the config file.
    ///
    /// The message log goes too, which holds the `new-session` lines of
    /// spawns made before it was turned off. A server started by an app
    /// that itself ran inside a pane holds that pane's token in its global
    /// environment, which is removed here.
    pub fn apply_options(&self) -> io::Result<()> {
        let unset_token = ["set-environment", "-g", "-u", RECORD_TOKEN_ENV];
        for args in [
            &["set-option", "-g", "window-size", "latest"][..],
            &["set-option", "-s", "message-limit", "0"],
            &unset_token,
        ] {
            match self.run(args) {
                Ok(_) => {}
                Err(e) if is_no_server(&e) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The flag that addresses the socket: `-S` for a path, `-L` for a name.
    fn socket_flag(&self) -> &'static str {
        if self.socket.contains('/') {
            "-S"
        } else {
            "-L"
        }
    }

    /// A `Command` for this server: `tmux -L|-S <socket> -f <config> ...`.
    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.arg(self.socket_flag())
            .arg(&self.socket)
            .arg("-f")
            .arg(&self.config);
        // The server inherits this process's environment on first start,
        // and every pane inherits the server's. An app launched from the
        // Dock gets launchd's minimal PATH, so add the usual tool dirs.
        cmd.env("PATH", augmented_path());
        // Without a UTF-8 locale tmux replaces the tab separators in
        // `-F` output with `_` (and a server started that way treats pane
        // output as ASCII). Dock-launched apps have no LANG at all.
        if !has_utf8_locale() {
            cmd.env("LANG", "en_US.UTF-8");
        }
        // When Switchboard itself was launched from inside a Claude Code
        // session, the inherited CLAUDE* variables make child agents skip
        // transcript writes, which breaks resume. Strip them.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CLAUDE") {
                cmd.env_remove(&key);
            }
        }
        // An app started from inside a pane has that pane's token, and a
        // server this command starts would hold it for every client.
        cmd.env_remove(RECORD_TOKEN_ENV);
        cmd.env_remove(GLOBAL_PATH_MARK);
        cmd
    }

    /// Run one tmux command and return its stdout, or its stderr as the
    /// error message on a non-zero exit.
    fn run(&self, args: &[&str]) -> io::Result<String> {
        let out = self.command().args(args).output()?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(io::Error::other(
                String::from_utf8_lossy(&out.stderr).trim_end().to_owned(),
            ))
        }
    }

    /// `run` with `input` on the command's stdin, for text that must not
    /// go on a command line: there is no argument limit on stdin, and a
    /// message never shows in a process listing.
    fn run_with_stdin(&self, args: &[&str], input: &[u8]) -> io::Result<String> {
        Self::feed(self.command().args(args), input)
    }

    /// The client that makes a session. tmux gives a new pane the `PATH`
    /// of the client that asked for it, over any `-e PATH=`
    /// (`spikes/20261221-2202-bare-name-allow`), so a session's own
    /// directory goes here and nowhere else.
    fn run_spawn(&self, spec: &SpawnSpec) -> io::Result<String> {
        let mut cmd = self.command();
        cmd.args(SPAWN_ARGS);
        if let Some(prefix) = &spec.path_prefix {
            cmd.env("PATH", prefixed_path(prefix)?);
            cmd.env(GLOBAL_PATH_MARK, "1");
        }
        Self::feed(&mut cmd, spawn_script(spec).as_bytes())
    }

    /// Run `cmd` with `input` on its stdin.
    fn feed(cmd: &mut Command, input: &[u8]) -> io::Result<String> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // Dropping the handle closes the pipe, which is the end of input
        // tmux waits for. A failed write still waits for the child, so it
        // is reaped, and tmux's own complaint wins over the broken pipe it
        // caused.
        let written = child
            .stdin
            .take()
            .map_or(Ok(()), |mut stdin| stdin.write_all(input));
        let out = child.wait_with_output()?;
        if !out.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&out.stderr).trim_end().to_owned(),
            ));
        }
        written?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Text with a line break goes as one paste, so a TUI reads its line
    /// breaks as part of the message rather than as Enter. `-p` brackets
    /// it only when the pane enabled bracketed paste, so a plain process
    /// never sees the markers; `-r` keeps LF, which tmux would otherwise
    /// turn into CR (an Enter per line); `-d` drops the buffer so the
    /// message does not linger in the server's buffer list.
    fn paste(&self, id: &HostId, text: &str) -> io::Result<()> {
        let buffer = format!("sb-send-{}", id.0);
        self.run_with_stdin(
            &["load-buffer", "-b", &buffer, "-"],
            paste_body(text).as_bytes(),
        )?;
        let pasted = self.run(&[
            "paste-buffer",
            "-p",
            "-r",
            "-d",
            "-b",
            &buffer,
            "-t",
            &pane_target(id),
        ]);
        if pasted.is_err() {
            let _ = self.run(&["delete-buffer", "-b", &buffer]);
        }
        pasted.map(drop)
    }

    /// A line's text without its Enter: one paste when it has a line
    /// break, typed keys when it does not.
    fn send_text(&self, id: &HostId, text: &str) -> io::Result<()> {
        if text.contains(['\n', '\r']) {
            self.paste(id, text)
        } else {
            self.write(id, text.as_bytes())
        }
    }

    fn pipe_to(&self, id: &HostId, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let shell = format!("cat >> {}", shell_quote(&path.to_string_lossy()));
        // `-o` only starts the pipe when none is running, so re-asserting
        // it at reattach does not toggle it off.
        let target = pane_target(id);
        // Keep the cursor in the pane, so it survives an app restart and
        // disappears with the pane. Only the pipe command is essential.
        // Capture the length before cat can append the first frame.
        let mut args = vec!["pipe-pane", "-o", "-t", &target, &shell];
        let marker;
        if let Ok(meta) =
            std::fs::symlink_metadata(path).or_else(|_| std::fs::File::create_new(path)?.metadata())
            && meta.is_file()
        {
            marker = format!("#{{pane_pid}}:{}:{}:{}", meta.dev(), meta.ino(), meta.len());
            args.extend([
                ";",
                "set-option",
                "-pF",
                "-t",
                &target,
                "@sb_log_start",
                &marker,
            ]);
        }
        self.run(&args)?;
        Ok(())
    }
}

impl ProcessHost for TmuxHost {
    fn probe(&self) -> Result<HostInfo, String> {
        let hint = format!(
            "Switchboard needs tmux {}.{} or newer (brew install tmux)",
            MIN_VERSION.0, MIN_VERSION.1
        );
        let out = Command::new(&self.bin)
            .arg("-V")
            .output()
            .map_err(|e| format!("tmux not found ({}): {e}. {hint}", self.bin.display()))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!("`tmux -V` failed: {}. {hint}", stderr.trim()));
        }
        let banner = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let version = parse_version(&banner)
            .ok_or_else(|| format!("unrecognised `tmux -V` output {banner:?}. {hint}"))?;
        if version < MIN_VERSION {
            return Err(format!("found {banner}, which is too old. {hint}"));
        }
        Ok(HostInfo {
            description: banner,
            persistent: true,
        })
    }

    fn list(&self) -> io::Result<Vec<HostStatus>> {
        Ok(self.list_with_pipes()?.statuses)
    }

    fn list_with_pipes(&self) -> io::Result<HostList> {
        let format = format!("#{{pane_pipe}}\t#{{@sb_log_start}}\t{STATUS_FORMAT}");
        let out = match self.run(&["list-panes", "-a", "-F", &format]) {
            Ok(out) => out,
            // No server means no sessions, which is the normal cold start.
            Err(e) if is_no_server(&e) => return Ok(HostList::default()),
            Err(e) => return Err(e),
        };
        let mut list = HostList::default();
        for line in out.lines() {
            let mut fields = line.splitn(3, '\t');
            let piped = fields.next() == Some("1");
            let start = fields.next().and_then(parse_pipe_start);
            let Some(status) = fields.next().and_then(parse_status) else {
                log::warn!("{}", unparseable(line));
                continue;
            };
            // A session's first pane stands for the session; the app
            // never opens more windows, so extras are the user's doing.
            if !list.statuses.iter().any(|s| s.id == status.id) {
                if piped
                    && let Some(start) = start
                    && matches!(status.liveness, Liveness::Running {pid, ..} if pid == start.pid)
                {
                    list.pipes.insert(status.id.clone(), start);
                }
                list.statuses.push(status);
            }
        }
        Ok(list)
    }

    fn spawn(&self, spec: &SpawnSpec) -> io::Result<()> {
        if self
            .run(&["has-session", "-t", &session_target(&spec.id)])
            .is_ok()
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("tmux session {:?} already exists", spec.id.0),
            ));
        }
        // The environment values (secrets among them) and the pane
        // command go on stdin, so no process listing ever shows them.
        if let Err(e) = self.run_spawn(spec) {
            // A failure after `new-session` would leave a pane holding
            // values the script did not get to remove. The id was free a
            // moment ago, so any session by that name is this one.
            let _ = self.run(&["kill-session", "-t", &session_target(&spec.id)]);
            return Err(e);
        }
        // A readable default title until the program sets its own.
        self.run(&[
            "select-pane",
            "-T",
            &spec.id.0,
            "-t",
            &pane_target(&spec.id),
        ])?;
        if let Some(path) = &spec.scrollback {
            self.pipe_to(&spec.id, path)?;
        }
        Ok(())
    }

    fn status(&self, id: &HostId) -> io::Result<HostStatus> {
        let missing = || HostStatus {
            id: id.clone(),
            liveness: Liveness::Missing,
            cwd: None,
            last_activity: None,
            title: None,
        };
        match self.run(&["list-panes", "-t", &session_target(id), "-F", STATUS_FORMAT]) {
            Ok(out) => Ok(out.lines().find_map(parse_status).unwrap_or_else(missing)),
            Err(e) if is_no_server(&e) || is_not_found(&e) => Ok(missing()),
            Err(e) => Err(e),
        }
    }

    fn snapshot(&self, id: &HostId, lines: Option<usize>) -> io::Result<String> {
        // `-S -N` starts N lines above the visible screen; `-S -` is the
        // top of history.
        let start = lines.map_or_else(|| "-".to_owned(), |n| format!("-{n}"));
        let out = self.run(&["capture-pane", "-p", "-t", &pane_target(id), "-S", &start])?;
        // The pane is 50 rows, so a short session ends in blank lines.
        let kept: Vec<&str> = out
            .lines()
            .rev()
            .skip_while(|l| l.trim().is_empty())
            .collect();
        Ok(kept.into_iter().rev().collect::<Vec<_>>().join("\n"))
    }

    fn write(&self, id: &HostId, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let target = pane_target(id);
        for chunk in bytes.chunks(SEND_CHUNK) {
            let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
            let mut args = vec!["send-keys", "-t", &target, "-H"];
            args.extend(hex.iter().map(String::as_str));
            self.run(&args)?;
        }
        Ok(())
    }

    fn write_line(&self, id: &HostId, text: &str) -> io::Result<()> {
        // Enter must follow the paste's closing marker, or a TUI reads it
        // as part of the paste; the thread below starts only once the text
        // has gone out, which orders it after.
        self.send_text(id, text)?;
        // The handle is a socket name and two paths, so the thread gets
        // its own copy and the UI thread never waits on the pause.
        let host = self.clone();
        let id = id.clone();
        std::thread::spawn(move || {
            std::thread::sleep(ENTER_DELAY);
            if let Err(e) = host.write(&id, b"\r") {
                log::warn!("enter after input to {} failed: {e}", id.0);
            }
        });
        Ok(())
    }

    fn send_line(&self, id: &HostId, text: &str) -> io::Result<()> {
        self.send_text(id, text)?;
        std::thread::sleep(ENTER_DELAY);
        self.write(id, b"\r")
    }

    fn send_typed(&self, id: &HostId, text: &str) -> io::Result<()> {
        self.write(id, typed_body(text).as_bytes())?;
        std::thread::sleep(ENTER_DELAY);
        self.write(id, b"\r")
    }

    /// The listing holds values: it is parsed here and only names leave.
    fn hide_env(&self, id: &HostId, hidden: &[String], keep: &[String]) -> io::Result<()> {
        let target = session_target(id);
        let listed = match self.run(&["show-environment", "-s", "-t", &target]) {
            Ok(out) => {
                let names = env_names(&out);
                if names.is_none() {
                    log::warn!(
                        "could not read the environment of {}; removing the named values only",
                        id.0
                    );
                }
                names
            }
            Err(e) => {
                log::warn!("could not list the environment of {}: {e}", id.0);
                None
            }
        };
        // tmux refreshes these from each attaching client; they are the
        // user's terminal's, not the app's.
        let refreshed: Vec<String> = self
            .run(&["show-options", "-gv", "update-environment"])
            .map(|out| out.lines().map(str::to_owned).collect())
            .unwrap_or_default();
        let remove: Vec<String> = match listed {
            Some(listed) => listed
                .into_iter()
                .filter(|n| {
                    hidden.iter().any(|h| held_name(h) == n)
                        || !(keep.iter().any(|k| held_name(k) == n) || refreshed.contains(n))
                })
                .collect(),
            None => hidden.to_vec(),
        };
        if !remove.is_empty() {
            log::info!(
                "removing {} from the environment of {}",
                remove.join(", "),
                id.0
            );
        }
        self.run_with_stdin(&["source-file", "-"], hide_script(id, &remove).as_bytes())?;
        Ok(())
    }

    fn kill(&self, id: &HostId) -> io::Result<()> {
        self.run(&["kill-session", "-t", &session_target(id)])?;
        Ok(())
    }

    /// `display-message -p` answers from the server and, unlike
    /// `new-session` or `start-server`, never starts one.
    fn server_pid(&self) -> io::Result<Option<u32>> {
        match self.read_server_pid() {
            Ok(pid) => Ok(Some(pid)),
            Err(e) if is_no_server(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Neither `kill-server` returning nor "server exited unexpectedly"
    /// proves the server is gone: a client that does not answer held one
    /// for seconds in the spike. So the old server's pid is watched until
    /// it is gone, or, when it could not be read, the socket until no
    /// server answers on it at all.
    fn shut_down(&self) -> io::Result<()> {
        // Not `server_pid`, which reads a server on its way out as none.
        let pid = match self.read_server_pid() {
            Ok(pid) => Some(pid),
            Err(e) if is_absent(&e) => return Ok(()),
            Err(e) => {
                log::warn!("could not read the tmux server's pid: {e}");
                None
            }
        };
        if let Err(e) = self.kill_server() {
            log::warn!("tmux kill-server: {e}");
        }
        if let Some(pid) = pid {
            return if Self::wait_for(|| !process_alive(pid)) {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "the tmux server (pid {pid}) has not exited"
                )))
            };
        }
        let gone =
            Self::wait_for(|| matches!(self.run(&["list-sessions"]), Err(e) if is_absent(&e)));
        if gone {
            Ok(())
        } else {
            Err(io::Error::other("the tmux server has not exited"))
        }
    }

    fn attach_command(&self, id: &HostId) -> Vec<String> {
        vec![
            self.bin.to_string_lossy().into_owned(),
            self.socket_flag().into(),
            self.socket.clone(),
            "-f".into(),
            self.config.to_string_lossy().into_owned(),
            "attach-session".into(),
            "-t".into(),
            session_target(id),
        ]
    }
}

/// Whether the locale variables tmux consults name a UTF-8 codeset.
fn has_utf8_locale() -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(std::env::var_os)
        .any(|v| v.to_string_lossy().to_ascii_uppercase().contains("UTF-8"))
}

/// Directories a Dock-launched app's PATH lacks but a login shell has.
fn extra_bin_dirs() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        super::home_dir().join(".local/bin"),
    ]
}

/// `tmux` from `PATH`, else from the usual install dirs, as an absolute
/// path so the same binary is handed to Ghostty. Falls back to the bare
/// name, which lets the probe report "not found".
fn locate_tmux() -> PathBuf {
    let dirs = super::path_dirs().into_iter().chain(extra_bin_dirs());
    super::find_in(dirs, "tmux").unwrap_or_else(|| PathBuf::from("tmux"))
}

/// The current PATH with any missing [`extra_bin_dirs`] appended.
fn augmented_path() -> std::ffi::OsString {
    let mut dirs = super::path_dirs();
    for d in extra_bin_dirs() {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| std::env::var_os("PATH").unwrap_or_default())
}

/// [`augmented_path`] behind `prefix`.
fn prefixed_path(prefix: &Path) -> io::Result<std::ffi::OsString> {
    let path = augmented_path();
    let dirs = std::iter::once(prefix.to_path_buf()).chain(std::env::split_paths(&path));
    std::env::join_paths(dirs).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

/// The body of a paste: line breaks as LF and ESC removed. tmux passes
/// CR through unchanged, where a TUI may read it as Enter, and an ESC in
/// the text could start a sequence that closes the bracket early (tmux
/// 3.7 shows it as a literal `^[`, which is no better in a prompt).
fn paste_body(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\x1b', "")
}

/// The keys of a typed send: line breaks as LF, which Claude Code takes
/// as a new line rather than Enter; TAB as a space, since a typed TAB is
/// lost; every other control character removed, since each is a keypress
/// (ESC, Ctrl+C, CR as Enter). One trailing space ends it, so a final `\`
/// or an open emoji popup does not take the Enter; Claude Code trims it
/// (`spikes/20261207-2116-typed-newline`).
fn typed_body(text: &str) -> String {
    let mut out: String = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter_map(|c| match c {
            '\n' => Some('\n'),
            '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    out.push(' ');
    out
}

/// `=name`: exact session match, so `foo` never resolves to `foobar`.
fn session_target(id: &HostId) -> String {
    format!("={}", id.0)
}

/// Pane-addressed commands (`send-keys`, `capture-pane`, `pipe-pane`,
/// `select-pane`) reject a bare `=name`; `=name:` means that session's
/// current window and its active pane.
fn pane_target(id: &HostId) -> String {
    format!("={}:", id.0)
}

/// A server that is not there, or is on its way out: after its last
/// session is killed tmux exits on its own time, and a command that
/// reaches it first is answered "server exited unexpectedly". Nothing
/// is hosted either way.
fn is_no_server(e: &io::Error) -> bool {
    let msg = e.to_string();
    msg.contains("no server running")
        || msg.contains("error connecting")
        || msg.contains("server exited unexpectedly")
}

/// No server at all on the socket. Unlike `is_no_server`, a server still
/// on its way out ("server exited unexpectedly") does not count.
fn is_absent(e: &io::Error) -> bool {
    let msg = e.to_string();
    msg.contains("no server running") || msg.contains("error connecting")
}

/// Whether a process with this pid still exists. Signal 0 checks without
/// sending anything; only "no such process" means gone.
fn process_alive(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    !matches!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    )
}

fn is_not_found(e: &io::Error) -> bool {
    e.to_string().contains("can't find")
}

/// `tmux 3.7c` -> `(3, 7)`; also accepts `tmux next-3.8` and `3.2a`.
fn parse_version(banner: &str) -> Option<(u32, u32)> {
    let rest = banner.trim().strip_prefix("tmux").unwrap_or(banner).trim();
    let rest = rest.strip_prefix("next-").unwrap_or(rest);
    let mut parts = rest.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor: String = parts
        .next()?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    Some((major, minor.parse().ok()?))
}

/// The warning for a `list-panes` line `parse_status` refused. A line
/// holds a pane's title and directory, and a newline in either splits
/// the record so a piece can start with path text, so only its shape is
/// told.
fn unparseable(line: &str) -> String {
    format!(
        "unparseable list-panes line: {} tab-separated fields, {} bytes",
        line.split('\t').count(),
        line.len()
    )
}

fn parse_pipe_start(text: &str) -> Option<PipeStart> {
    let mut parts = text.split(':');
    Some(PipeStart {
        pid: parts.next()?.parse().ok()?,
        device: parts.next()?.parse().ok()?,
        inode: parts.next()?.parse().ok()?,
        offset: parts.next()?.parse().ok()?,
    })
}

/// One `STATUS_FORMAT` line into a status; `None` for a malformed line.
fn parse_status(line: &str) -> Option<HostStatus> {
    let mut f = line.split('\t');
    let name = f.next()?;
    let dead = f.next()? == "1";
    let dead_status = f.next()?;
    let pid = f.next()?;
    let command = f.next()?;
    let path = f.next()?;
    let activity = f.next()?;
    let title = f.next().unwrap_or("");
    let liveness = if dead {
        Liveness::Exited {
            code: dead_status.parse().ok(),
        }
    } else {
        Liveness::Running {
            pid: pid.parse().ok()?,
            command: command.to_owned(),
        }
    };
    Some(HostStatus {
        id: HostId(name.to_owned()),
        liveness,
        cwd: (!path.is_empty()).then(|| PathBuf::from(path)),
        last_activity: activity
            .parse::<u64>()
            .ok()
            .filter(|&s| s > 0)
            .map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s)),
        title: (!title.is_empty()).then(|| title.to_owned()),
    })
}

/// Single-quote `s` for `sh` unless it is made only of safe characters.
/// Leaving plain words bare matters: tmux derives `pane_current_command`
/// of a dead pane from the command string, and `'sh'` reads badly. A word
/// that starts with `=` is always quoted: the pane's shell is the user's,
/// and zsh expands a bare `=ls` to the command's path.
fn shell_quote(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_-./:=@%+,".contains(c);
    if !s.is_empty() && !s.starts_with('=') && s.chars().all(safe) {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Double-quote `s` for tmux's command parser, escaping every character
/// it would otherwise act on: `\`, `"`, `$` (environment expansion) and
/// `~` (home expansion at the start of a word). A line break is written
/// as `\n`, never literally, because tmux drops a line that starts with
/// `#` as a comment even inside quotes (single quotes too), which would
/// cut a Markdown heading out of a prompt or a value. `#{}`, `%` and `;`
/// mean nothing inside quotes. Unlike `shell_quote` it never leaves a word
/// bare, because `%`, `#` and `;` mean something to tmux that they do not
/// mean to `sh`.
fn tmux_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' | '"' | '$' | '~' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The script `spawn` writes to the tmux client's stdin: the message log
/// off, the `new-session` line, then the removal of `spec.hidden`, each
/// line ending in one newline. One script, because tmux runs a client's
/// commands before it reads another client's, so no other client sees
/// the session with its values in place; sent as separate commands they
/// were readable in between (the token-scrub spike, section 2). The pane
/// command is `sh`-quoted per element, which keeps the argv boundaries
/// through tmux's `sh -c`, and the joined string is then tmux-quoted as
/// one argument.
///
/// With a `path_prefix`, a line before `new-session` gives a server this
/// very client started the global `PATH` without the prefix, which the
/// windows a user opens by hand see. The server decides, from
/// `GLOBAL_PATH_MARK`, since asking beforehand whether one runs can be
/// wrong by now: a server whose last session was just killed still
/// answers. One that was running keeps its `PATH` as it is.
fn spawn_script(spec: &SpawnSpec) -> String {
    let mut words = vec![
        "new-session".to_owned(),
        "-d".to_owned(),
        "-s".to_owned(),
        tmux_quote(&spec.id.0),
        "-c".to_owned(),
        tmux_quote(&spec.cwd.to_string_lossy()),
        "-x".to_owned(),
        "200".to_owned(),
        "-y".to_owned(),
        "50".to_owned(),
    ];
    for (k, v) in &spec.env {
        // It could never be removed again, so it is never set.
        if held_name(k).is_empty() {
            log::warn!("a variable whose name is empty or starts with `=` is not set");
            continue;
        }
        words.push("-e".to_owned());
        words.push(tmux_quote(&format!("{k}={v}")));
    }
    if let Some(argv) = &spec.command {
        let quoted: Vec<String> = argv.iter().map(|a| shell_quote(a)).collect();
        words.push(tmux_quote(&quoted.join(" ")));
    }
    let mut script = NO_MESSAGE_LOG.to_owned();
    if spec.path_prefix.is_some() {
        let path = tmux_quote(&augmented_path().to_string_lossy());
        let _ = writeln!(
            script,
            "if-shell -F \"#{{{GLOBAL_PATH_MARK}}}\" {{ set-environment -g PATH {path} ; \
             set-environment -g -u {GLOBAL_PATH_MARK} }}"
        );
    }
    script.push_str(&words.join(" "));
    script.push('\n');
    script.push_str(&removals(&spec.id, &spec.hidden));
    script
}

/// The script `hide_env` writes: the message log off, which also empties
/// it, then the removals.
fn hide_script(id: &HostId, names: &[String]) -> String {
    let mut script = NO_MESSAGE_LOG.to_owned();
    script.push_str(&removals(id, names));
    script
}

/// One `set-environment -r` line per name. `-r` marks the name removed
/// in the session; `-u` would drop the entry, and a window opened later
/// would then take the server's global value of the name, if it has one.
/// `--` keeps a name that starts with `-` from reading as a flag.
fn removals(id: &HostId, names: &[String]) -> String {
    let target = tmux_quote(&session_target(id));
    let mut script = String::new();
    for name in names.iter().map(|n| held_name(n)).filter(|n| !n.is_empty()) {
        script.push_str("set-environment -t ");
        script.push_str(&target);
        script.push_str(" -r -- ");
        script.push_str(&tmux_quote(name));
        script.push('\n');
    }
    script
}

/// The name tmux holds a variable under: it splits `-e NAME=value` at
/// the first `=`, and refuses to remove a name that has one. The
/// settings editor accepts such a name, so it is cut here the same way.
fn held_name(name: &str) -> &str {
    name.split_once('=').map_or(name, |(held, _)| held)
}

/// The names that hold a value in `show-environment -s` output, or
/// `None` when it does not read as that format. Each entry is
/// `NAME="value"; export NAME;` or `unset NAME;`, and the value is read
/// as a quoted string, never line by line: a value may hold line breaks
/// and lines shaped like entries. Inside the quotes tmux escapes `"`,
/// `\`, `$` and backquote with a backslash. Later versions encode the
/// line for their client as well: a line break as `\n`, and on 3.4 one
/// more backslash before a `$` that starts a name. Neither touches a
/// quote or its backslash, so the quotes stay paired.
///
/// A name is printed as it is held, spaces, quotes, `;` and `\` included.
/// So an entry's name is whatever its `export` half repeats, and an
/// `unset` entry, which holds no `=`, runs to the end of its line.
fn env_names(out: &str) -> Option<Vec<String>> {
    let mut names = Vec::new();
    let mut rest = out;
    loop {
        rest = rest.trim_start_matches('\n');
        if rest.is_empty() {
            return Some(names);
        }
        if let Some(after) = rest.strip_prefix("unset ") {
            let (line, tail) = after.split_once('\n').unwrap_or((after, ""));
            // A variable's name may itself start with `unset `.
            if !line.contains('=') {
                line.strip_suffix(';')?;
                rest = tail;
                continue;
            }
        }
        let (name, tail) = rest.split_once("=\"")?;
        if name.is_empty() || name.contains('=') {
            return None;
        }
        let mut chars = tail.char_indices();
        let end = loop {
            match chars.next()? {
                (_, '\\') => {
                    chars.next()?;
                }
                (i, '"') => break i,
                _ => {}
            }
        };
        let export = format!("; export {name};");
        rest = tail[end + 1..].strip_prefix(export.as_str())?;
        names.push(name.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    #[test]
    fn parses_versions() {
        assert_eq!(parse_version("tmux 3.7c"), Some((3, 7)));
        assert_eq!(parse_version("tmux 3.2a"), Some((3, 2)));
        assert_eq!(parse_version("tmux next-3.8"), Some((3, 8)));
        assert_eq!(parse_version("tmux 2.9"), Some((2, 9)));
        assert_eq!(parse_version("nonsense"), None);
        assert!((3, 2) >= MIN_VERSION);
        assert!((2, 9) < MIN_VERSION);
    }

    #[test]
    fn parses_status_lines() {
        let running = parse_status("s1\t0\t\t123\tzsh\t/tmp\t1788678297\tmy title").unwrap();
        assert_eq!(running.id, HostId("s1".into()));
        assert_eq!(
            running.liveness,
            Liveness::Running {
                pid: 123,
                command: "zsh".into()
            }
        );
        assert_eq!(running.cwd, Some(PathBuf::from("/tmp")));
        assert_eq!(running.title.as_deref(), Some("my title"));
        assert_eq!(
            running.last_activity,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_788_678_297))
        );

        let dead = parse_status("s2\t1\t3\t9\tsh\t\t0\t").unwrap();
        assert_eq!(dead.liveness, Liveness::Exited { code: Some(3) });
        assert_eq!(dead.cwd, None);
        assert_eq!(dead.last_activity, None);
        assert_eq!(dead.title, None);
        assert!(parse_status("garbage").is_none());
    }

    #[test]
    fn an_unparseable_line_is_told_by_its_shape_only() {
        // A pane title with a newline splits one record into two lines;
        // the second starts with the rest of the title and the path.
        let record = "s1\t0\t\t123\tzsh\t/Users/someone/private-dir\t17\tsecret\nplan title";
        for line in record.lines().chain(["no tabs here at all"]) {
            if parse_status(line).is_some() {
                continue;
            }
            let out = unparseable(line);
            for word in [
                "private", "secret", "plan", "title", "someone", "tabs", "here",
            ] {
                assert!(!out.contains(word), "{out}");
            }
        }
        let second = "plan title\t/Users/someone/private-dir";
        assert!(parse_status(second).is_none());
        assert_eq!(
            unparseable(second),
            "unparseable list-panes line: 2 tab-separated fields, 37 bytes"
        );
        assert!(unparseable("no tabs here at all").contains("1 tab-separated fields"));
    }

    #[test]
    fn quotes_for_sh() {
        assert_eq!(shell_quote("sh"), "sh");
        assert_eq!(shell_quote("-c"), "-c");
        assert_eq!(shell_quote("exit 3"), "'exit 3'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("=ls"), "'=ls'");
        assert_eq!(shell_quote("--name=x"), "--name=x");
    }

    #[test]
    fn quotes_for_tmux() {
        assert_eq!(tmux_quote(""), r#""""#);
        assert_eq!(tmux_quote("it's #{x} ; %"), r#""it's #{x} ; %""#);
        assert_eq!(tmux_quote(r#"~/a "q" $H \"#), r#""\~/a \"q\" \$H \\""#);
        assert_eq!(tmux_quote("a\n# b\r"), r#""a\n# b\r""#);
    }

    #[test]
    fn spawn_script_keeps_spec_off_the_argv() {
        let env_marker = format!("env-marker-{}", std::process::id());
        let cmd_marker = format!("cmd-marker-{}", std::process::id());
        let spec = SpawnSpec {
            id: HostId("a".into()),
            cwd: PathBuf::from("/tmp"),
            command: Some(vec!["echo".into(), cmd_marker.clone()]),
            env: vec![("SWITCHBOARD_TEST_MARKER".into(), env_marker.clone())],
            hidden: Vec::new(),
            path_prefix: None,
            scrollback: None,
        };
        // `SPAWN_ARGS` is a fixed `const`, so the argv cannot carry the
        // spec; what matters is that the spec lands on stdin instead.
        let script = spawn_script(&spec);
        assert!(script.contains(&env_marker), "{script}");
        assert!(script.contains(&cmd_marker), "{script}");
        let lines: Vec<&str> = script.lines().collect();
        assert_eq!(lines[0], "set-option -s message-limit 0", "{script}");
        assert!(lines[1].starts_with("new-session -d -s "), "{script}");
        assert_eq!(lines.len(), 2, "nothing hidden, nothing removed: {script}");
        assert!(
            script.ends_with('\n') && !script.ends_with("\n\n"),
            "{script}"
        );
    }

    #[test]
    fn spawn_script_removes_the_hidden_names_after_the_session() {
        let spec = SpawnSpec {
            id: HostId("a b".into()),
            cwd: PathBuf::from("/tmp"),
            command: None,
            env: vec![
                ("TOKEN".into(), "t".into()),
                ("API_KEY".into(), "k".into()),
                ("PLAIN".into(), "p".into()),
            ],
            hidden: vec!["TOKEN".into(), "API_KEY".into()],
            path_prefix: None,
            scrollback: None,
        };
        let script = spawn_script(&spec);
        let lines: Vec<&str> = script.lines().collect();
        assert_eq!(lines[0], "set-option -s message-limit 0");
        assert!(lines[1].starts_with("new-session "), "{script}");
        assert_eq!(
            lines[2..],
            [
                r#"set-environment -t "=a b" -r -- "TOKEN""#,
                r#"set-environment -t "=a b" -r -- "API_KEY""#,
            ]
        );
        assert_eq!(
            hide_script(&HostId("x".into()), &["N".into()]),
            "set-option -s message-limit 0\nset-environment -t \"=x\" -r -- \"N\"\n"
        );
    }

    #[test]
    fn env_names_reads_values_as_quoted_strings() {
        // As tmux 3.2 writes it: a value with quotes, backslashes, `$`, a
        // raw line break and a line shaped like an entry.
        let out = r#"A="x\"; export FAKE;
FAKE=\"y\\\$HOME"; export A;
unset GONE;
B=""; export B;
"#;
        assert_eq!(env_names(out), Some(vec!["A".to_owned(), "B".to_owned()]));
        // As tmux 3.4 writes it: the line break as `\n`, and one more
        // backslash before a `$` that starts a name.
        let out = r#"A="x\nFAKE=1\\$HOME\\"; export A;
"#;
        assert_eq!(env_names(out), Some(vec!["A".to_owned()]));
        assert_eq!(env_names(""), Some(Vec::new()));
        // Names are printed raw.
        let out = r#"MY KEY="1"; export MY KEY;
 q"u;o\te="2"; export  q"u;o\te;
unset gone;x;
unset end;;
unset me="3"; export unset me;
"#;
        assert_eq!(
            env_names(out),
            Some(vec![
                "MY KEY".to_owned(),
                r#" q"u;o\te"#.to_owned(),
                "unset me".to_owned()
            ])
        );
        // Anything else is refused whole, never read in part.
        for bad in [
            "A=1\n",
            "A=\"1\"; export B;\n",
            "A=\"open\n",
            "-A\n",
            "unset A\n",
        ] {
            assert_eq!(env_names(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn attach_command_uses_socket_and_config() {
        let host = TmuxHost::new("switchboard", Some(PathBuf::from("/x/tmux.conf")));
        let argv = host.attach_command(&HostId("abc".into()));
        assert_eq!(
            &argv[1..],
            [
                "-L",
                "switchboard",
                "-f",
                "/x/tmux.conf",
                "attach-session",
                "-t",
                "=abc"
            ]
        );
        assert_eq!(TmuxHost::default_socket(), "switchboard");
    }

    #[test]
    fn a_socket_path_is_passed_as_dash_s() {
        let host = TmuxHost::new("/x/switchboard-test-s", None);
        let attach = host.attach_command(&HostId("abc".into()));
        assert_eq!(attach[1..3], ["-S", "/x/switchboard-test-s"]);
        let cmd = host.command();
        let path_flags: Vec<_> = cmd.get_args().take(2).collect();
        assert_eq!(path_flags, ["-S", "/x/switchboard-test-s"]);

        let named = TmuxHost::new("switchboard-test-n", None);
        let name_flags: Vec<_> = named
            .command()
            .get_args()
            .take(2)
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(name_flags, ["-L", "switchboard-test-n"]);
    }

    #[test]
    fn a_relative_socket_path_is_made_absolute() {
        let host = TmuxHost::new("tmp/switchboard-test-s", None);
        let expected = std::env::current_dir()
            .unwrap()
            .join("tmp/switchboard-test-s");
        let attach = host.attach_command(&HostId("abc".into()));
        assert_eq!(Path::new(&attach[2]), expected);
    }

    #[test]
    fn test_socket_lives_in_the_guard_folder_and_goes_with_it() {
        let Some(s) = server() else { return };
        let socket = PathBuf::from(&s.host.socket);
        let folder = socket.parent().expect("socket in a folder").to_owned();
        assert!(folder.join("tmux.conf").exists(), "{}", socket.display());
        let id = HostId("sock".into());
        s.host
            .spawn(&SpawnSpec {
                id: id.clone(),
                cwd: std::env::temp_dir(),
                command: Some(vec!["sleep".into(), "30".into()]),
                env: Vec::new(),
                hidden: Vec::new(),
                path_prefix: None,
                scrollback: None,
            })
            .unwrap();
        assert!(socket.exists(), "socket missing while a session runs");
        drop(s);
        assert!(!socket.exists(), "socket left after the guard dropped");
        assert!(!folder.exists(), "folder left after the guard dropped");
    }

    #[test]
    fn command_carries_tool_dirs_and_a_utf8_locale() {
        let host = TmuxHost::new("switchboard-test-env", None);
        let cmd = host.command();
        let envs: Vec<_> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_owned())))
            .collect();
        let path = envs.iter().find(|(k, _)| k == "PATH").expect("PATH set");
        assert!(path.1.to_string_lossy().contains("/opt/homebrew/bin"));
        let lang = envs.iter().find(|(k, _)| k == "LANG");
        assert_eq!(lang.is_some(), !has_utf8_locale());
    }

    #[test]
    fn probe_fails_without_binary() {
        let host = TmuxHost {
            socket: "switchboard-test-none".into(),
            config: PathBuf::from("/dev/null"),
            bin: PathBuf::from("/nonexistent/tmux"),
        };
        let err = host.probe().unwrap_err();
        assert!(err.contains("brew install tmux"), "{err}");
    }

    // ---- integration tests: each on its own `switchboard-test-*` socket ----

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    /// A host on a fresh test socket whose server dies with the guard,
    /// even when the test panics. `_dir` holds the config and the socket;
    /// `drop` runs before the fields drop, so the server is told to exit
    /// before its folder, and with it the socket file, is removed.
    struct Server {
        host: TmuxHost,
        _dir: tempfile::TempDir,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.host.kill_server();
        }
    }

    /// `None` when tmux is unusable here, so CI without tmux stays green.
    fn server() -> Option<Server> {
        server_with("")
    }

    /// `server` with `extra` lines at the end of its config.
    fn server_with(extra: &str) -> Option<Server> {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = crate::adapters::fakes::test_tmux_socket(dir.path());
        let config = dir.path().join("tmux.conf");
        TmuxHost::write_default_config(&config).expect("write config");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&config)
            .and_then(|mut f| f.write_all(extra.as_bytes()))
            .expect("extend config");
        let host = TmuxHost::new(&socket, Some(config));
        if let Err(e) = host.probe() {
            eprintln!("skipping tmux integration test: {e}");
            return None;
        }
        if let Err(e) = host.smoke_test() {
            eprintln!("skipping tmux integration test: cannot start a session here: {e}");
            let _ = host.kill_server();
            return None;
        }
        Some(Server { host, _dir: dir })
    }

    fn poll(what: &str, mut ready: impl FnMut() -> bool) {
        poll_on(None, what, &mut ready);
    }

    /// Like `poll`, and on timeout the panic carries what `server` had:
    /// every pane in the status format and the session list, so a
    /// failure on a machine that cannot be reached afterwards (CI) says
    /// which of missing, still running or dead-without-status it was.
    fn poll_on(server: Option<&Server>, what: &str, ready: &mut dyn FnMut() -> bool) {
        if let Err(seen) = try_poll_on(server, ready) {
            panic!("timed out waiting for {what}{seen}");
        }
    }

    /// The deadline loop under `poll_on` at its 20 s default, for a
    /// caller that writes its own failure message: on timeout, what
    /// `server` had. Generous because a cold CI runner needs the
    /// headroom to start a server and report a pane's exit.
    fn try_poll_on(server: Option<&Server>, ready: &mut dyn FnMut() -> bool) -> Result<(), String> {
        poll_for(server, Duration::from_secs(20), ready)
    }

    fn poll_for(
        server: Option<&Server>,
        timeout: Duration,
        ready: &mut dyn FnMut() -> bool,
    ) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        while !ready() {
            if Instant::now() >= deadline {
                return Err(server.map_or(String::new(), |s| {
                    let panes = s.host.run(&["list-panes", "-a", "-F", STATUS_FORMAT]);
                    let sessions = s.host.run(&["list-sessions"]);
                    format!(
                        "; panes: {panes:?}; sessions: {sessions:?}{}",
                        pane_process_states(s)
                    )
                }));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    }

    /// Each pane's process state from `/proc`: a `Z` means tmux never
    /// reaped its child, which tells a tmux defect from a slow exit.
    #[cfg(target_os = "linux")]
    fn pane_process_states(s: &Server) -> String {
        let pids = s
            .host
            .run(&["list-panes", "-a", "-F", "#{pane_pid}"])
            .unwrap_or_default();
        let states: Vec<String> = pids
            .split_whitespace()
            .map(|pid| {
                // The state follows the command name, which is in
                // parentheses and may itself hold spaces or parentheses.
                let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .and_then(|stat| {
                        let (_, rest) = stat.rsplit_once(')')?;
                        rest.split_whitespace().next().map(str::to_owned)
                    })
                    .unwrap_or_else(|| "gone".into());
                format!("{pid}={state}")
            })
            .collect();
        format!("; pane processes: {}", states.join(" "))
    }

    #[cfg(not(target_os = "linux"))]
    fn pane_process_states(_: &Server) -> String {
        String::new()
    }

    fn shell_spec(id: &str, dir: &Path, scrollback: Option<PathBuf>) -> SpawnSpec {
        SpawnSpec {
            id: HostId(id.into()),
            cwd: dir.to_path_buf(),
            command: None,
            env: vec![("SWITCHBOARD_TEST".into(), "hello-from-tmux".into())],
            hidden: Vec::new(),
            path_prefix: None,
            scrollback,
        }
    }

    /// Type a line the way the app will: raw bytes plus a carriage return.
    fn type_line(host: &TmuxHost, id: &HostId, line: &str) {
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\r');
        host.write(id, &bytes).expect("send-keys");
    }

    fn file_contains(path: &Path, needle: &str) -> bool {
        std::fs::read(path).is_ok_and(|b| String::from_utf8_lossy(&b).contains(needle))
    }

    #[test]
    fn probe_reports_version() {
        let Some(s) = server() else { return };
        let info = s.host.probe().unwrap();
        assert!(
            info.description.starts_with("tmux "),
            "{}",
            info.description
        );
        assert!(info.persistent);
    }

    /// A window is created at a fixed size and then follows the size of
    /// the client that attaches, so an embedded terminal sees the whole
    /// pane. A control-mode client stands in for the widget here: it has
    /// no tty, so `refresh-client -C` tells tmux its size.
    #[test]
    fn window_follows_the_attached_client_size() {
        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let id = HostId("sized".into());
        s.host
            .spawn(&shell_spec("sized", dir.path(), None))
            .unwrap();
        let size = || {
            s.host
                .run(&[
                    "display-message",
                    "-p",
                    "-t",
                    "=sized:",
                    "#{window_width}x#{window_height}",
                ])
                .unwrap()
                .trim()
                .to_owned()
        };
        assert_eq!(size(), "200x50");
        s.host.apply_options().unwrap();

        let mut client = s
            .host
            .command()
            .args(["-C", "attach", "-t", "=sized"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("control client");
        {
            let stdin = client.stdin.as_mut().unwrap();
            stdin.write_all(b"refresh-client -C 120,40\n").unwrap();
            stdin.flush().unwrap();
        }
        poll("window follows the client", || size() == "120x40");
        drop(client.stdin.take());
        let _ = client.kill();
        let _ = client.wait();
        s.host.kill(&id).unwrap();
    }

    /// A message of many paragraphs arrives whole: `cat` in the pane
    /// writes what it was sent to a file.
    #[test]
    fn long_input_is_typed_in_full() {
        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("typed.txt");
        let ready = dir.path().join("ready");
        let id = HostId("long".into());
        s.host
            .spawn(&SpawnSpec {
                command: Some(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    // Canonical mode caps a line's length; a TUI turns it
                    // off, and so does this. The test needs it off before
                    // the text arrives, so the pane says when `stty` has run.
                    format!(
                        "stty -icanon; echo ok > {}; cat > {}",
                        ready.display(),
                        out.display()
                    ),
                ]),
                ..shell_spec("long", dir.path(), None)
            })
            .unwrap();
        let paragraph = "The quick brown fox jumps over the lazy dog. ".repeat(40);
        let text: String = (0..12)
            .map(|i| format!("Paragraph {i}: {paragraph}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.len() > 20_000);
        poll_on(Some(&s), "the pane's stty", &mut || ready.exists());
        // Multi-line text goes through `paste`, not `send-keys`, so this
        // covers the paste path.
        s.host.write_line(&id, &text).unwrap();
        // `cat` writes as lines complete; the Enter after the text ends the
        // last one. The text is a little over 20 000 bytes, so a further
        // 20 s on top of `poll_on`'s 20 s (a millisecond a byte) keeps a slow
        // but progressing paste from being cut off.
        let mut last = String::new();
        let arrived = poll_for(Some(&s), Duration::from_secs(40), &mut || {
            last = std::fs::read_to_string(&out).unwrap_or_default();
            last.trim_end() == text.trim_end()
        });
        if let Err(seen) = arrived {
            // The whole text is 21 kB; its length and tail say whether
            // the file stopped short or went wrong.
            let tail_from = last.floor_char_boundary(last.len().saturating_sub(200));
            panic!(
                "the whole text never reached the file: {} of {} bytes, ending {:?}; pane:\n{}{seen}",
                last.len(),
                text.len(),
                &last[tail_from..],
                s.host.snapshot(&id, Some(20)).unwrap_or_default()
            );
        }
        s.host.kill(&id).unwrap();
    }

    #[test]
    fn paste_body_normalises_breaks_and_drops_escape() {
        assert_eq!(
            paste_body("a\r\nb\rc\n\nd\x1b[201~e\tf é"),
            "a\nb\nc\n\nd[201~e\tf é"
        );
        assert_eq!(paste_body("plain"), "plain");
    }

    #[test]
    fn typed_body_keeps_line_breaks_and_drops_other_keys() {
        assert_eq!(
            typed_body("a\r\nb\rc\n\nd\x1b[201~e\tf é\x03\x7f"),
            "a\nb\nc\n\nd[201~e f é "
        );
        assert_eq!(typed_body("ends in \\"), "ends in \\ ");
        assert_eq!(typed_body(""), " ");
    }

    /// A pane running `cat -u` in raw mode, writing every byte it gets
    /// to a file, after enabling bracketed paste when `bracketed`. Waits
    /// until `cat` runs, so a send does not race the terminal setup.
    fn raw_cat(s: &Server, name: &str, dir: &Path, bracketed: bool) -> (HostId, PathBuf) {
        let out = dir.join(format!("{name}.bytes"));
        let id = HostId(name.into());
        let enable = if bracketed {
            "printf '\\033[?2004h'; "
        } else {
            ""
        };
        s.host
            .spawn(&SpawnSpec {
                command: Some(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    format!("{enable}stty raw -echo; exec cat -u > {}", out.display()),
                ]),
                ..shell_spec(name, dir, None)
            })
            .unwrap();
        let target = pane_target(&id);
        let shown = |format: &str| {
            s.host
                .run(&["display-message", "-p", "-t", &target, format])
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        poll_on(Some(s), "cat in the pane", &mut || {
            shown("#{pane_current_command}") == "cat"
        });
        // Some supported tmux versions (the Linux runner's) predate this
        // format and print nothing for it; the bytes each test expects
        // still show which mode the pane was in.
        let flag = shown("#{bracket_paste_flag}");
        if !flag.is_empty() {
            assert_eq!(flag, if bracketed { "1" } else { "0" });
        }
        (id, out)
    }

    /// Waits until the file holds exactly `expected`, and panics with
    /// what it held instead.
    fn expect_bytes(s: &Server, out: &Path, expected: &[u8]) {
        let mut last = Vec::new();
        let arrived = try_poll_on(Some(s), &mut || {
            last = std::fs::read(out).unwrap_or_default();
            last == expected
        });
        if let Err(seen) = arrived {
            panic!(
                "expected {:?}, the pane got {:?}{seen}",
                String::from_utf8_lossy(expected),
                String::from_utf8_lossy(&last)
            );
        }
    }

    fn three_paragraphs() -> String {
        [
            "First paragraph, one line.",
            "Second paragraph\nwith a second line.",
            "Third paragraph.",
        ]
        .join("\n\n")
    }

    /// A message with blank lines reaches a pane that asked for bracketed
    /// paste as one paste, then one Enter after the closing marker: one
    /// submission. No buffer is left behind on the server.
    #[test]
    fn multi_paragraph_input_is_one_bracketed_paste() {
        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let (id, out) = raw_cat(&s, "bracketed", dir.path(), true);
        let text = three_paragraphs();
        s.host.write_line(&id, &text).unwrap();
        expect_bytes(&s, &out, format!("\x1b[200~{text}\x1b[201~\r").as_bytes());
        assert_eq!(s.host.run(&["list-buffers"]).unwrap(), "");
        s.host.kill(&id).unwrap();
    }

    /// A process that never enabled bracketed paste gets the text bare,
    /// with its line breaks as LF.
    #[test]
    fn multi_line_input_without_bracketed_paste_has_no_markers() {
        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let (id, out) = raw_cat(&s, "plain", dir.path(), false);
        let text = three_paragraphs();
        s.host.write_line(&id, &text).unwrap();
        expect_bytes(&s, &out, format!("{text}\r").as_bytes());
        s.host.kill(&id).unwrap();
    }

    /// A closing marker inside the text cannot end the paste early, and
    /// CR arrives as LF.
    #[test]
    fn escape_and_carriage_returns_in_a_paste_are_normalised() {
        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let (id, out) = raw_cat(&s, "escapes", dir.path(), true);
        s.host.write_line(&id, "a\r\nb\x1b[201~c\rd").unwrap();
        expect_bytes(&s, &out, b"\x1b[200~a\nb[201~c\nd\x1b[201~\r");
        s.host.kill(&id).unwrap();
    }

    /// Two sends back to back keep their order, each with its own Enter;
    /// with a detached Enter the second text could land before the first
    /// `\r`.
    #[test]
    fn two_send_lines_arrive_as_two_lines_in_order() {
        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let (id, out) = raw_cat(&s, "order", dir.path(), false);
        s.host.send_line(&id, "first").unwrap();
        s.host.send_line(&id, "second").unwrap();
        expect_bytes(&s, &out, b"first\rsecond\r");
        s.host.kill(&id).unwrap();
    }

    /// A typed send keeps its line breaks as LF with no paste markers,
    /// even in a pane that asked for bracketed paste, then one Enter.
    #[test]
    fn a_typed_send_has_line_breaks_and_no_paste_markers() {
        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let (id, out) = raw_cat(&s, "typed", dir.path(), true);
        s.host
            .send_typed(&id, "d1 merge\nd2 other: a, b\nOwner message: hi\n\nbye")
            .unwrap();
        expect_bytes(
            &s,
            &out,
            b"d1 merge\nd2 other: a, b\nOwner message: hi\n\nbye \r",
        );
        assert_eq!(s.host.run(&["list-buffers"]).unwrap(), "");
        s.host.kill(&id).unwrap();
    }

    /// One line is still typed, so it gets no paste markers even in a
    /// pane that asked for them.
    #[test]
    fn single_line_input_is_typed() {
        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let (id, out) = raw_cat(&s, "single", dir.path(), true);
        s.host.write_line(&id, "just one line").unwrap();
        expect_bytes(&s, &out, b"just one line\r");
        s.host.kill(&id).unwrap();
    }

    #[test]
    fn codex_status_follows_the_real_pipe_and_ignores_a_prior_launch() {
        use crate::adapters::codex_status::Tracker;
        use crate::core::{CodexStatus, RecordId};

        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("codex.vt");
        std::fs::write(
            &log,
            b"\x1b]7501;state=blocked:app=codex:kind=permission\x07",
        )
        .unwrap();
        let record = RecordId::new();
        let id = HostId(record.host_name());
        s.host
            .spawn(&shell_spec(&id.0, dir.path(), Some(log.clone())))
            .unwrap();
        let mut tracker = Tracker::default();
        let mut read = || {
            let list = s.host.list_with_pipes().unwrap();
            tracker
                .observe(vec![(record, log.clone())], &list)
                .get(&record)
                .copied()
        };
        assert_eq!(read(), None);
        type_line(
            &s.host,
            &id,
            r"printf '\033]7501;state=blocked:app=codex:kind=question\033\\'",
        );
        poll("live question", || read() == Some(CodexStatus::Question));
        s.host.run(&["pipe-pane", "-t", &pane_target(&id)]).unwrap();
        poll("lost pipe", || read().is_none());
    }

    #[test]
    fn shell_session_with_env_cwd_and_scrollback() {
        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let log = dir.path().join("logs/a.log");
        let id = HostId("shell".into());
        s.host
            .spawn(&shell_spec("shell", &cwd, Some(log.clone())))
            .unwrap();

        type_line(&s.host, &id, "printf \"$SWITCHBOARD_TEST\\n\"");
        poll("env var in snapshot", || {
            s.host
                .snapshot(&id, Some(50))
                .unwrap()
                .contains("hello-from-tmux")
        });
        let full = s.host.snapshot(&id, None).unwrap();
        assert!(full.contains("hello-from-tmux"));
        assert!(!full.ends_with('\n'), "trailing blank lines trimmed");

        let status = s.host.status(&id).unwrap();
        assert!(
            matches!(status.liveness, Liveness::Running { pid, .. } if pid > 0),
            "{status:?}"
        );
        assert_eq!(status.cwd.as_deref(), Some(cwd.as_path()));
        assert!(status.last_activity.is_some());
        assert!(status.title.is_some());

        // pipe-pane streamed the raw bytes to disk.
        poll("scrollback file", || file_contains(&log, "hello-from-tmux"));

        // Rotation: later output lands in the new file only.
        let log2 = dir.path().join("logs/b.log");
        s.host.rotate_scrollback(&id, &log2).unwrap();
        let old_len = std::fs::metadata(&log).unwrap().len();
        type_line(&s.host, &id, "printf ROTATED-%s\\\\n MARK");
        poll("rotated scrollback", || {
            file_contains(&log2, "ROTATED-MARK")
        });
        assert_eq!(
            std::fs::metadata(&log).unwrap().len(),
            old_len,
            "old file stopped growing"
        );

        // Spawning the same id again is refused.
        let err = s.host.spawn(&shell_spec("shell", &cwd, None)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);

        // A second instance on the same socket sees the session (reattach).
        let other = TmuxHost::new(&s.host.socket, Some(s.host.config.clone()));
        let listed = other.list().unwrap();
        assert!(listed.iter().any(|h| h.id == id), "{listed:?}");
        assert!(
            other
                .snapshot(&id, None)
                .unwrap()
                .contains("hello-from-tmux")
        );

        s.host.kill(&id).unwrap();
        assert_eq!(s.host.status(&id).unwrap().liveness, Liveness::Missing);
        assert!(!s.host.list().unwrap().iter().any(|h| h.id == id));
    }

    #[test]
    fn spawn_keeps_env_values_off_every_command_line() {
        let Some(s) = server() else { return };
        // Built at run time so this file's own text can never match.
        let marker = format!(
            "argv-marker-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let id = HostId("marked".into());
        let spec = SpawnSpec {
            id: id.clone(),
            cwd: std::env::temp_dir(),
            command: Some(vec![
                "sh".into(),
                "-c".into(),
                "printf '%s\\n' \"$SWITCHBOARD_TEST_MARKER\"; sleep 30".into(),
            ]),
            env: vec![("SWITCHBOARD_TEST_MARKER".into(), marker.clone())],
            hidden: Vec::new(),
            path_prefix: None,
            scrollback: None,
        };
        s.host.spawn(&spec).unwrap();
        let pid = s.host.run(&["display-message", "-p", "#{pid}"]).unwrap();
        let pid = pid.trim();
        // The spawning client has exited by now; the long-lived server is
        // what a process listing keeps showing, and the unit test
        // `spawn_script_keeps_spec_off_the_argv` covers the client.
        match Command::new("ps")
            .args(["-o", "command=", "-p", pid])
            .output()
        {
            Ok(out) if out.status.success() => {
                let argv = String::from_utf8_lossy(&out.stdout);
                assert!(argv.contains("start-server"), "{argv}");
                assert!(!argv.contains(&marker), "server argv leaks: {argv}");
            }
            other => eprintln!("skipping the server argv check: ps failed: {other:?}"),
        }
        poll_on(Some(&s), "the marker in the pane", &mut || {
            s.host.snapshot(&id, None).unwrap().contains(&marker)
        });
        s.host.kill(&id).unwrap();
    }

    /// Values for the hiding tests, built at run time so this file's own
    /// text can never match: a token, a secret with quotes, `$`, a
    /// backslash, line breaks and lines shaped like `show-environment`
    /// entries, and an ordinary value.
    struct Values {
        token: String,
        /// A line of the secret alone, for searching encoded output.
        secret_mark: String,
        secret: String,
        plain: String,
    }

    fn values() -> Values {
        let n = format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let secret_mark = format!("sec-mark-{n}");
        Values {
            token: format!("tok-mark-{n}"),
            secret: format!(
                "it's \"q\" $HOME \\ {secret_mark}\nFAKE=\"x\"; export FAKE;\n\
                 unset OTHER;\n-PIECE"
            ),
            secret_mark,
            plain: format!("plain-mark-{n}"),
        }
    }

    /// The server's message log, read by a control-mode client: 3.2
    /// refuses `show-messages` from a client with no session. `-E`, or
    /// attaching would apply `update-environment` to that session.
    fn messages(s: &Server, id: &HostId) -> String {
        s.host
            .run_with_stdin(
                &["-C", "attach", "-E", "-t", &session_target(id)],
                b"show-messages\n\n",
            )
            .unwrap_or_else(|e| panic!("show-messages: {e}"))
    }

    /// Plain `show-environment` of the session and of the server.
    fn environments(s: &Server, id: &HostId) -> (String, String) {
        let session = s
            .host
            .run(&["show-environment", "-t", &session_target(id)])
            .unwrap();
        let global = s.host.run(&["show-environment", "-g"]).unwrap();
        (session, global)
    }

    /// A pane command that writes its environment to `out` once `go`
    /// exists (at once when `go` is `None`), then has a child write its
    /// own to `out.child`, then stays.
    fn env_writer(out: &Path, go: Option<&Path>) -> Vec<String> {
        let wait = go.map_or_else(String::new, |go| {
            format!(
                "while [ ! -e {} ]; do sleep 0.05; done; ",
                shell_quote(&go.to_string_lossy())
            )
        });
        let out = shell_quote(&out.to_string_lossy());
        vec![
            "sh".into(),
            "-c".into(),
            format!(
                "{wait}env > {out}.tmp && mv {out}.tmp {out}; \
                 sh -c 'env > {out}.child.tmp && mv {out}.child.tmp {out}.child'; sleep 30"
            ),
        ]
    }

    fn read_when_there(s: &Server, path: &Path) -> String {
        poll_on(Some(s), &path.display().to_string(), &mut || path.exists());
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn spawn_hides_the_token_and_secrets_from_the_server() {
        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let v = values();
        let out = dir.path().join("env");
        let id = HostId("hidden".into());
        s.host
            .spawn(&SpawnSpec {
                id: id.clone(),
                cwd: dir.path().to_path_buf(),
                command: Some(env_writer(&out, None)),
                env: vec![
                    (RECORD_TOKEN_ENV.into(), v.token.clone()),
                    ("SB_TEST_SECRET".into(), v.secret.clone()),
                    ("SB_TEST_PLAIN".into(), v.plain.clone()),
                ],
                hidden: vec![RECORD_TOKEN_ENV.into(), "SB_TEST_SECRET".into()],
                path_prefix: None,
                scrollback: None,
            })
            .unwrap();
        for file in [out.clone(), dir.path().join("env.child")] {
            let env = read_when_there(&s, &file);
            for value in [&v.token, &v.secret, &v.plain] {
                assert!(
                    env.contains(value.as_str()),
                    "{} lacks a value",
                    file.display()
                );
            }
        }
        let (session, global) = environments(&s, &id);
        let log = messages(&s, &id);
        for (what, text) in [("session", &session), ("global", &global), ("log", &log)] {
            assert!(!text.contains(&v.token), "the token in the {what} output");
            assert!(
                !text.contains(&v.secret_mark),
                "the secret in the {what} output"
            );
        }
        assert!(session.contains(&v.plain), "{session}");
        assert!(
            session.contains(&format!("-{RECORD_TOKEN_ENV}\n")),
            "{session}"
        );

        // A window opened by hand gets only the ordinary value.
        let window = dir.path().join("window");
        s.host
            .run(&[
                "new-window",
                "-d",
                "-t",
                &pane_target(&id),
                &format!(
                    "env > {0}.tmp && mv {0}.tmp {0}; sleep 30",
                    window.display()
                ),
            ])
            .unwrap();
        let env = read_when_there(&s, &window);
        assert!(env.contains(&v.plain));
        assert!(!env.contains(&v.token) && !env.contains(&v.secret_mark));
        s.host.kill(&id).unwrap();
    }

    /// The user's own shell files may put directories ahead of any `PATH`
    /// a pane is given, so these panes run under a shell that reads none.
    const PLAIN_SHELL: &str = "set -g default-shell /bin/sh\n";

    /// Spawn a session that writes its environment, and return its `PATH`.
    fn pane_path(s: &Server, name: &str, prefix: Option<&Path>) -> String {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("env");
        s.host
            .spawn(&SpawnSpec {
                command: Some(env_writer(&out, None)),
                path_prefix: prefix.map(Path::to_path_buf),
                ..shell_spec(name, dir.path(), None)
            })
            .unwrap();
        let env = read_when_there(s, &out);
        assert!(!env.contains(GLOBAL_PATH_MARK), "{env}");
        env.lines()
            .find_map(|l| l.strip_prefix("PATH="))
            .expect("a PATH")
            .to_owned()
    }

    fn global_path(s: &Server) -> String {
        s.host
            .run(&["show-environment", "-g", "PATH"])
            .unwrap()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn a_spawn_that_starts_the_server_keeps_its_prefix_off_the_global_path() {
        let Some(s) = server_with(PLAIN_SHELL) else {
            return;
        };
        assert_eq!(s.host.server_pid().unwrap(), None, "a fresh socket");
        let prefix = Path::new("/helpers of $HOME/bin");
        let plain = augmented_path().into_string().unwrap();
        let path = pane_path(&s, "agent", Some(prefix));
        assert_eq!(path, format!("{}:{plain}", prefix.display()));
        assert_eq!(global_path(&s), format!("PATH={plain}"));
        let (_, global) = environments(&s, &HostId("agent".into()));
        assert!(!global.contains(GLOBAL_PATH_MARK), "{global}");
        assert_eq!(pane_path(&s, "shell", None), plain);
    }

    #[test]
    fn a_spawn_on_a_running_server_leaves_the_global_path_alone() {
        let Some(s) = server_with(PLAIN_SHELL) else {
            return;
        };
        pane_path(&s, "first", None);
        let pid = s.host.server_pid().unwrap();
        assert!(pid.is_some());
        // Not what a spawn would write, so a write would show.
        let own = "/set/by/the/owner:/usr/bin:/bin";
        s.host.run(&["set-environment", "-g", "PATH", own]).unwrap();
        let prefix = Path::new("/helpers/bin");
        let path = pane_path(&s, "agent", Some(prefix));
        assert!(path.starts_with("/helpers/bin:"), "{path}");
        assert_eq!(global_path(&s), format!("PATH={own}"));
        let (_, global) = environments(&s, &HostId("agent".into()));
        assert!(!global.contains(GLOBAL_PATH_MARK), "{global}");
        assert_eq!(s.host.server_pid().unwrap(), pid, "the same server");
    }

    #[test]
    fn a_shell_session_still_sees_its_hidden_values() {
        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let v = values();
        let id = HostId("hidden-shell".into());
        s.host
            .spawn(&SpawnSpec {
                id: id.clone(),
                cwd: dir.path().to_path_buf(),
                command: None,
                env: vec![
                    (RECORD_TOKEN_ENV.into(), v.token.clone()),
                    ("SB_TEST_SECRET".into(), v.secret.clone()),
                    ("SB_TEST_PLAIN".into(), v.plain.clone()),
                ],
                hidden: vec![RECORD_TOKEN_ENV.into(), "SB_TEST_SECRET".into()],
                path_prefix: None,
                scrollback: None,
            })
            .unwrap();
        let out = dir.path().join("env");
        type_line(
            &s.host,
            &id,
            &format!("env > {0}.tmp && mv {0}.tmp {0}", out.display()),
        );
        let env = read_when_there(&s, &out);
        for value in [&v.token, &v.secret, &v.plain] {
            assert!(env.contains(value.as_str()), "the shell lacks a value");
        }
        s.host.kill(&id).unwrap();
    }

    /// Names only the settings editor lets through, each on a secret.
    #[test]
    fn spawn_hides_secrets_under_names_tmux_reads_specially() {
        let Some(s) = server() else { return };
        let dir = tempfile::tempdir().unwrap();
        let v = values();
        let id = HostId("odd-names".into());
        let names = ["SB_TEST_KEY=abc", "-X", "=SB_TEST_NAMELESS"];
        s.host
            .spawn(&SpawnSpec {
                id: id.clone(),
                cwd: dir.path().to_path_buf(),
                command: Some(vec!["sleep".into(), "30".into()]),
                env: names
                    .iter()
                    .map(|n| ((*n).to_owned(), v.secret_mark.clone()))
                    .collect(),
                hidden: names.iter().map(|n| (*n).to_owned()).collect(),
                path_prefix: None,
                scrollback: None,
            })
            .unwrap();
        let (session, _) = environments(&s, &id);
        assert!(!session.contains(&v.secret_mark), "{session}");
        assert!(session.contains("-SB_TEST_KEY\n"), "{session}");
        s.host.kill(&id).unwrap();
    }

    #[test]
    fn a_spawn_whose_script_fails_leaves_no_session() {
        // The alias makes the removal fail, after `new-session` has run.
        let alias = "set -s 'command-alias[100]' \
                     'set-environment=kill-session -t =nope ; set-environment'\n";
        let Some(s) = server_with(alias) else { return };
        let id = HostId("half".into());
        let err = s
            .host
            .spawn(&SpawnSpec {
                id: id.clone(),
                cwd: std::env::temp_dir(),
                command: Some(vec!["sleep".into(), "30".into()]),
                env: vec![("SB_TEST_SECRET".into(), "x".into())],
                hidden: vec!["SB_TEST_SECRET".into()],
                path_prefix: None,
                scrollback: None,
            })
            .unwrap_err();
        assert!(!err.to_string().is_empty());
        assert_eq!(s.host.status(&id).unwrap().liveness, Liveness::Missing);
    }

    #[test]
    fn hide_env_cleans_a_running_session() {
        let Some(s) = server_with("set -g update-environment SB_TEST_REFRESHED\n") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let v = values();
        let out = dir.path().join("env");
        let go = dir.path().join("go");
        let id = HostId("running".into());
        // An older build's spawn: `new-session` alone, so every value is
        // in the session environment and in the message log.
        let older = spawn_script(&SpawnSpec {
            id: id.clone(),
            cwd: dir.path().to_path_buf(),
            command: Some(env_writer(&out, Some(&go))),
            env: vec![
                (RECORD_TOKEN_ENV.into(), v.token.clone()),
                ("SB_TEST_SECRET".into(), v.secret.clone()),
                ("SB_TEST_PLAIN".into(), v.plain.clone()),
                ("SB_TEST_GONE".into(), "in-neither-list".into()),
                ("SB TEST SPACED".into(), "spaced-and-stale".into()),
                ("SB_TEST_EQ=b".into(), "c".into()),
                ("SB_TEST_REFRESHED".into(), "from-the-terminal".into()),
            ],
            hidden: Vec::new(),
            path_prefix: None,
            scrollback: None,
        });
        let older = older.strip_prefix(NO_MESSAGE_LOG).unwrap();
        s.host
            .run_with_stdin(&SPAWN_ARGS, older.as_bytes())
            .unwrap();
        let (session, _) = environments(&s, &id);
        let log = messages(&s, &id);
        for (what, text) in [("session", &session), ("log", &log)] {
            assert!(text.contains(&v.token), "no token in the {what} output");
            assert!(
                text.contains(&v.secret_mark),
                "no secret in the {what} output"
            );
        }

        s.host
            .hide_env(
                &id,
                &[RECORD_TOKEN_ENV.into()],
                &[
                    "SB_TEST_PLAIN".into(),
                    "SB_TEST_EQ=b".into(),
                    "SB_TEST_SECRET_RENAMED".into(),
                ],
            )
            .unwrap();
        let (session, _) = environments(&s, &id);
        let log = messages(&s, &id);
        for (what, text) in [("session", &session), ("log", &log)] {
            assert!(!text.contains(&v.token), "the token in the {what} output");
            assert!(
                !text.contains(&v.secret_mark),
                "the secret in the {what} output"
            );
        }
        assert!(!session.contains("in-neither-list"), "{session}");
        assert!(session.contains(&format!("SB_TEST_PLAIN={}", v.plain)));
        assert!(session.contains("SB_TEST_REFRESHED=from-the-terminal"));
        assert!(session.contains("SB_TEST_EQ=b=c"), "{session}");
        // Only whole names were removed, none made of the secret's lines.
        let mut removed: Vec<&str> = session.lines().filter(|l| l.starts_with('-')).collect();
        removed.sort_unstable();
        assert_eq!(
            removed,
            [
                "-SB TEST SPACED",
                "-SB_TEST_GONE",
                "-SB_TEST_SECRET",
                &format!("-{RECORD_TOKEN_ENV}")
            ]
        );

        // The pane's own processes keep every value.
        std::fs::write(&go, "").unwrap();
        for file in [out.clone(), dir.path().join("env.child")] {
            let env = read_when_there(&s, &file);
            for value in [&v.token, &v.secret, &v.plain] {
                assert!(
                    env.contains(value.as_str()),
                    "{} lacks a value",
                    file.display()
                );
            }
        }
        s.host.kill(&id).unwrap();
    }

    /// A server an older build runs: its message log holds a spawn's
    /// values, and its global environment a token it was started with.
    #[test]
    fn apply_options_empties_the_log_and_drops_a_global_token() {
        let Some(s) = server() else { return };
        let v = values();
        let id = HostId("older".into());
        s.host
            .run_with_stdin(
                &SPAWN_ARGS,
                format!(
                    "new-session -d -s older -e {} \"sleep 30\"\n",
                    tmux_quote(&format!("SB_TEST_SECRET={}", v.secret_mark))
                )
                .as_bytes(),
            )
            .unwrap();
        s.host
            .run(&["set-environment", "-g", RECORD_TOKEN_ENV, &v.token])
            .unwrap();
        assert!(messages(&s, &id).contains(&v.secret_mark));
        s.host.apply_options().unwrap();
        assert!(!messages(&s, &id).contains(&v.secret_mark));
        let (_, global) = environments(&s, &id);
        assert!(!global.contains(&v.token), "{global}");
        s.host.kill(&id).unwrap();
    }

    #[test]
    fn spawn_env_value_round_trips_through_tmux_quoting() {
        let Some(s) = server() else { return };
        // A line starting with `#` is a tmux comment even inside quotes,
        // so the headings pin that line breaks never reach the parser.
        let value = "it's \"q\" $HOME ~ ; \\; #{session_name} back\\slash\n\
                     # Heading\n  ## Section\n~ last line";
        let id = HostId("quoted".into());
        // The pane prints both the argument and the variable, and the
        // assertions read its screen. `show-environment` is not the oracle:
        // tmux 3.4 vis-encodes a command's output to its client, so `$HOME`
        // prints as `\$HOME` there while the pane's environment holds the
        // value exactly (3.5 stopped encoding; `capture-pane` never did).
        let spec = SpawnSpec {
            id: id.clone(),
            cwd: std::env::temp_dir(),
            command: Some(vec![
                "sh".into(),
                "-c".into(),
                "printf '<%s>[%s]' \"$1\" \"$SWITCHBOARD_TEST_QUOTED\"; sleep 30".into(),
                "sh".into(),
                value.into(),
            ]),
            env: vec![("SWITCHBOARD_TEST_QUOTED".into(), value.into())],
            hidden: Vec::new(),
            path_prefix: None,
            scrollback: None,
        };
        s.host.spawn(&spec).unwrap();
        let first = "it's \"q\" $HOME ~ ; \\; #{session_name} back\\slash";
        poll_on(Some(&s), "the quoted command's output", &mut || {
            let shot = s.host.snapshot(&id, None).unwrap();
            shot.contains(&format!("<{first}"))
                && shot.contains("# Heading")
                && shot.contains("  ## Section")
                && shot.contains(&format!("~ last line>[{first}"))
                && shot.contains("~ last line]")
        });
        s.host.kill(&id).unwrap();
    }

    /// Every argv element reaches the pane's program unchanged through
    /// tmux's default-shell, which expands a bare `=word` when it is zsh.
    #[test]
    fn argv_reaches_the_pane_unchanged_through_its_shell() {
        let Some(s) = server_with(if Path::new("/bin/zsh").exists() {
            "set -g default-shell /bin/zsh\n"
        } else {
            ""
        }) else {
            return;
        };
        let words = ["=nosuchthing", ";", "$HOME", "a`id`b", "", "don't"];
        let mut command: Vec<String> = ["sh", "-c", "printf '<%s>' \"$#\" \"$@\"; sleep 30", "sh"]
            .map(str::to_owned)
            .to_vec();
        command.extend(words.map(str::to_owned));
        let id = HostId("argv".into());
        let spec = SpawnSpec {
            id: id.clone(),
            cwd: std::env::temp_dir(),
            command: Some(command),
            env: Vec::new(),
            hidden: Vec::new(),
            path_prefix: None,
            scrollback: None,
        };
        s.host.spawn(&spec).unwrap();
        let want = format!("<{}><{}>", words.len(), words.join("><"));
        poll_on(Some(&s), "the words in the pane", &mut || {
            s.host.snapshot(&id, None).unwrap().contains(&want)
        });
        s.host.kill(&id).unwrap();
    }

    #[test]
    fn command_exit_code_is_reported() {
        let Some(s) = server() else { return };
        let id = HostId("job".into());
        let spec = SpawnSpec {
            id: id.clone(),
            cwd: std::env::temp_dir(),
            // Not a bare `exit`: a command that lives into the pane's
            // first read exits through the ordinary path.
            command: Some(vec!["sh".into(), "-c".into(), "sleep 0.3; exit 3".into()]),
            env: Vec::new(),
            hidden: Vec::new(),
            path_prefix: None,
            scrollback: None,
        };
        s.host.spawn(&spec).unwrap();
        poll_on(Some(&s), "the pane's exit", &mut || {
            matches!(
                s.host.status(&id).unwrap().liveness,
                Liveness::Exited { .. }
            )
        });
        // tmux can report the death a moment before its status.
        let with_code = poll_for(Some(&s), Duration::from_secs(5), &mut || {
            s.host.status(&id).unwrap().liveness == Liveness::Exited { code: Some(3) }
        });
        if let Err(seen) = with_code {
            // An unreadable version takes the strict path: comparing the
            // `Option`s would let `None < Some((3, 5))` pass silently.
            let old_tmux = s
                .host
                .probe()
                .ok()
                .and_then(|info| parse_version(&info.description))
                .is_some_and(|v| v < (3, 5));
            if old_tmux && s.host.status(&id).unwrap().liveness == (Liveness::Exited { code: None })
            {
                eprintln!("this tmux left the pane dead without a status{seen}");
                return;
            }
            panic!("timed out waiting for exit status 3{seen}");
        }
        let listed = s.host.list().unwrap();
        let job = listed.iter().find(|h| h.id == id).expect("listed");
        assert_eq!(job.liveness, Liveness::Exited { code: Some(3) });
        assert_eq!(job.cwd, None);
    }

    #[test]
    fn no_server_is_an_empty_list() {
        let Some(s) = server() else { return };
        // Same socket, nothing spawned on it, `-f /dev/null`.
        let host = TmuxHost::new(&s.host.socket, None);
        assert_eq!(host.list().unwrap(), Vec::new());
        assert_eq!(
            host.status(&HostId("x".into())).unwrap().liveness,
            Liveness::Missing
        );
        host.kill_server().unwrap();
    }

    #[test]
    fn server_pid_names_the_running_server_and_none_without_one() {
        let Some(s) = server() else { return };
        // `server()` left no server behind its smoke test.
        assert_eq!(s.host.server_pid().unwrap(), None, "no server yet");
        assert_eq!(s.host.server_pid().unwrap(), None, "asking started none");
        let dir = tempfile::tempdir().unwrap();
        s.host.spawn(&shell_spec("a", dir.path(), None)).unwrap();
        let first = s
            .host
            .server_pid()
            .unwrap()
            .expect("a server after a spawn");
        s.host.kill_server().unwrap();
        poll("the server to exit", || {
            s.host.server_pid().is_ok_and(|p| p.is_none())
        });
        s.host.spawn(&shell_spec("b", dir.path(), None)).unwrap();
        let second = s.host.server_pid().unwrap().expect("a server again");
        assert_ne!(first, second, "a new server, a new pid");
    }

    /// `shut_down` returns only once the old server's process is gone,
    /// and a later spawn starts a new one; with no server it is a no-op.
    #[test]
    fn shut_down_waits_for_the_old_server_to_exit() {
        let Some(s) = server() else { return };
        let host = &s.host;
        let dir = tempfile::tempdir().unwrap();
        assert!(host.shut_down().is_ok(), "no server is fine");
        host.spawn(&shell_spec("a", dir.path(), None)).unwrap();
        host.spawn(&shell_spec("b", dir.path(), None)).unwrap();
        let old = host.server_pid().unwrap().expect("a server runs");
        assert!(process_alive(old));
        host.shut_down().unwrap();
        assert!(!process_alive(old), "server {old} still runs");
        assert!(host.list().unwrap().is_empty());
        host.spawn(&shell_spec("a", dir.path(), None)).unwrap();
        let new = host.server_pid().unwrap().expect("a new server");
        assert_ne!(new, old);
        host.shut_down().unwrap();
        assert!(host.shut_down().is_ok(), "again, with none running");
    }
}
