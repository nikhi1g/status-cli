//! Presentation: column headers, totals, diff cells, terminal geometry, and live frame painting.

use std::{borrow::Cow, collections::HashMap, fs, path::{Path, PathBuf}};
use std::{env, process::Command};

use crate::model::{GitDelta, GitSnapshot, GitState, SortMode, TreeLine};
use crate::search::{SearchMatches, fuzzy_indices_into, highlight_line_into};
use crate::text::{
    append_clipped, append_window, colors_enabled, paint, terminal_color, terminal_width, DATE_COLOR,
    DIFF_HEADER_COLOR, DIRECTORY_COLOR, DISK_COLOR, FILE_COLOR, GIT_BOTH_COLOR,
    GIT_CONFLICT_COLOR, GIT_DELETED_COLOR, GIT_DIFF_WIDTH, GIT_HEADER_COLOR,
    GIT_MODIFIED_COLOR, GIT_RENAMED_COLOR, GIT_STAGED_COLOR, GIT_STATUS_WIDTH,
    GIT_UNTRACKED_COLOR, LINES_COLOR, MUTED_COLOR,
};

pub(crate) fn git_color(state: GitState) -> &'static str {
    match state {
        GitState::Modified => GIT_MODIFIED_COLOR,
        GitState::Staged => GIT_STAGED_COLOR,
        GitState::Both => GIT_BOTH_COLOR,
        GitState::Untracked => GIT_UNTRACKED_COLOR,
        GitState::Deleted => GIT_DELETED_COLOR,
        GitState::Renamed => GIT_RENAMED_COLOR,
        GitState::Conflict => GIT_CONFLICT_COLOR,
        GitState::Subtree => GIT_MODIFIED_COLOR,
        GitState::Clean => MUTED_COLOR,
    }
}

pub(crate) fn git_marker(state: GitState) -> String {
    let marker = match state {
        GitState::Clean => "clean",
        GitState::Modified => "modified",
        GitState::Staged => "staged",
        GitState::Both => "stg+mod",
        GitState::Untracked => "untracked",
        GitState::Deleted => "deleted",
        GitState::Renamed => "renamed",
        GitState::Conflict => "conflict",
        GitState::Subtree => "changed",
    };
    paint(&format!("{marker:<GIT_STATUS_WIDTH$}"), git_color(state))
}

pub(crate) fn render_git_delta(delta: GitDelta, width: Option<usize>) -> String {
    if delta.binary && delta.added == 0 && delta.deleted == 0 {
        return paint("binary", FILE_COLOR);
    }
    let added = format!("+{}", delta.added);
    let added_width = width.map_or(added.len() + 1, |width| (width / 2).max(added.len() + 1));
    format!(
        "{}{}{}",
        paint(&format!("{added:<added_width$}"), if delta.added == 0 { MUTED_COLOR } else { GIT_STAGED_COLOR }),
        paint(&format!("-{}", delta.deleted), if delta.deleted == 0 { MUTED_COLOR } else { GIT_DELETED_COLOR }),
        if delta.binary { " binary" } else { "" },
    )
}

pub(crate) fn render_top_line(root: &Path, snapshot: Option<&GitSnapshot>) -> String {
    use std::fmt::Write as _;
    let mut line = paint(&location_label(root), DIRECTORY_COLOR);
    let Some(snapshot) = snapshot else {
        return line;
    };
    let _ = write!(line, "  {}", paint(&snapshot.branch, GIT_UNTRACKED_COLOR));
    if snapshot.worktree {
        line.push_str(" (worktree)");
    }
    if snapshot.ahead > 0 {
        let _ = write!(line, "  {} ahead", snapshot.ahead);
    }
    if snapshot.behind > 0 {
        let _ = write!(line, "  {} behind", snapshot.behind);
    }
    line
}

pub(crate) fn render_totals(root: &Path, snapshot: Option<&GitSnapshot>) -> Vec<String> {
    let Some(snapshot) = snapshot else { return Vec::new(); };
    let counts = &snapshot.counts;
    let dirty = counts.staged + counts.modified + counts.deleted + counts.renamed + counts.untracked + counts.conflicts > 0;
    let delta = snapshot.delta_for(root);
    let added = delta.map_or_else(|| if dirty { "unknown".to_owned() } else { "+0".to_owned() },
        |delta| format!("+{}", delta.added));
    let deleted = delta.map_or_else(|| if dirty { "unknown".to_owned() } else { "-0".to_owned() },
        |delta| format!("-{}", delta.deleted));
    let cells = [
        ("ADDED", added, GIT_STAGED_COLOR),
        ("DELETED", deleted, GIT_DELETED_COLOR),
        ("MODIFIED", counts.modified.to_string(), GIT_MODIFIED_COLOR),
        ("STAGED", counts.staged.to_string(), GIT_STAGED_COLOR),
        ("UNTRACKED", counts.untracked.to_string(), GIT_UNTRACKED_COLOR),
        ("CONFLICT", counts.conflicts.to_string(), GIT_CONFLICT_COLOR),
    ];
    let mut headings = String::from("TOTALS  ");
    let mut values = String::from("        ");
    for (index, (label, value, color)) in cells.iter().enumerate() {
        if index > 0 { headings.push_str("  "); values.push_str("  "); }
        let width = label.len().max(value.len());
        headings.push_str(&paint(&format!("{label:>width$}"), DIFF_HEADER_COLOR));
        values.push_str(&paint(&format!("{value:>width$}"), color));
    }
    if delta.is_some_and(|delta| delta.binary) { values.push_str(" · binary changes"); }
    vec![headings, values]
}

pub(crate) fn location_label(root: &Path) -> String {
    let path = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let path = if fs::metadata(root)
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false)
    {
        path
    } else {
        path.parent().unwrap_or(&path).to_path_buf()
    };
    path.to_string_lossy().into_owned()
}

/// Live pane title: the shown absolute path. Control characters are escaped so a path cannot end
/// the OSC sequence.
pub(crate) fn window_title(root: &Path) -> String {
    crate::history::safe(&location_label(root))
}

