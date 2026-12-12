//! Filesystem traversal: entry collection, size and line metrics, sorting, budgeting, and row formatting.

use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(not(unix))]
use std::process::Command;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use crate::git::checkout_boundary;
use crate::git_process::git_cancelled;
use crate::model::{
    overview_row, DiffCell, Entry, GitSnapshot, GitState, LinkMode, MetricsCache, SortMode, TreeLine, entry_color,
    UNREADABLE,
};
use crate::render::{git_columns, git_marker, line_column_width, render_git_delta};
use crate::text::{
    DATE_COLOR, DISK_COLOR, GIT_DIFF_WIDTH, GIT_STATUS_WIDTH, LINES_COLOR, MUTED_COLOR, TREE_COLOR,
    append_clipped, paint, terminal_width, truncate_label,
};

pub(crate) const FAST_TREE_ROWS: usize = 512;
const FAST_DIRECTORY_ENTRIES: usize = 256;

pub(crate) fn sort_entries(
    entries: &mut [Entry],
    mode: SortMode,
    git: Option<&GitSnapshot>,
    metrics: &mut MetricsCache,
) {
    use std::cmp::Reverse;
    if git_cancelled() { return; }
    let name = |entry: &Entry| entry.path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    match mode {
        SortMode::Git => entries.sort_by_cached_key(|entry| {
            let dirty = git.is_some_and(|snapshot| snapshot.state_for(&entry.path) != GitState::Clean);
            let changes = git.map_or(0, |snapshot| snapshot.change_for(&entry.path));
            (Reverse(dirty), Reverse(changes), name(entry))
        }),
        SortMode::Lines => entries.sort_by_cached_key(|entry| {
            (Reverse(line_sort_value(entry, metrics)), name(entry))
        }),
        SortMode::Disk => entries.sort_by_cached_key(|entry| {
            (Reverse(disk_sort_value(entry, metrics)), name(entry))
        }),
        SortMode::Name => entries.sort_by_cached_key(name),
        SortMode::Modified => entries.sort_by_cached_key(|entry| (Reverse(entry.modified), name(entry))),
    }
}

pub(crate) fn line_sort_value(entry: &Entry, metrics: &mut MetricsCache) -> usize {
    metrics.metrics_for(entry).lines_value
}

pub(crate) fn disk_sort_value(entry: &Entry, metrics: &mut MetricsCache) -> u64 {
    metrics.metrics_for(entry).disk_value
}

pub(crate) fn tree_row_count(path: &Path, depth: usize, limit: usize) -> usize {
    let Ok((entries, truncated)) = scan_entries(path, limit.min(FAST_DIRECTORY_ENTRIES)) else {
        return 0;
    };
    if truncated { return limit; }
    let mut count = entries.len();
    if count >= limit || depth == 0 {
        return count;
    }
    for entry in &entries {
        if entry.is_dir && !excluded_directory(&entry.path) && !checkout_boundary(&entry.path) {
            count += tree_row_count(&entry.path, depth - 1, limit.saturating_sub(count));
            if count >= limit {
                break;
            }
        }
    }
    count
}

pub(crate) fn fit_depth(root: &Path, available_rows: usize) -> usize {
    let mut depth = 0;
    let mut prev_count = tree_row_count(root, 0, available_rows.saturating_add(1));
    if prev_count > available_rows {
        return 0;
    }
    while depth < 32 {
        let count = tree_row_count(root, depth + 1, available_rows.saturating_add(1));
        if count > available_rows || count == prev_count {
            break;
        }
        depth += 1;
        prev_count = count;
    }
    depth
}

pub(crate) fn collect_boundary_dirs(
    path: &Path,
    depth: usize,
    sort: SortMode,
    git: Option<&GitSnapshot>,
    metrics: &mut MetricsCache,
    out: &mut Vec<PathBuf>,
) {
    let Ok((mut children, _)) = scan_entries(path, FAST_DIRECTORY_ENTRIES) else {
        return;
    };
    sort_entries(&mut children, sort, git, metrics);

    for entry in children {
        if entry.is_dir && !excluded_directory(&entry.path) && !checkout_boundary(&entry.path) {
            if depth == 0 {
                out.push(entry.path);
            } else {
                collect_boundary_dirs(&entry.path, depth - 1, sort, git, metrics, out);
            }
        }
    }
}

pub(crate) fn compute_budgeted_expansions(
    root: &Path,
    base_depth: usize,
    mut budget: usize,
    sort: SortMode,
    git: Option<&GitSnapshot>,
    metrics: &mut MetricsCache,
) -> HashSet<PathBuf> {
    let mut expanded = HashSet::new();
    if budget == 0 {
        return expanded;
    }

    let mut current_candidates = Vec::new();
    collect_boundary_dirs(root, base_depth, sort, git, metrics, &mut current_candidates);

    while budget > 0 && !current_candidates.is_empty() {
        let mut next_candidates = Vec::new();
        for dir in current_candidates {
            if budget == 0 {
                break;
            }
            let cost = tree_row_count(&dir, 0, budget.saturating_add(1));
            if cost <= budget {
                expanded.insert(dir.clone());
                budget = budget.saturating_sub(cost);

                let Ok((mut sub_children, _)) = scan_entries(&dir, FAST_DIRECTORY_ENTRIES) else {
                    continue;
                };
                sort_entries(&mut sub_children, sort, git, metrics);
                for sub_entry in sub_children {
                    if sub_entry.is_dir && !excluded_directory(&sub_entry.path) && !checkout_boundary(&sub_entry.path) {
                        next_candidates.push(sub_entry.path);
                    }
                }
            }
        }
        current_candidates = next_candidates;
    }

    expanded
}

