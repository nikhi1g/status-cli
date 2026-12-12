//! Behavior that depends on the process environment or on a real terminal: each test runs the
//! built binary, most of them on a pseudo-terminal.
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::fd::FromRawFd,
    path::PathBuf,
    process::{Child, Command, ExitStatus},
    time::{Duration, Instant},
};

#[cfg_attr(target_os = "linux", link(name = "util"))]
unsafe extern "C" {
    fn openpty(master: *mut i32, slave: *mut i32, name: *mut i8, termios: *const u8, size: *const u16) -> i32;
    fn fcntl(fd: i32, command: i32, ...) -> i32;
}

const LIMIT: Duration = Duration::from_secs(60);

/// A directory holding `work/a.txt`, removed on drop. `home` inside it does not exist yet.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("status-terminal-{name}-{}", std::process::id()));
        fs::create_dir_all(root.join("work")).unwrap();
        fs::write(root.join("work/a.txt"), "one\n").unwrap();
        Self(fs::canonicalize(root).unwrap())
    }

    /// The binary in `work` with nothing inherited but PATH.
    fn status(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_status"));
        command.args(args).current_dir(self.0.join("work")).env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.0.join("home")).env("TERM", "xterm-256color").env("COLORTERM", "truecolor");
        command
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Session {
    child: Child,
    master: File,
    slave: File,
    seen: Vec<u8>,
}