pub(crate) fn git_columns(columns: Option<usize>) -> (usize, usize) {
    match columns {
        Some(0..=39) => (0, 0),
        Some(40..=69) => (0, 14),
        Some(70..=89) => (GIT_STATUS_WIDTH, 14),
        _ => (GIT_STATUS_WIDTH, GIT_DIFF_WIDTH),
    }
}

pub(crate) fn line_column_width(columns: Option<usize>) -> usize {
    if columns.is_some_and(|columns| columns >= 50) { 10 } else { 0 }
}

pub(crate) fn header(columns: Option<usize>, include_git: bool, sort: SortMode) -> String {
    let mut text = String::new();
    let (status_width, diff_width) = git_columns(columns);
    let lines_width = line_column_width(columns);
    if include_git {
        if status_width > 0 {
            text.push_str(&header_cell("GIT", status_width, GIT_HEADER_COLOR, sort == SortMode::Git));
        }
        if diff_width > 0 {
            text.push_str(&header_cell("DIFF", diff_width, DIFF_HEADER_COLOR, sort == SortMode::Git));
            text.push(' ');
        }
    }
    text.push_str(&header_cell("TREE", 4, DIRECTORY_COLOR, sort == SortMode::Name));
    let sort_label = match sort {
        SortMode::Lines if lines_width == 0 => Some(("lines", LINES_COLOR)),
        SortMode::Disk => Some(("disk", DISK_COLOR)),
        SortMode::Modified => Some(("modified", DATE_COLOR)),
        SortMode::Git | SortMode::Name | SortMode::Lines => None,
    };
    if let Some((label, color)) = sort_label {
        text.push_str("  ");
        text.push_str(&header_cell(&format!("[sort: {label}]"), 0, color, true));
    }
    if let Some(columns) = columns {
        let mut bounded = String::new();
        let used = append_clipped(&mut bounded, &text, columns.saturating_sub(if lines_width > 0 { lines_width + 2 } else { 0 }));
        if lines_width > 0 {
            bounded.push_str(&" ".repeat(columns.saturating_sub(used + 5)));
            bounded.push_str(&header_cell("LINES", 5, LINES_COLOR, sort == SortMode::Lines));
        }
        bounded
    } else {
        text
    }
}

pub(crate) fn header_cell(label: &str, width: usize, color: &str, active: bool) -> String {
    let padding = " ".repeat(width.saturating_sub(terminal_width(label)));
    let label = paint(label, color);
    if active && colors_enabled() {
        format!("\x1b[4m{label}{padding}")
    } else {
        format!("{label}{padding}")
    }
}

// Assign every changed file to its nearest row in the actual viewport, never to both.
pub(crate) fn visible_deltas(rows: &[TreeLine], changes: &HashMap<PathBuf, GitDelta>) -> Vec<GitDelta> {
    let paths: HashMap<&Path, usize> = rows.iter().enumerate().filter_map(|(index, row)| {
        row.diff.as_ref().map(|cell| (cell.path.as_path(), index))
    }).collect();
    let mut deltas = vec![GitDelta::default(); rows.len()];
    if paths.is_empty() { return deltas; }
    for (path, change) in changes {
        for ancestor in path.ancestors() {
            if let Some(&index) = paths.get(ancestor) {
                deltas[index].added = deltas[index].added.saturating_add(change.added);
                deltas[index].deleted = deltas[index].deleted.saturating_add(change.deleted);
                deltas[index].binary |= change.binary;
                break;
            }
        }
    }
    deltas
}

pub(crate) fn row_with_delta<'a>(row: &'a TreeLine, full: bool, delta: GitDelta, buffer: &'a mut String) -> &'a str {
    let text = if full { row.full_text() } else { &row.display };
    let Some(cell) = &row.diff else { return text; };
    let (start, width) = if full { cell.full } else { cell.fitted };
    buffer.clear();
    append_window(buffer, text, 0, start);
    let label = if delta == GitDelta::default() { String::new() } else { render_git_delta(delta, Some(width)) };
    let written = if terminal_width(&label) > width {
        let written = append_clipped(buffer, &label, width.saturating_sub(1));
        buffer.push_str(&paint("…", MUTED_COLOR));
        written + 1
    } else {
        append_clipped(buffer, &label, width)
    };
    buffer.extend(std::iter::repeat_n(' ', width.saturating_sub(written) + 1));
    append_window(buffer, text, start + width + 1, usize::MAX);
    buffer
}

/// Trailing overview summary (worktree/branch counts, key hints) pinned above the command line.
pub(crate) fn live_footer(text: &str) -> bool {
    text.contains("b returns to files")
        || text.contains("worktrees ·")
        || text.contains("worktree ·")
        || (text.starts_with("… ") && text.contains("more "))
}

pub(crate) fn append_live_row(buffer: &mut String, row: usize, columns: usize, text: &str, offset: usize) {
    use std::fmt::Write as _;
    let _ = write!(buffer, "\x1b[{row};1H\x1b[2K");
    append_window(buffer, text, offset, columns);
}

/// A neutral gray-blue, distinct from the slate shown-checkout marker; background only, so cell
/// foregrounds survive.
const SELECTED_ROW_BACKGROUND: &str = "\x1b[48;2;72;78;104m";

/// Opens the selection background, or reverse video under `NO_COLOR`.
fn selection_on(colors: bool) -> Cow<'static, str> {
    if colors { terminal_color(SELECTED_ROW_BACKGROUND) } else { Cow::Borrowed("\x1b[7m") }
}

/// The live file selector: the whole row on the selection background (reverse video under
/// `NO_COLOR`), re-applied after every escape so cell colors keep their meaning without
/// shifting a single column.
fn append_selected_file_row(output: &mut String, line: &str, width: usize, colors: bool) {
    let on = selection_on(colors);
    output.clear();
    output.push_str(&on);
    let mut index = 0;
    while index < line.len() {
        if line.as_bytes()[index] == 0x1b {
            let end = crate::text::terminal_escape_end(line.as_bytes(), index);
            output.push_str(&line[index..end]);
            output.push_str(&on);
            index = end;
        } else {
            let next = line[index..].find('\x1b').map_or(line.len(), |offset| index + offset);
            output.push_str(&line[index..next]);
            index = next;
        }
    }
    let used = terminal_width(line);
    output.extend(std::iter::repeat_n(' ', width.saturating_sub(used)));
    output.push_str("\x1b[0m");
}