pub(crate) fn collect_tree_recursive(
    path: &Path,
    prefix: &str,
    depth: usize,
    expanded: &HashSet<PathBuf>,
    columns: Option<usize>,
    include_modified: bool,
    lines: &mut Vec<TreeLine>,
    git: Option<&GitSnapshot>,
    sort: SortMode,
    metrics: &mut MetricsCache,
    links: LinkMode,
    max_lines: usize,
    prune_ignored: bool,
) -> io::Result<()> {
    if git_cancelled() { return Err(io::Error::new(io::ErrorKind::Interrupted, "scan superseded")); }
    let (mut children, truncated) = if metrics.full_scan {
        (entries(path)?, false)
    } else {
        scan_entries(path, FAST_DIRECTORY_ENTRIES)?
    };
    metrics.tree_truncated |= truncated;
    sort_entries(&mut children, sort, git, metrics);

    for (index, entry) in children.iter().enumerate() {
        if git_cancelled() { return Err(io::Error::new(io::ErrorKind::Interrupted, "scan superseded")); }
        if lines.len() >= max_lines {
            metrics.tree_truncated = true;
            break;
        }
        let last = index + 1 == children.len();
        let branch = if last { "└── " } else { "├── " };
        let next_prefix = format!("{}{}", prefix, if last { "    " } else { "│   " });
        if !entry.is_dir { metrics.recent_files.push((entry.modified, entry.path.clone())); }
        let entry_metrics = metrics.metrics_for(entry);
        let row = lines.len();
        lines.push(format_entry(
            entry,
            prefix,
            branch,
            &entry_metrics.lines,
            &entry_metrics.disk,
            columns,
            include_modified,
            git,
            links,
        ));

        let ignored = prune_ignored && !metrics.full_scan && excluded_directory(&entry.path);
        if entry.is_dir && !checkout_boundary(&entry.path)
            && !git.is_some_and(|git| git.worktree_containers.contains_key(&entry.path))
            && !ignored && (depth > 0 || expanded.contains(&entry.path)) {
            let next_depth = depth.saturating_sub(1);
            match collect_tree_recursive(
                &entry.path,
                &next_prefix,
                next_depth,
                expanded,
                columns,
                include_modified,
                lines,
                git,
                sort,
                metrics,
                links,
                max_lines,
                prune_ignored,
            ) {
                // Only the root's own read is fatal: an unreadable folder keeps its row, marked
                // unreadable, and its metrics already leave every ancestor total partial.
                Err(error) if error.kind() != io::ErrorKind::Interrupted => {
                    lines[row] = format_entry(entry, prefix, branch, "-", UNREADABLE, columns, include_modified, git, links);
                }
                result => result?,
            }
        }
    }
    Ok(())
}

pub(crate) fn collect_tree(
    path: &Path,
    prefix: &str,
    depth: usize,
    columns: Option<usize>,
    include_modified: bool,
    lines: &mut Vec<TreeLine>,
    git: Option<&GitSnapshot>,
    sort: SortMode,
    metrics: &mut MetricsCache,
    links: LinkMode,
) -> io::Result<()> {
    let empty_expanded = HashSet::new();
    let max_lines = if metrics.full_scan { usize::MAX } else { lines.len().saturating_add(FAST_TREE_ROWS) };
    collect_tree_recursive(
        path,
        prefix,
        depth,
        &empty_expanded,
        columns,
        include_modified,
        lines,
        git,
        sort,
        metrics,
        links,
        max_lines,
        true,
    )?;
    append_scan_notice(lines, metrics, columns);
    Ok(())
}

pub(crate) fn append_scan_notice(lines: &mut Vec<TreeLine>, metrics: &MetricsCache, columns: Option<usize>) {
    if metrics.tree_truncated {
        lines.push(overview_row("… tree limited · --full-scan or st PATH for more".to_owned(), columns));
    }
}

fn excluded_directory(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()).is_some_and(is_ignored_dir)
}

