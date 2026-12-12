use std::{
    cell::{Cell, RefCell},
    io::{self, Read},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

const CANCELLATION_POLL_MS: i32 = 20;

/// Set when live mode starts: only there can a Git child be cancelled, so only there does it get
/// its own process group to kill as a whole. Plain-mode children stay in the foreground group,
/// so the terminal's Ctrl-C reaches them along with `status` instead of orphaning them.
static LIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn mark_live() {
    LIVE.store(true, Ordering::Relaxed);
}

thread_local! {
    static GIT_CANCELLATION: RefCell<Option<Arc<AtomicBool>>> = RefCell::new(None);
    /// Exit status of this thread's latest finished command; `None` if it never ran or was killed.
    static EXIT_CODE: Cell<Option<i32>> = const { Cell::new(None) };
}

struct CancellationScope {
    previous: Option<Arc<AtomicBool>>,
}

impl Drop for CancellationScope {
    fn drop(&mut self) {
        GIT_CANCELLATION.with(|slot| {
            slot.replace(self.previous.take());
        });
    }
}

pub(super) fn with_git_cancellation<T>(
    cancel: Arc<AtomicBool>,
    operation: impl FnOnce() -> T,
) -> T {
    let previous = GIT_CANCELLATION.with(|slot| slot.replace(Some(cancel)));
    let _scope = CancellationScope { previous };
    operation()
}

/// Runs `side` on a scoped thread under the caller's cancellation token while `main` runs here,
/// so two independent Git commands overlap instead of queueing.
pub(crate) fn git_join<A, B: Send>(main: impl FnOnce() -> A, side: impl FnOnce() -> B + Send) -> (A, B) {
    let token = GIT_CANCELLATION.with(|slot| slot.borrow().clone());
    thread::scope(|scope| {
        let side = scope.spawn(move || match token {
            Some(token) => with_git_cancellation(token, side),
            None => side(),
        });
        let main = main();
        (main, side.join().unwrap_or_else(|payload| std::panic::resume_unwind(payload)))
    })
}

pub(super) fn git_cancelled() -> bool {
    GIT_CANCELLATION.with(|slot| {
        slot.borrow()
            .as_ref()
            .map_or(false, |cancel| cancel.load(Ordering::Relaxed))
    })
}

pub(super) fn git_command(path: &Path, args: &[&str]) -> Option<Vec<u8>> {
    capture_command(new_git_command(path, args)?)
}

/// Captures at most limit + 1 bytes; the extra byte proves truncation.
pub(crate) fn git_command_bounded(path: &Path, args: &[&str], limit: usize) -> Option<Vec<u8>> {
    let command = new_git_command(path, args)?;
    GIT_CANCELLATION.with(|slot| {
        let token = slot.borrow();
        let idle = AtomicBool::new(false);
        run_cancellable(command, token.as_deref().unwrap_or(&idle), limit)
    })
}

/// The worktree registry in its NUL-separated form, whichever one this Git can print: `-z` needs
/// Git 2.36, and an older one rejecting it as a usage error (exit status 129) switches the rest of
/// the process to line output. Any other failure would fail there too, and is tried again next time.
/// Line output cannot represent a path containing a newline; such a path is cut at the newline.
pub(crate) fn worktree_registry(read: impl Fn(&[&str]) -> Option<Vec<u8>>) -> Option<Vec<u8>> {
    static LINES_ONLY: AtomicBool = AtomicBool::new(false);
    if !LINES_ONLY.load(Ordering::Relaxed) {
        let raw = read(&["worktree", "list", "--porcelain", "-z"]);
        if raw.is_some() || git_cancelled() || EXIT_CODE.get() != Some(129) {
            return raw;
        }
        LINES_ONLY.store(true, Ordering::Relaxed);
    }
    Some(registry_records(&read(&["worktree", "list", "--porcelain"])?))
}

/// Both formats hold the same fields in the same order, each ended by its separator. Only line
/// output quotes an unusual lock or prune reason; the flag is kept without that mangled text.
pub(crate) fn registry_records(lines: &[u8]) -> Vec<u8> {
    let fields: Vec<&[u8]> = lines.split(|byte| *byte == b'\n').map(|line| {
        [&b"locked"[..], b"prunable"].into_iter()
            .find(|flag| line.strip_prefix(*flag).is_some_and(|reason| reason.starts_with(b" \"")))
            .unwrap_or(line)
    }).collect();
    fields.join(&0)
}

/// Runs a command again after it failed, this time keeping Git's own explanation: its first
/// `fatal:` line, or else its first line. Only failure paths pay for this second run.
pub(crate) fn git_failure(path: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let (Some(executable), Some(mut command)) = (git_executable(), new_git_command(path, args)) else {
        return Err("unavailable: install the Command Line Tools (xcode-select --install)".to_owned());
    };
    command.env("LC_ALL", "C").env_remove("LANGUAGE"); // `fatal:` is translated too.
    let message = match capture_with_stderr(command) {
        (Some(output), _) => return Ok(output),
        (None, message) => message,
    };
    let message = String::from_utf8_lossy(&message);
    let mut lines = message.lines().map(str::trim).filter(|line| !line.is_empty());
    let first = lines.clone().next();
    if let Some(line) = lines.find(|line| line.starts_with("fatal:")).or(first) {
        return Err(format!("unavailable: {line}"));
    }
    let launch = Command::new(executable).arg("--version")
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    Err(match launch {
        Err(error) if error.kind() == io::ErrorKind::NotFound => "git not found on PATH".to_owned(),
        Err(error) => format!("unavailable: {error}"),
        Ok(_) => "unavailable".to_owned(),
    })
}

/// `capture_command` plus up to 64 KiB of stderr. A process Git left behind can hold its stderr
/// open indefinitely, so once Git itself is gone only what it already wrote is collected.
fn capture_with_stderr(mut command: Command) -> (Option<Vec<u8>>, Vec<u8>) {
    const LIMIT: usize = 64 * 1024;
    let Ok((mut reader, writer)) = io::pipe() else { return (capture_command(command), Vec::new()) };
    command.stderr(writer);
    let finished = AtomicBool::new(false);
    thread::scope(|scope| {
        let message = scope.spawn(|| {
            let (mut message, mut buffer) = (Vec::new(), [0_u8; 4096]);
            loop {
                // Read before polling: what Git wrote before it finished is then never missed.
                let last = finished.load(Ordering::Acquire);
                match readable(&reader) {
                    Ok(false) if last => break,
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(_) => break,
                }
                let Ok(length @ 1..) = reader.read(&mut buffer) else { break };
                // Past the limit it is still read, so Git never blocks on a full pipe.
                let kept = length.min(LIMIT - message.len());
                message.extend_from_slice(&buffer[..kept]);
                if last && message.len() == LIMIT { break; }
            }
            message
        });
        let output = capture_command(command);
        finished.store(true, Ordering::Release);
        (output, message.join().unwrap_or_default())
    })
}

pub(crate) fn capture_command(command: Command) -> Option<Vec<u8>> {
    GIT_CANCELLATION.with(|slot| {
        let token = slot.borrow();
        let idle = AtomicBool::new(false);
        let cancel = token.as_deref().unwrap_or(&idle);
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        run_cancellable(command, cancel, usize::MAX)
    })
}

fn new_git_command(path: &Path, args: &[&str]) -> Option<Command> {
    let mut command = Command::new(git_executable()?);
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(path)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    Some(command)
}

/// The Git to launch; `None` on a Mac whose only Git is Apple's launcher without developer tools,
/// because merely running that one opens an installation dialog.
fn git_executable() -> Option<&'static std::ffi::OsStr> {
    #[cfg(target_os = "macos")]
    {
        use std::{env, ffi::OsString, os::unix::ffi::OsStringExt, sync::LazyLock};
        static EXECUTABLE: LazyLock<Option<OsString>> = LazyLock::new(|| {
            // Apple's /usr/bin/git is a developer-tool launcher. Resolve it once,
            // but leave Homebrew Git and user-provided PATH wrappers untouched.
            if finds_apple_launcher(env::var_os("PATH").as_deref()) {
                if let Some(git) = selected_developer_git() {
                    return Some(git.into_os_string());
                }
                // An explicit DEVELOPER_DIR makes the launcher report errors instead of asking.
                let selected = std::fs::read_link("/var/db/xcode_select_link").ok();
                if env::var_os("DEVELOPER_DIR").is_none() && !developer_git_installed(selected.as_deref(), Path::is_file) {
                    return None;
                }
                if let Ok(output) = Command::new("/usr/bin/xcrun").args(["--find", "git"])
                    .stdin(Stdio::null()).stderr(Stdio::null()).output() {
                    if output.status.success() {
                        let path = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
                        if !path.is_empty() {
                            return Some(OsString::from_vec(path.to_vec()));
                        }
                    }
                }
            }
            Some(OsString::from("git"))
        });
        EXECUTABLE.as_deref()
    }
    #[cfg(not(target_os = "macos"))]
    Some(std::ffi::OsStr::new("git"))
}

