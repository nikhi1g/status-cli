//! `status -l` in a real repository paints, follows changes, quits on `q` or SIGTERM, and hands the
//! terminal back.
//! `STATUS_SMOKE_BIN=/path/to/status` runs the same checks against a packaged binary.
use std::{
    ffi::OsString,
    fs::File,
    io::{ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus},
    time::{Duration, Instant},
};

#[cfg_attr(target_os = "linux", link(name = "util"))]
unsafe extern "C" {
    fn openpty(master: *mut i32, slave: *mut i32, name: *mut i8, termios: *const u8, size: *const u16) -> i32;
    fn fcntl(fd: i32, command: i32, ...) -> i32;
    fn tcgetattr(fd: i32, termios: *mut u8) -> i32;
    fn kill(process: i32, signal: i32) -> i32;
}

const FILE: &str = "smoke_marker.txt";
const SIGTERM: i32 = 15;
/// Generous: a loaded CI runner may take seconds to schedule Git.
const PATIENCE: Duration = Duration::from_secs(60);

/// The whole `struct termios` as bytes (72 on macOS, 60 on Linux), padding zeroed. Minus Darwin's
/// PENDIN (lflag 0x20000000): the kernel itself raises it on any switch back to canonical input,
/// until the next read, so it is not something a program saves or restores.
fn termios(terminal: &File) -> [u8; 128] {
    let mut bytes = [0u8; 128];
    assert_eq!(unsafe { tcgetattr(terminal.as_raw_fd(), bytes.as_mut_ptr()) }, 0);
    if cfg!(target_os = "macos") {
        bytes[27] &= !0x20;
    }
    bytes
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=smoke", "-c", "user.email=smoke@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

/// Appends whatever the terminal has to offer; `false` when there was nothing.
fn drain(master: &mut File, seen: &mut Vec<u8>) -> bool {
    let mut chunk = [0u8; 4096];
    match master.read(&mut chunk) {
        Ok(count) => {
            seen.extend_from_slice(&chunk[..count]);
            count > 0
        }
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => false,
        Err(error) => panic!("reading the terminal failed: {error}"),
    }
}

fn last(seen: &[u8], needle: &str) -> Option<usize> {
    seen.windows(needle.len()).rposition(|window| window == needle.as_bytes())
}

struct Session {
    root: PathBuf,
    child: Child,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Runs a live session up to its first full frame, ends it with `finish` (terminal, process, output
/// so far, directory), checks the terminal.
fn live_session(name: &str, finish: impl FnOnce(&mut File, i32, &mut Vec<u8>, &Path)) -> ExitStatus {
    let root = std::env::temp_dir().join(format!("status-smoke-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    std::fs::write(root.join(FILE), "one\ntwo\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "smoke"]);

    let (mut master, mut slave) = (-1, -1);
    let size: [u16; 4] = [24, 80, 0, 0];
    assert_eq!(unsafe { openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), size.as_ptr()) }, 0);
    let mut master = unsafe { File::from_raw_fd(master) };
    // Held open to the end, so the last output and the final termios stay readable after the exit.
    let slave = unsafe { File::from_raw_fd(slave) };
    #[cfg(target_os = "linux")]
    const O_NONBLOCK: i32 = 0o4000;
    #[cfg(not(target_os = "linux"))]
    const O_NONBLOCK: i32 = 4;
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        assert_eq!(unsafe { fcntl(fd, 2, 1) }, 0); // F_SETFD FD_CLOEXEC
    }
    assert_eq!(unsafe { fcntl(master.as_raw_fd(), 4, O_NONBLOCK) }, 0); // F_SETFL

    let before = termios(&slave);
    let binary = std::env::var_os("STATUS_SMOKE_BIN").unwrap_or_else(|| OsString::from(env!("CARGO_BIN_EXE_status")));
    let child = Command::new(binary)
        .arg("-l")
        .current_dir(&root)
        .env("TERM", "xterm-256color")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("XDG_CONFIG_HOME", root.join(".config"))
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap())
        .spawn()
        .unwrap();
    let mut session = Session { root, child };

    let (mut seen, started) = (Vec::new(), Instant::now());
    // A frame is painted once the file row is followed by the end of its synchronized update.
    while !matches!((last(&seen, FILE), last(&seen, "\x1b[?2026l")), (Some(row), Some(end)) if row < end) {
        if !drain(&mut master, &mut seen) {
            assert!(session.child.try_wait().unwrap().is_none(), "exited early: {}", String::from_utf8_lossy(&seen));
            assert!(started.elapsed() < PATIENCE, "no frame: {}", String::from_utf8_lossy(&seen));
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert_ne!(termios(&slave)[..], before[..], "live mode never changed the terminal, so restoring it proves nothing");
    finish(&mut master, session.child.id() as i32, &mut seen, &session.root);

    let asked = Instant::now();
    let status = loop {
        // Keep reading: a full terminal buffer would block the exit itself.
        if drain(&mut master, &mut seen) {
            continue;
        }
        if let Some(status) = session.child.try_wait().unwrap() {
            break status;
        }
        assert!(asked.elapsed() < PATIENCE, "live mode did not exit");
        std::thread::sleep(Duration::from_millis(10));
    };
    while drain(&mut master, &mut seen) {}

    assert_eq!(termios(&slave)[..], before[..], "termios not restored");
    let off = |mode: &str| {
        let reset = last(&seen, &format!("\x1b[?{mode}l"));
        reset.is_some() && reset > last(&seen, &format!("\x1b[?{mode}h"))
    };
    for mode in ["1049", "1000", "1002", "1003", "1006", "2026"] {
        assert!(off(mode), "mode {mode} left on: {:?}", String::from_utf8_lossy(&seen));
    }
    assert!(!off("25"), "cursor left hidden");
    let tail = &seen[last(&seen, "\x1b[?1049l").unwrap()..];
    assert!(tail.len() < 64, "painted after leaving the alternate screen: {:?}", String::from_utf8_lossy(tail));
    status
}

#[test]
fn q_exits_zero_and_restores_the_terminal() {
    let status = live_session("q", |master, _, _, _| master.write_all(b"q").unwrap());
    assert_eq!(status.code(), Some(0));
}

#[test]
fn sigterm_restores_the_terminal_then_exits_by_that_signal() {
    let status = live_session("term", |_, child, _, _| assert_eq!(unsafe { kill(child, SIGTERM) }, 0));
    assert_eq!(status.signal(), Some(SIGTERM));
}

#[test]
fn a_new_file_appears_without_a_key_press() {
    live_session("refresh", |master, child, seen, root| {
        // Past the refreshes that follow start-up, so only noticing the change can show it.
        let settled = Instant::now();
        while settled.elapsed() < Duration::from_secs(4) {
            drain(master, seen);
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::write(root.join("arrival.txt"), "new\n").unwrap();
        let written = Instant::now();
        while last(seen, "arrival.txt").is_none() {
            // Polling platforms look every 8 s at worst; the full refresh after 60 s must not pass for one.
            if written.elapsed() > Duration::from_secs(30) {
                #[cfg(target_os = "macos")] // Where every thread is: stuck, or waiting for an event that never came?
                let _ = Command::new("/usr/bin/sample").args([&child.to_string(), "1", "-mayDie"]).status();
                panic!("the new file never appeared in process {child}");
            }
            if !drain(master, seen) {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        println!("live refresh latency: {:.2?}", written.elapsed());
        master.write_all(b"q").unwrap();
    });
}
