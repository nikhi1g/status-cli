//! Shared data types: filesystem entries, rendered rows, Git state, and display modes.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs,
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::git::checkout_boundary;
use crate::git_process::git_cancelled;
use crate::install_signal_handlers;
use crate::text::{DIRECTORY_COLOR, FILE_COLOR, IGNORED_DIRECTORY_COLOR, IGNORED_FILE_COLOR, append_clipped, terminal_width};
use crate::tree::{entry_from_dir_entry, human_disk_size, is_ignored_dir, is_text_file, line_count};

pub(crate) struct Entry {
    pub(crate) path: PathBuf,
    pub(crate) modified: SystemTime,
    pub(crate) size: u64,
    pub(crate) allocated_size: u64,
    pub(crate) is_dir: bool,
    /// Regular file: only these are opened for line counts (a FIFO would block the scan).
    pub(crate) is_file: bool,
}

#[derive(PartialEq, Eq)]
pub(crate) struct TreeLine {
    pub(crate) display: String,
    pub(crate) full: Option<String>,
    pub(crate) full_width: usize,
    pub(crate) diff: Option<DiffCell>,
    pub(crate) history: Option<crate::history::Action>,
    pub(crate) checkout: Option<PathBuf>,
    pub(crate) checkout_continuation: bool,
    pub(crate) worktree_identity: Option<Box<WorktreeIdentity>>,
    pub(crate) history_hit: Option<(usize, usize)>,
    pub(crate) navigation: Option<Box<[(crate::runtime::View, usize, usize)]>>,
    pub(crate) git_occupied: bool,
    /// End of the fitted tree label/details, before right-aligned line-count padding.
    pub(crate) tree_end: Option<usize>,
    pub(crate) repository_panel: Option<std::sync::Arc<RepositoryPanel>>,
    /// The filesystem entry a tree row shows; the live file selector opens it.
    pub(crate) path: Option<PathBuf>,
}