pub(crate) fn format_entry(
    entry: &Entry,
    prefix: &str,
    branch: &str,
    lines: &str,
    disk: &str,
    columns: Option<usize>,
    include_modified: bool,
    git: Option<&GitSnapshot>,
    links: LinkMode,
) -> TreeLine {
    use std::fmt::Write as _;
    let mut rendered = String::new();
    let mut used = 0;
    let mut overflow = false;
    let mut diff = None;
    let mut git_occupied = false;
    let lines_width = line_column_width(columns);
    let body_columns = columns.map(|columns| columns.saturating_sub(if lines_width > 0 { lines_width + 2 } else { 0 }));
    let original_lines = lines;
    let original_disk = disk;
    let boundary = entry.is_dir && checkout_boundary(&entry.path);
    let container_count = git.and_then(|git| git.worktree_containers.get(&entry.path)).copied();
    let excluded = disk == "not scanned";
    let unreadable = disk == UNREADABLE;
    let lines = if container_count.is_some() || lines == "≥0" { "-" } else { lines };
    let disk = if container_count.is_some() || excluded || unreadable { "-" } else { disk };
    if let Some(git) = git {
        let (status_width, mut diff_width) = git_columns(columns);
        overflow |= (status_width, diff_width) != (GIT_STATUS_WIDTH, GIT_DIFF_WIDTH);
        let state = if boundary { GitState::Clean } else { git.state_for(&entry.path) };
        git_occupied = state != GitState::Clean;
        if status_width > 0 {
            if state == GitState::Clean {
                rendered.push_str(&" ".repeat(status_width));
            } else {
                rendered.push_str(&git_marker(state));
            }
            used += status_width;
        }
        if diff_width > 0 {
            let delta = match state {
                GitState::Clean => String::new(),
                GitState::Untracked => paint("-", MUTED_COLOR),
                _ => git.delta_for(&entry.path).map(|delta| render_git_delta(delta, Some(diff_width)))
                    .unwrap_or_else(|| paint("unavailable", MUTED_COLOR)),
            };
            let delta_width = terminal_width(&delta);
            if columns.is_none() {
                diff_width = diff_width.max(delta_width);
            }
            if git.diff_available && state != GitState::Untracked && !boundary {
                diff = Some(DiffCell { path: entry.path.clone(), fitted: (used, diff_width), full: (used, diff_width) });
            }
            let width = if delta_width > diff_width {
                overflow = true;
                let written = append_clipped(&mut rendered, &delta, diff_width - 1);
                rendered.push_str(&paint("…", MUTED_COLOR));
                written + 1
            } else {
                append_clipped(&mut rendered, &delta, diff_width)
            };
            let _ = write!(rendered, "{:width$} ", "", width = diff_width - width);
            used += diff_width + 1;
        }
    }
    let tree_space = body_columns.map_or(usize::MAX, |columns| columns.saturating_sub(used));
    let mut compact_prefix = String::with_capacity(prefix.len() / 2);
    for guide in prefix.chars().step_by(4) {
        compact_prefix.push(guide);
        compact_prefix.push(' ');
    }
    let branch = match branch { "├── " => "├─ ", "└── " => "└─ ", other => other };
    let indent_limit = (tree_space / 3).min(16) / 2 * 2;
    let tree = if columns.is_some() && terminal_width(&compact_prefix) > indent_limit {
        overflow = true;
        let tail: String = compact_prefix.chars().rev().take(indent_limit.saturating_sub(2)).collect();
        format!("{}{}{branch}", if indent_limit >= 2 { "⋮ " } else { "" }, tail.chars().rev().collect::<String>())
    } else {
        format!("{compact_prefix}{branch}")
    };
    rendered.push_str(&paint(&tree, TREE_COLOR));
    used += terminal_width(&tree);
    let remaining = body_columns.map_or(usize::MAX, |columns| columns.saturating_sub(used));
    let marker = if entry.is_dir { "/" } else { "" };
    let basename = format!("{}{marker}", entry.path.file_name().unwrap_or_default().to_string_lossy());
    let size_width = if columns.is_none() { 11 } else if remaining >= 20 { 6 } else { 0 };
    let size_space = if size_width > 0 { size_width + 2 } else { 0 };
    if size_width > 0 {
        let value = if entry.is_dir && disk != "-" { disk } else { "" };
        let fitted = if terminal_width(value) > size_width {
            overflow = true;
            "…"
        } else {
            value
        };
        let _ = write!(rendered, "{}{}  ", " ".repeat(size_width.saturating_sub(terminal_width(fitted))), paint(fitted, DISK_COLOR));
    } else {
        overflow |= entry.is_dir && !disk.is_empty() && disk != "-";
    }
    let remaining = remaining.saturating_sub(size_space);
    let minimum_label = terminal_width(&basename).min(remaining);
    let mut details = String::new();
    if let Some(count) = container_count {
        details = format!(" [{} linked worktree{}]", count, if count == 1 { "" } else { "s" });
    } else if boundary {
        details.push_str(" [worktree]");
    } else if excluded {
        details.push_str(" [excluded]");
    } else if unreadable {
        details.push_str(" [unreadable]");
    }
    let mut details_width = terminal_width(&details);
    if details_width > remaining.saturating_sub(minimum_label) {
        overflow = true;
        details = container_count.map_or_else(String::new, |count| format!(" [{count} worktree{}]", if count == 1 { "" } else { "s" }));
        if terminal_width(&details) > remaining.saturating_sub(minimum_label) {
            details.clear();
        }
        details_width = terminal_width(&details);
    }
    let line_label = if lines == "-" {
        String::new()
    } else {
        format!("{lines} {}", if lines.trim_start_matches('≥') == "1" { "line" } else { "lines" })
    };
    let inline_lines = columns.is_none() && !line_label.is_empty();
    overflow |= !line_label.is_empty() && columns.is_some() && lines_width == 0;
    let line_width = if inline_lines { terminal_width(&line_label) + 2 } else { 0 };
    if include_modified {
        let modified = format_time(entry.modified);
        let width = modified.len() + 2;
        if remaining >= minimum_label + details_width + line_width + width {
            let _ = write!(details, "  {}", paint(&modified, DATE_COLOR));
            details_width += width;
        } else {
            overflow = true;
        }
    }
    let available_label = remaining.saturating_sub(details_width + line_width);
    let label = if links == LinkMode::Semantic && columns.is_none() {
        let path = entry.path.strip_prefix(".").unwrap_or(&entry.path);
        format!("{}{marker}", path.to_string_lossy())
    } else {
        if links == LinkMode::Semantic {
            overflow |= entry.path.strip_prefix(".").unwrap_or(&entry.path)
                != Path::new(entry.path.file_name().unwrap_or_default());
        }
        basename
    };
    overflow |= terminal_width(&label) > available_label;
    let display_name = truncate_label(&label, available_label);
    rendered.push_str(&render_link(links, &entry.path, &paint(&display_name, entry_color(entry, git.is_some_and(|git| git.is_ignored(&entry.path)))), columns.is_some() || crate::text::stdout_is_terminal()));
    rendered.push_str(&details);
    let tree_end = Some(terminal_width(&rendered));
    if inline_lines {
        let _ = write!(rendered, "  {}", paint(&line_label, LINES_COLOR));
    } else if lines_width > 0 && lines != "-" && !lines.is_empty() {
        let value = if terminal_width(lines) <= lines_width {
            lines
        } else {
            overflow = true;
            "…"
        };
        let padding = columns.unwrap().saturating_sub(terminal_width(&rendered) + terminal_width(value));
        let _ = write!(rendered, "{}{}", " ".repeat(padding), paint(value, LINES_COLOR));
    }
    if let Some(columns) = columns {
        overflow |= terminal_width(&rendered) > columns;
        let mut bounded = String::with_capacity(rendered.len());
        append_clipped(&mut bounded, &rendered, columns);
        rendered = bounded;
    }
    let (full, full_width) = if columns.is_some() && overflow {
        let original = format_entry(entry, prefix, branch, original_lines, original_disk, None, include_modified, git, links);
        if let (Some(cell), Some(original_cell)) = (diff.as_mut(), original.diff.as_ref()) {
            cell.full = original_cell.full;
        }
        (Some(original.display), original.full_width)
    } else {
        (None, terminal_width(&rendered))
    };
    TreeLine { display: rendered, full, full_width, diff, history: None, checkout: None, checkout_continuation: false, worktree_identity: None, history_hit: None, navigation: None, git_occupied, tree_end, repository_panel: None, path: Some(entry.path.clone()) }
}