/// Whether the first `git` on this PATH is Apple's launcher, however the path spells it. Without a
/// PATH the system searches `/usr/bin:/bin`.
#[cfg(target_os = "macos")]
fn finds_apple_launcher(path: Option<&std::ffi::OsStr>) -> bool {
    std::env::split_paths(path.unwrap_or("/usr/bin:/bin".as_ref()))
        .map(|directory| directory.join("git")).find(|path| path.is_file())
        .is_some_and(|path| std::fs::canonicalize(path).is_ok_and(|path| path == Path::new("/usr/bin/git")))
}

/// Whether Apple's launcher has a Git to launch: in the selected developer directory or in
/// either default one it searches.
#[cfg(any(target_os = "macos", test))]
fn developer_git_installed(selected: Option<&Path>, is_file: impl Fn(&Path) -> bool) -> bool {
    selected.into_iter()
        .chain(["/Library/Developer/CommandLineTools", "/Applications/Xcode.app/Contents/Developer"].map(Path::new))
        .any(|developer| is_file(&developer.join("usr/bin/git")))
}

/// The Git that `xcrun --find git` reports for the `xcode-select` developer directory, read
/// from its link instead of launching xcrun (~10 ms per run). Any xcrun override or a toolchain
/// or platform Git that xcrun would search first leaves the answer to xcrun.
#[cfg(target_os = "macos")]
fn selected_developer_git() -> Option<std::path::PathBuf> {
    if ["DEVELOPER_DIR", "TOOLCHAINS", "SDKROOT"].iter().any(|name| std::env::var_os(name).is_some()) {
        return None;
    }
    let developer = std::fs::read_link("/var/db/xcode_select_link").ok().filter(|path| path.is_absolute())?;
    let shadowed = ["Toolchains/XcodeDefault.xctoolchain/usr/bin/git", "Platforms/MacOSX.platform/Developer/usr/bin/git"]
        .iter().any(|path| std::fs::symlink_metadata(developer.join(path)).is_ok());
    let git = developer.join("usr/bin/git");
    (!shadowed && git.is_file()).then_some(git)
}