impl TreeLine {
    pub(crate) fn full_text(&self) -> &str {
        self.full.as_deref().unwrap_or(&self.display)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RepositoryPanel {
    pub(crate) width: usize,
    pub(crate) columns: usize,
    pub(crate) worktrees: Vec<String>,
    pub(crate) worktree_ends: Vec<usize>,
    pub(crate) worktree_identities: Vec<Option<WorktreeIdentity>>,
    pub(crate) branches: Vec<String>,
    /// Recent activity filling free panel rows below the branches; clicking opens `view`.
    pub(crate) sections: Vec<PanelSection>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PanelSection {
    pub(crate) view: Option<crate::runtime::View>,
    pub(crate) lines: Vec<String>,
    /// What Enter inspects on each line (`None` opens `view`).
    pub(crate) actions: Vec<Option<crate::history::Action>>,
}

/// Byte boundaries of the identity only, excluding Git columns. Updated on occupancy
/// events, never during painting; the complete link targets remain untouched.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct WorktreeIdentity {
    pub(crate) path: PathBuf,
    pub(crate) end: usize,
    pub(crate) full_end: Option<usize>,
    pub(crate) marker: Option<char>,
    pub(crate) current: bool,
    pub(crate) occupied: bool,
}

impl WorktreeIdentity {
    fn update(&mut self, display: &mut String, full: Option<&mut String>, occupied: bool) {
        if occupied == self.occupied { return; }
        if let Some(end) = self.update_text(display, self.end, occupied) { self.end = end; }
        if let Some((text, end)) = full.zip(self.full_end) {
            if let Some(end) = self.update_text(text, end, occupied) { self.full_end = Some(end); }
        }
        self.occupied = occupied;
    }

    fn update_text(&self, text: &mut String, mut end: usize, occupied: bool) -> Option<usize> {
        use crate::text::{colors_enabled, terminal_color, terminal_escape_end, OCCUPIED_CHECKOUT_COLOR, RESET};
        if end == 0 || end > text.len() { return None; }
        let colored = colors_enabled() && !self.current;
        let color = terminal_color(OCCUPIED_CHECKOUT_COLOR);
        if self.occupied && colored {
            text.replace_range(end - RESET.len()..end, "");
            text.replace_range(..color.len(), "");
            end -= RESET.len() + color.len();
        }
        if let Some(marker) = self.marker {
            let mut start = 0;
            while start < end && text.as_bytes()[start] == 0x1b {
                start = terminal_escape_end(text.as_bytes(), start);
            }
            if start < end {
                let old = text[start..].chars().next().unwrap();
                let new = if occupied { if self.current { '◆' } else { '●' } } else { marker };
                text.replace_range(start..start + old.len_utf8(), new.encode_utf8(&mut [0; 4]));
                end = end - old.len_utf8() + new.len_utf8();
            }
        }
        if occupied && colored {
            text.insert_str(end, RESET);
            text.insert_str(0, &color);
            end += RESET.len() + color.len();
        }
        Some(end)
    }
}

pub(crate) fn apply_occupancy(rows: &mut [TreeLine], occupied: &HashSet<PathBuf>) {
    for row in rows {
        if let Some(identity) = &mut row.worktree_identity {
            identity.update(&mut row.display, row.full.as_mut(), occupied.contains(&identity.path));
        }
        if let Some(panel) = &mut row.repository_panel {
            let panel = std::sync::Arc::make_mut(panel);
            for (text, identity) in panel.worktrees.iter_mut().zip(&mut panel.worktree_identities) {
                if let Some(identity) = identity {
                    identity.update(text, None, occupied.contains(&identity.path));
                }
            }
        }
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct DiffCell {
    pub(crate) path: PathBuf,
    pub(crate) fitted: (usize, usize),
    pub(crate) full: (usize, usize),
}

pub(crate) struct CachedMetrics {
    pub(crate) modified: SystemTime,
    pub(crate) size: u64,
    pub(crate) is_dir: bool,
    pub(crate) complete: bool,
    pub(crate) seen: bool,
    pub(crate) lines: String,
    pub(crate) lines_value: usize,
    pub(crate) disk: String,
    pub(crate) disk_value: u64,
}

/// Disk cell of a directory whose entries could not be read: no totals are invented, and every
/// ancestor that would have included it is a lower bound.
pub(crate) const UNREADABLE: &str = "unreadable";

pub(crate) struct MetricsCache {
    pub(crate) values: HashMap<PathBuf, CachedMetrics>,
    pub(crate) full_scan: bool,
    pub(crate) tree_truncated: bool,
    /// Files listed by the latest tree scan, for the live recently-changed panel.
    pub(crate) recent_files: Vec<(SystemTime, PathBuf)>,
    remaining_entries: usize,
    remaining_bytes: u64,
}

impl Default for MetricsCache {
    fn default() -> Self {
        Self {
            values: HashMap::new(),
            full_scan: false,
            remaining_entries: 256,
            tree_truncated: false,
            recent_files: Vec::new(),
            remaining_bytes: 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GitState {
    Clean,
    Modified,
    Staged,
    Both,
    Untracked,
    Deleted,
    Renamed,
    Conflict,
    Subtree,
}

#[derive(Default)]
pub(crate) struct GitCounts {
    pub(crate) staged: usize,
    pub(crate) modified: usize,
    pub(crate) untracked: usize,
    pub(crate) deleted: usize,
    pub(crate) renamed: usize,
    pub(crate) conflicts: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GitDelta {
    pub(crate) added: usize,
    pub(crate) deleted: usize,
    pub(crate) binary: bool,
}

pub(crate) struct GitSnapshot {
    pub(crate) root: PathBuf,
    pub(crate) branch: String,
    pub(crate) head: Option<String>,
    pub(crate) worktree: bool,
    pub(crate) ahead: usize,
    pub(crate) behind: usize,
    pub(crate) states: HashMap<PathBuf, GitState>,
    /// Untracked paths matching an ignore rule; descendants inherit it.
    pub(crate) ignored: HashSet<PathBuf>,
    pub(crate) changes: HashMap<PathBuf, GitDelta>,
    pub(crate) file_changes: HashMap<PathBuf, GitDelta>,
    pub(crate) diff_available: bool,
    pub(crate) counts: GitCounts,
    pub(crate) worktree_containers: HashMap<PathBuf, usize>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SortMode {
    Git,
    Lines,
    Disk,
    Name,
    Modified,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkMode {
    Osc8,
    Semantic,
    Never,
}

impl LinkMode {
    /// The mode in effect: `--links` as given, else the configured default, which is no links
    /// where a terminal would misprint them or (OSC 8) where no terminal reads the output.
    pub(crate) fn resolve(flag: Option<Self>, configured: Option<Self>, term: Option<&OsStr>, terminal: bool) -> Self {
        if let Some(mode) = flag { return mode; }
        let mode = configured.unwrap_or(Self::Osc8);
        // The Linux console can print an OSC payload as text.
        let unsupported = term.is_some_and(|term| term == "dumb" || term == "linux");
        if unsupported || (mode == Self::Osc8 && !terminal) { Self::Never } else { mode }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Osc8 => "osc8",
            Self::Semantic => "semantic",
            Self::Never => "never",
        }
    }

    pub(crate) fn from_str(value: &str) -> Option<Self> {
        match value {
            "osc8" => Some(Self::Osc8),
            "semantic" => Some(Self::Semantic),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

impl MetricsCache {
    pub(crate) fn begin_scan(&mut self) {
        self.remaining_entries = 256;
        self.remaining_bytes = 1024 * 1024;
        self.tree_truncated = false;
        self.recent_files.clear();
        // A descendant edit does not change its ancestors' directory metadata.
        self.values.retain(|_, cached| {
            let keep = !cached.is_dir && cached.complete && cached.seen;
            cached.seen = false;
            keep
        });
    }

    pub(crate) fn metrics_for(&mut self, entry: &Entry) -> &CachedMetrics {
        let refresh = self.values.get(&entry.path).map_or(true, |cached| {
            cached.modified != entry.modified || cached.size != entry.size
                || cached.is_dir != entry.is_dir
        });
        if refresh {
            let mut complete = true;
            let mut disk_value = entry.allocated_size;
            let (lines_value, lines, disk) = if entry.is_dir {
                let excluded = (!self.full_scan && entry.path.file_name().and_then(|name| name.to_str())
                    .is_some_and(is_ignored_dir)) || checkout_boundary(&entry.path);
                let mut sum = 0usize;
                let mut unreadable = false;
                if excluded {
                    complete = false;
                    disk_value = 0;
                } else if !self.full_scan && self.remaining_entries == 0 {
                    complete = false;
                } else {
                    match fs::read_dir(&entry.path) {
                        Ok(children) => for child in children {
                            if git_cancelled() { complete = false; break; }
                            if !self.full_scan {
                                if self.remaining_entries == 0 { complete = false; break; }
                                self.remaining_entries -= 1;
                            }
                            let child = match child {
                                Ok(child) => child,
                                Err(_) => { complete = false; continue; }
                            };
                            if child.file_name().to_string_lossy().starts_with('.') {
                                continue;
                            }
                            let Some(child) = entry_from_dir_entry(child) else {
                                complete = false;
                                continue;
                            };
                            let metrics = self.metrics_for(&child);
                            sum = sum.saturating_add(metrics.lines_value);
                            disk_value = disk_value.saturating_add(metrics.disk_value);
                            complete &= metrics.complete;
                        },
                        Err(_) => {
                            complete = false;
                            unreadable = true;
                        }
                    }
                }
                let qualifier = if complete { "" } else { "≥" };
                let lines = if excluded || unreadable { "-".to_owned() } else { format!("{qualifier}{sum}") };
                let disk = if excluded { "not scanned".to_owned() }
                    else if unreadable { UNREADABLE.to_owned() }
                    else { format!("{qualifier}{}", human_disk_size(disk_value)) };
                (sum, lines, disk)
            } else {
                let text = entry.is_file && is_text_file(&entry.path, entry.size);
                let deferred = text && !self.full_scan && entry.size > self.remaining_bytes;
                let lines = if deferred || !text { "-".to_owned() } else {
                    if text && !self.full_scan {
                        self.remaining_bytes = self.remaining_bytes.saturating_sub(entry.size);
                    }
                    line_count(&entry.path, entry.size)
                };
                complete = !deferred && (lines != "-" || !text);
                let value = lines.parse().unwrap_or_default();
                (value, lines, String::new())
            };
            self.values.insert(
                entry.path.clone(),
                CachedMetrics {
                    modified: entry.modified,
                    size: entry.size,
                    is_dir: entry.is_dir,
                    complete,
                    seen: true,
                    lines,
                    lines_value,
                    disk,
                    disk_value,
                },
            );
        }
        let cached = self.values.get_mut(&entry.path).expect("metrics inserted");
        cached.seen = true;
        cached
    }
}

impl Default for SortMode {
    fn default() -> Self {
        Self::Git
    }
}

impl SortMode {
    pub(crate) fn next(self) -> Self {
        match self {
            Self::Git => Self::Lines,
            Self::Lines => Self::Disk,
            Self::Disk => Self::Git,
            Self::Name => Self::Lines,
            Self::Modified => Self::Lines,
        }
    }

    pub(crate) fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "git" | "g" => Some(Self::Git),
            "lines" | "line" | "l" | "liens" => Some(Self::Lines),
            "disk" | "size" | "d" | "bytes" | "b" => Some(Self::Disk),
            "name" | "alpha" | "n" => Some(Self::Name),
            "modified" | "time" | "date" | "m" | "t" => Some(Self::Modified),
            _ => None,
        }
    }
}

#[cfg(target_os = "linux")]
type Flag = u32;
#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy)]
struct Termios { iflag: Flag, oflag: Flag, cflag: Flag, lflag: Flag, line: u8, cc: [u8; 32], ispeed: u32, ospeed: u32 }
#[cfg(target_os = "linux")]
const TERMIOS: (Flag, Flag, usize, usize) = (0o2 | 0o10 | 0o100000, 0o2000, 6, 5); // ICANON|ECHO|IEXTEN, IXON, VMIN, VTIME
#[cfg(not(target_os = "linux"))]
type Flag = u64;
#[cfg(not(target_os = "linux"))]
#[repr(C)]
#[derive(Clone, Copy)]
struct Termios { iflag: Flag, oflag: Flag, cflag: Flag, lflag: Flag, cc: [u8; 20], ispeed: u64, ospeed: u64 }
#[cfg(not(target_os = "linux"))]
const TERMIOS: (Flag, Flag, usize, usize) = (0x100 | 0x8 | 0x400, 0x200, 16, 17);

unsafe extern "C" {
    fn tcgetattr(fd: i32, termios: *mut Termios) -> i32;
    fn tcsetattr(fd: i32, action: i32, termios: *const Termios) -> i32;
}

/// Live-mode terminal state. Saves the caller's exact termios once and restores exactly that on
/// suspend and drop (never `stty sane`); all writes tolerate a terminal that has already hung up.
pub(crate) struct TerminalGuard {
    saved: Option<Termios>,
    active: bool,
}

fn write_terminal(bytes: &[u8]) {
    let mut stdout = io::stdout().lock();
    let _ = io::Write::write_all(&mut stdout, bytes);
    let _ = io::Write::flush(&mut stdout);
}

impl TerminalGuard {
    pub(crate) fn enter() -> Self {
        let mut saved = std::mem::MaybeUninit::<Termios>::uninit();
        let saved = (unsafe { tcgetattr(0, saved.as_mut_ptr()) } == 0).then(|| unsafe { saved.assume_init() });
        install_signal_handlers();
        let mut guard = Self { saved, active: false };
        guard.resume();
        guard
    }

    /// (Re-)enters the alternate screen and non-canonical input: blocking reads of at least one
    /// byte, so EOF is unambiguous (hangup) and idle input costs no wakeups.
    pub(crate) fn resume(&mut self) {
        // SIGCONT after our own stop finds the screen entered already: only one push per pop.
        if !self.active { write_terminal(b"\x1b[22;0t\x1b[?1049h"); }
        // The modes are set again in any case: after a SIGSTOP the shell may have reset them.
        write_terminal(b"\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?25h\x1b[0m");
        if let Some(mut raw) = self.saved {
            // Without IEXTEN and IXON the driver swallows no Ctrl-O/V/S, and Ctrl-S cannot freeze
            // painting; ISIG stays, so Ctrl-C and Ctrl-Z still signal.
            let (local, ixon, vmin, vtime) = TERMIOS;
            raw.lflag &= !local;
            raw.iflag &= !ixon;
            raw.cc[vmin] = 1;
            raw.cc[vtime] = 0;
            unsafe { tcsetattr(0, 0, &raw) };
        }
        self.active = true;
    }

    pub(crate) fn suspend(&mut self) {
        if self.active {
            if let Some(saved) = self.saved.as_ref() {
                unsafe { tcsetattr(0, 0, saved) };
            }
            write_terminal(b"\x1b[?1003l\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[?1049l\x1b[?25h\x1b[?2026l\x1b[0m\x1b[23;0t");
            self.active = false;
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.suspend();
    }
}

pub(crate) fn overview_row(text: String, columns: Option<usize>) -> TreeLine {
    let full_width = terminal_width(&text);
    let mut display = String::new();
    append_clipped(&mut display, &text, columns.unwrap_or(usize::MAX));
    let full = (display != text).then_some(text);
    let git_occupied = !display.is_empty();
    TreeLine { display, full, full_width, diff: None, history: None, checkout: None, checkout_continuation: false, worktree_identity: None, history_hit: None, navigation: None, git_occupied, tree_end: None, repository_panel: None, path: None }
}

impl GitSnapshot {
    pub(crate) fn state_for(&self, path: &Path) -> GitState {
        let Ok(path) = path.strip_prefix(&self.root) else {
            return GitState::Clean;
        };
        self.states.get(path).copied().unwrap_or(GitState::Clean)
    }
    pub(crate) fn is_ignored(&self, path: &Path) -> bool {
        path.strip_prefix(&self.root).is_ok_and(|path| path.ancestors().any(|path| self.ignored.contains(path)))
    }
    pub(crate) fn change_for(&self, path: &Path) -> usize {
        let Ok(path) = path.strip_prefix(&self.root) else {
            return 0;
        };
        self.changes.get(path).map_or(0, |delta| {
            delta.added.saturating_add(delta.deleted).max(1)
        })
    }

    pub(crate) fn delta_for(&self, path: &Path) -> Option<GitDelta> {
        let path = path.strip_prefix(&self.root).ok()?;
        self.diff_available.then(|| self.changes.get(path).copied().unwrap_or_default())
    }
}

pub(crate) fn entry_color(entry: &Entry, ignored: bool) -> &'static str {
    match (entry.is_dir, ignored) {
        (true, false) => DIRECTORY_COLOR,
        (false, false) => FILE_COLOR,
        (true, true) => IGNORED_DIRECTORY_COLOR,
        (false, true) => IGNORED_FILE_COLOR,
    }
}

#[cfg(test)]
mod occupancy_tests {
    use super::*;
    use crate::text::{colors_enabled, paint, terminal_color, ACTIVE_CHECKOUT_COLOR, OCCUPIED_CHECKOUT_COLOR};
    use crate::tree::render_link;

    #[test]
    fn occupancy_styles_only_identities_and_restores_links_and_markers_exactly() {
        let path = PathBuf::from("/tmp/界 spaced'checkout");
        for (marker, current) in [(' ', false), ('•', false), ('›', true)] {
            for continuation in [false, true] {
                let label = if continuation { "    continued branch".into() } else { format!("{marker} 界 checkout") };
                let mut identity = render_link(LinkMode::Osc8, &path, &label, true);
                if current { identity = paint(&identity, ACTIVE_CHECKOUT_COLOR); }
                let end = identity.len();
                let suffix = format!("  ↑0 ↓0  {}", paint("+2 -1", crate::text::DIFF_HEADER_COLOR));
                let original = format!("{identity}{suffix}");
                let mut row = overview_row(original.clone(), None);
                row.full = Some(original.clone());
                row.worktree_identity = Some(Box::new(WorktreeIdentity {
                    path: path.clone(), end, full_end: Some(end),
                    marker: (!continuation).then_some(marker), current, occupied: false,
                }));
                let width = terminal_width(&original);
                let occupied = HashSet::from([path.clone()]);
                apply_occupancy(std::slice::from_mut(&mut row), &occupied);
                assert_eq!(terminal_width(&row.display), width);
                assert!(row.display.ends_with(&suffix), "Git column styles stay untouched");
                assert!(row.display.contains("file:///tmp/%E7%95%8C%20spaced%27checkout"));
                assert_eq!(row.full.as_deref(), Some(row.display.as_str()));
                assert_eq!(row.display.contains(&*terminal_color(OCCUPIED_CHECKOUT_COLOR)), colors_enabled() && !current);
                if !continuation { assert!(row.display.contains(if current { '◆' } else { '●' })); }
                let styled = row.display.clone();
                apply_occupancy(std::slice::from_mut(&mut row), &occupied);
                assert_eq!(row.display, styled, "unchanged occupancy must not stack styles");
                apply_occupancy(std::slice::from_mut(&mut row), &HashSet::new());
                assert_eq!(row.display, original);
                assert_eq!(row.full.as_deref(), Some(original.as_str()));
                assert_eq!(row.worktree_identity.unwrap().end, end);
            }
        }
    }
}