fn append_hover_target(output: &mut String, line: &str, range: (usize, usize)) {
    append_styled_range(output, line, range, "\x1b[4m", "\x1b[24m");
}

/// `line` with `on` held across the cells of `range` (re-applied after inner escapes).
fn append_styled_range(output: &mut String, line: &str, range: (usize, usize), on: &str, off: &str) {
    use unicode_width::UnicodeWidthChar;
    let mut index = 0;
    let mut cell = 0;
    let mut underlined = false;
    while index < line.len() {
        if line.as_bytes()[index] == 0x1b {
            let end = crate::text::terminal_escape_end(line.as_bytes(), index);
            output.push_str(&line[index..end]);
            if underlined { output.push_str(on); }
            index = end;
            continue;
        }
        let ch = line[index..].chars().next().unwrap();
        let active = cell >= range.0 && cell < range.1;
        if active != underlined {
            output.push_str(if active { on } else { off });
            underlined = active;
        }
        output.push(ch);
        cell += ch.width().unwrap_or(0);
        index += ch.len_utf8();
    }
    if underlined { output.push_str(off); }
}

/// Cell ranges and labels of the pinned totals: `TOTALS`, then each label widened to its value.
pub(crate) fn totals_cells(totals: &[String]) -> Vec<(usize, usize, String)> {
    let words = |line: &str| {
        let mut plain = String::new();
        let mut index = 0;
        while index < line.len() {
            if line.as_bytes()[index] == 0x1b { index = crate::text::terminal_escape_end(line.as_bytes(), index); continue; }
            let ch = line[index..].chars().next().unwrap();
            plain.push(ch);
            index += ch.len_utf8();
        }
        let chars: Vec<char> = plain.chars().collect();
        let mut words = Vec::new();
        let mut cell = 0;
        while cell < chars.len() {
            if chars[cell] == ' ' { cell += 1; continue; }
            let start = cell;
            while cell < chars.len() && chars[cell] != ' ' { cell += 1; }
            words.push((start, cell, chars[start..cell].iter().collect::<String>()));
        }
        words
    };
    let (Some(headings), Some(values)) = (totals.first(), totals.get(1)) else { return Vec::new(); };
    let values = words(values);
    words(headings).into_iter().enumerate().map(|(index, (start, end, label))| {
        let start = index.checked_sub(1).and_then(|value| values.get(value)).map_or(start, |value| value.0.min(start));
        (start, end, label)
    }).collect()
}

/// Widen repository navigation only with padding that the retained file labels do not need.
/// This runs on the scanner, not while painting; full/horizontal rows stay unmodified.
pub(crate) fn fit_live_tree_width(lines: &mut [TreeLine], columns: usize) -> usize {
    let (status, diff) = git_columns(Some(columns));
    let tree_start = status + diff + 1;
    let lines_width = line_column_width(Some(columns));
    let body_end = columns.saturating_sub(if lines_width > 0 { lines_width + 2 } else { 0 });
    let label_end = lines.iter().filter_map(|row| row.tree_end).max().unwrap_or(tree_start);
    let extra = body_end.saturating_sub(label_end).min((columns / 2).saturating_sub(tree_start));
    if extra > 0 {
        for (index, row) in lines.iter_mut().enumerate() {
            if index > 0 && row.tree_end.is_none() { continue; }
            let mut fitted = String::with_capacity(row.display.len() + extra);
            append_window(&mut fitted, &row.display, 0, tree_start);
            fitted.extend(std::iter::repeat_n(' ', extra));
            append_window(&mut fitted, &row.display, tree_start, body_end.saturating_sub(tree_start + extra));
            append_window(&mut fitted, &row.display, body_end, columns.saturating_sub(body_end));
            row.display = fitted;
            if let Some(end) = &mut row.tree_end { *end += extra; }
            if row.full.is_none() { row.full_width = terminal_width(&row.display); }
        }
    }
    tree_start + extra - 1
}

/// Worktrees occupy a full-width band pinned under the totals, capped to a third of the window.
pub(crate) fn worktree_band(tree_lines: &[TreeLine], rows: usize, columns: usize) -> usize {
    tree_lines.first().and_then(|row| row.repository_panel.as_ref())
        .filter(|panel| panel.columns == columns && columns >= 70)
        .map_or(0, |panel| panel.worktrees.len().min((rows / 3).max(2)))
}

/// The lower-left branch panel only occupies the trailing blank Git/diff region of the viewport.
/// The returned start is relative to its first content row; the tree is never moved.
pub(crate) fn repository_panel_layout(visible: &[TreeLine], height: usize) -> Option<usize> {
    let start = visible.iter().rposition(|row| row.git_occupied).map_or(0, |index| index + 1);
    (height.saturating_sub(start) >= 2).then_some(start)
}

