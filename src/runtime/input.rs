//! Terminal input: raw byte decoding into `Key` events, plus signal-driven quit, resize and
//! job control.

use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc,
    },
    thread,
};

use crate::render::terminal_dimensions;
use crate::runtime::{Event, Key};

/// How long a lone ESC (or a split sequence) waits for its continuation, as the old `VTIME=1`.
const ESCAPE_TIMEOUT_MS: i32 = 100;

/// What woke the input thread.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Wake {
    Bytes(usize),
    /// `ESCAPE_TIMEOUT_MS` passed with no new byte while a partial sequence was pending.
    Timeout,
    Signal(i32),
    /// EOF, EIO, POLLHUP/POLLERR/POLLNVAL: the terminal is gone and will never deliver input.
    Closed,
}

/// Blocks on the terminal (`input`) and the signal self-pipe without any periodic wakeup.
/// `timeout_ms < 0` waits indefinitely.
pub(crate) fn wait_for_input(input: i32, signals: i32, buf: &mut [u8], timeout_ms: i32) -> Wake {
    #[repr(C)]
    struct PollFd { fd: i32, events: i16, revents: i16 }
    const POLLIN: i16 = 0x1;
    const POLLERR: i16 = 0x8;
    const POLLHUP: i16 = 0x10;
    const POLLNVAL: i16 = 0x20;
    #[cfg(target_os = "linux")]
    type Count = std::os::raw::c_ulong;
    #[cfg(not(target_os = "linux"))]
    type Count = u32;
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, count: Count, timeout: i32) -> i32;
        fn read(fd: i32, buffer: *mut u8, length: usize) -> isize;
    }
    loop {
        let mut fds = [PollFd { fd: input, events: POLLIN, revents: 0 }, PollFd { fd: signals, events: POLLIN, revents: 0 }];
        let ready = unsafe { poll(fds.as_mut_ptr(), if signals >= 0 { 2 } else { 1 }, timeout_ms) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted { continue; }
            return Wake::Closed;
        }
        if ready == 0 {
            return Wake::Timeout;
        }
        if fds[1].revents & POLLIN != 0 {
            let mut signal = 0u8;
            if unsafe { read(signals, &mut signal, 1) } == 1 {
                return Wake::Signal(i32::from(signal));
            }
        }
        if fds[0].revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL) != 0 {
            match unsafe { read(input, buf.as_mut_ptr(), buf.len()) } {
                count if count > 0 => return Wake::Bytes(count as usize),
                // With VMIN=1 a zero-length read is EOF, never a timeout.
                0 => return Wake::Closed,
                _ => match io::Error::last_os_error().kind() {
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => continue,
                    _ => return Wake::Closed,
                },
            }
        }
    }
}

/// A wheel report (button bit 64): the low bits are the direction.
fn wheel_key(button: u32) -> Key {
    match button & 3 {
        0 => Key::WheelUp,
        1 => Key::WheelDown,
        2 => Key::Left,
        _ => Key::Right,
    }
}

/// An X10 report (terminals without SGR 1006, such as `screen`): button, column and row, each
/// offset by 32. Like SGR, only wheel, left press and buttonless motion mean anything.
fn x10_mouse_key(report: [u8; 3]) -> Option<Key> {
    let [button, column, row] = report.map(|byte| byte.saturating_sub(32));
    match button {
        button if button & 64 != 0 => Some(wheel_key(u32::from(button))),
        0 | 35 => Some(Key::Mouse { column: usize::from(column), row: usize::from(row), click: button == 0 }),
        _ => None,
    }
}