pub(crate) fn render_link(mode: LinkMode, path: &Path, label: &str, terminal: bool) -> String {
    use std::fmt::Write as _;
    if mode == LinkMode::Never || !path.is_absolute() || (mode == LinkMode::Semantic && !terminal) {
        return label.to_owned();
    }
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes()
    };
    #[cfg(not(unix))]
    let path_text = path.to_string_lossy();
    #[cfg(not(unix))]
    let bytes = path_text.as_bytes();
    let mut output = String::with_capacity(bytes.len() + label.len() + 32);
    output.push_str("\x1b]8;;file://");
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            output.push(char::from(byte));
        } else {
            let _ = write!(output, "%{byte:02X}");
        }
    }
    // iTerm 3.4+: a file URL fragment invokes the configured Semantic History action.
    if mode == LinkMode::Semantic {
        output.push_str("#1");
    }
    output.push_str("\x1b\\");
    output.push_str(label);
    output.push_str("\x1b]8;;\x1b\\");
    output
}

pub(crate) fn entry_from_dir_entry(entry: fs::DirEntry) -> Option<Entry> {
    if entry.file_name().to_string_lossy().starts_with('.') {
        return None;
    }
    let metadata = entry.metadata().ok()?;
    Some(Entry {
        modified: metadata.modified().unwrap_or(UNIX_EPOCH),
        size: metadata.len(),
        allocated_size: allocated_bytes(&metadata),
        is_dir: metadata.is_dir(),
        is_file: metadata.is_file(),
        path: entry.path(),
    })
}

pub(crate) fn entries(path: &Path) -> io::Result<Vec<Entry>> {
    Ok(fs::read_dir(path)?
        .filter_map(Result::ok)
        .filter_map(entry_from_dir_entry)
        .collect())
}

pub(crate) fn entries_bounded(path: &Path, limit: usize) -> io::Result<Vec<Entry>> {
    Ok(fs::read_dir(path)?
        .take(limit)
        .filter_map(Result::ok)
        .filter_map(entry_from_dir_entry)
        .collect())
}

fn scan_entries(path: &Path, limit: usize) -> io::Result<(Vec<Entry>, bool)> {
    let mut children = fs::read_dir(path)?;
    let entries = children.by_ref().take(limit)
        .filter_map(Result::ok)
        .filter_map(entry_from_dir_entry)
        .collect();
    Ok((entries, children.next().is_some()))
}

pub(crate) fn allocated_bytes(metadata: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        metadata.blocks().saturating_mul(512)
    }
    #[cfg(not(unix))]
    {
        metadata.len()
    }
}

pub(crate) fn human_disk_size(bytes: u64) -> String {
    let (value, suffix) = match bytes {
        bytes if bytes >= 1_u64 << 40 => (bytes as f64 / (1_u64 << 40) as f64, "T"),
        bytes if bytes >= 1_u64 << 30 => (bytes as f64 / (1_u64 << 30) as f64, "G"),
        bytes if bytes >= 1_u64 << 20 => (bytes as f64 / (1_u64 << 20) as f64, "M"),
        bytes if bytes >= 1_u64 << 10 => (bytes as f64 / (1_u64 << 10) as f64, "K"),
        bytes => return format!("{bytes}B"),
    };
    if value < 10.0 {
        format!("{value:.1}{suffix}")
    } else {
        format!("{value:.0}{suffix}")
    }
}

pub(crate) fn count_lines<R: Read>(mut reader: R) -> io::Result<usize> {
    let mut buffer = [0_u8; 64 * 1024];
    let mut count = 0;
    let mut last_byte = None;
    loop {
        if git_cancelled() { return Err(io::Error::new(io::ErrorKind::Interrupted, "scan superseded")); }
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        count += count_newlines(&buffer[..read]);
        last_byte = Some(buffer[read - 1]);
    }
    Ok(count + usize::from(last_byte.is_some_and(|byte| byte != b'\n')))
}