/// Free panel rows relative to the first content row, as (first row, rows, section), where
/// `None` is the branch list. A panel narrower than the window shares the left Git/diff strip
/// with the branches; a full-width panel only uses rows below the tree. Each recent-activity
/// section needs a heading plus one entry and may be cut short; one blank row separates parts.
pub(crate) fn panel_layout(
    panel: &crate::model::RepositoryPanel, visible: &[TreeLine], height: usize,
) -> Vec<(usize, usize, Option<usize>)> {
    let mut parts = Vec::new();
    let mut row = if panel.width < panel.columns {
        let Some(start) = repository_panel_layout(visible, height) else { return parts; };
        let rows = panel.branches.len().min(height - start);
        if rows == 0 { start } else { parts.push((start, rows, None)); start + rows + 1 }
    } else if visible.len() < height { visible.len() + 1 } else { return parts; };
    // Water-fill: equal shares, with rows a short section leaves unused going to the others.
    // Later sections are dropped until every shown one has a heading and an entry.
    let lengths: Vec<_> = panel.sections.iter().map(|section| section.lines.len()).collect();
    let mut shown = lengths.len();
    let shares = loop {
        let mut remaining = height.saturating_sub(row + shown.saturating_sub(1));
        let mut shares = vec![0; shown];
        let mut open: Vec<_> = (0..shown).collect();
        while remaining > 0 && !open.is_empty() {
            let share = (remaining / open.len()).max(1);
            open.retain(|&index| {
                let take = (lengths[index] - shares[index]).min(share).min(remaining);
                shares[index] += take;
                remaining -= take;
                shares[index] < lengths[index]
            });
        }
        if shown == 0 || shares.iter().all(|&rows| rows >= 2) { break shares; }
        shown -= 1;
    };
    for (index, rows) in shares.into_iter().enumerate() {
        parts.push((row, rows, Some(index)));
        row += rows + 1;
    }
    parts
}

/// Recent commits and recently modified files, fitted to the panel width on the scanner.
pub(crate) fn recent_sections(
    root: &Path, commits: &[(String, u64, String)], files: &[(std::time::SystemTime, PathBuf)],
    width: usize, links: crate::model::LinkMode, now: u64,
) -> Vec<crate::model::PanelSection> {
    use crate::model::PanelSection;
    let fit = |text: String| { let mut line = String::new(); append_clipped(&mut line, &text, width); line };
    let mut sections = Vec::new();
    if !commits.is_empty() {
        let mut lines = vec![paint("RECENT COMMITS [h]", DIRECTORY_COLOR)];
        lines.extend(commits.iter().map(|(hash, time, subject)| fit(format!("{} {} {}",
            paint(&format!("{:>4}", compact_age(now.saturating_sub(*time))), MUTED_COLOR),
            paint(hash.get(..7).unwrap_or(hash), DATE_COLOR), crate::history::safe(subject)))));
        let mut actions = vec![None];
        actions.extend(commits.iter().map(|(oid, _, _)| Some(crate::history::Action::Commit { oid: oid.clone(), parent: 0 })));
        sections.push(PanelSection { view: Some(crate::runtime::View::Graph), lines, actions });
    }
    if !files.is_empty() {
        let mut lines = vec![paint("RECENTLY CHANGED", DIRECTORY_COLOR)];
        let mut actions = vec![None];
        for (modified, path) in files {
            actions.push(Some(crate::history::Action::Working { path: path.clone(), untracked: false }));
            let modified = modified.duration_since(std::time::UNIX_EPOCH).map_or(0, |time| time.as_secs());
            let label = crate::history::safe(&path.strip_prefix(root).unwrap_or(path).to_string_lossy());
            let label = crate::text::truncate_label(&label, width.saturating_sub(5));
            lines.push(format!("{} {}", paint(&format!("{:>4}", compact_age(now.saturating_sub(modified))), MUTED_COLOR),
                crate::tree::render_link(links, path, &paint(&label, FILE_COLOR), true)));
        }
        sections.push(PanelSection { view: None, lines, actions });
    }
    sections
}

pub(crate) fn compact_age(seconds: u64) -> String {
    match seconds {
        0..60 => "now".to_owned(),
        60..3_600 => format!("{}m", seconds / 60),
        3_600..86_400 => format!("{}h", seconds / 3_600),
        86_400..604_800 => format!("{}d", seconds / 86_400),
        604_800..31_536_000 => format!("{}w", seconds / 604_800),
        _ => format!("{}y", seconds / 31_536_000),
    }
}

/// Lines of a pinned section that fit in `height`, never splitting a wrapped entry.
pub(crate) fn section_shown(lines: usize, ends: Option<&[usize]>, height: usize) -> usize {
    let overflow = lines > height;
    let capacity = if overflow { height.saturating_sub(1) } else { height };
    if overflow {
        ends.map_or(capacity, |ends| ends.iter().copied().take_while(|&end| end <= capacity).last().unwrap_or(1).min(capacity))
    } else { capacity.min(lines) }
}

/// Line ranges of the worktree entries the band fully shows at `height` rows (line 0 is the heading).
pub(crate) fn band_entries(panel: &crate::model::RepositoryPanel, height: usize) -> Vec<(usize, usize)> {
    let shown = section_shown(panel.worktrees.len(), Some(&panel.worktree_ends), height);
    let starts = std::iter::once(1).chain(panel.worktree_ends.iter().copied());
    starts.zip(panel.worktree_ends.iter().copied()).take_while(|&(_, end)| end <= shown).collect()
}

fn append_repository_section(
    buffer: &mut String, lines: &[String], ends: Option<&[usize]>, start: usize, height: usize, width: usize, more: &str,
    highlight: Option<(usize, usize)>,
) {
    use std::fmt::Write as _;
    if height == 0 { return; }
    let overflow = lines.len() > height;
    let shown = section_shown(lines.len(), ends, height);
    let mut selected = String::new();
    for (index, line) in lines.iter().take(shown).enumerate() {
        let _ = write!(buffer, "\x1b[{};1H", start + index);
        if highlight.is_some_and(|(first, end)| index >= first && index < end) {
            append_selected_file_row(&mut selected, line, width, colors_enabled());
            append_window(buffer, &selected, 0, width);
        } else {
            append_window(buffer, line, 0, width);
        }
    }
    if overflow {
        let _ = write!(buffer, "\x1b[{};1H", start + height - 1);
        append_window(buffer, more, 0, width);
    }
}

pub(crate) fn command_rows(rows: usize, columns: usize, commands: &str, count: usize) -> usize {
    let ruler = 3 * count.max(1).ilog10() as usize + 5;
    if rows >= 3 && terminal_width(commands) > columns.saturating_sub(ruler + 2) { 2 } else { 1 }
}

/// Below this height live mode drops the TOTALS table for a top-line summary.
pub(crate) const TINY_LIVE_ROWS: usize = 16;