/// Spawns the stdin reader thread.
///
/// Keeps the raw-byte decoding from the old `spawn_live_input` verbatim
/// (bare-ESC disambiguation via one read timeout, CSI/SS3 sequences, SGR and
/// X10 mouse reports, multi-byte UTF-8 reassembly) but instead of mutating a
/// shared `LiveInput` it sends one `Event::Key(..)` per decoded keystroke.
///
/// The decoder is stateless and knows nothing about prompt mode: every byte
/// maps to a single `Key` unconditionally and `live.rs` decides what it means.
/// Only Ctrl-C and terminal hangup send `Event::Quit` directly; `q` / `Q` arrive as
/// `Key::Text` so they can be typed into the search prompt. Signals arrive through the
/// self-pipe: SIGWINCH becomes `Resize`, SIGTSTP `Suspend`, SIGCONT `Resume`, and the quit
/// signals `Quit`, so the render thread wakes even when nothing else is happening.
///
/// If the receiver is gone (`send` fails) the thread sets `quit` and returns.
pub(crate) fn spawn_input_thread(events: Sender<Event>, quit: Arc<AtomicBool>) {
    let _ = thread::Builder::new().name("status-input".into()).spawn(move || {
        let emit = |event: Event, dead: &mut bool| {
            if !*dead && events.send(event).is_err() {
                quit.store(true, Ordering::Relaxed);
                *dead = true;
            }
        };
        let mut buf = [0u8; 128];
        let mut pending = Vec::with_capacity(256);
        let mut dead = false;
        let signals = crate::signal_pipe();
        while !quit.load(Ordering::Relaxed) {
            let timeout = if pending.is_empty() { -1 } else { ESCAPE_TIMEOUT_MS };
            let count = match wait_for_input(0, signals, &mut buf, timeout) {
                Wake::Bytes(count) => count,
                Wake::Timeout => 0,
                Wake::Signal(signal) => {
                    let event = match signal {
                        crate::SIGWINCH => {
                            let (rows, columns) = terminal_dimensions();
                            Event::Resize(rows, columns)
                        }
                        crate::SIGTSTP => Event::Suspend,
                        crate::SIGCONT => Event::Resume,
                        _ => Event::Quit,
                    };
                    let quitting = matches!(event, Event::Quit);
                    emit(event, &mut dead);
                    if quitting || dead {
                        quit.store(true, Ordering::Relaxed);
                        return;
                    }
                    continue;
                }
                Wake::Closed => {
                    let _ = events.send(Event::Quit);
                    quit.store(true, Ordering::Relaxed);
                    return;
                }
            };
            pending.extend_from_slice(&buf[..count]);

            let bytes = pending.as_slice();
            let mut i = 0;
            while i < bytes.len() {
                if dead {
                    break;
                }
                if bytes[i] == 27 {
                    let rem = &bytes[i..];
                    if rem.len() == 1 {
                        // Wait one terminal read timeout to distinguish ESC from a split sequence.
                        if count != 0 {
                            break;
                        }
                        emit(Event::Key(Key::Escape), &mut dead);
                        i += 1;
                    } else if rem.starts_with(b"\x1b[A") || rem.starts_with(b"\x1bOA") {
                        // Up Arrow
                        emit(Event::Key(Key::Up), &mut dead);
                        i += 3;
                    } else if rem.starts_with(b"\x1b[C") || rem.starts_with(b"\x1bOC") {
                        emit(Event::Key(Key::Right), &mut dead);
                        i += 3;
                    } else if rem.starts_with(b"\x1b[D") || rem.starts_with(b"\x1bOD") {
                        emit(Event::Key(Key::Left), &mut dead);
                        i += 3;
                    } else if rem.starts_with(b"\x1b[B") || rem.starts_with(b"\x1bOB") {
                        // Down Arrow
                        emit(Event::Key(Key::Down), &mut dead);
                        i += 3;
                    } else if rem.starts_with(b"\x1b[5~") || rem.starts_with(b"\x1b[I") {
                        // Page Up
                        emit(Event::Key(Key::PageUp), &mut dead);
                        i += if rem.starts_with(b"\x1b[5~") { 4 } else { 3 };
                    } else if rem.starts_with(b"\x1b[6~") || rem.starts_with(b"\x1b[G") {
                        // Page Down
                        emit(Event::Key(Key::PageDown), &mut dead);
                        i += if rem.starts_with(b"\x1b[6~") { 4 } else { 3 };
                    } else if rem.starts_with(b"\x1b[H")
                        || rem.starts_with(b"\x1b[1~")
                        || rem.starts_with(b"\x1b[7~")
                        || rem.starts_with(b"\x1bOH")
                    {
                        // Home
                        emit(Event::Key(Key::Home), &mut dead);
                        i += if rem.starts_with(b"\x1b[1~") || rem.starts_with(b"\x1b[7~") {
                            4
                        } else {
                            3
                        };
                    } else if rem.starts_with(b"\x1b[F")
                        || rem.starts_with(b"\x1b[4~")
                        || rem.starts_with(b"\x1b[8~")
                        || rem.starts_with(b"\x1bOF")
                    {
                        // End
                        emit(Event::Key(Key::End), &mut dead);
                        i += if rem.starts_with(b"\x1b[4~") || rem.starts_with(b"\x1b[8~") {
                            4
                        } else {
                            3
                        };
                    } else if rem.starts_with(b"\x1b[3~") {
                        emit(Event::Key(Key::Delete), &mut dead);
                        i += 4;
                    } else if rem.starts_with(b"\x1b[<") {
                        // SGR Mouse event: \x1b[<BUTTON;X;YM or \x1b[<BUTTON;X;Ym
                        let rest = &rem[3..];
                        if let Some(m_pos) = rest.iter().position(|&b| b == b'M' || b == b'm') {
                            let seq_len = 3 + m_pos + 1;
                            let payload = &rest[..m_pos];
                            if let Some(semi_pos) = payload.iter().position(|&b| b == b';') {
                                if let Ok(btn_str) = std::str::from_utf8(&payload[..semi_pos]) {
                                    if let Ok(btn) = btn_str.parse::<u32>() {
                                        if (btn & 64) != 0 {
                                            emit(Event::Key(wheel_key(btn)), &mut dead);
                                        } else if rem[seq_len - 1] == b'M' && matches!(btn, 0 | 35) {
                                            let mut coords = payload[semi_pos + 1..].split(|byte| *byte == b';');
                                            if let (Some(x), Some(y)) = (coords.next(), coords.next()) {
                                                if let (Ok(column), Ok(row)) = (
                                                    std::str::from_utf8(x).unwrap_or("").parse::<usize>(),
                                                    std::str::from_utf8(y).unwrap_or("").parse::<usize>(),
                                                ) {
                                                    emit(Event::Key(Key::Mouse { column, row, click: btn == 0 }), &mut dead);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            i += seq_len;
                        } else {
                            break;
                        }
                    } else if rem.starts_with(b"\x1b[M") {
                        if rem.len() < 6 {
                            break;
                        }
                        if let Some(key) = x10_mouse_key([rem[3], rem[4], rem[5]]) {
                            emit(Event::Key(key), &mut dead);
                        }
                        i += 6;
                    } else {
                        // Unrecognized escape sequence - advance past it
                        if let Some(end) = rem[1..].iter().position(|&b| {
                            (b >= b'A' && b <= b'Z') || (b >= b'a' && b <= b'z') || b == b'~'
                        }) {
                            i += 1 + end + 1;
                        } else {
                            break;
                        }
                    }
                } else {
                    let value = bytes[i];
                    if value == 3 {
                        // Ctrl-C
                        let _ = events.send(Event::Quit);
                        quit.store(true, Ordering::Relaxed);
                        return;
                    }
                    if value >= 128 {
                        let length = match value {
                            0xc2..=0xdf => 2,
                            0xe0..=0xef => 3,
                            0xf0..=0xf4 => 4,
                            _ => 1,
                        };
                        if bytes.len() - i < length {
                            break;
                        }
                        if let Ok(text) = std::str::from_utf8(&bytes[i..i + length]) {
                            if !text.chars().any(char::is_control) {
                                emit(Event::Key(Key::Text(text.to_owned())), &mut dead);
                            }
                            i += length;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    match value {
                        b'\r' | b'\n' => {
                            emit(Event::Key(Key::Enter), &mut dead);
                        }
                        8 | 127 => {
                            emit(Event::Key(Key::Backspace), &mut dead);
                        }
                        b'\t' => {
                            emit(Event::Key(Key::Tab), &mut dead);
                        }
                        4 => {
                            emit(Event::Key(Key::CtrlD), &mut dead);
                        }
                        21 => {
                            emit(Event::Key(Key::CtrlU), &mut dead);
                        }
                        23 => {
                            emit(Event::Key(Key::CtrlW), &mut dead);
                        }
                        value if value.is_ascii_graphic() || value == b' ' => {
                            emit(
                                Event::Key(Key::Text(
                                    std::str::from_utf8(&bytes[i..i + 1]).unwrap().to_owned(),
                                )),
                                &mut dead,
                            );
                        }
                        _ => {}
                    }
                    i += 1;
                }
            }
            if dead {
                return;
            }
            if count == 0 {
                // The continuation never came: a split sequence left after the timeout is noise.
                pending.clear();
            } else {
                pending.drain(..i);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x10_mouse_motion_and_drags_are_not_wheel_or_arrow_keys() {
        let report = |button: u8| x10_mouse_key([button + 32, 10 + 32, 5 + 32]);
        assert_eq!(report(35), Some(Key::Mouse { column: 10, row: 5, click: false }), "motion");
        assert_eq!(report(32), None, "left drag");
        assert_eq!(report(0), Some(Key::Mouse { column: 10, row: 5, click: true }), "left press");
        assert_eq!(report(3), None, "release");
        assert_eq!([report(64), report(65)], [Some(Key::WheelUp), Some(Key::WheelDown)]);
        assert_eq!([report(66), report(67)], [Some(Key::Left), Some(Key::Right)], "horizontal wheel");
    }
}