impl Session {
    fn start(mut command: Command, rows: u16, columns: u16) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let size = [rows, columns, 0, 0];
        assert_eq!(unsafe { openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), size.as_ptr()) }, 0);
        #[cfg(target_os = "linux")]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(not(target_os = "linux"))]
        const O_NONBLOCK: i32 = 4;
        assert_eq!(unsafe { fcntl(master, 2, 1) }, 0); // F_SETFD, FD_CLOEXEC
        assert_eq!(unsafe { fcntl(master, 4, O_NONBLOCK) }, 0); // F_SETFL
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let copy = || slave.try_clone().unwrap();
        let child = command.stdin(copy()).stdout(copy()).stderr(copy()).spawn().unwrap();
        Self { child, master, slave, seen: Vec::new() }
    }

    /// Takes what the terminal has received; false when nothing was waiting.
    fn read(&mut self) -> bool {
        let mut chunk = [0u8; 4096];
        match self.master.read(&mut chunk) {
            Ok(count) => {
                self.seen.extend_from_slice(&chunk[..count]);
                count > 0
            }
            Err(_) => false,
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen).into_owned()
    }

    fn wait_for(&mut self, expected: &str) {
        let start = Instant::now();
        while !self.text().contains(expected) {
            if !self.read() {
                assert!(start.elapsed() < LIMIT, "{expected:?} never appeared in {:?}", self.text());
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// Forgets earlier output, so `wait_for` sees only what `bytes` caused.
    fn send(&mut self, bytes: &[u8]) {
        while self.read() {}
        self.seen.clear();
        self.master.write_all(bytes).unwrap();
    }

    fn stty(&self, argument: &str) -> String {
        let output = Command::new("stty").arg(argument).stdin(self.slave.try_clone().unwrap()).output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    }

    fn finish(&mut self) -> ExitStatus {
        let start = Instant::now();
        let status = loop {
            while self.read() {}
            if let Some(status) = self.child.try_wait().unwrap() { break status; }
            assert!(start.elapsed() < LIMIT, "never exited: {:?}", self.text());
            std::thread::sleep(Duration::from_millis(10));
        };
        // Linux delivers the last bytes to the master from a kernel worker.
        let mut quiet = Instant::now();
        while quiet.elapsed() < Duration::from_millis(200) {
            if self.read() { quiet = Instant::now(); } else { std::thread::sleep(Duration::from_millis(10)); }
        }
        status
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Plain output of `command` on a terminal of that size.
fn on_terminal(command: Command, rows: u16, columns: u16) -> String {
    let mut session = Session::start(command, rows, columns);
    let status = session.finish();
    assert!(status.success(), "{status}: {:?}", session.text());
    session.text()
}

#[test]
fn live_mode_takes_control_s_and_restores_the_exact_terminal_settings() {
    let scratch = Scratch::new("termios");
    let mut session = Session::start(scratch.status(&["-l"]), 30, 120);
    // The child may already have changed them, so the reference comes from an untouched terminal.
    let saved = Session::start(scratch.status(&["--version"]), 30, 120).stty("-g");
    session.wait_for("a.txt");
    let live = session.stty("-a");
    for mode in ["-ixon", "-iexten", "-icanon", "-echo", "isig"] {
        assert!(live.split_whitespace().any(|word| word == mode), "{mode} in live mode: {live}");
    }
    session.send(b"\x13");
    fs::write(scratch.0.join("work/later.txt"), "two\n").unwrap();
    session.wait_for("later.txt");
    session.send(b"q");
    assert!(session.finish().success());
    assert_eq!(session.stty("-g"), saved);
}

#[test]
fn links_to_the_default_location_have_no_dot_components() {
    let scratch = Scratch::new("dot");
    std::os::unix::fs::symlink(scratch.0.join("work"), scratch.0.join("link")).unwrap();
    let absolute = scratch.0.join("link").into_os_string().into_string().unwrap();
    for (argument, location) in [(None, "work"), (Some("."), "work"), (Some("./../link/"), "work/../link"), (Some(absolute.as_str()), "link")] {
        let output = on_terminal(scratch.status(argument.as_slice()), 30, 120);
        let target = format!("file://{}/{location}/a.txt", scratch.0.display());
        assert!(output.contains(&target), "{argument:?} links to {target}: {output:?}");
    }
}

#[test]
fn a_terminal_without_a_size_uses_lines_and_columns_before_any_subprocess() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new("size");
    for index in 0..40 { fs::write(scratch.0.join(format!("work/file-{index:02}")), "").unwrap(); }
    let (bin, log) = (scratch.0.join("bin"), scratch.0.join("log"));
    fs::create_dir(&bin).unwrap();
    for tool in ["stty", "tput"] {
        let path = bin.join(tool);
        fs::write(&path, format!("#!/bin/sh\necho {tool} $1 >> '{}'\necho 12\n", log.display())).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let rows = |lines: Option<&str>| {
        let mut command = scratch.status(&[]);
        command.env("PATH", &bin).env("COLUMNS", "60");
        if let Some(lines) = lines { command.env("LINES", lines); }
        on_terminal(command, 0, 0).lines().count()
    };
    assert!((3..=9).contains(&rows(Some("9"))));
    assert!(!log.exists(), "LINES and COLUMNS need no subprocess: {}", fs::read_to_string(&log).unwrap());
    assert!((10..=12).contains(&rows(None)));
    assert_eq!(fs::read_to_string(&log).unwrap(), "tput lines\n", "stty cannot see the terminal through a null stdin");
}

#[test]
fn links_and_color_follow_the_terminal_and_explicit_links_win() {
    const LINK: &str = "\x1b]8;;file://";
    let scratch = Scratch::new("links");
    let plain = scratch.status(&["."]).output().unwrap();
    assert!(plain.status.success() && !plain.stdout.contains(&0x1b), "piped output has no escapes: {plain:?}");
    let forced = scratch.status(&["--links", "osc8", "."]).env("TERM", "dumb").output().unwrap();
    assert!(String::from_utf8(forced.stdout).unwrap().contains(LINK));

    let terminal = |term: &str, args: &[&str]| {
        let mut command = scratch.status(args);
        command.env("TERM", term);
        on_terminal(command, 30, 120)
    };
    let normal = terminal("xterm-256color", &[]);
    assert!(normal.contains(LINK) && normal.contains("\x1b[38;2;"));
    let console = terminal("linux", &[]);
    assert!(!console.contains("\x1b]") && console.contains("\x1b[38;2;"));
    assert!(terminal("linux", &["--links=osc8"]).contains(LINK));
    assert!(!terminal("dumb", &[]).contains('\x1b'));
}

#[test]
fn live_mode_is_a_usage_error_on_a_dumb_terminal() {
    let scratch = Scratch::new("dumb");
    let mut command = scratch.status(&["-l"]);
    command.env("TERM", "dumb");
    let mut session = Session::start(command, 30, 120);
    assert_eq!(session.finish().code(), Some(2));
    assert!(session.text().starts_with("status: --live needs a terminal that can move the cursor") && !session.text().contains('\x1b'));
}

impl Scratch {
    fn write_settings(&self, text: &str) -> String {
        let path = self.0.join("home/.config/status/settings");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path.into_os_string().into_string().unwrap()
    }
}

/// Standard output and error of a successful piped run.
fn piped(mut command: Command) -> (String, String) {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    (String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
}

#[test]
fn the_configured_time_zone_reaches_git_and_modified_dates_unless_tz_is_set() {
    if !std::path::Path::new("/usr/share/zoneinfo/Asia/Kolkata").exists() {
        eprintln!("skipped: no time zone database");
        return;
    }
    let scratch = Scratch::new("zone");
    let noon = std::time::UNIX_EPOCH + Duration::from_secs(1_768_478_400); // 2026-01-15 12:00 UTC
    File::options().write(true).open(scratch.0.join("work/a.txt")).unwrap().set_modified(noon).unwrap();
    for arguments in [&["init", "-q"][..], &["add", "a.txt"], &["commit", "-q", "-m", "first"]] {
        let status = Command::new("git").args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false"])
            .args(arguments).current_dir(scratch.0.join("work")).env("HOME", scratch.0.join("home"))
            .env("GIT_AUTHOR_DATE", "1768478400 +0000").env("GIT_COMMITTER_DATE", "1768478400 +0000").status().unwrap();
        assert!(status.success());
    }
    scratch.write_settings("timezone = Asia/Kolkata\n");
    for (tz, hour) in [(None, "17:30"), (Some("UTC"), "12:00")] {
        for arguments in ["--history", "-v"] {
            let mut command = scratch.status(&[arguments]);
            if let Some(tz) = tz { command.env("TZ", tz); }
            let (output, errors) = piped(command);
            assert!(output.contains(&format!("2026-01-15 {hour}")) && errors.is_empty(), "{arguments} with TZ {tz:?}: {output}{errors}");
        }
    }
}

#[test]
fn the_settings_option_explains_each_value_and_problems_are_never_fatal() {
    let scratch = Scratch::new("settings");
    let (output, errors) = piped(scratch.status(&["--settings"]));
    assert!(errors.is_empty() && output.contains("(not read; defaults apply)") && output.contains("\nlinks = osc8  (default)\n"), "{output}{errors}");

    let mut homeless = scratch.status(&["--settings"]);
    homeless.env_remove("HOME");
    assert!(piped(homeless).0.starts_with("file: none (neither XDG_CONFIG_HOME nor HOME"));

    let path = scratch.write_settings("links = semantic\nwidth = 3\ncolor = 256\n");
    let (output, errors) = piped(scratch.status(&["--links", "never", "--settings"]));
    assert!(output.starts_with(&format!("file: {path}\n")) && output.contains("links = never  (flag --links)")
        && output.contains("color = 256  (file line 3)"), "{output}");
    assert_eq!(errors, format!("status: {path}:2: unknown setting 'width'; line ignored\n"));
    let (output, repeated) = piped(scratch.status(&["."]));
    assert!(output.contains("a.txt") && repeated == errors, "plain output reports the same problem once: {repeated}");

    let shown = on_terminal(scratch.status(&[]), 30, 120);
    assert!(shown.contains("a.txt#1\x1b\\") && shown.contains("\x1b[38;5;") && !shown.contains("\x1b[38;2;"), "{shown:?}");
}

#[test]
fn live_mode_shows_settings_problems_in_the_command_bar_until_a_key() {
    let scratch = Scratch::new("notice");
    fs::create_dir(scratch.0.join("c")).unwrap();
    fs::create_dir(scratch.0.join("c/status")).unwrap();
    fs::write(scratch.0.join("c/status/settings"), "width = 3\n").unwrap();
    let mut command = scratch.status(&["-l"]);
    command.env("XDG_CONFIG_HOME", scratch.0.join("c"));
    let mut session = Session::start(command, 30, 200);
    session.wait_for("settings:1: unknown setting 'width'");
    session.wait_for("a.txt");
    session.send(b"j");
    session.wait_for("Verbose:off");
    session.send(b"q");
    assert!(session.finish().success());
}

#[test]
fn live_mode_runs_without_a_home_and_says_the_name_toggle_cannot_be_saved() {
    let scratch = Scratch::new("homeless");
    let mut command = scratch.status(&["-l"]);
    command.env_remove("HOME");
    let mut session = Session::start(command, 30, 160);
    session.wait_for("a.txt");
    session.wait_for("Verbose:off");
    session.send(b"V");
    session.wait_for("[V] cannot be saved: neither XDG_CONFIG_HOME nor HOME");
    session.send(b"j");
    session.wait_for("Verbose:off");
    session.send(b"q");
    assert!(session.finish().success());
}

#[test]
fn live_mode_sends_the_linux_console_no_window_title() {
    let scratch = Scratch::new("console");
    for (term, titled) in [("linux", false), ("xterm-256color", true)] {
        let mut command = scratch.status(&["-l"]);
        command.env("TERM", term);
        let mut session = Session::start(command, 30, 120);
        session.wait_for("a.txt");
        session.wait_for("Verbose:off");
        assert_eq!(session.text().contains("\x1b]"), titled, "{term}: {:?}", session.text());
        session.send(b"q");
        assert!(session.finish().success());
    }
}

#[test]
fn one_suspend_and_continue_enters_the_live_screen_once() {
    use std::os::unix::process::CommandExt;
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
        fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    }
    const WNOHANG_WUNTRACED: i32 = 1 | 2;
    #[cfg(target_os = "linux")]
    const STOP_CONTINUE: (i32, i32) = (20, 18);
    #[cfg(not(target_os = "linux"))]
    const STOP_CONTINUE: (i32, i32) = (18, 19);
    let scratch = Scratch::new("suspend");
    let saved = Session::start(scratch.status(&["--version"]), 30, 120).stty("-g");
    let mut command = scratch.status(&["-l"]);
    // Its own group with a parent outside it: not orphaned, so the kernel really stops it.
    command.process_group(0);
    let mut session = Session::start(command, 30, 120);
    session.wait_for("a.txt");
    let live = session.stty("-g");
    let pid = session.child.id() as i32;
    session.send(b"");
    assert_eq!(unsafe { kill(pid, STOP_CONTINUE.0) }, 0);
    let (start, mut status) = (Instant::now(), 0);
    while unsafe { waitpid(pid, &mut status, WNOHANG_WUNTRACED) } != pid {
        session.read();
        assert!(start.elapsed() < LIMIT, "never stopped");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(status & 0xff, 0x7f, "stopped, not exited");
    assert_eq!(session.stty("-g"), saved, "the shell gets its own settings back");
    session.wait_for("\x1b[?1049l");
    assert_eq!(unsafe { kill(pid, STOP_CONTINUE.1) }, 0);
    session.wait_for("a.txt");
    assert_eq!(session.stty("-g"), live);
    session.master.write_all(b"q").unwrap(); // not `send`: the count below covers the whole cycle
    assert!(session.finish().success());
    assert_eq!(session.stty("-g"), saved);
    for (sequence, count) in [("\x1b[?1049h", 1), ("\x1b[22;0t", 1), ("\x1b[?1049l", 2), ("\x1b[23;0t", 2)] {
        assert_eq!(session.text().matches(sequence).count(), count, "{sequence:?} in {:?}", session.text());
    }
}