/// Shared by painting, paging, clamping, and mouse hit-testing.
pub(crate) fn live_layout(rows: usize, totals: usize, commands: usize, has_footer: bool) -> (usize, usize, usize) {
    let heading = 1 + totals.min(rows.saturating_sub(commands + 1));
    let footer = usize::from(has_footer && rows > heading + commands);
    (heading, footer, rows.saturating_sub(heading + commands + footer))
}

fn command_split(commands: &str, first_width: usize, second_width: usize) -> Option<usize> {
    let total = terminal_width(commands);
    let mut previous = 0;
    let mut prefix_width = 0;
    commands.match_indices('[').skip(1).map(|(index, _)| {
        prefix_width += terminal_width(&commands[previous..index]);
        previous = index;
        let gap = index - commands[..index].trim_end().len();
        (index, prefix_width - gap, total - prefix_width)
    }).filter(|&(_, first, second)| first <= first_width && second <= second_width)
        .min_by_key(|&(_, first, second)| (first_width - first).abs_diff(second_width - second))
        .map(|(index, _, _)| index)
}

fn append_command_rows(buffer: &mut String, rows: usize, columns: usize, last_width: usize, height: usize, commands: &str) {
    use std::fmt::Write as _;
    if height == 1 {
        append_clipped(buffer, commands, last_width);
    } else if let Some(split) = command_split(commands, columns, last_width) {
        append_live_row(buffer, rows - 1, columns, commands[..split].trim_end(), 0);
        let _ = write!(buffer, "\x1b[{rows};1H");
        append_clipped(buffer, &commands[split..], last_width);
    } else {
        // Labels cannot fit in two rows: preserve complete key tokens before descriptive text.
        let prefix = commands.split('[').next().unwrap_or("").trim_end();
        append_live_row(buffer, rows - 1, columns, prefix, 0);
        let mut used = terminal_width(prefix).min(columns);
        let mut bottom = false;
        let _ = write!(buffer, "\x1b[{};{}H", rows - 1, used + 1);
        for (index, _) in commands.match_indices('[') {
            let token = &commands[index..];
            let Some(end) = token.find(']') else { continue; };
            let key = if token.starts_with("[V] Verbose:") {
                token[..token[1..].find('[').map_or(token.len(), |next| next + 1)].trim_end()
            } else { &token[..=end] };
            let width = terminal_width(key) + usize::from(used > 0);
            let available = if bottom { last_width } else { columns };
            if used + width > available {
                if bottom { break; }
                bottom = true;
                used = 0;
                let _ = write!(buffer, "\x1b[{rows};1H");
            }
            if used > 0 { buffer.push(' '); used += 1; }
            let written = append_clipped(buffer, key, (if bottom { last_width } else { columns }).saturating_sub(used));
            used += written;
        }
    }
}

