//! The live event loop: one owned `Model`, one channel, one reducer.
//!
//! The render thread owns the `Model` exclusively and blocks on a single
//! `mpsc::Receiver<Event>`. Keystrokes, resize notifications, and scanner
//! wake-ups all arrive as `Event`s; [`reduce`] folds each one into the model
//! and reports whether to repaint (`Redraw::Frame`), repaint and re-request a
//! scan (`Redraw::Rescan`), or do nothing (`Redraw::No`).

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
};

use crate::model::{apply_occupancy, LinkMode, SortMode, TerminalGuard, TreeLine};
use crate::render::{draw_live_frame, terminal_dimensions};
use crate::search::{SearchCache, SearchMove};

use super::input::spawn_input_thread;
use super::{Event, Focus, Key, LiveScanConfig, LiveScanner, Model, Redraw, View, spawn_live_scanner};

/// The last scan configuration sent to the scanner worker.
///
/// `Model` carries no `requested_depth`/`verbose`/`links`, yet `Scanned`
/// acceptance must compare each snapshot against the currently requested
/// layout (`same_layout`) and the exact current request (`==`). The loop
/// records every request here via [`note_request`] before calling
/// `LiveScanner::request`, and [`reduce`] reads it back when draining
/// snapshots. Only one live loop ever runs at a time, so a single slot
/// suffices.
static LAST_REQUEST: Mutex<Option<LiveScanConfig>> = Mutex::new(None);

fn note_request(config: &LiveScanConfig) {
    match LAST_REQUEST.lock() {
        Ok(mut guard) => *guard = Some(config.clone()),
        Err(poisoned) => *poisoned.into_inner() = Some(config.clone()),
    }
}