#[cfg(unix)]
fn run_cancellable(mut command: Command, cancel: &AtomicBool, limit: usize) -> Option<Vec<u8>> {
    use std::os::unix::process::CommandExt;

    EXIT_CODE.set(None);
    if LIVE.load(Ordering::Relaxed) {
        command.process_group(0);
    }
    command.stdout(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let Some(mut stdout) = child.stdout.take() else {
        terminate_and_reap(&mut child);
        return None;
    };

    let nonblocking = set_nonblocking(&stdout);
    let mut output = Vec::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut eof = false;
    // A process left behind can hold stdout open after Git is gone: one it started itself, or on
    // macOS any child spawned between std creating this pipe and marking it close-on-exec. So end
    // of file is not waited for once the exit was seen before a whole empty poll.
    let mut exited = false;

    while !eof {
        if cancel.load(Ordering::Relaxed) {
            terminate_and_reap(&mut child);
            return None;
        }

        if nonblocking {
            match drain_stdout(
                &mut stdout,
                &mut output,
                &mut buffer,
                cancel,
                16,
                limit,
            ) {
                Ok(DrainState::Open) => {}
                Ok(DrainState::Eof) => {
                    eof = true;
                    continue;
                }
                Ok(DrainState::Limit) => {
                    terminate_and_reap(&mut child);
                    return Some(output);
                }
                Ok(DrainState::Cancelled) => {
                    terminate_and_reap(&mut child);
                    return None;
                }
                Err(_) => {
                    terminate_and_reap(&mut child);
                    return None;
                }
            }
        }

        match readable(&stdout) {
            Ok(false) if exited => break,
            Ok(false) => {
                exited = matches!(child.try_wait(), Ok(Some(_)));
                continue;
            }
            Ok(true) if nonblocking => continue,
            Ok(true) => {}
            Err(_) => {
                terminate_and_reap(&mut child);
                return None;
            }
        }

        match drain_stdout(&mut stdout, &mut output, &mut buffer, cancel, 1, limit) {
            Ok(DrainState::Open) => {}
            Ok(DrainState::Eof) => eof = true,
            Ok(DrainState::Limit) => {
                terminate_and_reap(&mut child);
                return Some(output);
            }
            Ok(DrainState::Cancelled) => {
                terminate_and_reap(&mut child);
                return None;
            }
            Err(_) => {
                terminate_and_reap(&mut child);
                return None;
            }
        }
    }

    drop(stdout);
    let mut immediate_exit_checks = 4;
    let mut exit_delay = Duration::from_millis(1);
    loop {
        if cancel.load(Ordering::Relaxed) {
            terminate_and_reap(&mut child);
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                EXIT_CODE.set(status.code());
                return (!cancel.load(Ordering::Relaxed) && status.success()).then_some(output);
            }
            Ok(None) if immediate_exit_checks > 0 => {
                // Pipe closure can become visible just before the exit status. Yield briefly
                // rather than charging every short command a full cancellation poll interval.
                immediate_exit_checks -= 1;
                thread::yield_now();
            }
            Ok(None) => {
                thread::sleep(exit_delay);
                exit_delay = (exit_delay * 2).min(cancellation_poll_interval());
            }
            Err(_) => {
                terminate_and_reap(&mut child);
                return None;
            }
        }
    }
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum DrainState {
    Open,
    Eof,
    Cancelled,
    Limit,
}

#[cfg(unix)]
fn drain_stdout(
    stdout: &mut std::process::ChildStdout,
    output: &mut Vec<u8>,
    buffer: &mut [u8],
    cancel: &AtomicBool,
    max_reads: usize,
    limit: usize,
) -> io::Result<DrainState> {
    let mut reads = 0;
    while reads < max_reads {
        if cancel.load(Ordering::Relaxed) {
            return Ok(DrainState::Cancelled);
        }
        match stdout.read(buffer) {
            Ok(0) => return Ok(DrainState::Eof),
            Ok(length) => {
                let retained = length.min(limit.saturating_add(1).saturating_sub(output.len()));
                output.extend_from_slice(&buffer[..retained]);
                if output.len() > limit { return Ok(DrainState::Limit); }
                reads += 1;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(DrainState::Open);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(DrainState::Open)
}

#[cfg(unix)]
#[repr(C)]
struct PollDescriptor {
    fd: std::os::raw::c_int,
    events: std::os::raw::c_short,
    revents: std::os::raw::c_short,
}

#[cfg(any(
    target_vendor = "apple",
    target_os = "android",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
type PollCount = std::os::raw::c_uint;

#[cfg(all(
    unix,
    not(any(
        target_vendor = "apple",
        target_os = "android",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
type PollCount = std::os::raw::c_ulong;

#[cfg(unix)]
/// Waits up to one poll interval for data or end of file.
fn readable(pipe: &impl std::os::fd::AsRawFd) -> io::Result<bool> {

    const POLLIN: std::os::raw::c_short = 0x0001;
    const POLLERR: std::os::raw::c_short = 0x0008;
    const POLLHUP: std::os::raw::c_short = 0x0010;
    const POLLNVAL: std::os::raw::c_short = 0x0020;

    unsafe extern "C" {
        fn poll(
            descriptors: *mut PollDescriptor,
            count: PollCount,
            timeout: std::os::raw::c_int,
        ) -> std::os::raw::c_int;
    }

    let mut descriptor = PollDescriptor {
        fd: pipe.as_raw_fd(),
        events: POLLIN,
        revents: 0,
    };
    let result = unsafe { poll(&mut descriptor, 1, CANCELLATION_POLL_MS) };
    if result == 0 {
        return Ok(false);
    }
    if result < 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(error)
        };
    }
    if descriptor.revents & POLLNVAL != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "stdout pipe became invalid",
        ));
    }
    Ok(descriptor.revents & (POLLIN | POLLERR | POLLHUP) != 0)
}

#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
fn set_nonblocking(stdout: &std::process::ChildStdout) -> bool {
    use std::os::fd::AsRawFd;

    const F_GETFL: std::os::raw::c_int = 3;
    const F_SETFL: std::os::raw::c_int = 4;
    #[cfg(target_vendor = "apple")]
    const O_NONBLOCK: std::os::raw::c_int = 0x0004;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const O_NONBLOCK: std::os::raw::c_int = 0x0800;

    unsafe extern "C" {
        fn fcntl(fd: std::os::raw::c_int, command: std::os::raw::c_int, ...) -> std::os::raw::c_int;
    }

    let fd = stdout.as_raw_fd();
    let flags = unsafe { fcntl(fd, F_GETFL) };
    flags >= 0 && unsafe { fcntl(fd, F_SETFL, flags | O_NONBLOCK) } >= 0
}

#[cfg(all(
    unix,
    not(any(target_vendor = "apple", target_os = "linux", target_os = "android"))
))]
fn set_nonblocking(_: &std::process::ChildStdout) -> bool {
    false
}