#[inline(always)]
pub(crate) fn count_newlines(bytes: &[u8]) -> usize {
    let mut count = 0;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let val = u64::from_ne_bytes(chunk.try_into().unwrap());
        let has_nl = (val ^ 0x0A0A0A0A0A0A0A0Au64).wrapping_sub(0x0101010101010101u64)
            & !(val ^ 0x0A0A0A0A0A0A0A0Au64)
            & 0x8080808080808080u64;
        if has_nl != 0 {
            for &b in chunk {
                if b == b'\n' {
                    count += 1;
                }
            }
        }
    }
    for &b in chunks.remainder() {
         if b == b'\n' {
             count += 1;
         }
     }
    count
}

pub(crate) fn is_ignored_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "target"
            | "venv"
            | ".venv"
            | "env"
            | ".env"
            | "__pycache__"
            | ".next"
            | ".nuxt"
            | ".cache"
            | "vendor"
            | "dist"
            | "build"
            | ".turbo"
            | ".svelte-kit"
    )
}

pub(crate) fn is_text_file(path: &Path, size: u64) -> bool {
    if size > 10 * 1024 * 1024 {
        return false;
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        !matches!(
            ext.to_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "ico"
                | "pdf" | "zip" | "tar" | "gz" | "bz2" | "xz" | "7z" | "rar" | "zst"
                | "dylib" | "so" | "dll" | "a" | "o" | "obj" | "exe" | "wasm"
                | "mp4" | "mov" | "avi" | "mp3" | "wav" | "flac" | "ogg"
                | "dmg" | "iso" | "bin" | "dat" | "db" | "sqlite" | "sqlite3"
                | "safetensors" | "pt" | "pth" | "ckpt" | "onnx" | "gguf" | "parquet"
                | "arrow" | "feather" | "npy" | "npz" | "h5" | "hdf5" | "lockb"
        )
    } else {
        true
    }
}

pub(crate) fn line_count(path: &Path, size: u64) -> String {
    if !is_text_file(path, size) {
        return "-".to_owned();
    }
    open_regular(path)
        .and_then(|file| {
            // A growing log must not turn a bounded snapshot into an endless read.
            let count = count_lines((&file).take(size))?;
            if file.metadata()?.len() != size {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "file changed during scan"));
            }
            Ok(count)
        })
        .map(|count| count.to_string())
        .unwrap_or_else(|_| "-".to_owned())
}

/// Opening a FIFO or device blocks until a peer appears; listings count only regular files, and
/// a non-blocking open plus this check covers a path replaced by one after it was listed.
pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_vendor = "apple")]
        const O_NONBLOCK: i32 = 0x0004;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0x0800;
        options.custom_flags(O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

#[cfg(unix)]
pub(crate) fn format_time(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    unsafe {
        #[repr(C)]
        struct Tm {
            tm_sec: i32,
            tm_min: i32,
            tm_hour: i32,
            tm_mday: i32,
            tm_mon: i32,
            tm_year: i32,
            tm_wday: i32,
            tm_yday: i32,
            tm_isdst: i32,
            tm_gmtoff: i64,
            tm_zone: *const u8,
        }
        extern "C" {
            fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
        }
        let mut tm = std::mem::zeroed::<Tm>();
        if !localtime_r(&secs, &mut tm).is_null() {
            return format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            );
        }
    }
    "unknown".to_owned()
}

