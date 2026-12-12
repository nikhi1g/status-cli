//! Live mode must exit — not spin — when its terminal goes away, and must refuse to run blind.
use std::{
    fs::File,
    io::Read,
    os::fd::{AsRawFd, FromRawFd},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

#[cfg_attr(target_os = "linux", link(name = "util"))]
unsafe extern "C" {
    fn openpty(master: *mut i32, slave: *mut i32, name: *mut i8, termios: *const u8, size: *const u16) -> i32;
    fn fcntl(fd: i32, command: i32, ...) -> i32;
}

/// For anything that includes launching the binary: macOS checks a newly built one before its first
/// instruction runs, which took up to 9.5 s on a loaded machine.
const LAUNCH_LIMIT: Duration = Duration::from_secs(60);

fn exit_within(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let start = Instant::now();
    while start.elapsed() < limit {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

#[test]
fn live_mode_exits_when_its_terminal_hangs_up_after_its_directory_is_deleted() {
    // The field incident: a `status -l` whose directory had been deleted and whose terminal had
    // hung up spun at ~100% CPU for days, re-reading EOF from stdin.
    let root = std::env::temp_dir().join(format!("status-hangup-{}", std::process::id()));
    std::fs::create_dir_all(root.join("nested")).unwrap();
    let (mut master, mut slave) = (-1, -1);
    let size: [u16; 4] = [24, 80, 0, 0];
    assert_eq!(unsafe { openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), size.as_ptr()) }, 0);
    // F_SETFD FD_CLOEXEC: the child must not inherit the master, or closing ours is no hangup.
    assert_eq!(unsafe { fcntl(master, 2, 1) }, 0);
    let mut master = unsafe { File::from_raw_fd(master) };
    let slave = unsafe { File::from_raw_fd(slave) };
    let mut child = Command::new(env!("CARGO_BIN_EXE_status"))
        .arg("-l")
        .current_dir(&root)
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave)
        .spawn()
        .unwrap();
    #[cfg(target_os = "linux")]
    const O_NONBLOCK: i32 = 0o4000;
    #[cfg(not(target_os = "linux"))]
    const O_NONBLOCK: i32 = 4;
    assert_eq!(unsafe { fcntl(master.as_raw_fd(), 4, O_NONBLOCK) }, 0); // F_SETFL
    // Wait until the view has settled: an idle live view paints nothing more, which is exactly
    // when the old reader loop had no failed write to stop it.
    let (mut seen, mut chunk, started, mut quiet) = (Vec::new(), [0u8; 4096], Instant::now(), Instant::now());
    loop {
        match master.read(&mut chunk) {
            Ok(0) => panic!("terminal closed early"),
            Ok(count) => {
                seen.extend_from_slice(&chunk[..count]);
                quiet = Instant::now();
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if seen.windows(8).any(|window| window == b"\x1b[?1049h") && quiet.elapsed() > Duration::from_millis(1500) {
                    break;
                }
                assert!(started.elapsed() < LAUNCH_LIMIT, "live view never settled: {}", String::from_utf8_lossy(&seen));
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => panic!("reading the terminal failed: {error}"),
        }
    }
    std::fs::remove_dir_all(&root).unwrap();
    std::thread::sleep(Duration::from_millis(1500)); // scans of the vanished root fail silently
    drop(master);
    assert!(exit_within(&mut child, Duration::from_secs(5)).is_some(), "live mode kept running after its terminal hung up");
}

#[test]
fn live_mode_refuses_without_a_terminal() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_status"))
        .arg("-l")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let status = exit_within(&mut child, LAUNCH_LIMIT).expect("live mode spun on a non-terminal stdin");
    assert_eq!(status.code(), Some(2));
}

#[test]
fn unknown_options_are_usage_errors_not_paths() {
    let output = Command::new(env!("CARGO_BIN_EXE_status")).arg("--bogus").output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).starts_with("status: unknown option '--bogus'"));
}