fn last_request() -> Option<LiveScanConfig> {
    match LAST_REQUEST.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Swap the displayed rows to `next`, stashing the current rows in the
/// per-view cache. Never waits for Git or filesystem work: when the target
/// view has no cached rows yet, a placeholder tells the user a scan is coming.
pub(crate) fn switch_live_view(model: &mut Model, next: View) -> bool {
    if model.displayed == next {
        return false;
    }
    if model.displayed == View::Files {
        model.file_cursor = selected_path(model);
    }
    let inspected = model.displayed == View::Graph && model.inspect_return.is_some();
    if inspected {
        let (history, back, forward) = *model.inspect_return.take().unwrap();
        model.history = history;
        model.history_back = back;
        model.history_forward = forward;
    }
    std::mem::swap(&mut model.rows, &mut model.cached[model.displayed.index()]);
    if inspected { model.cached[View::Graph.index()].clear(); }
    model.positions[model.displayed.index()] = model.offset;
    model.displayed = next;
    model.offset = model.positions[next.index()];
    std::mem::swap(&mut model.rows, &mut model.cached[next.index()]);
    model.selected = if next == View::Files {
        model.file_cursor.as_ref().and_then(|path| model.rows.iter().position(|row| row.path.as_ref() == Some(path)))
    } else {
        model.rows.iter().position(|row| selectable(next, row))
    };
    if model.rows.is_empty() {
        let message = match next {
            View::Branches => "BRANCHES · loading details… · b returns to files",
            View::Graph => "COMMIT HISTORY · loading… · h returns to files",
            View::Worktrees => "WORKTREES · loading details… · w returns to files",
            View::Processes => "PROCESSES · loading… · r returns to files",
            View::Files => "FILES · refreshing…",
        };
        model
            .rows
            .push(crate::model::overview_row(message.to_owned(), Some(model.geometry.1)));
    }
    true
}

/// Fold one channel event into the model: the single place where live-mode
/// state transitions happen. Pure w.r.t. rendering; the caller repaints and
/// re-requests scans according to the returned [`Redraw`].
pub(crate) fn reduce(
    model: &mut Model,
    event: Event,
    scanner: &LiveScanner,
    search: &mut SearchCache,
) -> Redraw {
    match event {
        Event::Key(key) => {
            let previous_offset = model.offset;
            let dismissed = !matches!(key, Key::Mouse { click: false, .. }) && model.notice.take().is_some();
            let mut base = reduce_key(model, key);
            if dismissed { base = base.merge(Redraw::Frame); }
            if std::mem::take(&mut model.toggle_names) { scanner.toggle_names(); }
            let settled = settle_search(model, search);
            clamp_viewport(model);
            let redraw = base.merge(settled);
            if matches!(model.view, View::Worktrees | View::Branches) && model.offset != previous_offset {
                redraw.merge(Redraw::Rescan)
            } else { redraw }
        }
        Event::Resize(rows, columns) => {
            // A resize invalidates every cached row: widths are baked into the
            // stored lines, so each view must be rescanned for the new shape.
            model.geometry = (rows, columns);
            model.hovered = None;
            for cached in &mut model.cached {
                cached.clear();
            }
            let settled = settle_search(model, search);
            clamp_viewport(model);
            Redraw::Rescan.merge(settled)
        }
        Event::NameMode(result) => apply_name_mode(model, result),
        Event::Occupancy(occupied) => {
            if model.occupied == occupied { return Redraw::No; }
            let mut current = Some(&mut *model);
            while let Some(model) = current {
                apply_occupancy(&mut model.rows, &occupied);
                for rows in &mut model.cached { apply_occupancy(rows, &occupied); }
                model.occupied.clone_from(&occupied);
                model.revision = model.revision.wrapping_add(1);
                current = model.checkout_back.as_deref_mut();
            }
            settle_search(model, search);
            clamp_viewport(model);
            Redraw::Frame
        }
        Event::Scanned => {
            let Some(current) = last_request() else {
                return Redraw::No;
            };
            let mut base = Redraw::No;
            for mut snapshot in scanner.take_snapshots().into_iter().flatten() {
                if !snapshot.config.same_layout(&current) {
                    continue;
                }
                apply_occupancy(&mut snapshot.tree_lines, &model.occupied);
                let view = snapshot.config.view_index();
                if view != model.displayed.index() {
                    model.cached[view] = snapshot.tree_lines;
                } else if snapshot.config == current
                    && (model.rows != snapshot.tree_lines
                        || model.top_line != snapshot.top_line
                        || model.totals != snapshot.totals
                        || model.changes != snapshot.file_changes)
                {
                    let selected_action = if model.view == View::Graph {
                        model.selected.and_then(|index| model.rows.get(index)).and_then(|row| row.history.clone())
                    } else { None };
                    let selected_checkout = model.selected.and_then(|index| model.rows.get(index))
                        .and_then(|row| row.checkout.clone());
                    let selected_file = if model.view == View::Files { selected_path(model) } else { None };
                    // The first frame can arrive before the worktree band; its default highlight then
                    // moves to the shown checkout once the band appears.
                    let provisional = model.view == View::Files && model.focus.is_none() && model.band_items().is_empty()
                        && model.selected == model.rows.iter().position(|row| selectable(View::Files, row));
                    model.hovered = None;
                    model.rows = snapshot.tree_lines;
                    if let Some(action) = selected_action {
                        model.selected = model.rows.iter().position(|row| row.history.as_ref() == Some(&action));
                    }
                    if model.view == View::Graph && model.selected.and_then(|index| model.rows.get(index)).and_then(|row| row.history.as_ref()).is_none() {
                        model.selected = model.rows.iter().position(|row| row.history.is_some());
                    }
                    if model.view == View::Files {
                        model.selected = selected_file.filter(|_| !provisional)
                            .and_then(|path| model.rows.iter().position(|row| row.path.as_ref() == Some(&path)));
                    }
                    if matches!(model.view, View::Worktrees | View::Branches) {
                        model.selected = selected_checkout.as_ref()
                            .and_then(|path| model.rows.iter().position(|row| row.checkout.as_ref() == Some(path)))
                            .or_else(|| model.rows.iter().position(|row| row.checkout.is_some()));
                    }
                    model.top_line = snapshot.top_line;
                    model.totals = snapshot.totals;
                    model.changes = snapshot.file_changes;
                    model.revision = model.revision.wrapping_add(1);
                    base = Redraw::Frame;
                }
            }
            let settled = settle_search(model, search);
            clamp_viewport(model);
            let redraw = base.merge(settled);
            if matches!(model.view, View::Worktrees | View::Branches) && current.branch_offset != model.offset {
                redraw.merge(Redraw::Rescan)
            } else { redraw }
        }
        // The loop exits on `Quit`; reaching here (e.g. in tests) changes nothing.
        Event::Quit | Event::Suspend | Event::Resume => Redraw::No,
    }
}

fn apply_name_mode(model: &mut Model, result: Result<bool, String>) -> Redraw {
    let enabled = match result {
        Ok(enabled) => enabled,
        Err(error) => {
            model.name_error = Some(format!("[V] Names setting: {error} · [q] Quit"));
            return Redraw::Frame;
        }
    };
    let mut changed = false;
    let mut cleared_error = false;
    let mut current = Some(model);
    while let Some(model) = current {
        cleared_error |= model.name_error.take().is_some();
        if model.smart_names != enabled {
            changed = true;
            model.smart_names = enabled;
            model.hovered = None;
            for view in [View::Files, View::Worktrees, View::Branches] { model.cached[view.index()].clear(); }
        }
        current = model.checkout_back.as_deref_mut();
    }
    if changed { Redraw::Rescan } else if cleared_error { Redraw::Frame } else { Redraw::No }
}

fn selectable(view: View, row: &TreeLine) -> bool {
    match view {
        View::Graph => row.history.is_some(),
        View::Worktrees | View::Branches => row.checkout.is_some() && !row.checkout_continuation,
        View::Files => row.path.is_some() || (row.checkout.is_some() && !row.checkout_continuation),
        View::Processes => false,
    }
}

/// Arrow keys over the file view's pinned and side regions, like a grid: the totals cells on top,
/// then the worktree band, with the left panel beside the tree. Up from the first tree row climbs
/// into the band (then the totals), Left from a tree row crosses to the panel line beside it and
/// Right crosses back. Enter inspects the highlighted item; Esc returns to the tree.
fn reduce_focus_key(model: &mut Model, key: &Key) -> Option<Redraw> {
    let text = |names: &[&str]| matches!(key, Key::Text(text) if names.contains(&text.as_str()));
    let up = matches!(key, Key::Up) || text(&["k", "K"]);
    let down = matches!(key, Key::Down) || text(&["j", "J"]);
    let first_row = model.rows.iter().position(|row| selectable(View::Files, row));
    let band = model.band_items().len();
    let cells = crate::render::totals_cells(&model.totals).len();
    let above = |model: &mut Model| {
        model.focus = if band > 0 { Some(Focus::Band(band - 1)) } else if cells > 0 { Some(Focus::Totals(0)) } else { return false; };
        true
    };
    let Some(focus) = model.focus else {
        if up && model.selected.is_some() && model.selected == first_row {
            return above(model).then_some(Redraw::Frame);
        }
        if matches!(key, Key::Left) {
            let (_, footer, height) = model.layout();
            let start = model.offset.min(model.rows.len().saturating_sub(footer).saturating_sub(height));
            let row = model.selected.unwrap_or(start).saturating_sub(start);
            let nearest = model.panel_lines().into_iter().min_by_key(|line| line.0.abs_diff(row))?;
            model.focus = Some(Focus::Panel(nearest.1, nearest.2));
            return Some(Redraw::Frame);
        }
        return None;
    };
    let enter = matches!(key, Key::Enter);
    // Esc leaves the totals and panel for the tree; in the band it keeps returning from a checkout.
    if matches!(key, Key::Escape) && !matches!(focus, Focus::Band(_)) {
        model.focus = None;
        return Some(Redraw::Frame);
    }
    match focus {
        Focus::Totals(cell) => {
            if matches!(key, Key::Left) { model.focus = Some(Focus::Totals(cell.saturating_sub(1))); }
            else if matches!(key, Key::Right) { model.focus = Some(Focus::Totals((cell + 1).min(cells.saturating_sub(1)))); }
            else if down { model.focus = if band > 0 { Some(Focus::Band(0)) } else { model.selected = first_row; None }; }
            else if enter {
                let label = crate::render::totals_cells(&model.totals).into_iter().nth(cell)?.2;
                return Some(inspect(model, crate::history::Action::Changes(label)));
            } else if !up { return None; }
        }
        Focus::Band(item) => {
            let items = model.band_items();
            let item = item.min(items.len().saturating_sub(1));
            if up {
                if item > 0 { model.focus = Some(Focus::Band(item - 1)); } else if cells > 0 { model.focus = Some(Focus::Totals(0)); }
            } else if down {
                if item + 1 < items.len() { model.focus = Some(Focus::Band(item + 1)); } else {
                    model.focus = None;
                    model.selected = first_row;
                }
            } else if enter || matches!(key, Key::Right) {
                match items.get(item).cloned().flatten() {
                    None => { model.view = View::Worktrees; return Some(Redraw::Rescan); }
                    // Kept, so Left/Esc from the opened worktree lands back on it.
                    Some(path) if path.is_dir() && path != model.root => return Some(open_root(model, path)),
                    Some(_) => {}
                }
            } else {
                return None;
            }
        }
        Focus::Panel(section, line) => {
            let lines = model.panel_lines();
            let Some(index) = lines.iter().position(|entry| (entry.1, entry.2) == (section, line)) else {
                model.focus = None;
                return None;
            };
            if up {
                if index > 0 { model.focus = Some(Focus::Panel(lines[index - 1].1, lines[index - 1].2)); } else { above(model); }
            } else if down {
                if let Some(next) = lines.get(index + 1) { model.focus = Some(Focus::Panel(next.1, next.2)); }
            } else if matches!(key, Key::Right) {
                let (_, footer, height) = model.layout();
                let start = model.offset.min(model.rows.len().saturating_sub(footer).saturating_sub(height));
                let row = start + lines[index].0;
                let end = model.rows.len().saturating_sub(footer);
                let candidates = (start..end.min(start + height)).filter(|&row| selectable(View::Files, &model.rows[row]));
                model.selected = candidates.min_by_key(|candidate| candidate.abs_diff(row)).or(model.selected);
                model.focus = None;
            } else if enter {
                let panel = model.rows.first()?.repository_panel.clone()?;
                let Some(section) = section else { model.view = View::Branches; return Some(Redraw::Rescan); };
                let section = panel.sections.get(section)?;
                return match section.actions.get(line).cloned().flatten() {
                    Some(action) => Some(inspect(model, action)),
                    None => section.view.map(|view| { model.view = view; Redraw::Rescan }),
                };
            } else {
                return None;
            }
        }
    }
    Some(Redraw::Frame)
}

/// Opens `action` full screen in the history view, setting the history state aside so Esc and
/// Left come back to the file view unchanged.
fn inspect(model: &mut Model, action: crate::history::Action) -> Redraw {
    model.view = View::Graph;
    switch_live_view(model, View::Graph);
    if model.inspect_return.is_none() {
        let back = std::mem::take(&mut model.history_back);
        let forward = std::mem::take(&mut model.history_forward);
        model.inspect_return = Some(Box::new((model.history.clone(), back, forward)));
    }
    model.history.scopes = false;
    model.history.target = Some(action);
    history_loading(model)
}

fn selected_path(model: &Model) -> Option<PathBuf> {
    model.selected.and_then(|index| model.rows.get(index)).and_then(|row| row.path.clone())
}

/// Enter on the selected file row: a directory opens as its own live view (nested repositories
/// included; Left/Esc returns), a file opens its uncommitted diff and commit history.
fn open_file_row(model: &mut Model) -> Redraw {
    let Some(row) = model.selected.and_then(|index| model.rows.get(index)) else { return Redraw::No; };
    if row.path.is_none() && row.checkout.is_some() {
        return open_checkout(model);
    }
    let Some(path) = row.path.clone() else { return Redraw::No; };
    if path.is_dir() {
        return open_root(model, path);
    }
    // Changed rows without a diff cell are untracked; clean files show their history.
    let untracked = row.git_occupied && row.diff.is_none();
    inspect(model, crate::history::Action::Working { path, untracked })
}

fn open_checkout(model: &mut Model) -> Redraw {
    let Some(root) = model.selected.and_then(|index| model.rows.get(index))
        .and_then(|row| row.checkout.clone()) else { return Redraw::No; };
    open_root(model, root)
}

/// Shows `root` in this pane as a fresh live view, keeping the current one for Left/Esc.
fn open_root(model: &mut Model, root: PathBuf) -> Redraw {
    let mut next = Model::new(model.geometry, model.sort);
    next.root = root;
    next.full_scan = model.full_scan;
    next.smart_names = model.smart_names;
    next.toggle_names = model.toggle_names;
    next.name_error = model.name_error.clone();
    next.occupied = model.occupied.clone();
    next.revision = model.revision.wrapping_add(1);
    next.top_line = crate::render::render_top_line(&next.root, None);
    next.rows.push(crate::model::overview_row("FILES · refreshing…".into(), Some(model.geometry.1)));
    let previous = std::mem::replace(model, next);
    model.checkout_back = Some(Box::new(previous));
    // ponytail: keeps the newest CHECKOUT_DEPTH checkouts (each holds its view caches) and drops
    // older ones, so Left cannot return past that depth; a deduplicating history would lift it.
    let mut level = Some(&mut *model);
    for _ in 0..CHECKOUT_DEPTH {
        level = level.and_then(|level| level.checkout_back.as_deref_mut());
    }
    if let Some(level) = level {
        level.checkout_back = None;
    }
    Redraw::Rescan
}

const CHECKOUT_DEPTH: usize = 32;
const HISTORY_DEPTH: usize = 256;

/// Records the current Git-history position for Left/Esc, keeping the newest `HISTORY_DEPTH`.
fn push_history_back(model: &mut Model) {
    if model.history_back.len() >= HISTORY_DEPTH {
        model.history_back.remove(0);
    }
    model.history_back.push((model.history.clone(), model.offset, model.selected));
}

fn return_checkout(model: &mut Model) -> Redraw {
    let Some(previous) = model.checkout_back.take() else { return Redraw::No; };
    let geometry = model.geometry;
    let revision = model.revision.wrapping_add(1);
    let toggle_names = model.toggle_names;
    *model = *previous;
    model.revision = revision;
    model.toggle_names = toggle_names;
    if model.geometry != geometry {
        model.geometry = geometry;
        for rows in &mut model.cached { rows.clear(); }
    }
    model.hovered = None;
    model.hover_range = None;
    Redraw::Rescan
}

/// The pure key transition inside [`reduce`]: prompt editing, scrolling,
/// panning, view toggles, sort cycling, and search intents. Needs no scanner
/// or search cache, so unit tests drive it directly.
fn reduce_key(model: &mut Model, key: Key) -> Redraw {
    if let Key::Mouse { column, row, click } = key {
        if model.prompt.is_some() { return Redraw::No; }
        let (heading_rows, footer, height) = model.layout();
        let content_end = model.rows.len().saturating_sub(footer);
        let start = model.offset.min(content_end.saturating_sub(height));
        let band = crate::render::worktree_band(&model.rows, model.geometry.0, model.geometry.1);
        if model.view == View::Files && band > 0 && row < heading_rows + 1 && row + band >= heading_rows + 1 {
            if click { model.view = View::Worktrees; model.hovered = None; return Redraw::Rescan; }
            return Redraw::No;
        }
        if model.view == View::Files && model.pan.is_none() && model.query.is_empty() {
            if let Some(panel) = model.rows.first().and_then(|line| line.repository_panel.as_ref())
                .filter(|panel| panel.columns == model.geometry.1) {
                let visible = &model.rows[start..start.saturating_add(height).min(content_end)];
                for (first, rows, section) in crate::render::panel_layout(panel, visible, height) {
                    if column > 0 && column <= panel.width && row > heading_rows + first && row <= heading_rows + first + rows {
                        let view = section.map_or(Some(View::Branches), |index| panel.sections[index].view);
                        if let (true, Some(view)) = (click, view) {
                            model.view = view;
                            model.hovered = None;
                            return Redraw::Rescan;
                        }
                        return Redraw::No;
                    }
                }
            }
        }
        let index = row.checked_sub(heading_rows + 1).and_then(|line| start.checked_add(line));
        let marker = if model.selected.is_some() && matches!(model.view, View::Graph | View::Worktrees | View::Branches) { 2 } else { 0 };
        let cell = column.saturating_sub(1).saturating_add(model.pan.unwrap_or(0));
        let mut target_view = None;
        let mut range = None;
        let hit = index.filter(|&index| {
            if row <= heading_rows || row > heading_rows + height || column == 0 || column > model.geometry.1 { return false; }
            let Some(line) = model.rows.get(index) else { return false; };
            if let Some(targets) = &line.navigation {
                for &(view, start, end) in targets.iter() {
                    if cell >= start + marker && cell < end + marker {
                        target_view = Some(view); range = Some((start, end)); return true;
                    }
                }
            }
            if matches!(model.view, View::Worktrees | View::Branches) && line.checkout.is_some() {
                range = Some((0, crate::text::terminal_width(&line.display)));
                return true;
            }
            if model.view == View::Graph {
                if let Some((start, end)) = line.history_hit {
                    if cell >= start + marker && cell < end + marker { range = Some((start, end)); return true; }
                }
            }
            false
        });
        if click && hit.is_none() && model.view == View::Files && row > heading_rows && row <= heading_rows + height
            && column > 0 && column <= model.geometry.1 {
            if let Some(index) = index.filter(|&index| index < content_end && model.rows[index].path.is_some()) {
                if model.selected == Some(index) && model.focus.is_none() { return open_file_row(model); }
                model.selected = Some(index);
                model.focus = None;
                return Redraw::Frame;
            }
        }
        if click {
            if let Some(index) = hit {
                model.query.clear();
                model.hovered = None;
                if let Some(view) = target_view {
                    model.view = view;
                    model.pan = None;
                    return Redraw::Rescan;
                }
                model.selected = Some(index);
                return reduce_key(model, Key::Enter);
            }
        }
        if model.hovered == hit && model.hover_range == range { return Redraw::No; }
        model.hovered = hit;
        model.hover_range = range;
        return Redraw::Frame;
    }
    model.hovered = None;
    if model.view == View::Files && model.prompt.is_none() {
        if let Some(redraw) = reduce_focus_key(model, &key) { return redraw; }
    }
    if matches!(model.view, View::Graph | View::Worktrees | View::Branches | View::Files) && model.prompt.is_none() {
        let files = model.view == View::Files;
        let direction = match &key {
            Key::Down => Some(1),
            Key::Up => Some(-1),
            Key::WheelDown if !files => Some(1),
            Key::WheelUp if !files => Some(-1),
            Key::Text(text) if text == "j" || text == "J" => Some(1),
            Key::Text(text) if text == "k" || text == "K" => Some(-1),
            _ => None,
        };
        if model.selected.is_some() {
            let current = model.selected.unwrap_or(0);
            let target = match &key {
                Key::PageDown => Some(current.saturating_add(model.page_rows())),
                Key::PageUp => Some(current.saturating_sub(model.page_rows())),
                Key::CtrlD => Some(current.saturating_add(model.page_rows().div_ceil(2))),
                Key::CtrlU => Some(current.saturating_sub(model.page_rows().div_ceil(2))),
                Key::Home => Some(0),
                Key::End => Some(model.rows.len().saturating_sub(1)),
                Key::Text(text) => match text.as_str() {
                    " " => Some(current.saturating_add(model.page_rows())),
                    "d" => Some(current.saturating_add(model.page_rows().div_ceil(2))),
                    "u" => Some(current.saturating_sub(model.page_rows().div_ceil(2))),
                    "g" => Some(0), "G" => Some(model.rows.len().saturating_sub(1)), _ => None,
                },
                _ => None,
            };
            if let Some(target) = target {
                let target = target.min(model.rows.len().saturating_sub(1));
                model.selected = (target..model.rows.len()).find(|&index| selectable(model.view, &model.rows[index]))
                    .or_else(|| (0..=target).rev().find(|&index| selectable(model.view, &model.rows[index])));
                if matches!(&key, Key::Home) || matches!(&key, Key::Text(text) if text == "g") { model.pan = None; }
                return Redraw::Frame;
            }
        }
        if let Some(direction) = direction {
            if model.rows.iter().any(|row| selectable(model.view, row)) {
                let current = model.selected.unwrap_or(0);
                model.selected = if direction > 0 {
                    ((current + 1)..model.rows.len()).find(|&index| selectable(model.view, &model.rows[index])).or(model.selected)
                } else {
                    (0..current).rev().find(|&index| selectable(model.view, &model.rows[index])).or(model.selected)
                };
                return Redraw::Frame;
            }
        }
    }
    match key {
        Key::Mouse { .. } => Redraw::No,
        Key::Down => {
            model.offset = model.offset.saturating_add(1);
            Redraw::Frame
        }
        Key::Up => {
            model.offset = model.offset.saturating_sub(1);
            Redraw::Frame
        }
        Key::WheelDown => {
            model.offset = model.offset.saturating_add(3);
            keep_file_selection_visible(model);
            Redraw::Frame
        }
        Key::WheelUp => {
            model.offset = model.offset.saturating_sub(3);
            keep_file_selection_visible(model);
            Redraw::Frame
        }
        Key::PageDown => {
            model.offset = model.offset.saturating_add(model.page_rows());
            Redraw::Frame
        }
        Key::PageUp => {
            model.offset = model.offset.saturating_sub(model.page_rows());
            Redraw::Frame
        }
        Key::Home => {
            if model.prompt.is_some() {
                model.prompt_cursor = 0;
            } else {
                model.offset = 0;
                model.pan = None;
            }
            Redraw::Frame
        }
        Key::End => {
            if let Some(prompt) = model.prompt.as_ref() {
                model.prompt_cursor = prompt.len();
            } else {
                // Clamped back to the last page by `clamp_viewport`.
                model.offset = usize::MAX;
            }
            Redraw::Frame
        }
        Key::Right => {
            if model.prompt.is_some() {
                prompt_cursor_right(model);
            } else if matches!(model.view, View::Worktrees | View::Branches) {
                return open_checkout(model);
            } else if model.view == View::Graph {
                if let Some((request, offset, selected)) = model.history_forward.pop() {
                    push_history_back(model);
                    model.history = request;
                    let redraw = history_loading(model);
                    model.offset = offset;
                    model.selected = selected;
                    return redraw;
                }
                return reduce_key(model, Key::Enter);
            } else {
                model.pan = Some(model.pan.map_or(0, |pan| pan.saturating_add(8)));
            }
            Redraw::Frame
        }
        Key::Left => {
            if model.prompt.is_some() {
                prompt_cursor_left(model);
            } else if model.view == View::Files && model.checkout_back.is_some() {
                return return_checkout(model);
            } else if matches!(model.view, View::Worktrees | View::Branches) {
                return reduce_key(model, Key::Escape);
            } else if model.view == View::Graph {
                return reduce_key(model, Key::Escape);
            } else {
                model.pan = match model.pan {
                    Some(0) | None => None,
                    Some(pan) => Some(pan.saturating_sub(8)),
                };
            }
            Redraw::Frame
        }
        Key::Enter => {
            if model.prompt.is_none() {
                if matches!(model.view, View::Worktrees | View::Branches) {
                    return open_checkout(model);
                }
                if model.view == View::Files {
                    return open_file_row(model);
                }
                if model.view == View::Graph {
                    let action = model.selected.and_then(|index| model.rows.get(index)).and_then(|row| row.history.clone());
                    if let Some(action) = action {
                        model.history_forward.clear();
                        if !matches!((&model.history.target, &action), (Some(crate::history::Action::Commit { .. }), crate::history::Action::Commit { .. })) {
                            push_history_back(model);
                        }
                        match action {
                            crate::history::Action::Scope(scope) => {
                                model.history_back.clear();
                                model.history.scope = (!scope.is_empty()).then_some(scope);
                                model.history.scopes = false;
                                model.history.target = None;
                                model.history.limit = crate::history::PAGE;
                            }
                            target => model.history.target = Some(target),
                        }
                        return history_loading(model);
                    }
                }
                Redraw::No
            } else {
                accept_prompt(model);
                Redraw::Frame
            }
        }
        Key::Escape => {
            if model.prompt.is_some() {
                cancel_prompt(model);
                return Redraw::Frame;
            }
            if model.view == View::Files && model.checkout_back.is_some() {
                return return_checkout(model);
            }
            let cleared = !model.query.is_empty() || model.pan.is_some();
            model.query.clear();
            model.pan = None;
            if model.view == View::Graph {
                if let Some((request, offset, selected)) = model.history_back.pop() {
                    model.history_forward.push((model.history.clone(), model.offset, model.selected));
                    model.history = request;
                    let redraw = history_loading(model);
                    model.offset = offset;
                    model.selected = selected;
                    return redraw;
                }
            }
            if model.view != View::Files {
                model.view = View::Files;
                Redraw::Rescan
            } else if cleared {
                Redraw::Frame
            } else {
                Redraw::No
            }
        }
        Key::Backspace => {
            if model.prompt.is_some() {
                delete_prompt_char_before(model);
                Redraw::Frame
            } else {
                Redraw::No
            }
        }
        Key::Tab => {
            if model.prompt.is_some() || model.view == View::Graph {
                Redraw::No
            } else {
                model.sort = model.sort.next();
                model.offset = 0;
                model.pan = None;
                Redraw::Rescan
            }
        }
        Key::CtrlU => {
            if let Some(prompt) = model.prompt.as_mut() {
                prompt.drain(..model.prompt_cursor);
                model.prompt_cursor = 0;
                Redraw::Frame
            } else {
                model.offset = model
                    .offset
                    .saturating_sub(model.page_rows().div_ceil(2));
                Redraw::Frame
            }
        }
        Key::CtrlD => {
            if model.prompt.is_some() {
                Redraw::No
            } else {
                model.offset = model
                    .offset
                    .saturating_add(model.page_rows().div_ceil(2));
                Redraw::Frame
            }
        }
        Key::CtrlW => {
            if model.prompt.is_some() {
                delete_prompt_word_before(model);
                Redraw::Frame
            } else {
                Redraw::No
            }
        }
        Key::Delete => {
            if let Some(prompt) = model.prompt.as_mut() {
                if model.prompt_cursor < prompt.len() {
                    let next = prompt[model.prompt_cursor..]
                        .chars()
                        .next()
                        .map_or(0, |character| character.len_utf8());
                    prompt.drain(model.prompt_cursor..model.prompt_cursor + next);
                }
                Redraw::Frame
            } else {
                Redraw::No
            }
        }
        Key::Text(text) => {
            if text.is_empty() {
                return Redraw::No;
            }
            // Character by character, like the old byte loop: each step
            // re-reads prompt state, so a pasted "/" followed by letters still
            // lands in the freshly opened prompt instead of toggling views.
            let mut redraw = Redraw::No;
            let mut encoded = [0u8; 4];
            for character in text.chars() {
                let slice = character.encode_utf8(&mut encoded);
                let step = if model.prompt.is_some() {
                    reduce_prompt_text(model, slice)
                } else {
                    reduce_normal_text(model, slice)
                };
                redraw = redraw.merge(step);
            }
            redraw
        }
    }
}

/// Printable input while the search prompt is open: everything lands in the
/// prompt buffer; view toggles and scrolling are suspended.
fn reduce_prompt_text(model: &mut Model, text: &str) -> Redraw {
    match text {
        "\r" | "\n" => {
            accept_prompt(model);
            Redraw::Frame
        }
        "\u{8}" | "\u{7f}" => {
            delete_prompt_char_before(model);
            Redraw::Frame
        }
        _ if text.chars().any(char::is_control) => Redraw::No,
        _ => {
            insert_prompt_text(model, text);
            Redraw::Frame
        }
    }
}

/// Single-character bindings when no prompt is open. Mirrors the old raw-byte
/// match arm for arm, including which keys do nothing.
fn reduce_normal_text(model: &mut Model, text: &str) -> Redraw {
    match text {
        "V" => match crate::preferences::path() {
            Ok(_) => {
                model.toggle_names = !model.toggle_names;
                Redraw::No
            }
            Err(error) => {
                model.notice = Some(format!("[V] cannot be saved: {error}"));
                Redraw::Frame
            }
        }
        "j" | "J" => {
            model.offset = model.offset.saturating_add(1);
            Redraw::Frame
        }
        "k" | "K" => {
            model.offset = model.offset.saturating_sub(1);
            Redraw::Frame
        }
        // Ctrl-D never reaches us as text (the decoder swallows it), but the
        // old `4 | b'd'` binding scrolled half a page, so both spellings stay.
        "d" | "\u{4}" => {
            model.offset = model
                .offset
                .saturating_add(model.page_rows().div_ceil(2));
            Redraw::Frame
        }
        // Likewise Ctrl-U arrives as `Key::CtrlU`; the old `21 | b'u'`
        // spelling is kept for the byte table's sake.
        "u" | "\u{15}" => {
            model.offset = model
                .offset
                .saturating_sub(model.page_rows().div_ceil(2));
            Redraw::Frame
        }
        "g" => {
            model.offset = 0;
            model.pan = None;
            Redraw::Frame
        }
        "G" => {
            model.offset = usize::MAX;
            Redraw::Frame
        }
        " " => {
            model.offset = model.offset.saturating_add(model.page_rows());
            Redraw::Frame
        }
        "/" => {
            model.prompt_origin = (model.offset, model.current_match);
            model.prompt = Some(String::new());
            model.prompt_cursor = 0;
            Redraw::Frame
        }
        "s" if model.view == View::Graph && model.history.target.is_none() && !model.history.scopes => {
            push_history_back(model);
            model.history_forward.clear();
            model.history.scopes = true;
            history_loading(model)
        }
        "o" if model.view == View::Graph && model.history.target.is_none() && !model.history.scopes => {
            model.history.limit = (model.history.limit + crate::history::PAGE).min(crate::history::MAX_COMMITS);
            Redraw::Rescan
        }
        "b" => {
            model.view = model.view.toggle(View::Branches);
            model.pan = None;
            Redraw::Rescan
        }
        "w" => {
            model.view = model.view.toggle(View::Worktrees);
            model.pan = None;
            Redraw::Rescan
        }
        "h" | "H" => {
            model.view = model.view.toggle(View::Graph);
            model.pan = None;
            Redraw::Rescan
        }
        "r" => {
            model.view = model.view.toggle(View::Processes);
            model.pan = None;
            Redraw::Rescan
        }
        // `q` quits only outside the prompt; with a prompt open it is
        // inserted by `reduce_prompt_text` and never reaches this arm.
        "q" | "Q" => {
            model.quit = true;
            Redraw::No
        }
        "n" => {
            model.pending_search = Some(SearchMove::Next);
            Redraw::Frame
        }
        "N" | "p" | "P" => {
            model.pending_search = Some(SearchMove::Previous);
            Redraw::Frame
        }
        _ => Redraw::No,
    }
}

fn prompt_cursor_left(model: &mut Model) {
    if let Some(prompt) = model.prompt.as_ref() {
        model.prompt_cursor = prompt[..model.prompt_cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index);
    }
}

fn prompt_cursor_right(model: &mut Model) {
    if let Some(prompt) = model.prompt.as_ref() {
        if let Some(character) = prompt[model.prompt_cursor..].chars().next() {
            model.prompt_cursor += character.len_utf8();
        }
    }
}

fn insert_prompt_text(model: &mut Model, text: &str) {
    if let Some(prompt) = model.prompt.as_mut() {
        prompt.insert_str(model.prompt_cursor, text);
        model.prompt_cursor += text.len();
    }
}

fn accept_prompt(model: &mut Model) {
    let prompt = model.prompt.take().unwrap_or_default();
    if !prompt.is_empty() {
        model.query = prompt;
        model.pending_search = Some(SearchMove::Best);
    }
}

fn cancel_prompt(model: &mut Model) {
    model.prompt = None;
    model.pending_search = Some(SearchMove::Restore {
        offset: model.prompt_origin.0,
        current_match: model.prompt_origin.1,
    });
}

fn delete_prompt_char_before(model: &mut Model) {
    let end = model.prompt_cursor;
    prompt_cursor_left(model);
    let start = model.prompt_cursor;
    if let Some(prompt) = model.prompt.as_mut() {
        prompt.drain(start..end);
    }
}

fn delete_prompt_word_before(model: &mut Model) {
    let end = model.prompt_cursor;
    let mut start = end;
    if let Some(prompt) = model.prompt.as_ref() {
        for whitespace in [true, false] {
            while let Some(character) = prompt[..start].chars().next_back() {
                if character.is_whitespace() != whitespace {
                    break;
                }
                start -= character.len_utf8();
            }
        }
    }
    if let Some(prompt) = model.prompt.as_mut() {
        prompt.drain(start..end);
    }
    model.prompt_cursor = start;
}

/// Resolve a changed query and any pending search movement against the ranked
/// matches, exactly as the old loop's post-processing did. Reports `Frame`
/// when the visible selection moved (or the query text itself changed).
fn settle_search(model: &mut Model, search: &mut SearchCache) -> Redraw {
    let before = (model.offset, model.current_match);
    let query_changed = search.query.as_str() != model.active_query();
    if query_changed {
        model.current_match = 0;
    }
    let matches = search.matches_for_revision(&model.rows, model.active_query(), model.revision);
    let pending = model.pending_search.take();
    if let Some(SearchMove::Restore { offset, current_match }) = pending {
        model.offset = offset;
        model.current_match = current_match.min(matches.len().saturating_sub(1));
    } else if matches.is_empty() {
        model.current_match = 0;
    } else {
        model.current_match %= matches.len();
        if let Some(movement) = pending {
            model.current_match = match movement {
                SearchMove::Best => 0,
                SearchMove::Next => (model.current_match + 1) % matches.len(),
                SearchMove::Previous => {
                    if model.current_match == 0 {
                        matches.len() - 1
                    } else {
                        model.current_match - 1
                    }
                }
                SearchMove::Restore { current_match, .. } => current_match,
            };
            model.offset = matches.line(model.current_match);
        } else if query_changed {
            model.offset = matches.line(0);
        }
    }
    if matches!(model.view, View::Graph | View::Worktrees | View::Branches) && !model.active_query().is_empty() && !matches.is_empty() {
        model.selected = Some(matches.line(model.current_match));
    }
    if query_changed || (model.offset, model.current_match) != before {
        Redraw::Frame
    } else {
        Redraw::No
    }
}

/// Keep the viewport inside the rows and the pan inside the widest row, using
/// the old loop's expressions verbatim.
fn history_loading(model: &mut Model) -> Redraw {
    model.rows = vec![crate::model::overview_row("Git history · loading…".into(), Some(model.geometry.1))];
    model.offset = 0;
    model.selected = None;
    model.hovered = None;
    model.query.clear();
    model.pan = None;
    model.revision = model.revision.wrapping_add(1);
    Redraw::Rescan
}

/// The wheel scrolls the file view; a selection it scrolls past moves to the nearest visible row,
/// so the selection never pulls the viewport back.
fn keep_file_selection_visible(model: &mut Model) {
    let Some(selected) = model.selected.filter(|_| model.view == View::Files) else { return; };
    let (_, footer, height) = model.layout();
    let first = model.offset.min(model.rows.len().saturating_sub(footer).saturating_sub(height));
    let last = first.saturating_add(model.page_rows()).min(model.rows.len());
    if selected < first {
        model.selected = (first..last).find(|&index| model.rows[index].path.is_some()).or(Some(selected));
    } else if selected >= last {
        model.selected = (first..last).rev().find(|&index| model.rows[index].path.is_some()).or(Some(selected));
    }
}

/// The file view always shows a highlight: kept where it was, else on the shown checkout in the
/// worktree band, else on the first tree row.
fn ensure_file_selection(model: &mut Model) {
    if model.view != View::Files || model.focus.is_some()
        || model.selected.and_then(|index| model.rows.get(index)).is_some_and(|row| selectable(View::Files, row)) {
        return;
    }
    let root: PathBuf = model.root.components().collect();
    if let Some(item) = model.band_items().iter().position(|path| path.as_ref().is_some_and(|path| path.components().collect::<PathBuf>() == root)) {
        model.focus = Some(Focus::Band(item));
    } else {
        model.selected = model.rows.iter().position(|row| selectable(View::Files, row));
    }
}

fn clamp_viewport(model: &mut Model) {
    ensure_file_selection(model);
    if matches!(model.view, View::Graph | View::Worktrees | View::Branches | View::Files) {
        if let Some(selected) = model.selected {
            if selected < model.offset { model.offset = selected; }
            if selected >= model.offset.saturating_add(model.page_rows()) {
                model.offset = selected.saturating_sub(model.page_rows() - 1);
            }
        }
    }
    let (_, footer, height) = model.layout();
    model.offset = model.offset.min(model.rows.len().saturating_sub(footer).saturating_sub(height));
    if let Some(pan) = model.pan.as_mut() {
        let max_width = model.rows.iter().map(|line| line.full_width).max().unwrap_or(0);
        *pan = (*pan).min(max_width.saturating_sub(model.geometry.1));
    }
}

fn scan_config(
    model: &Model,
    requested_depth: Option<usize>,
    verbose: bool,
    links: LinkMode,
) -> LiveScanConfig {
    LiveScanConfig {
        root: model.root.clone(),
        requested_depth,
        rows: model.geometry.0,
        columns: model.geometry.1,
        verbose,
        full_scan: model.full_scan,
        smart_names: model.smart_names,
        links,
        sort: model.sort,
        view: model.view,
        history: model.history.clone(),
        branch_offset: if model.view == View::Graph {
            0
        } else {
            model.offset
        },
    }
}

fn request_scan(
    scanner: &LiveScanner,
    model: &Model,
    requested_depth: Option<usize>,
    verbose: bool,
    links: LinkMode,
) {
    let config = scan_config(model, requested_depth, verbose, links);
    note_request(&config);
    scanner.request(config);
}

pub(super) fn view_commands(model: &Model) -> &str {
    if let Some(notice) = model.notice.as_ref().or(model.name_error.as_ref()) { return notice; }
    macro_rules! commands {
        ($base:literal) => {
            if model.smart_names { concat!($base, " [V] Verbose:on [q] Quit") }
            else { concat!($base, " [V] Verbose:off [q] Quit") }
        };
    }
    match model.view {
        View::Files if model.checkout_back.is_some() => commands!("Files · [←/Esc] Back [h] Git [w] Worktrees [b] Branches [r] Resources [/] Search"),
        View::Files => commands!("Files · [h] Git [w] Worktrees [b] Branches [r] Resources [/] Search"),
        View::Branches => commands!("Branches · [↑/↓] Select [Enter/→] Open [←/Esc] Files [w] Worktrees [/] Search"),
        View::Worktrees => commands!("Worktrees · [↑/↓] Select [Enter/→] Open [←/Esc] Files [b] Branches [/] Search"),
        View::Processes => commands!("Resources · [Esc] Files [r] Files [h] Git [w] Worktrees [/] Search"),
        View::Graph if model.history.scopes => commands!("Git scopes · [→] Select [←] Back [h] Files"),
        View::Graph if matches!(model.history.target, Some(crate::history::Action::Patch { .. })) => commands!("Git patch · [←] Back [→] Forward [/] Search [h] Files"),
        View::Graph if model.history.target.is_some() => commands!("Git commit · [→] Inspect/forward [←] Back [/] Search [h] Files"),
        View::Graph => commands!("Git history · [←] Files [→] Inspect/forward [s] Scope [o] Older [h] Files [/] Search"),
    }
}

fn draw(
    model: &Model,
    search: &mut SearchCache,
    match_indices: &mut Vec<usize>,
    highlighted: &mut String,
    frame_buffer: &mut String,
) {
    let matches = search.matches_for_revision(&model.rows, model.active_query(), model.revision);
    let current_match = matches.order.get(model.current_match).copied();
    draw_live_frame(
        model.geometry.0,
        model.geometry.1,
        &model.rows,
        model.offset,
        model.pan,
        matches!(model.view, View::Graph | View::Worktrees | View::Branches).then_some(model.selected).flatten(),
        (model.view == View::Files && model.focus.is_none()).then_some(model.selected).flatten(),
        model.focus.filter(|_| model.view == View::Files),
        model.hovered.zip(model.hover_range),
        view_commands(model),
        model.prompt.as_deref(),
        model.prompt_cursor,
        model.active_query(),
        &model.top_line,
        &model.totals,
        &model.changes,
        matches,
        current_match,
        match_indices,
        highlighted,
        frame_buffer,
    );
}

fn paint(
    model: &Model,
    search: &mut SearchCache,
    match_indices: &mut Vec<usize>,
    highlighted: &mut String,
    frame_buffer: &mut String,
    last_frame: &mut String,
    titled: &mut Option<PathBuf>,
) -> io::Result<()> {
    if titled.as_deref() != Some(model.root.as_path()) {
        // OSC 0 names the pane (tab/session label) and window after the shown checkout; the guard restores the caller's title.
        // The Linux console has no title and can print the payload as text.
        if std::env::var_os("TERM").is_none_or(|term| term != "linux") {
            let title = format!("\x1b]0;{}\x07", crate::render::window_title(&model.root));
            let mut stdout = io::stdout().lock();
            io::Write::write_all(&mut stdout, title.as_bytes())?;
            io::Write::flush(&mut stdout)?;
        }
        *titled = Some(model.root.clone());
    }
    draw(model, search, match_indices, highlighted, frame_buffer);
    // A frame identical to the one on screen (an off-screen age label turning over, an
    // unchanged occupancy or snapshot) costs no terminal write.
    if frame_buffer == last_frame {
        return Ok(());
    }
    let mut stdout = io::stdout().lock();
    io::Write::write_all(&mut stdout, frame_buffer.as_bytes())?;
    io::Write::flush(&mut stdout)?;
    std::mem::swap(frame_buffer, last_frame);
    Ok(())
}

/// Run live mode: one owned [`Model`], one channel, one reducer. The scanner and the
/// key/signal decoder each own a `Sender<Event>` clone and wake this thread; there is
/// no polling loop and no shared input lock.
pub(crate) fn run_live_loop(
    root: &Path,
    requested_depth: Option<usize>,
    verbose: bool,
    links: LinkMode,
    sort: SortMode,
    full_scan: bool,
    processes: bool,
    history: bool,
    rows: Vec<TreeLine>,
) -> io::Result<()> {
    // Without a configuration directory the toggle stays off and `V` says why; this path never exists.
    let preference = crate::preferences::path().unwrap_or_else(|_| "/nonexistent/smart-names".into());
    // Only live Git children can be cancelled, so only they get their own process group.
    crate::git_process::mark_live();
    let mut terminal_guard = TerminalGuard::enter();
    let (events, live) = mpsc::channel::<Event>();
    let quit = Arc::new(AtomicBool::new(false));
    let mut model = Model::new(terminal_dimensions(), sort);
    model.root = root.to_path_buf();
    model.full_scan = full_scan;
    if history {
        model.view = View::Graph;
        model.displayed = View::Graph;
    } else if processes {
        model.view = View::Processes;
        model.displayed = View::Processes;
    }
    model.rows = rows;
    let problems = crate::settings::problems(1);
    model.notice = (!problems.is_empty()).then(|| problems.join(" · "));
    let mut search = SearchCache::default();
    let scanner = spawn_live_scanner(root.to_path_buf(), preference, Arc::clone(&quit), events.clone());
    spawn_input_thread(events.clone(), Arc::clone(&quit));
    let mut match_indices = Vec::new();
    let mut highlighted = String::new();
    let mut frame_buffer = String::new();
    let mut last_frame = String::new();
    let mut titled = None;
    // The first request plus the first paint mirror the old loop's initial
    // `dirty = true` iteration over the placeholder rows.
    request_scan(&scanner, &model, requested_depth, verbose, links);
    if let Err(error) = paint(&model, &mut search, &mut match_indices, &mut highlighted, &mut frame_buffer, &mut last_frame, &mut titled) {
        shut_down(&quit, &mut terminal_guard, &scanner);
        return Err(error);
    }
    for event in live {
        if crate::signal_requested() || quit.load(Ordering::Relaxed) || model.quit {
            break;
        }
        let redraw = match event {
            Event::Quit => break,
            event @ (Event::Suspend | Event::Resume) => {
                if matches!(event, Event::Suspend) {
                    terminal_guard.suspend();
                    // Returns after `fg`, or at once when no shell could ever resume the group.
                    crate::stop_self();
                } else {
                    scanner.resumed();
                }
                terminal_guard.resume();
                last_frame.clear(); // the re-entered alternate screen is blank
                titled = None; // the guard popped our title on suspend
                let (rows, columns) = terminal_dimensions();
                let resized = if model.geometry == (rows, columns) { Redraw::No } else {
                    reduce(&mut model, Event::Resize(rows, columns), &scanner, &mut search)
                };
                resized.merge(Redraw::Frame)
            }
            event => reduce(&mut model, event, &scanner, &mut search),
        };
        if model.quit {
            break;
        }
        match redraw {
            Redraw::No => {}
            Redraw::Frame | Redraw::Rescan => {
                let next = model.view;
                if switch_live_view(&mut model, next) {
                    model.revision = model.revision.wrapping_add(1);
                }
                if matches!(redraw, Redraw::Rescan) {
                    request_scan(&scanner, &model, requested_depth, verbose, links);
                }
                if let Err(error) = paint(&model, &mut search, &mut match_indices, &mut highlighted, &mut frame_buffer, &mut last_frame, &mut titled) {
                    shut_down(&quit, &mut terminal_guard, &scanner);
                    return Err(error);
                }
            }
        }
    }
    shut_down(&quit, &mut terminal_guard, &scanner);
    Ok(())
}

/// Restores the terminal and default signal actions before joining the worker, so a worker stuck
/// in a blocking syscall can never leave the terminal raw and a second Ctrl-C still kills.
fn shut_down(quit: &AtomicBool, terminal_guard: &mut TerminalGuard, scanner: &LiveScanner) {
    quit.store(true, Ordering::Relaxed);
    terminal_guard.suspend();
    crate::release_signals();
    scanner.finish();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_model() -> Model {
        Model::new((24, 80), SortMode::Git)
    }

    fn text_key(text: &str) -> Key {
        Key::Text(text.to_owned())
    }

    #[test]
    fn occupancy_updates_cached_and_parent_views_without_requesting_git_scans() {
        let quit = Arc::new(AtomicBool::new(false));
        let (events, _receiver) = mpsc::channel();
        let scanner = spawn_live_scanner("/unused".into(), "/unused/smart-names".into(), Arc::clone(&quit), events);
        let row = || {
            let mut row = crate::model::overview_row("  worker".into(), None);
            row.worktree_identity = Some(Box::new(crate::model::WorktreeIdentity {
                path: "/repo/worker".into(), end: row.display.len(), full_end: None,
                marker: Some(' '), current: false, occupied: false,
            }));
            row
        };
        let mut model = test_model();
        model.rows.push(row());
        model.cached[View::Worktrees.index()].push(row());
        let mut parent = test_model();
        parent.rows.push(row());
        model.checkout_back = Some(Box::new(parent));
        let occupied = std::collections::HashSet::from(["/repo/worker".into()]);
        let mut search = SearchCache::default();
        assert_eq!(reduce(&mut model, Event::Occupancy(occupied.clone()), &scanner, &mut search), Redraw::Frame);
        assert!(model.rows[0].display.contains('●'));
        assert!(model.cached[View::Worktrees.index()][0].display.contains('●'));
        assert!(model.checkout_back.as_ref().unwrap().rows[0].display.contains('●'));
        assert_eq!(reduce(&mut model, Event::Occupancy(occupied), &scanner, &mut search), Redraw::No);
        assert_eq!(reduce(&mut model, Event::Occupancy(Default::default()), &scanner, &mut search), Redraw::Frame);
        assert_eq!(model.rows[0].display, "  worker");
        assert_eq!(model.cached[View::Worktrees.index()][0].display, "  worker");
        assert_eq!(model.checkout_back.as_ref().unwrap().rows[0].display, "  worker");
        quit.store(true, Ordering::Relaxed);
        scanner.finish();
    }

    #[test]
    fn checkout_viewport_moves_request_new_git_details() {
        let quit = Arc::new(AtomicBool::new(false));
        let (events, _receiver) = mpsc::channel();
        let scanner = spawn_live_scanner("/unused".into(), "/unused/smart-names".into(), Arc::clone(&quit), events);
        for view in [View::Worktrees, View::Branches] {
            let mut model = test_model();
            model.view = view;
            model.displayed = view;
            for index in 0..50 {
                let mut row = crate::model::overview_row(format!("checkout-{index}"), None);
                row.checkout = Some(format!("/checkout-{index}").into());
                model.rows.push(row);
            }
            model.selected = Some(0);
            let mut search = SearchCache::default();
            assert_eq!(reduce(&mut model, Event::Key(Key::End), &scanner, &mut search), Redraw::Rescan);
            assert_eq!(model.selected, Some(49));
            assert_eq!(reduce(&mut model, Event::Key(text_key("/checkout-0")), &scanner, &mut search), Redraw::Rescan);
            assert_eq!(model.selected, Some(0));
        }
        quit.store(true, Ordering::Relaxed);
        scanner.finish();
    }

    #[test]
    fn naming_mode_survives_navigation_and_does_not_toggle_inside_search() {
        let mut model = test_model();
        model.root = "/repo".into();
        model.view = View::Worktrees;
        model.displayed = View::Worktrees;
        let mut row = crate::model::overview_row("worktrees/feature · feature".into(), None);
        row.checkout = Some("/repo/worktrees/feature".into());
        model.rows.push(row);
        model.selected = Some(0);
        let original = scan_config(&model, None, false, LinkMode::Never);
        assert!(!model.smart_names);
        reduce_key(&mut model, text_key("V"));
        assert!(std::mem::take(&mut model.toggle_names));
        apply_name_mode(&mut model, Ok(true));
        assert!(!scan_config(&model, None, false, LinkMode::Never).same_layout(&original));
        reduce_key(&mut model, Key::Enter);
        assert!(model.smart_names);
        apply_name_mode(&mut model, Err("read only".into()));
        assert!(model.smart_names, "a save failure must not silently turn the setting off");
        apply_name_mode(&mut model, Ok(false));
        reduce_key(&mut model, Key::Left);
        assert!(!model.smart_names && model.name_error.is_none());
        assert_eq!(model.view, View::Worktrees);
        reduce_key(&mut model, text_key("/V"));
        assert_eq!(model.prompt.as_deref(), Some("V"));
        assert!(!model.toggle_names);
    }

    #[test]
    fn navigation_stacks_stay_bounded_over_long_sessions() {
        let mut model = test_model();
        model.view = View::Worktrees;
        model.displayed = View::Worktrees;
        for _ in 0..CHECKOUT_DEPTH + 8 {
            let mut row = crate::model::overview_row("/repo".into(), None);
            row.checkout = Some("/repo".into());
            model.rows = vec![row];
            model.selected = Some(0);
            assert_eq!(open_checkout(&mut model), Redraw::Rescan);
        }
        let (mut depth, mut level) = (0, model.checkout_back.as_deref());
        while let Some(previous) = level {
            depth += 1;
            level = previous.checkout_back.as_deref();
        }
        assert_eq!(depth, CHECKOUT_DEPTH);
        for _ in 0..HISTORY_DEPTH + 10 {
            push_history_back(&mut model);
        }
        assert_eq!(model.history_back.len(), HISTORY_DEPTH);
    }

    #[test]
    fn wrapped_checkout_rows_select_once_but_continuation_clicks_open() {
        let mut model = test_model();
        model.view = View::Worktrees;
        model.displayed = View::Worktrees;
        for (path, continuation) in [("/one", false), ("/one", true), ("/two", false)] {
            let mut row = crate::model::overview_row(path.into(), None);
            row.checkout = Some(path.into());
            row.checkout_continuation = continuation;
            model.rows.push(row);
        }
        model.selected = Some(0);
        reduce_key(&mut model, Key::Down);
        assert_eq!(model.selected, Some(2));
        reduce_key(&mut model, Key::Up);
        assert_eq!(model.selected, Some(0));
        let row = model.layout().0 + 2;
        reduce_key(&mut model, Key::Mouse { column: 3, row, click: true });
        assert_eq!(model.root, Path::new("/one"));
    }

    #[test]
    fn checkout_navigation_preserves_parent_and_opens_main() {
        for view in [View::Worktrees, View::Branches] {
            let mut model = test_model();
            model.root = "/repo".into();
            model.view = view;
            model.displayed = view;
            for (label, path) in [("heading", None), ("main", Some("/repo")),
                ("missing", None), ("feature", Some("/external/feature"))] {
                let mut row = crate::model::overview_row(label.into(), Some(80));
                row.checkout = path.map(Into::into);
                model.rows.push(row);
            }
            model.selected = Some(1);
            reduce_key(&mut model, Key::Down);
            assert_eq!(model.selected, Some(3), "skip headings and unavailable checkouts");
            model.offset = 1;
            model.pan = Some(8);
            model.query = "feature".into();
            let parent_config = scan_config(&model, None, false, LinkMode::Never);
            assert_eq!(reduce_key(&mut model, Key::Right), Redraw::Rescan);
            assert_eq!(model.root, Path::new("/external/feature"));
            assert_eq!(model.view, View::Files);
            assert!(model.query.is_empty() && model.pan.is_none());
            assert!(!scan_config(&model, None, false, LinkMode::Never).same_layout(&parent_config),
                "snapshots from the parent checkout must be rejected");
            model.geometry = (18, 60);
            assert_eq!(reduce_key(&mut model, Key::Left), Redraw::Rescan);
            assert_eq!(model.root, Path::new("/repo"));
            assert_eq!(model.view, view);
            assert_eq!((model.offset, model.selected, model.pan), (1, Some(3), Some(8)));
            assert_eq!(model.query, "feature");
            assert_eq!(model.geometry, (18, 60));
            reduce_key(&mut model, Key::Up);
            assert_eq!(model.selected, Some(1));
            assert_eq!(reduce_key(&mut model, Key::Enter), Redraw::Rescan);
            assert_eq!(model.root, Path::new("/repo"), "main opens even at the same root");
            assert_eq!(model.view, View::Files);
            reduce_key(&mut model, Key::Escape);
            assert_eq!(model.view, view);
            assert_eq!(model.selected, Some(1));
            assert!(model.checkout_back.is_none());
        }
    }

    #[test]
    fn checkout_click_opens_row_and_prompt_escape_stays_in_checkout() {
        let mut model = test_model();
        model.root = "/repo".into();
        model.view = View::Worktrees;
        model.displayed = View::Worktrees;
        model.rows.push(crate::model::overview_row("WORKTREE".into(), Some(80)));
        let mut row = crate::model::overview_row("feature".into(), Some(80));
        row.checkout = Some("/repo/feature".into());
        model.rows.push(row);
        let row = model.layout().0 + 2;
        assert_eq!(reduce_key(&mut model, Key::Mouse { column: 5, row, click: true }), Redraw::Rescan);
        assert_eq!(model.root, Path::new("/repo/feature"));
        reduce_key(&mut model, text_key("/"));
        reduce_key(&mut model, text_key("file"));
        reduce_key(&mut model, Key::Escape);
        assert_eq!(model.view, View::Files);
        assert_eq!(model.root, Path::new("/repo/feature"));
        reduce_key(&mut model, Key::Escape);
        assert_eq!(model.view, View::Worktrees);
        assert_eq!(model.root, Path::new("/repo"));
        assert_eq!(model.selected, Some(1));
    }

    #[test]
    fn history_navigation_restores_selection_and_bounds_parent_back_stack() {
        use crate::history::{Action, Request};
        let mut model = test_model();
        model.view = View::Graph;
        model.displayed = View::Graph;
        let oid = "a".repeat(40);
        let mut row = crate::model::overview_row("commit".into(), Some(80));
        row.history = Some(Action::Commit { oid: oid.clone(), parent: 0 });
        model.rows = vec![row];
        model.selected = Some(0);
        assert_eq!(reduce_key(&mut model, Key::Enter), Redraw::Rescan);
        assert_eq!(model.history_back.len(), 1);
        let mut row = crate::model::overview_row("parent".into(), Some(80));
        row.history = Some(Action::Commit { oid, parent: 1 });
        model.rows = vec![row]; model.selected = Some(0);
        reduce_key(&mut model, Key::Enter);
        assert_eq!(model.history_back.len(), 1, "parent comparisons stay at the same navigation depth");
        reduce_key(&mut model, Key::Escape);
        assert_eq!(model.history, Request::default());
        assert_eq!(model.selected, Some(0));
        reduce_key(&mut model, text_key("s"));
        let mut row = crate::model::overview_row("HEAD".into(), Some(80));
        row.history = Some(Action::Scope("HEAD".into()));
        model.rows = vec![row]; model.selected = Some(0);
        reduce_key(&mut model, Key::Enter);
        assert!(model.history_back.is_empty());
        assert_eq!(model.history.scope.as_deref(), Some("HEAD"));
        for _ in 0..20 { reduce_key(&mut model, text_key("o")); }
        assert_eq!(model.history.limit, crate::history::MAX_COMMITS);
        assert!(view_commands(&model).contains("[h] Files"));
    }

    #[test]
    fn file_selector_opens_diffs_and_folders_and_returns_to_the_same_row() {
        use crate::history::Action;
        let folder = std::env::temp_dir().join(format!("st-selector-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file_row = |path: &str, changed: bool| {
            let mut row = crate::model::overview_row(path.into(), Some(80));
            row.path = Some(PathBuf::from(path));
            row.git_occupied = changed;
            row
        };
        let mut model = test_model();
        let mut folder_row = file_row("folder", false);
        folder_row.path = Some(folder.clone());
        model.rows = vec![crate::model::overview_row("TREE".into(), Some(80)), file_row("/repo/clean.rs", false),
            file_row("/repo/new.rs", true), folder_row];
        // Arrows select tree rows instead of scrolling; a clean file opens its history.
        reduce_key(&mut model, Key::Down);
        assert_eq!(model.selected, Some(1));
        assert_eq!(reduce_key(&mut model, Key::Enter), Redraw::Rescan);
        assert_eq!(model.history.target, Some(Action::Working { path: "/repo/clean.rs".into(), untracked: false }));
        reduce_key(&mut model, Key::Escape);
        let next = model.view;
        switch_live_view(&mut model, next);
        assert_eq!(model.selected, Some(1));
        // An untracked change opens as a working-tree diff; Esc comes back to the same row.
        reduce_key(&mut model, text_key("j"));
        assert_eq!(reduce_key(&mut model, Key::Enter), Redraw::Rescan);
        assert_eq!(model.view, View::Graph);
        assert_eq!(model.history.target, Some(Action::Working { path: "/repo/new.rs".into(), untracked: true }));
        assert_eq!(reduce_key(&mut model, Key::Escape), Redraw::Rescan);
        let next = model.view;
        switch_live_view(&mut model, next);
        assert_eq!((model.view, model.selected, model.history.target.clone()), (View::Files, Some(2), None));
        // A folder opens as its own live view; Left returns with the selection intact.
        reduce_key(&mut model, Key::Down);
        assert_eq!(reduce_key(&mut model, Key::Enter), Redraw::Rescan);
        assert_eq!(model.root, folder);
        assert_eq!(reduce_key(&mut model, Key::Left), Redraw::Rescan);
        assert_eq!(model.selected, Some(3));
        std::fs::remove_dir(&folder).unwrap();
    }

    #[test]
    fn escape_returns_through_inspection_to_files_without_quitting() {
        use crate::history::{Action, Request};
        let mut model = test_model();
        model.view = View::Graph;
        let graph = Request::default();
        let commit = Request { target: Some(Action::Commit { oid: "a".repeat(40), parent: 0 }), ..graph.clone() };
        model.history_back = vec![(graph.clone(), 4, Some(4)), (commit.clone(), 2, Some(2))];
        model.history.target = Some(Action::Patch { oid: "a".repeat(40), base: None, path: "file".into() });
        model.query = "accepted search".into();
        model.pan = Some(8);
        assert_eq!(reduce_key(&mut model, Key::Escape), Redraw::Rescan);
        assert_eq!(model.history, commit);
        assert!(model.query.is_empty() && model.pan.is_none());
        reduce_key(&mut model, Key::Escape);
        assert_eq!(model.history, graph);
        assert_eq!(model.view, View::Graph);
        reduce_key(&mut model, Key::Escape);
        assert_eq!(model.view, View::Files);
        // The file selector stays; Esc in files does nothing.
        assert_eq!(reduce_key(&mut model, Key::Escape), Redraw::No);
        assert!(model.selected.is_some());
        assert!(!model.quit);
        for view in [View::Branches, View::Worktrees, View::Processes] {
            model.view = view;
            assert_eq!(reduce_key(&mut model, Key::Escape), Redraw::Rescan);
            assert_eq!(model.view, View::Files);
        }
    }

    #[test]
    fn mouse_hover_and_click_use_visible_hash_cells_and_enter_navigation() {
        let mut model = test_model();
        model.view = View::Graph;
        model.displayed = View::Graph;
        let mut row = crate::model::overview_row("● abcdef0 subject".into(), Some(80));
        row.history = Some(crate::history::Action::Commit { oid: "a".repeat(40), parent: 0 });
        row.history_hit = Some((2, 9));
        model.rows = vec![crate::model::overview_row("heading".into(), Some(80)), row];
        model.selected = Some(1);
        let mouse = |column, click| Key::Mouse { column, row: 3, click };
        assert_eq!(reduce_key(&mut model, mouse(5, false)), Redraw::Frame);
        assert_eq!(model.hovered, Some(1));
        assert_eq!(reduce_key(&mut model, mouse(5, false)), Redraw::No);
        assert_eq!(reduce_key(&mut model, mouse(12, true)), Redraw::Frame);
        assert!(model.history.target.is_none(), "subject clicks do not inspect a commit");
        model.pan = Some(2);
        assert_eq!(reduce_key(&mut model, mouse(3, true)), Redraw::Rescan);
        assert!(matches!(model.history.target, Some(crate::history::Action::Commit { .. })));
        assert_eq!(model.history_back.len(), 1);
        reduce_key(&mut model, Key::Escape);
        assert!(model.history.target.is_none());
    }

    #[test]
    fn git_arrows_inspect_go_back_and_restore_forward_path() {
        let mut model = test_model();
        model.view = View::Graph;
        let commit = crate::history::Action::Commit { oid: "a".repeat(40), parent: 0 };
        let mut row = crate::model::overview_row("commit".into(), Some(80));
        row.history = Some(commit.clone());
        model.rows = vec![row]; model.selected = Some(0);
        assert_eq!(reduce_key(&mut model, Key::Right), Redraw::Rescan);
        assert_eq!(model.history.target, Some(commit.clone()));
        let patch = crate::history::Action::Patch { oid: "a".repeat(40), base: None, path: "file".into() };
        let mut row = crate::model::overview_row("file".into(), Some(80)); row.history = Some(patch.clone());
        model.rows = vec![row]; model.selected = Some(0);
        reduce_key(&mut model, Key::Right);
        assert_eq!(model.history.target, Some(patch.clone()));
        reduce_key(&mut model, Key::Left);
        assert_eq!(model.history.target, Some(commit.clone()));
        reduce_key(&mut model, Key::Left);
        assert!(model.history.target.is_none());
        assert_eq!(model.history_forward.len(), 2);
        reduce_key(&mut model, Key::Right);
        assert_eq!(model.history.target, Some(commit));
        reduce_key(&mut model, Key::Right);
        assert_eq!(model.history.target, Some(patch));
        assert!(model.history_forward.is_empty());
        reduce_key(&mut model, Key::Left);
        reduce_key(&mut model, Key::Left);
        reduce_key(&mut model, Key::Left);
        assert_eq!(model.view, View::Files);
        model.view = View::Graph;
        model.prompt = Some("query".into()); model.prompt_cursor = 5;
        reduce_key(&mut model, Key::Left);
        assert_eq!(model.prompt_cursor, 4);
        assert_eq!(model.view, View::Graph);
    }

    #[test]
    fn table_heading_hover_and_click_open_corresponding_views() {
        let mut model = test_model();
        let mut heading = crate::model::overview_row("  WORKTREE                    BRANCH".into(), Some(80));
        heading.navigation = Some(vec![(View::Worktrees, 2, 10), (View::Branches, 30, 36)].into_boxed_slice());
        model.rows = vec![heading];
        let mouse = |column, click| Key::Mouse { column, row: 2, click };
        assert_eq!(reduce_key(&mut model, mouse(3, false)), Redraw::Frame);
        assert_eq!(model.hover_range, Some((2, 10)));
        assert_eq!(reduce_key(&mut model, mouse(31, false)), Redraw::Frame);
        assert_eq!(model.hover_range, Some((30, 36)));
        assert_eq!(reduce_key(&mut model, mouse(31, true)), Redraw::Rescan);
        assert_eq!(model.view, View::Branches);
        reduce_key(&mut model, Key::Escape);
        reduce_key(&mut model, mouse(3, true));
        assert_eq!(model.view, View::Worktrees);
        reduce_key(&mut model, Key::Escape);
        let mut heading = crate::model::overview_row("GIT DIFF TREE".into(), Some(80));
        heading.navigation = Some(vec![(View::Graph, 0, 3)].into_boxed_slice());
        model.rows = vec![heading];
        reduce_key(&mut model, mouse(1, true));
        assert_eq!(model.view, View::Graph);
    }

    #[test]
    fn up_from_the_tree_walks_the_worktree_band_and_opens_a_worktree() {
        let other = std::env::temp_dir().join(format!("st-band-{}", std::process::id()));
        std::fs::create_dir_all(&other).unwrap();
        let identity = |path: &Path| Some(crate::model::WorktreeIdentity {
            path: path.to_path_buf(), end: 0, full_end: None, marker: None, current: false, occupied: false });
        let mut model = test_model();
        model.geometry = (30, 100);
        model.root = PathBuf::from("/repo");
        let mut tree = crate::model::overview_row("a.txt".into(), Some(100));
        tree.path = Some(PathBuf::from("/repo/a.txt"));
        model.rows = vec![crate::model::overview_row("TREE".into(), Some(100)), tree];
        model.rows[0].repository_panel = Some(Arc::new(crate::model::RepositoryPanel {
            width: 20, columns: 100, worktrees: vec!["WORKTREES".into(), "• other".into(), "› ./".into()],
            worktree_ends: vec![2, 3], worktree_identities: vec![None, identity(&other), identity(Path::new("/repo"))],
            branches: vec![], sections: vec![],
        }));
        reduce_key(&mut model, Key::Down);
        assert_eq!(model.selected, Some(1));
        // Up from the first tree row lands on the nearest worktree, then climbs.
        reduce_key(&mut model, Key::Up);
        assert_eq!(model.focus, Some(Focus::Band(2)));
        reduce_key(&mut model, text_key("k"));
        assert_eq!(model.focus, Some(Focus::Band(1)));
        // Down past the last entry returns to the tree.
        reduce_key(&mut model, Key::Down);
        reduce_key(&mut model, Key::Down);
        assert_eq!((model.focus, model.selected), (None, Some(1)));
        // Enter opens the selected worktree in place; Left comes back.
        reduce_key(&mut model, Key::Up);
        reduce_key(&mut model, Key::Up);
        assert_eq!(reduce_key(&mut model, Key::Enter), Redraw::Rescan);
        assert_eq!(model.root, other);
        reduce_key(&mut model, Key::Left);
        assert_eq!((model.root.as_path(), model.focus), (Path::new("/repo"), Some(Focus::Band(1))));
        // Above the entries, the heading opens the worktree view.
        reduce_key(&mut model, Key::Up);
        assert_eq!(model.focus, Some(Focus::Band(0)));
        assert_eq!((reduce_key(&mut model, Key::Enter), model.view), (Redraw::Rescan, View::Worktrees));
        model.view = View::Files;
        // With no prior highlight, the file view starts on the shown checkout in the band.
        model.focus = None;
        model.selected = None;
        clamp_viewport(&mut model);
        assert_eq!(model.focus, Some(Focus::Band(2)));
        std::fs::remove_dir(&other).unwrap();
    }

    #[test]
    fn arrows_cross_between_tree_panel_and_totals_and_enter_inspects() {
        let mut model = test_model();
        model.geometry = (22, 100);
        model.totals = vec!["TOTALS  ADDED  MODIFIED".into(), "           +3         1".into()];
        let mut rows: Vec<_> = (0..6).map(|index| {
            let mut row = crate::model::overview_row(format!("f{index}"), Some(100));
            row.path = Some(PathBuf::from(format!("/repo/f{index}")));
            row.git_occupied = false;
            row
        }).collect();
        let (status, diff) = crate::render::git_columns(Some(100));
        let commit = crate::history::Action::Commit { oid: "c".repeat(40), parent: 0 };
        rows[0].repository_panel = Some(Arc::new(crate::model::RepositoryPanel {
            width: status + diff, columns: 100, worktrees: vec![], worktree_ends: vec![], worktree_identities: vec![],
            branches: vec!["BRANCHES (1) [b]".into(), "○ topic".into()],
            sections: vec![crate::model::PanelSection { view: Some(View::Graph),
                lines: vec!["RECENT COMMITS [h]".into(), "now ccccccc fix".into()], actions: vec![None, Some(commit.clone())] }],
        }));
        model.rows = rows;
        model.selected = Some(4);
        // Left crosses to the panel line beside the row: rows 0-1 branches, 3-4 commits.
        reduce_key(&mut model, Key::Left);
        assert_eq!(model.focus, Some(Focus::Panel(Some(0), 1)));
        reduce_key(&mut model, Key::Up);
        reduce_key(&mut model, Key::Up);
        assert_eq!(model.focus, Some(Focus::Panel(None, 1)));
        reduce_key(&mut model, Key::Right);
        assert_eq!((model.focus, model.selected), (None, Some(1)));
        // Enter on a commit inspects it full screen; Esc restores the history state and files.
        reduce_key(&mut model, Key::Left);
        reduce_key(&mut model, Key::Down);
        reduce_key(&mut model, Key::Down);
        reduce_key(&mut model, Key::Down);
        assert_eq!(model.focus, Some(Focus::Panel(Some(0), 1)));
        assert_eq!(reduce_key(&mut model, Key::Enter), Redraw::Rescan);
        assert_eq!((model.view, model.history.target.clone()), (View::Graph, Some(commit)));
        reduce_key(&mut model, Key::Escape);
        switch_live_view(&mut model, View::Files);
        assert_eq!((model.view, model.history.target.clone()), (View::Files, None));
        // Up from the first tree row with no band reaches the totals; Right walks the cells.
        model.focus = None;
        model.selected = Some(0);
        reduce_key(&mut model, Key::Up);
        assert_eq!(model.focus, Some(Focus::Totals(0)));
        reduce_key(&mut model, Key::Right);
        reduce_key(&mut model, Key::Right);
        reduce_key(&mut model, Key::Right);
        assert_eq!(model.focus, Some(Focus::Totals(2)));
        reduce_key(&mut model, Key::Enter);
        assert_eq!(model.history.target, Some(crate::history::Action::Changes("MODIFIED".into())));
        reduce_key(&mut model, Key::Left);
        switch_live_view(&mut model, View::Files);
        assert_eq!((model.view, model.focus), (View::Files, Some(Focus::Totals(2))));
        reduce_key(&mut model, Key::Down);
        assert_eq!((model.focus, model.selected), (None, Some(0)));
    }

    #[test]
    fn left_panels_accept_clicks_only_inside_their_visible_region() {
        let mut model = test_model();
        model.geometry = (22, 100);
        model.rows = (0..20).map(|_| crate::model::overview_row(String::new(), None)).collect();
        let (status, diff) = crate::render::git_columns(Some(model.geometry.1));
        model.rows[0].repository_panel = Some(Arc::new(crate::model::RepositoryPanel {
            width: status + diff, columns: 100, worktrees: vec!["WORKTREES".into()], worktree_ends: vec![], worktree_identities: vec![],
            branches: vec!["BRANCHES (1) [b]".into(), "○ unattached".into()],
            sections: vec![],
        }));
        let click = |column, row| Key::Mouse { column, row, click: true };
        reduce_key(&mut model, click(status + diff + 1, 14));
        assert_eq!(model.view, View::Files, "tree clicks are not panel clicks");
        reduce_key(&mut model, click(1, 2));
        assert_eq!(model.view, View::Worktrees);
        model.view = View::Files;
        reduce_key(&mut model, click(1, 4));
        assert_eq!(model.view, View::Branches);
        model.view = View::Files;
        model.rows[17].git_occupied = true;
        reduce_key(&mut model, click(1, 20));
        assert_eq!(model.view, View::Files, "a vanished panel cannot intercept changed rows");
        model.rows[17].git_occupied = false;
        model.pan = Some(0);
        reduce_key(&mut model, click(1, 20));
        assert_eq!(model.view, View::Files, "horizontal viewing hides panel hit targets");
        model.pan = None;
        model.geometry.1 = 80;
        reduce_key(&mut model, click(1, 20));
        assert_eq!(model.view, View::Files, "stale panel widths cannot intercept clicks after resize");
        model.geometry.1 = 100;
        model.rows.push(crate::model::overview_row("… 3 more worktrees".into(), None));
        reduce_key(&mut model, click(1, 21));
        assert_eq!(model.view, View::Files, "the pinned overflow notice is not part of a panel");
        model.rows.pop();
        Arc::get_mut(model.rows[0].repository_panel.as_mut().unwrap()).unwrap().sections = vec![
            crate::model::PanelSection { view: Some(View::Graph), lines: vec!["RECENT COMMITS [h]".into(), "now abc fix".into()], actions: vec![] },
            crate::model::PanelSection { view: None, lines: vec!["RECENTLY CHANGED".into(), "now a.rs".into()], actions: vec![] },
        ];
        reduce_key(&mut model, click(1, 6));
        assert_eq!(model.view, View::Graph, "recent commits open the history view");
        model.view = View::Files;
        reduce_key(&mut model, click(1, 9));
        assert_eq!(model.view, View::Files, "recent files leave clicks to their terminal links");
        Arc::get_mut(model.rows[0].repository_panel.as_mut().unwrap()).unwrap().sections.clear();
        Arc::get_mut(model.rows[0].repository_panel.as_mut().unwrap()).unwrap().branches.clear();
        reduce_key(&mut model, click(1, 4));
        assert_eq!(model.view, View::Files, "an empty branch inventory has no click target");
    }

    #[test]
    fn pressing_w_twice_returns_to_files() {
        let mut model = test_model();
        assert_eq!(reduce_key(&mut model, text_key("w")), Redraw::Rescan);
        assert_eq!(model.view, View::Worktrees);
        assert_eq!(reduce_key(&mut model, text_key("w")), Redraw::Rescan);
        assert_eq!(model.view, View::Files);
    }

    #[test]
    fn pressing_b_while_in_worktrees_lands_on_branches() {
        let mut model = test_model();
        reduce_key(&mut model, text_key("w"));
        assert_eq!(model.view, View::Worktrees);
        assert_eq!(reduce_key(&mut model, text_key("b")), Redraw::Rescan);
        assert_eq!(model.view, View::Branches);
    }

    #[test]
    fn slash_opens_prompt_and_letters_land_in_prompt() {
        let mut model = test_model();
        reduce_key(&mut model, text_key("/"));
        assert_eq!(model.prompt, Some(String::new()));
        // `b`/`w`/`h` must not toggle views while editing.
        reduce_key(&mut model, text_key("b"));
        reduce_key(&mut model, text_key("w"));
        assert_eq!(model.prompt, Some("bw".to_owned()));
        assert_eq!(model.view, View::Files);
    }

    #[test]
    fn enter_on_non_empty_prompt_accepts_query() {
        let mut model = test_model();
        reduce_key(&mut model, text_key("/"));
        reduce_key(&mut model, text_key("x"));
        reduce_key(&mut model, Key::Enter);
        assert_eq!(model.query, "x");
        assert_eq!(model.prompt, None);
        assert!(matches!(model.pending_search, Some(SearchMove::Best)));
    }

    #[test]
    fn escape_with_prompt_open_restores_prompt_origin() {
        let mut model = test_model();
        model.offset = 7;
        model.current_match = 2;
        reduce_key(&mut model, text_key("/"));
        assert_eq!(model.prompt_origin, (7, 2));
        reduce_key(&mut model, text_key("z"));
        reduce_key(&mut model, Key::Escape);
        assert_eq!(model.prompt, None);
        assert!(matches!(
            model.pending_search,
            Some(SearchMove::Restore {
                offset: 7,
                current_match: 2
            })
        ));
    }

    #[test]
    fn q_quits_only_outside_prompt() {
        let mut model = test_model();
        assert_eq!(reduce_key(&mut model, text_key("q")), Redraw::No);
        assert!(model.quit);
        let mut model = test_model();
        assert_eq!(reduce_key(&mut model, text_key("Q")), Redraw::No);
        assert!(model.quit);
        let mut model = test_model();
        reduce_key(&mut model, text_key("/"));
        assert_eq!(reduce_key(&mut model, text_key("q")), Redraw::Frame);
        assert_eq!(model.prompt, Some("q".to_owned()));
        assert!(!model.quit);
        assert_eq!(reduce_key(&mut model, text_key("Q")), Redraw::Frame);
        assert_eq!(model.prompt, Some("qQ".to_owned()));
        assert!(!model.quit);
    }

    #[test]
    fn tab_cycles_sort_only_outside_prompt() {
        let mut model = test_model();
        assert_eq!(reduce_key(&mut model, Key::Tab), Redraw::Rescan);
        assert!(matches!(model.sort, SortMode::Lines));
        assert_eq!(model.offset, 0);
        let mut model = test_model();
        reduce_key(&mut model, text_key("/"));
        reduce_key(&mut model, text_key("x"));
        assert!(matches!(model.sort, SortMode::Git));
        assert_eq!(reduce_key(&mut model, Key::Tab), Redraw::No);
        assert!(matches!(model.sort, SortMode::Git));
        assert_eq!(model.prompt, Some("x".to_owned()));
    }

    #[test]
    fn ctrl_u_clears_prompt_or_half_pages_up() {
        let mut model = test_model();
        reduce_key(&mut model, text_key("/"));
        reduce_key(&mut model, text_key("a"));
        reduce_key(&mut model, text_key("b"));
        reduce_key(&mut model, Key::Left);
        assert_eq!(model.prompt_cursor, 1);
        assert_eq!(reduce_key(&mut model, Key::CtrlU), Redraw::Frame);
        assert_eq!(model.prompt, Some("b".to_owned()));
        assert_eq!(model.prompt_cursor, 0);
        let mut model = test_model();
        let half = model.page_rows().div_ceil(2);
        model.offset = half + 3;
        assert_eq!(reduce_key(&mut model, Key::CtrlU), Redraw::Frame);
        assert_eq!(model.offset, 3);
    }

    #[test]
    fn view_toggle_restores_cached_content_without_waiting_for_refresh() {
        use crate::model::overview_row;
        let mut model = Model::new((24, 80), SortMode::Git);
        model.rows = vec![overview_row("file: changed.rs".to_owned(), None)];
        model.cached[View::Branches.index()].push(overview_row("branch: feature".to_owned(), None));
        assert!(switch_live_view(&mut model, View::Branches));
        assert_eq!(model.rows[0].full_text(), "branch: feature");
        assert!(switch_live_view(&mut model, View::Files));
        assert_eq!(model.rows[0].full_text(), "file: changed.rs");
        assert!(!switch_live_view(&mut model, View::Files));
        assert!(switch_live_view(&mut model, View::Graph));
        assert!(!model.rows.iter().any(|row| row.full_text().contains("changed.rs")));
        assert!(switch_live_view(&mut model, View::Branches));
        assert_eq!(model.rows[0].full_text(), "branch: feature");
    }
}