pub(crate) fn draw_live_frame(
    rows: usize,
    columns: usize,
    tree_lines: &[TreeLine],
    offset: usize,
    horizontal_offset: Option<usize>,
    selected: Option<usize>,
    file_selected: Option<usize>,
    focus: Option<crate::runtime::Focus>,
    hovered: Option<(usize, (usize, usize))>,
    commands: &str,
    prompt: Option<&str>,
    prompt_cursor: usize,
    query: &str,
    top_line: &str,
    totals: &[String],
    file_changes: &HashMap<PathBuf, GitDelta>,
    matches: SearchMatches<'_>,
    current_match: Option<usize>,
    match_indices: &mut Vec<usize>,
    highlighted: &mut String,
    mut buffer: &mut String,
) {
    use std::fmt::Write as _;
    let command_height = command_rows(rows, columns, commands, tree_lines.len());
    let footer = tree_lines.last().filter(|row| live_footer(&row.display));
    let band = worktree_band(tree_lines, rows, columns);
    let (heading_rows, footer_rows, content_rows) = live_layout(rows, totals.len() + band, command_height, footer.is_some());
    let content = if footer_rows == 1 { &tree_lines[..tree_lines.len() - 1] } else { tree_lines };
    let max_offset = content.len().saturating_sub(content_rows);
    let start = offset.min(max_offset);
    let colors = colors_enabled();

    buffer.clear();
    let _ = write!(buffer, "\x1b[?25l\x1b[?2026h");
    buffer.push_str(if !commands.starts_with("Resources") { "\x1b[?1003h" } else { "\x1b[?1003l" });
    if rows > command_height {
        append_live_row(&mut buffer, 1, columns, top_line, 0);
    }
    let shown_totals = totals.len().min(heading_rows - 1);
    let totals_cell = match focus { Some(crate::runtime::Focus::Totals(cell)) => totals_cells(totals).get(cell).map(|cell| (cell.0, cell.1)), _ => None };
    let mut cell_row = String::new();
    for (index, line) in totals.iter().take(shown_totals).enumerate() {
        let line = if let Some(range) = totals_cell.filter(|_| index < 2) {
            cell_row.clear();
            append_styled_range(&mut cell_row, line, range, &selection_on(colors), if colors { "\x1b[49m" } else { "\x1b[27m" });
            cell_row.as_str()
        } else { line };
        append_live_row(&mut buffer, index + 2, columns, line, 0);
    }
    if let Some(panel) = tree_lines.first().and_then(|row| row.repository_panel.as_ref()).filter(|_| band > 0) {
        let height = heading_rows - 1 - shown_totals;
        for row in 0..height { append_live_row(&mut buffer, shown_totals + 2 + row, columns, "", 0); }
        let highlight = match focus {
            Some(crate::runtime::Focus::Band(0)) => Some((0, 1)),
            Some(crate::runtime::Focus::Band(entry)) => band_entries(panel, height).get(entry - 1).copied(),
            _ => None,
        };
        append_repository_section(&mut buffer, &panel.worktrees, Some(&panel.worktree_ends), shown_totals + 2, height, columns, "… [w] all worktrees", highlight);
    }
    let visible = &content[start..start.saturating_add(content_rows).min(content.len())];
    let deltas = visible_deltas(visible, file_changes);
    let mut delta_row = String::new();
    let mut selected_row = String::new();
    let mut file_row = String::new();

    let mut rendered_rows = 0;
    for (line_index, row) in content.iter().enumerate().skip(start).take(content_rows) {
        let line = row_with_delta(row, horizontal_offset.is_some(), deltas[line_index - start], &mut delta_row);
        let hover_range = hovered.filter(|(index, _)| *index == line_index).map(|(_, range)| range);
        let line = if selected.is_some() || hover_range.is_some() {
            selected_row.clear();
            if selected.is_some() { selected_row.push_str(if selected == Some(line_index) { "› " } else { "  " }); }
            if let Some(range) = hover_range.filter(|_| colors) {
                append_hover_target(&mut selected_row, line, range);
            } else { selected_row.push_str(line); }
            selected_row.as_str()
        } else { line };
        rendered_rows += 1;
        if file_selected == Some(line_index) {
            let shown = if colors && matches.contains(line_index) && fuzzy_indices_into(line, query, match_indices) {
                highlight_line_into(line, match_indices, current_match == Some(line_index), highlighted);
                highlighted.as_str()
            } else { line };
            append_selected_file_row(&mut file_row, shown, columns + horizontal_offset.unwrap_or(0), colors);
            append_live_row(&mut buffer, rendered_rows + heading_rows, columns, &file_row, horizontal_offset.unwrap_or(0));
        } else if colors && matches.contains(line_index) {
            if fuzzy_indices_into(line, query, match_indices) {
                highlight_line_into(
                    line,
                    match_indices,
                    current_match == Some(line_index),
                    highlighted,
                );
                append_live_row(&mut buffer, rendered_rows + heading_rows, columns, highlighted, horizontal_offset.unwrap_or(0));
            } else {
                append_live_row(&mut buffer, rendered_rows + heading_rows, columns, line, horizontal_offset.unwrap_or(0));
            }
        } else {
            append_live_row(&mut buffer, rendered_rows + heading_rows, columns, line, horizontal_offset.unwrap_or(0));
        }
    }

    while rendered_rows < content_rows {
        rendered_rows += 1;
        append_live_row(&mut buffer, rendered_rows + heading_rows, columns, "", 0);
    }
    if horizontal_offset.is_none() && query.is_empty() && prompt.is_none() {
        if let Some(panel) = tree_lines.first().and_then(|row| row.repository_panel.as_ref())
            .filter(|panel| panel.columns == columns) {
            for (row, rows, section) in panel_layout(panel, visible, content_rows) {
                let lines = section.map_or(&panel.branches[..], |index| &panel.sections[index].lines[..rows]);
                let highlight = match focus { Some(crate::runtime::Focus::Panel(at, line)) if at == section => Some((line, line + 1)), _ => None };
                append_repository_section(&mut buffer, lines, None, heading_rows + row + 1, rows, panel.width, "… [b] all branches", highlight);
            }
        }
    }

    if footer_rows == 1 {
        let summary = footer.map(|row| row.display.as_str()).unwrap_or("");
        append_live_row(&mut buffer, rows - command_height, columns, summary, 0);
    }

    if rows > 0 {
        let _ = write!(buffer, "\x1b[{rows};1H\x1b[2K");
        let position = current_match
            .and_then(|line| matches.rank_of(line))
            .map_or(0, |rank| rank + 1);
        let first = if content.is_empty() || content_rows == 0 { 0 } else { start + 1 };
        let last = start.saturating_add(content_rows).min(content.len());
        let ruler = if !query.is_empty() {
            format!("[{position}/{}]", matches.len())
        } else {
            format!("{first}-{last}/{}", content.len())
        };
        let ruler_width = terminal_width(&ruler);
        let text_width = if columns > ruler_width + 3 { columns - ruler_width - 2 } else { columns };
        if command_height == 2 {
            append_live_row(&mut buffer, rows - 1, columns, "", 0);
            let _ = write!(buffer, "\x1b[{rows};1H");
        }
        let active = prompt.unwrap_or(query);
        let mut cursor_column = 0;
        if !active.is_empty() || prompt.is_some() {
            if command_height == 2 {
                let split = command_split(commands, columns, text_width).unwrap_or(commands.len());
                append_live_row(&mut buffer, rows - 1, columns, commands[..split].trim_end(), 0);
                let _ = write!(buffer, "\x1b[{rows};1H");
            }
            if text_width > 0 {
                buffer.push('/');
                let cursor = if prompt.is_some() { terminal_width(&active[..prompt_cursor]) } else { 0 };
                let start = cursor.saturating_sub(text_width.saturating_sub(2));
                append_window(&mut buffer, active, start, text_width.saturating_sub(1));
                cursor_column = (1 + cursor.saturating_sub(start)).min(columns.saturating_sub(1));
            }
        } else {
            append_command_rows(&mut buffer, rows, columns, text_width, command_height, commands);
        }
        if text_width < columns {
            let _ = write!(buffer, "\x1b[{rows};{}H{}", columns - ruler_width + 1, paint(&ruler, MUTED_COLOR));
        }
        if prompt.is_some() && columns > 0 {
            let _ = write!(buffer, "\x1b[{rows};{}H\x1b[?25h", cursor_column + 1);
        }
    }
    let _ = write!(buffer, "\x1b[?2026l");
}

#[cfg(unix)]
pub(crate) fn native_terminal_dimensions() -> Option<(usize, usize)> {
    #[repr(C)]
    struct Winsize {
        rows: u16,
        columns: u16,
        x_pixels: u16,
        y_pixels: u16,
    }

    #[cfg(target_os = "macos")]
    const TIOCGWINSZ: usize = 0x4008_7468;
    #[cfg(target_os = "linux")]
    const TIOCGWINSZ: usize = 0x5413;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    return None;

    unsafe extern "C" {
        fn ioctl(fd: i32, request: usize, ...) -> i32;
    }
    let mut window = Winsize {
        rows: 0,
        columns: 0,
        x_pixels: 0,
        y_pixels: 0,
    };
    for fd in [1, 0, 2] {
        let status = unsafe { ioctl(fd, TIOCGWINSZ, &mut window) };
        if status == 0 && window.rows > 0 && window.columns > 0 {
            return Some((usize::from(window.rows), usize::from(window.columns)));
        }
    }
    None
}