#[cfg(unix)]
fn terminate_and_reap(child: &mut Child) {
    const SIGKILL: std::os::raw::c_int = 9;

    unsafe extern "C" {
        fn kill(process: std::os::raw::c_int, signal: std::os::raw::c_int) -> std::os::raw::c_int;
    }

    if LIVE.load(Ordering::Relaxed) {
        if let Ok(process_group) = std::os::raw::c_int::try_from(child.id()) {
            let _ = unsafe { kill(-process_group, SIGKILL) };
        }
    }
    let _ = child.kill();
    reap(child);
}

#[cfg(not(unix))]
fn readable<T>(_pipe: &T) -> io::Result<bool> {
    Ok(true)
}

#[cfg(not(unix))]
fn run_cancellable(mut command: Command, cancel: &AtomicBool, limit: usize) -> Option<Vec<u8>> {
    command.stdout(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let Some(stdout) = child.stdout.take() else {
        terminate_and_reap(&mut child);
        return None;
    };
    let reader = match thread::Builder::new()
        .name("status-git-stdout".to_owned())
        .spawn(move || {
            let mut output = Vec::new();
            stdout.take(limit.saturating_add(1) as u64).read_to_end(&mut output).map(|_| output)
        })
    {
        Ok(reader) => reader,
        Err(_) => {
            terminate_and_reap(&mut child);
            return None;
        }
    };

    let mut reader = Some(reader);
    let mut finished_output = None;
    let status = loop {
        if reader.as_ref().is_some_and(|reader| reader.is_finished()) {
            match reader.take().unwrap().join() {
                Ok(Ok(output)) if output.len() > limit => {
                    terminate_and_reap(&mut child);
                    return Some(output);
                }
                Ok(Ok(output)) => finished_output = Some(output),
                _ => { terminate_and_reap(&mut child); return None; }
            }
        }
        if cancel.load(Ordering::Relaxed) {
            terminate_and_reap(&mut child);
            if let Some(reader) = reader.take() { let _ = reader.join(); }
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(cancellation_poll_interval()),
            Err(_) => {
                terminate_and_reap(&mut child);
                if let Some(reader) = reader.take() { let _ = reader.join(); }
                return None;
            }
        }
    };

    let output = match finished_output {
        Some(output) => output,
        None => reader?.join().ok()?.ok()?,
    };
    (!cancel.load(Ordering::Relaxed) && status.success()).then_some(output)
}

#[cfg(windows)]
fn terminate_and_reap(child: &mut Child) {
    let process = child.id().to_string();
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", process.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    reap(child);
}

#[cfg(all(not(unix), not(windows)))]
fn terminate_and_reap(child: &mut Child) {
    let _ = child.kill();
    reap(child);
}

fn reap(child: &mut Child) {
    loop {
        match child.wait() {
            Ok(_) => return,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn cancellation_poll_interval() -> Duration {
    Duration::from_millis(CANCELLATION_POLL_MS as u64)
}

/// Runs one test of this binary again in its own process, so it can own its environment.
#[cfg(test)]
pub(crate) fn rerun_test(name: &str, environment: &[(&str, &std::ffi::OsStr)]) -> String {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .envs(environment.iter().copied())
        .output()
        .unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success() && text.contains("1 passed"), "{name}: {text}");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_scopes_restore_nested_and_panicking_tokens() {
        let outer = Arc::new(AtomicBool::new(true));
        let inner = Arc::new(AtomicBool::new(false));

        with_git_cancellation(Arc::clone(&outer), || {
            assert!(git_cancelled());
            with_git_cancellation(Arc::clone(&inner), || assert!(!git_cancelled()));
            assert!(git_cancelled());

            let panic = std::panic::catch_unwind(|| {
                with_git_cancellation(Arc::clone(&inner), || panic!("scope panic"));
            });
            assert!(panic.is_err());
            assert!(git_cancelled());
        });

        assert!(!git_cancelled());
    }

    #[cfg(unix)]
    #[test]
    fn processes_left_behind_delay_neither_output_nor_cancellation() {
        let shell = |script: &str| {
            let mut command = Command::new("sh");
            command.args(["-c", script]).stdin(Stdio::null());
            command
        };
        // The background process keeps stderr or stdout open, as a hook or wrapper can. The holders
        // outlive the generous bound below, so a loaded machine cannot hide or fake a wait.
        let started = std::time::Instant::now();
        let failing = "echo 'fatal: refused' >&2; sleep 60 >/dev/null & exit 1";
        assert_eq!(capture_with_stderr(shell(failing)), (None, b"fatal: refused\n".to_vec()));
        let holding = "echo done; sleep 60 2>/dev/null & exit 0";
        assert_eq!(capture_command(shell(holding)).as_deref(), Some(&b"done\n"[..]));
        let idle = Arc::new(AtomicBool::new(false));
        assert_eq!(with_git_cancellation(Arc::clone(&idle), || capture_command(shell(holding))).as_deref(), Some(&b"done\n"[..]));
        assert_eq!(with_git_cancellation(idle, || capture_with_stderr(shell(failing))), (None, b"fatal: refused\n".to_vec()));
        let cancel = Arc::new(AtomicBool::new(false));
        let request = Arc::clone(&cancel);
        let setter = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            request.store(true, Ordering::Relaxed);
        });
        assert_eq!(with_git_cancellation(cancel, || capture_with_stderr(shell("sleep 60 >/dev/null & exec sleep 60"))).0, None);
        setter.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
        // More stderr than a pipe holds must not block the command.
        let (output, message) = capture_with_stderr(shell("dd if=/dev/zero bs=1024 count=512 >&2 2>/dev/null; echo done"));
        assert_eq!(output.as_deref(), Some(&b"done\n"[..]));
        assert_eq!(message.len(), 64 * 1024);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_apple_git_launcher_is_recognised_however_it_is_reached() {
        let directory = std::env::temp_dir().join(format!("status-launcher-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let found = |path: &str| finds_apple_launcher(Some(path.as_ref()));
        assert!(finds_apple_launcher(None));
        assert!(found("/usr/bin:/bin") && found("/usr/bin/../bin:/bin") && found("/nonexistent:/usr/bin/"));
        let own = format!("{}:/usr/bin", directory.display());
        assert!(found(&own));
        std::fs::write(directory.join("git"), "").unwrap();
        assert!(!found(&own) && !found("/nonexistent"));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn the_apple_git_launcher_runs_only_with_developer_tools() {
        let tools = "/Library/Developer/CommandLineTools/usr/bin/git";
        let xcode = "/Applications/Xcode.app/Contents/Developer/usr/bin/git";
        let beta = "/Applications/Xcode-beta.app/Contents/Developer";
        for (selected, installed, expected) in [
            (None, vec![], false),
            (Some(beta), vec![], false), // The selected Xcode was deleted.
            (Some(beta), vec!["/Applications/Xcode-beta.app/Contents/Developer/usr/bin/git"], true),
            (Some(beta), vec![tools], true),
            (None, vec![tools], true),
            (None, vec![xcode], true),
            (None, vec!["/usr/bin/git"], false),
        ] {
            let found = developer_git_installed(selected.map(Path::new), |path| installed.iter().any(|file| path == Path::new(file)));
            assert_eq!(found, expected, "{selected:?} {installed:?}");
        }
    }

    /// Prints every view of `STATUS_TEST_ROOT` that reads the worktree registry.
    #[cfg(unix)]
    fn print_registry_views(root: &Path) {
        use crate::{branches::{worktree_overview, BranchCache}, history, model::LinkMode};
        let scopes = history::Request { scopes: true, ..Default::default() };
        let idle = Arc::new(AtomicBool::new(false));
        println!("containers {}", crate::git::worktree_containers(root).len());
        for (view, rows) in [
            ("overview", worktree_overview(root, true, None, LinkMode::Never, usize::MAX, 0..0, &mut BranchCache::default(), idle)),
            ("processes", crate::processes::process_overview(root, 200)),
            ("history", history::Cache::default().collect(root, &history::Request::default(), usize::MAX)),
            ("scopes", history::Cache::default().collect(root, &scopes, usize::MAX)),
        ] {
            for row in rows { println!("{view}| {}", row.full_text()); }
        }
    }

    #[cfg(unix)]
    #[test]
    fn old_missing_or_refusing_git_is_never_silent() {
        use std::{fs, os::unix::fs::PermissionsExt};
        if let Some(root) = std::env::var_os("STATUS_TEST_ROOT") {
            return print_registry_views(Path::new(&root));
        }
        let base = fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("status-old-git-{}", std::process::id()));
        let (root, bin, log) = (base.join("repo"), base.join("bin"), base.join("log"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&bin).unwrap();
        git_command(&root, &["init", "-q", "-b", "main"]).unwrap();
        git_command(&root, &["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-q", "--allow-empty", "-m", "fixture"]).unwrap();
        git_command(&root, &["worktree", "add", "-qb", "feature", "trees/linked"]).unwrap();
        // Git before 2.36 rejects only `-z`; STATUS_TEST_REJECT widens that to the whole command.
        fs::write(bin.join("git"), "#!/bin/sh\nif [ \"$STATUS_TEST_REJECT\" = transient ] && ! [ -e \"$STATUS_TEST_LOG\" ]; then echo transient > \"$STATUS_TEST_LOG\"; exit 1; fi\nprintf '%s\\n' \"$*\" >> \"$STATUS_TEST_LOG\"\ncase \"$*\" in *\"$STATUS_TEST_REJECT\"*) printf 'hint: x\\nfatal: \\033]0;title\\007refused\\n' >&2; exit 129;; esac\nPATH=\"$STATUS_TEST_PATH\" exec git \"$@\"\n").unwrap();
        fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
        let real = std::env::var_os("PATH").unwrap();
        let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(&real))).unwrap();
        let run = |reject: &str| {
            let _ = fs::remove_file(&log);
            let text = rerun_test("git_process::tests::old_missing_or_refusing_git_is_never_silent", &[
                ("PATH", &path), ("STATUS_TEST_PATH", &real), ("STATUS_TEST_ROOT", root.as_os_str()),
                ("STATUS_TEST_LOG", log.as_os_str()), ("STATUS_TEST_REJECT", reject.as_ref()),
            ]);
            (text, fs::read_to_string(&log).unwrap())
        };
        let (text, calls) = run("worktree list --porcelain -z");
        assert!(text.contains("containers 1"), "{text}");
        for (view, expected) in [("overview| ", "feature"), ("overview| ", "2 worktrees"), ("history| ", "linked"), ("scopes| ", "trees/linked @ ")] {
            assert!(text.lines().any(|line| line.starts_with(view) && line.contains(expected)), "{view}{expected}: {text}");
        }
        assert!(!text.contains("WORKTREES · unavailable"), "{text}");
        assert_eq!(calls.lines().filter(|call| call.ends_with("--porcelain -z")).count(), 1, "the outcome is remembered: {calls}");
        // The first matching call alone fails, and not as a usage error: Git still has `-z`.
        let (text, calls) = run("transient");
        assert!(text.contains("containers 0") && text.contains("overview| 2 worktrees"), "{text}");
        assert_eq!(calls.lines().filter(|call| call.ends_with("worktree list --porcelain")).count(), 0, "{calls}");
        let (text, _) = run("worktree list");
        for view in ["overview", "processes", "history", "scopes"] {
            assert!(text.contains(&format!("{view}| WORKTREES · unavailable")), "{view}: {text}");
        }
        // Missing Git and a refused repository say so instead of looking like a plain folder.
        let (text, calls) = run("");
        assert_eq!(calls.lines().filter(|call| call.contains("--is-inside-work-tree")).count(), 1, "every view shares one answer: {calls}");
        for view in ["overview", "processes", "history", "scopes"] {
            assert!(text.contains(&format!("{view}| GIT · unavailable: fatal: \\u{{1b}}]0;title\\u{{7}}refused")), "{view}: {text}");
        }
        assert!(!text.contains("]0;title\u{7}"), "Git's message cannot reach the terminal raw");
        fs::remove_file(bin.join("git")).unwrap();
        let text = rerun_test("git_process::tests::old_missing_or_refusing_git_is_never_silent",
            &[("PATH", bin.as_os_str()), ("STATUS_TEST_ROOT", root.as_os_str())]);
        for view in ["overview", "history", "scopes"] {
            assert!(text.contains(&format!("{view}| GIT · git not found on PATH")), "{view}: {text}");
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_developer_git_matches_xcrun() {
        use std::os::unix::ffi::OsStrExt;
        let Some(native) = selected_developer_git() else { return };
        let output = Command::new("/usr/bin/xcrun").args(["--find", "git"]).output().unwrap();
        assert_eq!(native.as_os_str().as_bytes(), output.stdout.strip_suffix(b"\n").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn cancellable_git_command_drains_large_stdout() {
        let root = std::env::current_dir().unwrap();
        let alias = "alias.status-large-output=!dd if=/dev/zero bs=1048576 count=4 2>/dev/null";
        let cancel = Arc::new(AtomicBool::new(false));

        let output = with_git_cancellation(cancel, || {
            git_command(&root, &["-c", alias, "status-large-output"])
        })
        .expect("command should succeed");

        assert_eq!(output.len(), 4 * 1024 * 1024);
        let bounded = git_command_bounded(&root, &["-c", alias, "status-large-output"], 1024).unwrap();
        assert_eq!(bounded.len(), 1025, "one extra byte signals truncation without retaining the full output");
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_stops_a_git_alias_process_group() {
        // Plain mode: children share our process group, so a terminal Ctrl-C reaches them.
        unsafe extern "C" {
            fn getpgrp() -> i32;
        }
        let root = std::env::current_dir().unwrap();
        let alias = "alias.status-process-group=!ps -o pgid= -p $$";
        let group = with_git_cancellation(Arc::new(AtomicBool::new(false)), || {
            git_command(&root, &["-c", alias, "status-process-group"])
        }).unwrap();
        assert_eq!(String::from_utf8_lossy(&group).trim(), unsafe { getpgrp() }.to_string());
        // Live mode: each child leads its own group so cancellation can kill the whole tree.
        mark_live();
        let marker = std::env::temp_dir().join(format!(
            "status-git-cancellation-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&marker);
        let quoted_marker = format!(
            "'{}'",
            marker.to_string_lossy().replace('\'', "'\"'\"'")
        );
        let alias = format!(
            "alias.status-cancellation-test=!sleep 30 & child=$!; printf '%s\\n' \"$child\" > {quoted_marker}; wait \"$child\""
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let request = Arc::clone(&cancel);
        let marker_for_setter = marker.clone();
        let setter = thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                if let Ok(contents) = std::fs::read_to_string(&marker_for_setter) {
                    if let Ok(process) = contents.trim().parse::<i32>() {
                        request.store(true, Ordering::Relaxed);
                        return Some(process);
                    }
                }
                if std::time::Instant::now() >= deadline {
                    request.store(true, Ordering::Relaxed);
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
        let root = std::env::current_dir().unwrap();
        let started = std::time::Instant::now();

        let output = with_git_cancellation(cancel, || {
            git_command(&root, &["-c", &alias, "status-cancellation-test"])
        });

        let process = setter
            .join()
            .unwrap()
            .expect("Git alias should launch its child process");
        let _ = std::fs::remove_file(marker);
        assert!(output.is_none());
        assert!(started.elapsed() < Duration::from_secs(2));

        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while process_is_running(process) && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if process_is_running(process) {
            kill_process(process);
            panic!("Git alias child survived cancellation");
        }
    }

    #[cfg(unix)]
    fn process_is_running(process: i32) -> bool {
        Command::new("ps")
            .args(["-o", "stat=", "-p", &process.to_string()])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| output.stdout.into_iter().find(|byte| !byte.is_ascii_whitespace()))
            .map_or(false, |state| state != b'Z')
    }

    #[cfg(unix)]
    fn kill_process(process: i32) {
        unsafe extern "C" {
            fn kill(process: i32, signal: i32) -> i32;
        }
        let _ = unsafe { kill(process, 9) };
    }
}