#[cfg(not(unix))]
pub(crate) fn format_time(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    Command::new("date")
        .args(["-r", &seconds.to_string(), "+%Y-%m-%d %H:%M:%S"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_owned())
        .unwrap_or_else(|| "unknown".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Entry, LinkMode, MetricsCache, SortMode};
    use crate::search::SearchCache;
    use crate::text::{append_window, terminal_escape_end};
    use std::{
        env,
        fs,
        path::{Path, PathBuf},
        time::UNIX_EPOCH,
    };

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

    fn visible_width(text: &str) -> usize {
        unicode_width::UnicodeWidthStr::width(visible_text(text).as_str())
    }

    #[test]
    fn folder_totals_include_descendants_refresh_edits_and_mark_exclusions() {
        let root = env::temp_dir().join(format!("status-recursive-metrics-{}", std::process::id()));
        let folder = root.join("MacTap");
        let nested = folder.join("Resources/Assets.xcassets");
        fs::create_dir_all(&nested).unwrap();
        let text = nested.join("Contents.json");
        let image = nested.join("icon.png");
        fs::write(&text, "{}\n{}\n").unwrap();
        fs::write(&image, [0u8; 8192]).unwrap();
        fs::write(nested.join(".hidden.txt"), "not counted\n").unwrap();
        let entry = entries(&root).unwrap().pop().unwrap();
        let mut cache = MetricsCache::default();
        let expected_disk: u64 = [&folder, &folder.join("Resources"), &nested, &text, &image]
            .iter().map(|path| allocated_bytes(&fs::symlink_metadata(path).unwrap())).sum();
        let metrics = cache.metrics_for(&entry);
        assert_eq!(metrics.lines, "2");
        assert_eq!(metrics.disk_value, expected_disk);
        fs::write(&text, "{}\n{}\n{}\n{}\n").unwrap();
        cache.begin_scan();
        assert_eq!(cache.metrics_for(&entry).lines, "4");
        let excluded = folder.join("target");
        fs::create_dir(&excluded).unwrap();
        fs::write(excluded.join("generated.rs"), "generated\n".repeat(100)).unwrap();
        cache.begin_scan();
        let metrics = cache.metrics_for(&entry);
        assert_eq!(metrics.lines, "≥4");
        assert!(metrics.disk.starts_with('≥'));
        let excluded_entry = entries(&folder).unwrap().into_iter().find(|child| child.path == excluded).unwrap();
        let skipped = cache.metrics_for(&excluded_entry);
        assert_eq!(skipped.disk, "not scanned");
        assert_eq!(skipped.lines, "-");
        fs::remove_file(&text).unwrap();
        cache.begin_scan();
        assert_eq!(cache.metrics_for(&entry).lines, "≥0");
        cache.begin_scan();
        assert!(!cache.values.contains_key(&text), "deleted paths must not accumulate across refreshes");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bounded_scans_mark_omissions_and_full_scan_restores_totals() {
        let root = env::temp_dir().join(format!("status-bounded-scan-{}", std::process::id()));
        let folder = root.join("generated");
        fs::create_dir_all(&folder).unwrap();
        for index in 0..300 {
            fs::write(folder.join(format!("{index}.txt")), "line\n").unwrap();
        }
        fs::create_dir(root.join("target")).unwrap();
        fs::write(root.join("target/build.txt"), "build\n").unwrap();
        let entry = entries(&root).unwrap().into_iter().find(|entry| entry.path == folder).unwrap();
        let mut fast = MetricsCache::default();
        let metrics = fast.metrics_for(&entry);
        assert!(metrics.lines.starts_with('≥'));
        assert!(metrics.lines_value < 300);
        let mut rows = Vec::new();
        collect_tree(&root, "", 2, None, false, &mut rows, None,
            SortMode::Name, &mut fast, LinkMode::Never).unwrap();
        assert!(rows.iter().any(|row| row.display.contains("tree limited")));
        assert!(!rows.iter().any(|row| row.display.contains("build.txt")));

        let mut full = MetricsCache::default();
        full.full_scan = true;
        assert_eq!(full.metrics_for(&entry).lines, "300");
        let mut rows = Vec::new();
        collect_tree(&root, "", 2, None, false, &mut rows, None,
            SortMode::Name, &mut full, LinkMode::Never).unwrap();
        assert_eq!(rows.iter().filter(|row| row.display.contains(".txt")).count(), 301);
        assert!(!rows.iter().any(|row| row.display.contains("tree limited")));

        let big = root.join("large.txt");
        fs::write(&big, "line\n".repeat(300_000)).unwrap();
        let entry = entries(&root).unwrap().into_iter().find(|entry| entry.path == big).unwrap();
        assert_eq!(MetricsCache::default().metrics_for(&entry).lines, "-");
        assert_eq!(full.metrics_for(&entry).lines, "300000");
        assert_eq!(line_count(&big, 1), "-", "a changed length must not produce an exact prefix count");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_subdirectories_stay_listed_and_leave_ancestor_totals_partial() {
        use std::os::unix::fs::PermissionsExt;
        struct Restore(Vec<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for path in &self.0 { let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755)); }
            }
        }
        let root = env::temp_dir().join(format!("status-unreadable-{}", std::process::id()));
        let parent = root.join("a/parent");
        let locked = parent.join("locked");
        // `a_bulk` is listed first and spends the default entry budget, so metrics never read
        // `late/locked`: only the tree walk discovers that it is unreadable.
        let late = root.join("b/late/locked");
        fs::create_dir_all(&locked).unwrap();
        fs::create_dir_all(parent.join("ok")).unwrap();
        fs::create_dir_all(root.join("b/a_bulk")).unwrap();
        fs::create_dir_all(&late).unwrap();
        fs::write(parent.join("ok/a.txt"), "hi\n").unwrap();
        for index in 0..300 { fs::write(root.join(format!("b/a_bulk/{index}.txt")), "").unwrap(); }
        let _restore = Restore(vec![locked.clone(), late.clone()]);
        for path in [&locked, &late] { fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap(); }
        if fs::read_dir(&locked).is_ok() { return; } // A superuser reads everything: nothing to test.
        let listing = |path: &Path, depth: usize, full_scan: bool, include_modified: bool| -> Vec<String> {
            let mut metrics = MetricsCache::default();
            metrics.full_scan = full_scan;
            let mut rows = Vec::new();
            collect_tree(path, "", depth, None, include_modified, &mut rows, None, SortMode::Name, &mut metrics, LinkMode::Never)
                .expect("an unreadable subdirectory must not abort the listing");
            rows.iter().map(|row| visible_text(&row.display)).collect()
        };
        let row = |rows: &[String], name: &str| rows.iter().find(|row| row.contains(name)).cloned()
            .unwrap_or_else(|| panic!("{name} is listed: {rows:?}"));

        for (full_scan, depth, include_modified) in [(false, 1, false), (false, 3, true), (true, 1, false), (true, usize::MAX, true)] {
            let rows = listing(&parent, depth, full_scan, include_modified);
            let unreadable = row(&rows, "locked/");
            assert!(unreadable.contains("[unreadable]") && !unreadable.contains("line"), "no invented totals: {unreadable}");
            assert!(row(&rows, "ok/").contains(" 1 line") && !row(&rows, "ok/").contains('≥'), "readable siblings stay exact");
            let ancestor = row(&listing(&root.join("a"), depth, full_scan, include_modified), "parent/");
            assert!(ancestor.contains("≥1 line") && ancestor.matches('≥').count() == 2, "ancestor totals are lower bounds: {ancestor}");
        }
        let walked = row(&listing(&root.join("b"), 2, false, false), "locked/");
        assert!(walked.contains("[unreadable]"), "a folder first read by the tree walk is marked too: {walked}");
        let mut rows = Vec::new();
        assert!(collect_tree(&locked, "", 1, None, false, &mut rows, None, SortMode::Name, &mut MetricsCache::default(), LinkMode::Never).is_err(),
            "an unreadable root is still an error");
        drop(_restore);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn fifos_list_without_blocking_or_line_counts() {
        use std::{sync::mpsc, thread, time::Duration};
        let root = env::temp_dir().join(format!("status-fifo-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.txt"), "one\n").unwrap();
        assert!(std::process::Command::new("mkfifo").arg(root.join("pipe")).status().unwrap().success());
        std::os::unix::fs::symlink(root.join("pipe"), root.join("link")).unwrap();
        let (sender, receiver) = mpsc::channel();
        let scanned = root.clone();
        thread::spawn(move || {
            let mut rows = Vec::new();
            collect_tree(&scanned, "", 1, None, false, &mut rows, None, SortMode::Name,
                &mut MetricsCache::default(), LinkMode::Never).unwrap();
            let _ = sender.send(rows.into_iter().map(|row| visible_text(&row.display)).collect::<Vec<_>>());
        });
        let rows = receiver.recv_timeout(Duration::from_secs(5)).expect("a FIFO must not block the listing");
        assert!(rows.iter().any(|row| row.contains("a.txt") && row.contains("1 line")));
        for name in ["pipe", "link"] {
            let row = rows.iter().find(|row| row.contains(name)).unwrap();
            assert!(!row.contains("line"), "{name} has no line count: {row}");
        }
        assert_eq!(line_count(&root.join("pipe"), 0), "-", "a path swapped for a FIFO is rejected without blocking");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fitted_hierarchy_uses_consistent_basenames_and_complete_guide_levels() {
        let entry = Entry {
            path: PathBuf::from("MacTap/Resources/Contents.json"),
            modified: UNIX_EPOCH, size: 0, allocated_size: 0, is_dir: false, is_file: true,
        };
        for columns in [40, 80, 160] {
            let row = format_entry(&entry, "│       ", "├── ", "1", "", Some(columns), false, None, LinkMode::Semantic);
            let plain = visible_text(&row.display);
            assert!(plain.starts_with("│   ├─ "));
            assert!(plain.contains("Contents.json"));
            assert!(!plain.contains("MacTap/Resources/"));
            assert!(row.full_text().contains("MacTap/Resources/Contents.json"));
        }
        let row = format_entry(&entry, &"│   ".repeat(20), "└── ", "1", "", Some(50), false, None, LinkMode::Semantic);
        let plain = visible_text(&row.display);
        let guides = plain.split_once("└─ ").unwrap().0.strip_prefix("⋮ ").unwrap();
        assert!(guides.chars().enumerate().all(|(index, ch)| ch == if index % 2 == 0 { '│' } else { ' ' }));
        assert!(visible_width(&row.display) <= 50);
    }

    #[test]
    fn tree_metrics_align_sizes_before_names_and_counts_at_the_right() {
        let mut entry = Entry {
            path: PathBuf::from("/tmp/core"),
            modified: UNIX_EPOCH,
            size: 0,
            allocated_size: 0,
            is_dir: true,
            is_file: false,
        };
        for links in [LinkMode::Osc8, LinkMode::Semantic, LinkMode::Never] {
            for columns in [32, 80] {
                let directory = format_entry(&entry, "", "├── ", "121", "64K", Some(columns), false, None, links);
                let plain = visible_text(&directory.display);
                assert!(plain.contains("64K  core/"));
                if columns >= 50 {
                    assert!(plain.ends_with("121"));
                    assert_eq!(visible_width(&directory.display), columns);
                } else {
                    assert!(!plain.contains("121"));
                    assert!(directory.full_text().contains("121 lines"));
                }
                assert!(visible_width(&directory.display) <= columns);
            }
        }
        entry.is_dir = false;
        entry.path = PathBuf::from("/tmp/界e\u{301}-a-long-filename-that-needs-to-fit.rs");
        for links in [LinkMode::Osc8, LinkMode::Semantic, LinkMode::Never] {
            let file = format_entry(&entry, "", "└── ", "1", "8.0K", Some(80), false, None, links);
            let plain = visible_text(&file.display);
            assert!(!plain.contains("8.0K"), "file sizes must not appear in the tree");
            assert!(plain.ends_with('1'));
            assert!(plain.contains(".rs"));
            assert!(visible_width(&file.display) <= 80);
            assert!(file.full_text().contains("a-long-filename-that-needs-to-fit.rs"));
            if links != LinkMode::Never {
                assert!(file.display.find("\x1b]8;;\x1b\\").unwrap() < file.display.rfind('1').unwrap());
            }
            let narrow = format_entry(&entry, "", "└── ", "1", "8.0K", Some(32), false, None, links);
            assert!(visible_text(&narrow.display).ends_with(".rs"));
            assert!(!visible_text(&narrow.display).contains("1 line"));
            assert!(visible_text(narrow.full_text()).ends_with(".rs  1 line"));
            assert!(visible_width(&narrow.display) <= 32);
        }
    }

    #[test]
    fn deep_semantic_paths_keep_the_filename_and_remain_searchable() {
        let entry = Entry {
            path: PathBuf::from("/tmp/project/Resources/Assets.xcassets/AppIcon.appiconset/Contents.json"),
            modified: UNIX_EPOCH, size: 0, allocated_size: 0, is_dir: false, is_file: true,
        };
        let prefix = "│   ".repeat(12);
        let row = format_entry(&entry, &prefix, "└── ", "1", "", Some(50), false, None, LinkMode::Semantic);
        assert!(visible_text(&row.display).contains("Contents.json"));
        assert!(visible_text(&row.display).ends_with('1'));
        assert!(visible_width(&row.display) <= 50);
        assert!(row.full_text().contains(entry.path.to_string_lossy().as_ref()));
        let mut window = String::new();
        let suffix_offset = row.full_width - "Contents.json  1 line".len();
        append_window(&mut window, row.full_text(), suffix_offset, 50);
        assert_eq!(visible_text(&window), "Contents.json  1 line");
        let mut search = SearchCache::default();
        assert_eq!(search.matches_for_revision(&[row], "AppIcon.appiconset/Contents.json", 1).order, &[0]);
    }

    #[test]
    fn test_tree_row_count_and_fit_depth() {
        let root = Path::new(".");
        let count_0 = tree_row_count(root, 0, 1000);
        let count_1 = tree_row_count(root, 1, 1000);
        let count_2 = tree_row_count(root, 2, 1000);
        println!("count_0: {count_0}, count_1: {count_1}, count_2: {count_2}");
        assert!(count_0 > 0);
        assert!(count_1 >= count_0);
        assert!(count_2 >= count_1);

        let d_small = fit_depth(root, count_0.saturating_sub(1));
        assert_eq!(d_small, 0);

        let d_count0 = fit_depth(root, count_0);
        assert_eq!(d_count0, 0);

        let d_count1 = fit_depth(root, count_1);
        assert!(d_count1 >= 1);
    }

    #[test]
    fn link_modes_render_expected_labels() {
        let root = Path::new("/tmp/status-links-root");
        let long_name = "nested/a complete path with spaces that must not be ellipsized.rs";
        let entry = Entry {
            path: root.join(long_name),
            modified: UNIX_EPOCH,
            size: 0,
            allocated_size: 0,
            is_dir: false,
            is_file: true,
        };

        let osc8 = render_link(LinkMode::Osc8, &entry.path, "label", true);
        assert!(osc8.contains("\x1b]8;;file://"));
        assert!(osc8.contains("a%20complete%20path"));

        let semantic = format_entry(
            &entry,
            "",
            "└── ",
            "-",
            "0B",
            None,
            false,
            None,
            LinkMode::Semantic,
        );
        assert!(!semantic.display.contains("\x1b]8"));
        assert!(semantic.display.contains(long_name));
        assert!(semantic.display.contains(root.join(long_name).to_string_lossy().as_ref()));
        assert!(!semantic.display.contains('…'));

        let never = format_entry(
            &entry,
            "",
            "└── ",
            "-",
            "0B",
            None,
            false,
            None,
            LinkMode::Never,
        );
        assert!(!never.display.contains("\x1b]8"));
        assert!(never.display.contains("a complete path with spaces that must not be ellipsized.rs"));
        assert!(!never.display.contains("nested/"));
    }

    #[test]
    fn semantic_links_preserve_encoded_targets_independent_of_visible_labels() {
        let path = Path::new("/tmp/nested folder/icon #1%?.png");
        let linked = render_link(LinkMode::Semantic, path, "icon…png", true);
        assert_eq!(linked, "\x1b]8;;file:///tmp/nested%20folder/icon%20%231%25%3F.png#1\x1b\\icon…png\x1b]8;;\x1b\\");
        assert_eq!(render_link(LinkMode::Semantic, path, "label", false), "label");
        assert_eq!(render_link(LinkMode::Never, path, "label", true), "label");
        let unicode = render_link(LinkMode::Semantic, Path::new("/tmp/界.txt"), "界.txt", true);
        assert!(unicode.contains("/tmp/%E7%95%8C.txt#1"));
    }

    #[test]
    fn normal_and_live_collectors_apply_semantic_links() {
        let root = env::temp_dir().join(format!("status-links-{}", std::process::id()));
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(root.join("file with spaces.txt"), "root\n").unwrap();
        fs::write(nested.join("deep file.txt"), "nested\n").unwrap();

        let mut normal = Vec::new();
        collect_tree(
            &root,
            "",
            1,
            None,
            false,
            &mut normal,
            None,
            SortMode::Name,
            &mut MetricsCache::default(),
            LinkMode::Semantic,
        )
        .unwrap();
        assert!(normal.iter().all(|line| !line.display.contains("\x1b]8")));
        assert!(normal.iter().any(|line| line.display.contains("nested/deep file.txt")));

        let mut live_preview = Vec::new();
        collect_tree_recursive(
            &root,
            "",
            usize::MAX,
            &std::collections::HashSet::new(),
            Some(unicode_width::UnicodeWidthStr::width(root.to_string_lossy().as_ref()) + 64),
            false,
            &mut live_preview,
            None,
            SortMode::Name,
            &mut MetricsCache::default(),
            LinkMode::Semantic,
            usize::MAX,
            true,
        )
        .unwrap();
        assert!(live_preview.iter().all(|line| line.display.contains("#1\x1b\\")));
        assert!(live_preview
            .iter()
            .any(|line| line.display.contains("file with spaces.txt")));

        fs::remove_dir_all(root).unwrap();
    }
}