#[cfg(not(unix))]
pub(crate) fn native_terminal_dimensions() -> Option<(usize, usize)> {
    None
}

pub(crate) fn terminal_dimensions() -> (usize, usize) {
    if let Some(dimensions) = native_terminal_dimensions() {
        return dimensions;
    }
    terminal_dimensions_fallback()
}

pub(crate) fn terminal_dimensions_fallback() -> (usize, usize) {
    let positive = |value: &str| value.trim().parse::<usize>().ok().filter(|cells| *cells > 0);
    let dimension = |variable: &str, capability: &str, default: usize| {
        env::var(variable).ok().and_then(|value| positive(&value))
            .or_else(|| Command::new("tput").arg(capability).output().ok()
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .and_then(|value| positive(&value)))
            .unwrap_or(default)
    };
    (dimension("LINES", "lines", 24), dimension("COLUMNS", "cols", 80))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::GitDelta;
    use crate::text::terminal_escape_end;

    #[test]
    fn branch_panel_yields_to_changed_rows_and_recovers_after_cleanup() {
        let mut rows: Vec<_> = (0..20).map(|_| crate::model::overview_row(String::new(), None)).collect();
        assert_eq!(repository_panel_layout(&rows, 20), Some(0));
        rows[13].git_occupied = true;
        assert_eq!(repository_panel_layout(&rows, 20), Some(14));
        rows[19].git_occupied = true;
        assert_eq!(repository_panel_layout(&rows, 20), None);
        rows[19].git_occupied = false;
        rows[13].git_occupied = false;
        assert_eq!(repository_panel_layout(&rows, 20), Some(0));
        rows[0].repository_panel = Some(std::sync::Arc::new(crate::model::RepositoryPanel {
            width: 20, columns: 100, worktrees: vec!["W".into(); 30], worktree_ends: vec![], worktree_identities: vec![], branches: vec![],
            sections: vec![],
        }));
        assert_eq!(worktree_band(&rows, 30, 100), 10, "band is capped to a third of the window");
        assert_eq!(worktree_band(&rows, 30, 80), 0, "stale panels add no band after resize");
    }
    #[test]
    fn recent_activity_fills_free_panel_rows_after_the_branches() {
        use crate::model::{PanelSection, RepositoryPanel};
        let rows: Vec<_> = (0..20).map(|_| crate::model::overview_row(String::new(), None)).collect();
        let section = |lines: usize| PanelSection { view: None, lines: vec![String::new(); lines], actions: vec![] };
        let mut panel = RepositoryPanel {
            width: 20, columns: 100, worktrees: vec![], worktree_ends: vec![], worktree_identities: vec![],
            branches: vec!["BRANCHES".into(), "○ a".into()], sections: vec![section(3), section(4)],
        };
        assert_eq!(panel_layout(&panel, &rows, 12), [(0, 2, None), (3, 3, Some(0)), (7, 4, Some(1))]);
        assert_eq!(panel_layout(&panel, &rows, 9), [(0, 2, None), (3, 3, Some(0)), (7, 2, Some(1))],
            "the last section is cut short");
        assert_eq!(panel_layout(&panel, &rows, 8), [(0, 2, None), (3, 2, Some(0)), (6, 2, Some(1))],
            "tight space is shared rather than given to the first section");
        assert_eq!(panel_layout(&panel, &rows, 6), [(0, 2, None), (3, 3, Some(0))], "a lone heading is never shown");
        panel.sections = vec![section(20), section(20)];
        assert_eq!(panel_layout(&panel, &rows, 13), [(0, 2, None), (3, 5, Some(0)), (9, 4, Some(1))],
            "long sections split the free rows evenly");
        panel.sections = vec![section(3), section(4)];
        panel.width = 100;
        assert_eq!(panel_layout(&panel, &rows[..5], 10), [(6, 3, Some(0))], "full-width panels start below the tree");
        assert!(panel_layout(&panel, &rows, 20).is_empty(), "a full tree leaves no room");
        assert_eq!([compact_age(5), compact_age(600), compact_age(7_200), compact_age(172_800), compact_age(1_209_600)],
            ["now", "10m", "2h", "2d", "2w"]);
    }

    #[test]
    fn live_footer_pins_only_overview_summaries() {
        assert!(live_footer("3 worktrees · oldest → newest · … = not scanned"));
        assert!(live_footer("… 2 more branches"));
        assert!(live_footer("b returns to files · … = not scanned · scroll/search loads details"));
        assert!(!live_footer("› ./  —        see above  main"));
        assert!(!live_footer("  worktrees/dynamic-window-fit  ↑1 ↓44   clean       dynamic-window-fit"));
        assert!(!live_footer("COMMIT HISTORY · local branches + worktree HEADs · latest 80 commits · h closes"));
    }

    #[test]
    fn totals_cells_cover_each_label_and_its_value() {
        let totals = render_totals_cells_fixture();
        let cells: Vec<_> = totals_cells(&totals).into_iter().map(|(start, end, label)| (start, end, label)).collect();
        assert_eq!(cells, [(0, 6, "TOTALS".into()), (8, 15, "ADDED".into()), (17, 25, "MODIFIED".into())]);
    }

    fn render_totals_cells_fixture() -> Vec<String> {
        vec![format!("TOTALS  {}  {}", paint("  ADDED", "\x1b[1m"), paint("MODIFIED", "\x1b[1m")),
            format!("        {}  {}", paint("unknown", "\x1b[2m"), paint("       1", "\x1b[2m"))]
    }

    #[test]
    fn window_title_is_the_escaped_absolute_path() {
        let parent = std::env::temp_dir().join(format!("st-title-{}", std::process::id()));
        let root = parent.join("it's a\x07dir");
        fs::create_dir_all(&root).unwrap();
        let parent = fs::canonicalize(&parent).unwrap();
        assert_eq!(window_title(&root), format!("{}/it's a\\u{{7}}dir", parent.display()));
        assert_eq!(window_title(Path::new("/")), "/");
        fs::remove_dir(&root).unwrap();
        fs::remove_dir(&parent).unwrap();
    }

    fn visible_text(text: &str) -> String {
        let mut plain = String::new();
        let mut index = 0;
        while index < text.len() {
            if text.as_bytes()[index] == 0x1b {
                index = terminal_escape_end(text.as_bytes(), index);
            } else {
                let ch = text[index..].chars().next().unwrap();
                plain.push(ch);
                index += ch.len_utf8();
            }
        }
        plain
    }

    #[test]
    fn wider_left_pane_preserves_fitting_names_line_counts_and_full_rows() {
        let label = "界e\u{301}_long_filename.md";
        let text = format!("{}├─ {label}", " ".repeat(28));
        let end = terminal_width(&text);
        let mut row = crate::model::overview_row(format!("{text}{}123", " ".repeat(100 - end - 3)), Some(100));
        row.tree_end = Some(end);
        row.full = Some("original full row".into());
        let mut rows = vec![row];
        let width = fit_live_tree_width(&mut rows, 100);
        assert!(width > 27);
        assert!(rows[0].display.contains(label));
        assert_eq!(terminal_width(&rows[0].display), 100);
        assert!(rows[0].display.ends_with("123"));
        assert_eq!(rows[0].full_text(), "original full row");
        let before = rows[0].display.clone();
        rows[0].tree_end = Some(88);
        assert_eq!(fit_live_tree_width(&mut rows, 100), 27);
        assert_eq!(rows[0].display, before, "a filename using the available width cannot be displaced");
    }

    #[test]
    fn overflowing_worktree_panels_never_show_half_an_identity() {
        let lines: Vec<String> = ["header", "first", "continued", "second", "continued"].into_iter().map(str::to_owned).collect();
        let mut frame = String::new();
        append_repository_section(&mut frame, &lines, Some(&[3, 5]), 1, 4, 30, "more", None);
        let visible = visible_text(&frame);
        assert!(visible.contains("first") && visible.contains("continued"));
        assert!(!visible.contains("second"));
        assert!(visible.contains("more"));
    }

    #[test]
    fn command_bar_wraps_whole_bindings_and_keeps_keys_in_compact_windows() {
        let commands = "Files · [h] Git [w] Worktrees [b] Branches [r] Resources [/] Search [q] Quit";
        assert_eq!(command_rows(24, 120, commands, 500), 1);
        assert_eq!(command_rows(24, 60, commands, 500), 2);
        let mut frame = String::new();
        append_command_rows(&mut frame, 24, 60, 48, 2, commands);
        let visible = visible_text(&frame);
        for binding in ["[h] Git", "[w] Worktrees", "[b] Branches", "[r] Resources", "[/] Search", "[q] Quit"] {
            assert!(visible.contains(binding), "missing {binding}: {visible}");
        }
        frame.clear();
        append_command_rows(&mut frame, 24, 30, 20, 2, commands);
        let visible = visible_text(&frame);
        for key in ["[h]", "[w]", "[b]", "[r]", "[/]", "[q]"] { assert!(visible.contains(key)); }
        assert_eq!(live_layout(24, 2, 2, true), (3, 1, 18));
        assert_eq!(live_layout(2, 2, 1, false), (1, 0, 0));
    }

    #[test]
    fn git_delta_fields_keep_additions_and_deletions_in_their_columns() {
        for width in [14, 17] {
            for (added, deleted) in [(45, 1), (2, 21), (1532, 0)] {
                let text = visible_text(&render_git_delta(GitDelta { added, deleted, binary: false }, Some(width)));
                assert!(text.starts_with(&format!("+{added}")));
                assert_eq!(text.find('-'), Some(width / 2));
                assert!(text.ends_with(&format!("-{deleted}")));
            }
        }
        assert_eq!(visible_text(&render_git_delta(GitDelta { added: 45, deleted: 1, binary: false }, None)), "+45 -1");
    }

    #[test]
    fn a_single_worktree_summary_is_still_the_pinned_footer() {
        assert!(live_footer("1 worktree · newest → oldest · … = not scanned"));
        assert!(live_footer("2 worktrees · newest → oldest · … = not scanned"));
        assert!(!live_footer("├── src [2 linked worktrees]"));
    }

    #[test]
    fn test_native_terminal_dimensions() {
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn openpty(amaster: *mut i32, aslave: *mut i32, name: *mut u8, termp: *const u8, winp: *const u8) -> i32;
            }
            let mut master = 0;
            let mut slave = 0;
            let ret = unsafe { openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()) };
            assert_eq!(ret, 0);

            #[repr(C)]
            struct Winsize {
                rows: u16,
                columns: u16,
                x_pixels: u16,
                y_pixels: u16,
            }
            #[cfg(target_os = "macos")]
            const TIOCSWINSZ: usize = 0x8008_7467;
            #[cfg(target_os = "linux")]
            const TIOCSWINSZ: usize = 0x5414;

            let ws = Winsize { rows: 42, columns: 137, x_pixels: 0, y_pixels: 0 };
            unsafe extern "C" {
                fn ioctl(fd: i32, request: usize, ...) -> i32;
            }
            unsafe {
                ioctl(slave, TIOCSWINSZ, &ws as *const _);
            }

            #[cfg(target_os = "macos")]
            const TIOCGWINSZ: usize = 0x4008_7468;
            #[cfg(target_os = "linux")]
            const TIOCGWINSZ: usize = 0x5413;
            let mut read_ws = Winsize { rows: 0, columns: 0, x_pixels: 0, y_pixels: 0 };
            let status = unsafe { ioctl(slave, TIOCGWINSZ, &mut read_ws as *mut _) };
            println!("ioctl status: {status}, read_ws: rows={}, cols={}", read_ws.rows, read_ws.columns);
            assert_eq!(status, 0);
            assert_eq!(read_ws.rows, 42);
            unsafe extern "C" {
                fn close(fd: i32) -> i32;
            }
            unsafe {
                close(master);
                close(slave);
            }
        }
    }
}
