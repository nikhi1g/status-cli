//! Bounded, read-only Git history. All collection runs on the scanner worker.
use crate::text::{paint, DATE_COLOR, DIRECTORY_COLOR, GIT_DELETED_COLOR, GIT_STAGED_COLOR, MUTED_COLOR};
use crate::{
    git::registry_notice,
    git_process::{git_cancelled, git_command_bounded, worktree_registry},
    model::{overview_row, TreeLine},
};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
};

pub(crate) const PAGE: usize = 80;
pub(crate) const MAX_COMMITS: usize = 1000;
const ROW_LIMIT: usize = 4096;
const OUTPUT_LIMIT: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Commit {
        oid: String,
        parent: usize,
    },
    Patch {
        oid: String,
        base: Option<String>,
        path: String,
    },
    Scope(String),
    /// A live file's uncommitted change against `HEAD`; untracked files show as wholly added.
    /// Never cached: the working tree changes under it.
    Working {
        path: PathBuf,
        untracked: bool,
    },
    /// Uncommitted files in one totals category (its label), each opening its own change,
    /// followed by their combined diff. Never cached.
    Changes(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) limit: usize,
    /// None includes local branches and every registered worktree HEAD.
    pub(crate) scope: Option<String>,
    pub(crate) target: Option<Action>,
    pub(crate) scopes: bool,
}
impl Default for Request {
    fn default() -> Self {
        Self {
            limit: PAGE,
            scope: None,
            target: None,
            scopes: false,
        }
    }
}

#[derive(Default)]
pub(crate) struct Cache {
    // Immutable detail output only. Eight entries cap retained output at 2 MiB.
    details: VecDeque<(Action, Vec<u8>, bool)>,
    graph: Option<(Request, Vec<u8>, Vec<u8>, bool)>,
}

fn probe(root: &Path) -> &Path {
    if root.is_file() {
        root.parent().unwrap_or(root)
    } else {
        root
    }
}
fn capture(root: &Path, args: &[&str]) -> Option<(Vec<u8>, bool)> {
    git_command_bounded(probe(root), args, OUTPUT_LIMIT).map(bounded)
}
fn registry(root: &Path) -> Option<(Vec<u8>, bool)> {
    worktree_registry(|args| git_command_bounded(probe(root), args, OUTPUT_LIMIT)).map(bounded)
}
fn bounded(mut bytes: Vec<u8>) -> (Vec<u8>, bool) {
    let truncated = bytes.len() > OUTPUT_LIMIT;
    if truncated {
        bytes.truncate(OUTPUT_LIMIT);
    }
    (bytes, truncated)
}
pub(crate) fn safe(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            output.extend(ch.escape_default());
        } else {
            output.push(ch);
        }
    }
    output
}
// Each replacement occupies one terminal cell, preserving Git's graph lanes.
fn graph_icons(graph: &str) -> String {
    graph
        .chars()
        .map(|ch| match ch {
            '*' => '●',
            '|' => '│',
            '/' => '╱',
            '\\' => '╲',
            '_' | '-' => '─',
            other => other,
        })
        .collect()
}

fn row(text: String, action: Option<Action>, columns: usize) -> TreeLine {
    let color = if text.starts_with("COMMIT ")
        || text.starts_with("PATCH ")
        || text.starts_with("HISTORY ")
        || text.starts_with("FILES ")
        || text.starts_with("FILE ")
        || text.starts_with("CHANGES ")
        || text.starts_with("LATEST ")
        || text.starts_with("DIFF ")
    {
        Some(DIRECTORY_COLOR)
    } else if text.starts_with('+') {
        Some(GIT_STAGED_COLOR)
    } else if text.starts_with('-') {
        Some(GIT_DELETED_COLOR)
    } else {
        None
    };
    let text = if let Some(color) = color {
        paint(&text, color)
    } else {
        text
    };
    let mut row = overview_row(text, Some(columns));
    row.history_hit = action.as_ref().map(|_| (0, row.full_width));
    row.history = action;
    row
}
fn lines(bytes: &[u8], columns: usize) -> Vec<TreeLine> {
    let text = String::from_utf8_lossy(bytes);
    let mut rows: Vec<_> = text
        .lines()
        .take(ROW_LIMIT)
        .map(|line| row(safe(line), None, columns))
        .collect();
    if text.lines().count() > ROW_LIMIT {
        rows.push(row(
            "… output rows omitted (4,096-row limit)".into(),
            None,
            columns,
        ));
    }
    rows
}

/// Recent commits keep their local time (the viewer's `TZ` or system zone); narrower windows shorten the label instead of hiding it.
fn date_label(date_time: &str, with_time: bool, columns: usize) -> &str {
    let part = |range: std::ops::Range<usize>| date_time.get(range).unwrap_or(date_time);
    match (with_time, columns) {
        (_, 0..=23) => part(5..10),
        (true, 24..=59) => part(5..16),
        (true, _) => date_time,
        (false, _) => part(0..10),
    }
}

fn date_columns(date: &str, columns: usize) -> usize {
    if columns == usize::MAX { columns } else { columns.saturating_sub(crate::text::terminal_width(date) + 2) }
}

fn append_date(text: &mut String, date: &str, columns: usize) {
    let padding = if columns == usize::MAX {
        2
    } else {
        columns.saturating_sub(crate::text::terminal_width(text) + crate::text::terminal_width(date))
    };
    text.extend(std::iter::repeat_n(' ', padding));
    text.push_str(&paint(date, DATE_COLOR));
}

// Wrap on the scanner worker; continuation rows leave graph/hash cells empty.
fn commit_rows(prefix: String, body: String, decoration_bytes: usize, action: Action, date: &str, columns: usize) -> Vec<TreeLine> {
    use unicode_width::UnicodeWidthChar;
    let columns = if columns == usize::MAX { columns } else { columns.saturating_sub(2).max(1) }; // Live selection marker.
    let text_columns = date_columns(date, columns);
    let indent = crate::text::terminal_width(&prefix).min(text_columns.saturating_sub(2));
    let capacity = text_columns.saturating_sub(indent).max(2);
    let mut fitted_prefix = String::new();
    crate::text::append_clipped(&mut fitted_prefix, &prefix, indent);
    let mut remaining = body.as_str();
    let mut rows = Vec::new();
    loop {
        let consumed = body.len() - remaining.len();
        let mut width = 0;
        let mut end = remaining.len();
        let mut space = None;
        for (index, ch) in remaining.char_indices() {
            let cells = ch.width().unwrap_or(0);
            if width + cells > capacity {
                end = space.filter(|&index| index > 0).unwrap_or(index);
                break;
            }
            width += cells;
            if ch.is_whitespace() {
                space = Some(index);
            }
        }
        let first = rows.is_empty();
        let mut text = format!("{}{}{}", if first { fitted_prefix.clone() } else { " ".repeat(indent) },
            paint(&remaining[..end.min(decoration_bytes.saturating_sub(consumed))], DIRECTORY_COLOR),
            &remaining[end.min(decoration_bytes.saturating_sub(consumed))..end]);
        if first {
            append_date(&mut text, date, columns);
        }
        rows.push(row(
            text,
            if first { Some(action.clone()) } else { None },
            columns,
        ));
        let next = remaining[end..].trim_start();
        remaining = next;
        if remaining.is_empty() {
            break;
        }
    }
    rows
}
/// `git diff HEAD` for one tracked path, or an untracked file's text as added lines, both bounded
/// by `OUTPUT_LIMIT`. Binary untracked content is reported rather than dumped.
fn working_patch(root: &Path, path: &Path, untracked: bool) -> Option<(Vec<u8>, bool)> {
    if !untracked {
        let path = path.to_str()?;
        return capture(root, &["--literal-pathspecs", "diff", "HEAD", "--no-color", "--no-ext-diff", "--no-textconv", "--", path]);
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(std::fs::File::open(path).ok()?, OUTPUT_LIMIT as u64 + 1), &mut bytes).ok()?;
    if bytes.contains(&0) {
        return Some((b"Binary file".to_vec(), false));
    }
    let truncated = bytes.len() > OUTPUT_LIMIT;
    bytes.truncate(OUTPUT_LIMIT);
    let mut added = Vec::with_capacity(bytes.len() + bytes.len() / 16);
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        added.push(b'+');
        added.extend_from_slice(line);
    }
    Some((added, truncated))
}

/// Rows for [`Action::Changes`]: `MODIFIED`, `STAGED`, `UNTRACKED` and `CONFLICT` list their own
/// files and diff; any other label (`TOTALS`, `ADDED`, `DELETED`) lists every change against `HEAD`.
fn changes(root: &Path, label: &str, columns: usize) -> Vec<TreeLine> {
    use crate::model::GitState;
    let Some(snapshot) = crate::git::git_snapshot_with(root, true, false) else {
        return vec![row("CHANGES · Git status unavailable · Esc returns".into(), None, columns)];
    };
    let wanted = |state: GitState| match label {
        "MODIFIED" => matches!(state, GitState::Modified | GitState::Both),
        "STAGED" => matches!(state, GitState::Staged | GitState::Both),
        "UNTRACKED" => state == GitState::Untracked,
        "CONFLICT" => state == GitState::Conflict,
        _ => !matches!(state, GitState::Clean | GitState::Subtree),
    };
    let mut files: Vec<_> = snapshot.states.iter().filter(|(_, state)| wanted(**state)).collect();
    files.sort_by_key(|(path, _)| *path);
    let mut rows = vec![row(
        format!("CHANGES · {} · {} files · Enter opens a file · Esc returns", safe(label), files.len()),
        None,
        columns,
    )];
    for (path, state) in files.iter().take(ROW_LIMIT) {
        let action = Action::Working { path: snapshot.root.join(path), untracked: **state == GitState::Untracked };
        rows.push(row(format!("  {}  {}", crate::render::git_marker(**state), safe(&path.to_string_lossy())), Some(action), columns));
    }
    let tracked: Vec<_> = files.iter().filter(|(_, state)| **state != GitState::Untracked)
        .map(|(path, _)| path.as_path()).collect();
    let mut args = vec!["--literal-pathspecs", "diff", "--no-color", "--no-ext-diff", "--no-textconv"];
    match label {
        "STAGED" => args.push("--cached"),
        "MODIFIED" | "CONFLICT" => {}
        _ => args.push("HEAD"),
    }
    args.push("--");
    if tracked.is_empty() { return rows; }
    args.extend(diff_paths(&tracked));
    if let Some((bytes, truncated)) = capture(root, &args) {
        rows.push(row(format!("DIFF · {}", if label == "STAGED" { "index vs HEAD" } else if matches!(label, "MODIFIED" | "CONFLICT") { "working tree vs index" } else { "working tree vs HEAD" }), None, columns));
        rows.extend(lines(&bytes, columns));
        if truncated { rows.push(row("Output truncated at 256 KiB".into(), None, columns)); }
    }
    rows
}

/// ponytail: names at most 256 paths on the command line; larger sets, and sets holding a name
/// that is not UTF-8 (arguments are text here), diff the whole checkout instead of leaving files out.
fn diff_paths<'a>(files: &[&'a Path]) -> Vec<&'a str> {
    let named: Option<Vec<_>> = files.iter().map(|path| path.to_str()).collect();
    named.filter(|paths| paths.len() <= 256).unwrap_or_else(|| vec!["."])
}

fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Cache {
    fn detail(&mut self, root: &Path, action: &Action) -> Option<(Vec<u8>, bool)> {
        if let Action::Working { path, untracked } = action {
            return working_patch(root, path, *untracked);
        }
        if let Some(index) = self.details.iter().position(|(key, _, _)| key == action) {
            let entry = self.details.remove(index)?;
            let output = (entry.1.clone(), entry.2);
            self.details.push_back(entry);
            return Some(output);
        }
        let output = match action {
            Action::Commit { oid, .. } if valid_oid(oid) => capture(
                root,
                &[
                    "show",
                    "--no-patch",
                    "--no-color",
                    "--no-show-signature",
                    "--format=%H%n%P%nAuthor: %an <%ae>%nDate: %aI%n%n%B",
                    oid,
                    "--",
                ],
            ),
            Action::Patch { oid, base, path } if valid_oid(oid) => {
                let mut args = vec![
                    "--literal-pathspecs",
                    "diff-tree",
                    "--root",
                    "--no-commit-id",
                    "-r",
                    "-p",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                ];
                if let Some(base) = base {
                    args.push(base);
                }
                args.extend([oid.as_str(), "--", path.as_str()]);
                capture(root, &args)
            }
            _ => None,
        }?;
        if !git_cancelled() {
            if self.details.len() == 8 {
                self.details.pop_front();
            }
            self.details
                .push_back((action.clone(), output.0.clone(), output.1));
        }
        Some(output)
    }

    pub(crate) fn collect(
        &mut self,
        root: &Path,
        request: &Request,
        columns: usize,
    ) -> Vec<TreeLine> {
        let mut rows = Vec::new();
        if request.scopes {
            rows.push(row(
                "HISTORY SCOPE · Enter selects · Esc returns".into(),
                None,
                columns,
            ));
            rows.push(row(
                "All local branches + registered worktree HEADs".into(),
                Some(Action::Scope(String::new())),
                columns,
            ));
            rows.push(row(
                "Current checkout (HEAD)".into(),
                Some(Action::Scope("HEAD".into())),
                columns,
            ));
            if let Some((refs, truncated)) = capture(
                root,
                &["for-each-ref", "--format=%(refname)", "refs/heads/"],
            ) {
                for name in String::from_utf8_lossy(&refs).lines().take(ROW_LIMIT) {
                    rows.push(row(
                        format!("Branch {}", safe(name.trim_start_matches("refs/heads/"))),
                        Some(Action::Scope(name.into())),
                        columns,
                    ));
                }
                if truncated || String::from_utf8_lossy(&refs).lines().count() > ROW_LIMIT {
                    rows.push(row(
                        "Branch list incomplete (256 KiB / 4,096-row limit)".into(),
                        None,
                        columns,
                    ));
                }
            }
            if let Some((registry, truncated)) = registry(root) {
                let mut path = String::new();
                for field in registry.split(|b| *b == 0) {
                    if rows.len() >= ROW_LIMIT {
                        rows.push(row(
                            "… scope rows omitted (4,096-row limit)".into(),
                            None,
                            columns,
                        ));
                        break;
                    }
                    if let Some(value) = field.strip_prefix(b"worktree ") {
                        path = safe(&String::from_utf8_lossy(value));
                    }
                    if let Some(value) = field.strip_prefix(b"HEAD ") {
                        let oid = String::from_utf8_lossy(value);
                        if valid_oid(&oid) && !oid.bytes().all(|b| b == b'0') {
                            rows.push(row(
                                format!("Worktree {path} @ {}", &oid[..8]),
                                Some(Action::Scope(oid.into_owned())),
                                columns,
                            ));
                        }
                    }
                }
                if truncated {
                    rows.push(row(
                        "Worktree scope list truncated at 256 KiB".into(),
                        None,
                        columns,
                    ));
                }
            } else if let Some(notice) = registry_notice(probe(root)) {
                rows.push(row(notice, None, columns));
            }
            return rows;
        }
        if let Some(Action::Changes(label)) = &request.target {
            return changes(root, label, columns);
        }
        if let Some(action) = &request.target {
            if let Some((bytes, truncated)) = self.detail(root, action) {
                match action {
                    Action::Commit { oid, parent } => {
                        let text = String::from_utf8_lossy(&bytes);
                        let mut metadata = text.splitn(3, '\n');
                        let full_oid = metadata.next().unwrap_or(oid);
                        let parents: Vec<&str> =
                            metadata.next().unwrap_or("").split_whitespace().collect();
                        let base = parents.get(*parent).copied();
                        rows.push(row(
                            format!("COMMIT {full_oid} · Esc returns"),
                            None,
                            columns,
                        ));
                        for (index, id) in parents.iter().enumerate() {
                            rows.push(row(
                                format!(
                                    "{} Parent {}: {} · Enter compares",
                                    if index == *parent { "›" } else { " " },
                                    index + 1,
                                    id
                                ),
                                Some(Action::Commit {
                                    oid: oid.clone(),
                                    parent: index,
                                }),
                                columns,
                            ));
                        }
                        rows.extend(lines(metadata.next().unwrap_or("").as_bytes(), columns));
                        rows.push(row(
                            format!(
                                "FILES · {} · Enter opens patch",
                                base.map_or("root commit".into(), |id| format!(
                                    "compared with parent {} ({})",
                                    parent + 1,
                                    &id[..8]
                                ))
                            ),
                            None,
                            columns,
                        ));
                        let mut args = vec![
                            "diff-tree",
                            "--root",
                            "--no-commit-id",
                            "-r",
                            "--numstat",
                            "-z",
                            "--no-renames",
                            "--no-ext-diff",
                            "--no-textconv",
                        ];
                        if let Some(base) = base {
                            args.push(base);
                        }
                        args.extend([oid.as_str(), "--"]);
                        if let Some((stats, partial)) = capture(root, &args) {
                            for record in stats
                                .split(|b| *b == 0)
                                .filter(|r| !r.is_empty())
                                .take(ROW_LIMIT)
                            {
                                let mut fields = record.splitn(3, |b| *b == b'\t');
                                let added = fields.next().unwrap_or_default();
                                let deleted = fields.next().unwrap_or_default();
                                let Some(path) = fields.next() else {
                                    continue;
                                };
                                // Keep the exact path separately from its escaped terminal label.
                                let Ok(path) = std::str::from_utf8(path) else {
                                    rows.push(row(
                                        "Non-UTF-8 path · patch unavailable".into(),
                                        None,
                                        columns,
                                    ));
                                    continue;
                                };
                                let diff = if added == b"-" {
                                    "binary".into()
                                } else {
                                    format!(
                                        "+{} -{}",
                                        String::from_utf8_lossy(added),
                                        String::from_utf8_lossy(deleted)
                                    )
                                };
                                rows.push(row(
                                    format!("  {diff}  {}", safe(path)),
                                    Some(Action::Patch {
                                        oid: oid.clone(),
                                        base: base.map(str::to_owned),
                                        path: path.into(),
                                    }),
                                    columns,
                                ));
                            }
                            if partial
                                || stats.split(|b| *b == 0).filter(|r| !r.is_empty()).count()
                                    > ROW_LIMIT
                            {
                                rows.push(row(
                                    "File summary incomplete (256 KiB / 4,096-row limit)".into(),
                                    None,
                                    columns,
                                ));
                            }
                        } else {
                            rows.push(row(
                                "File summary unavailable (parent object may be missing)".into(),
                                None,
                                columns,
                            ));
                        }
                    }
                    Action::Patch { oid, path, base } => {
                        rows.push(row(
                            format!(
                                "PATCH {} · {} · {} · Esc returns",
                                &oid[..8],
                                safe(path),
                                base.as_deref()
                                    .map_or("root".into(), |id| format!("parent {}", &id[..8]))
                            ),
                            None,
                            columns,
                        ));
                        rows.extend(lines(&bytes, columns));
                        if bytes.is_empty() {
                            rows.push(row("No textual patch available".into(), None, columns));
                        }
                    }
                    Action::Working { path, untracked } => {
                        let full: PathBuf = path.components().collect();
                        let base: PathBuf = probe(root).components().collect();
                        // Relative to the Git working directory, so commit patches name it plainly.
                        let relative = full.strip_prefix(&base).unwrap_or(&full).to_string_lossy().into_owned();
                        let shown = safe(&relative);
                        // Newest first; each commit opens its own patch of this file.
                        let commits = Some(relative.as_str()).filter(|_| !*untracked).and_then(|spec| capture(root, &[
                            "--literal-pathspecs", "log", "-n", "40", "--no-color",
                            "--format=%H%x09%cd%x09%s", "--date=format-local:%Y-%m-%d", "--", spec,
                        ])).map(|(log, _)| String::from_utf8_lossy(&log).lines().filter_map(|line| {
                            let mut fields = line.splitn(3, '\t');
                            let (oid, date, subject) = (fields.next()?, fields.next()?, fields.next().unwrap_or(""));
                            valid_oid(oid).then(|| (oid.to_owned(), date.to_owned(), subject.to_owned()))
                        }).collect::<Vec<_>>()).unwrap_or_default();
                        rows.push(row(
                            format!("FILE · {shown} · {} commits · Enter opens a commit · Esc returns", commits.len()),
                            None,
                            columns,
                        ));
                        for (oid, date, subject) in &commits {
                            let action = Action::Patch { oid: oid.clone(), base: None, path: relative.clone() };
                            rows.push(row(format!("  {date}  {}  {}", &oid[..7], safe(subject)), Some(action), columns));
                        }
                        // A file with neither a diff nor history is untracked even if not marked so.
                        let fallback = (!*untracked && bytes.is_empty() && commits.is_empty())
                            .then(|| working_patch(root, path, true)).flatten();
                        let (bytes, untracked) = match &fallback {
                            Some((added, _)) => (added.as_slice(), &true),
                            None => (bytes.as_slice(), untracked),
                        };
                        if !bytes.is_empty() {
                            rows.push(row(
                                format!("CHANGES · {}", if *untracked { "untracked, shown as added" } else { "uncommitted, working tree vs HEAD" }),
                                None,
                                columns,
                            ));
                            rows.extend(lines(bytes, columns));
                        } else if let Some((oid, _, subject)) = commits.first() {
                            // A clean file shows its latest committed change.
                            let latest = Action::Patch { oid: oid.clone(), base: None, path: relative.clone() };
                            rows.push(row(format!("LATEST · {} {} · no uncommitted changes", &oid[..7], safe(subject)), None, columns));
                            if let Some((patch, _)) = self.detail(root, &latest) {
                                rows.extend(lines(&patch, columns));
                            }
                        } else {
                            rows.push(row("No changes or committed history for this file".into(), None, columns));
                        }
                    }
                    Action::Scope(_) | Action::Changes(_) => {}
                }
                if truncated {
                    rows.push(row("Output truncated at 256 KiB".into(), None, columns));
                }
            } else {
                rows.push(row(
                    "Commit/patch unavailable · Esc returns".into(),
                    None,
                    columns,
                ));
            }
            return rows;
        }
        let scope = request
            .scope
            .as_deref()
            .unwrap_or("local branches + worktree HEADs");
        let heading = format!(
            "COMMIT HISTORY · {} · latest {} · [s] scope [o] older · Enter details",
            safe(scope),
            request.limit
        );
        let heading_columns = if columns == usize::MAX { columns } else { columns.saturating_sub(2).max(1) };
        let mut fitted_heading = String::new();
        crate::text::append_clipped(
            &mut fitted_heading,
            &heading,
            date_columns("DATE", heading_columns),
        );
        append_date(&mut fitted_heading, "DATE", heading_columns);
        rows.push(row(fitted_heading, None, heading_columns));
        let refs = capture(
            root,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads/",
            ],
        );
        let registry = registry(root);
        let head = capture(root, &["rev-parse", "--verify", "HEAD"]);
        let mut signature = Vec::new();
        let mut partial_refs = false;
        for value in [&refs, &registry, &head].into_iter().flatten() {
            signature.extend_from_slice(&value.0);
            signature.push(0);
            partial_refs |= value.1;
        }
        let mut worktree_heads: HashMap<String, Vec<String>> = HashMap::new();
        if let Some((bytes, _)) = &registry {
            let mut path = String::new();
            for field in bytes.split(|byte| *byte == 0) {
                if let Some(value) = field.strip_prefix(b"worktree ") {
                    let value = String::from_utf8_lossy(value);
                    path = safe(
                        Path::new(value.as_ref())
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or(value.as_ref()),
                    );
                }
                if let Some(value) = field.strip_prefix(b"HEAD ") {
                    if let Ok(oid) = std::str::from_utf8(value) {
                        worktree_heads
                            .entry(oid.to_owned())
                            .or_default()
                            .push(path.clone());
                    }
                }
            }
        }
        let cached = self
            .graph
            .as_ref()
            .filter(|(key, stamp, _, _)| key == request && stamp == &signature);
        let output = if let Some((_, _, bytes, partial)) = cached {
            Some((bytes.clone(), *partial))
        } else {
            let count = format!("--max-count={}", request.limit.min(MAX_COMMITS));
            let mut args = vec![
                "log",
                "--graph",
                "--no-color",
                "--no-show-signature",
                "--decorate=short",
                "--decorate-refs=refs/heads/*",
                "--date=format-local:%Y-%m-%d %H:%M",
                "--format=%x00%H%x00%P%x00%cd%x00%h %d %s",
                &count,
            ];
            let mut heads = Vec::new();
            if let Some(scope) = request.scope.as_deref() {
                args.push(scope);
            } else {
                args.push("--branches");
                if head.is_some() {
                    args.push("HEAD");
                }
                if let Some((bytes, _)) = &registry {
                    heads = bytes
                        .split(|b| *b == 0)
                        .filter_map(|field| std::str::from_utf8(field.strip_prefix(b"HEAD ")?).ok())
                        .filter(|oid| valid_oid(oid) && !oid.bytes().all(|b| b == b'0'))
                        .collect();
                    heads.sort_unstable();
                    heads.dedup();
                }
                args.extend(heads);
            }
            args.push("--");
            let output = capture(root, &args);
            if let Some((bytes, truncated)) = &output {
                if !git_cancelled() {
                    self.graph = Some((request.clone(), signature, bytes.clone(), *truncated));
                }
            }
            output
        };
        if let Some((bytes, truncated)) = output {
            let mut commits = 0;
            for line in String::from_utf8_lossy(&bytes).lines().take(ROW_LIMIT) {
                let mut fields = line.splitn(5, '\0');
                let graph = fields.next().unwrap_or("");
                if let (Some(oid), Some(parents), Some(date_time), Some(label)) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                {
                    if valid_oid(oid) {
                        commits += 1;
                        let date = date_label(
                            date_time,
                            commits <= 10,
                            if columns == usize::MAX { columns } else { columns.saturating_sub(2) },
                        );
                        let hash_width = label
                            .split_once(' ')
                            .map_or(label.len(), |(hash, _)| hash.len());
                        let graph_width = crate::text::terminal_width(graph);
                        let merge = parents.split_whitespace().take(2).count() > 1;
                        let glyphs = graph_icons(graph);
                        let glyphs = if merge {
                            glyphs.replace('●', "◆")
                        } else {
                            glyphs
                        };
                        let worktrees = worktree_heads
                            .get(oid)
                            .map(|names| format!(" [wt: {}]", names.join(", ")))
                            .unwrap_or_default();
                        let (hash, subject) = label.split_once(' ').unwrap_or((label, ""));
                        let prefix = format!(
                            "{}{} ",
                            paint(&glyphs, MUTED_COLOR),
                            paint(&safe(hash), DIRECTORY_COLOR),
                        );
                        let mut wrapped = commit_rows(
                            prefix,
                            format!("{} {}", worktrees.trim_start(), safe(subject)).trim_start().into(),
                            worktrees.trim_start().len(),
                            Action::Commit { oid: oid.into(), parent: 0 },
                            date,
                            columns,
                        );
                        wrapped[0].history_hit = Some((graph_width, graph_width + hash_width));
                        rows.extend(wrapped);
                    }
                } else {
                    rows.push(row(paint(&graph_icons(graph), MUTED_COLOR), None, columns));
                }
            }
            if commits == 0 {
                rows.push(row(
                    "No commits available (HEAD may be unborn)".into(),
                    None,
                    columns,
                ));
            }
            if truncated || String::from_utf8_lossy(&bytes).lines().count() > ROW_LIMIT {
                rows.push(row(
                    "Graph output incomplete (256 KiB / 4,096-row limit)".into(),
                    None,
                    columns,
                ));
            }
            if partial_refs {
                rows.push(row(
                    "History scope incomplete: ref/worktree output exceeded 256 KiB".into(),
                    None,
                    columns,
                ));
            }
            if registry.is_none() {
                rows.extend(registry_notice(probe(root)).map(|notice| row(notice, None, columns)));
            }
            if commits >= request.limit {
                rows.push(row(
                    if request.limit >= MAX_COMMITS {
                        "History limit reached: 1,000 commits".into()
                    } else {
                        "[o] Load 80 older commits".into()
                    },
                    None,
                    columns,
                ));
            }
        } else {
            rows.push(row(
                registry.is_none().then(|| registry_notice(probe(root))).flatten().unwrap_or_else(|| "History unavailable (repository/object may be missing)".into()),
                None,
                columns,
            ));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_process::git_command;
    use std::fs;

    #[test]
    fn commit_subject_wraps_without_losing_unicode_or_hash_navigation() {
        let action = Action::Commit { oid: "a".repeat(40), parent: 0 };
        let body = "Keep 界e\u{301} and extraordinarilylongwords intact";
        let rows = commit_rows("● abcdefg ".into(), body.into(), 0, action.clone(), "2026-10-04", 38);
        assert_eq!(rows[0].history, Some(action));
        assert!(rows[1..].iter().all(|row| row.history.is_none() && row.full_text().starts_with("          ")));
        assert!(rows.iter().all(|row| crate::text::terminal_width(&row.display) <= 36));
        assert!(rows[0].display.ends_with("  2026-10-04"));
        assert_eq!(crate::text::terminal_width(&rows[0].display), 36);
        assert!(rows[1..].iter().all(|row| !row.full_text().contains("2026-10-04")));
        let restored: String = rows.iter().enumerate().map(|(index, row)| {
            let text = if index == 0 { row.full_text().strip_suffix("2026-10-04").unwrap() } else { row.full_text() };
            text.chars().skip(10).filter(|ch| !ch.is_whitespace()).collect::<String>()
        }).collect();
        assert_eq!(restored, body.chars().filter(|ch| !ch.is_whitespace()).collect::<String>());
    }

    #[test]
    fn history_dates_stay_visible_and_shorten_with_width() {
        let action = Action::Commit { oid: "b".repeat(40), parent: 0 };
        let full = "2026-10-04 15:00";
        for (columns, with_time, expected) in [
            (usize::MAX, true, "2026-10-04 15:00"),
            (80, true, "2026-10-04 15:00"),
            (40, true, "10-04 15:00"),
            (40, false, "2026-10-04"),
            (20, true, "10-04"),
            (8, false, "10-04"),
        ] {
            let date = date_label(full, with_time, columns);
            assert_eq!(date, expected);
            let rows = commit_rows("● abcdefg ".into(), "A long commit subject".into(), 0, action.clone(), date, columns.saturating_add(2));
            assert!(rows[0].display.ends_with(expected), "{columns}: {}", rows[0].display);
            assert!(rows.iter().all(|row| crate::text::terminal_width(&row.display) <= columns));
            assert_eq!(rows.iter().filter(|row| row.history.is_some()).count(), 1);
        }
        let rows = commit_rows("● abcdefg ".into(), "A long commit subject".into(), 0, action, full, usize::MAX);
        assert_eq!(rows[0].display, "● abcdefg A long commit subject  2026-10-04 15:00");
    }

    #[test]
    fn history_dates_use_the_viewers_time_zone() {
        if let Some(root) = std::env::var_os("STATUS_TEST_ROOT") {
            for row in Cache::default().collect(Path::new(&root), &Request::default(), usize::MAX) {
                println!("{}", row.full_text());
            }
            let file = Request { target: Some(Action::Working { path: Path::new(&root).join("file"), untracked: false }), ..Request::default() };
            for row in Cache::default().collect(Path::new(&root), &file, usize::MAX) {
                println!("file| {}", row.full_text());
            }
            return;
        }
        let root = std::env::temp_dir().join(format!("status-history-zone-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        git_command(&root, &["init", "-q", "-b", "main"]).unwrap();
        // A fixed commit: 2026-01-02 20:30 UTC.
        fs::write(root.join("file"), "x\n").unwrap();
        git_command(&root, &["add", "file"]).unwrap();
        let tree = String::from_utf8(git_command(&root, &["write-tree"]).unwrap()).unwrap();
        let object = root.join("commit");
        fs::write(&object, format!("tree {}\nauthor T <t@example.invalid> 1767000000 +0000\ncommitter T <t@example.invalid> 1767385800 +0000\n\nfixed\n", tree.trim())).unwrap();
        let oid = String::from_utf8(git_command(&root, &["hash-object", "-w", "-t", "commit", object.to_str().unwrap()]).unwrap()).unwrap();
        git_command(&root, &["update-ref", "refs/heads/main", oid.trim()]).unwrap();
        // POSIX zones need no tzdata, so this holds in minimal containers too.
        for (zone, expected) in [("UTC0", "2026-01-02 20:30"), ("JST-9", "2026-01-03 05:30"), ("PST8PDT,M3.2.0,M11.1.0", "2026-01-02 12:30")] {
            let shown = crate::git_process::rerun_test("history::tests::history_dates_use_the_viewers_time_zone",
                &[("TZ", zone.as_ref()), ("STATUS_TEST_ROOT", root.as_os_str())]);
            assert!(shown.contains(&format!("fixed  {expected}")), "{zone}: {shown}");
            assert!(shown.contains(&format!("file|   {}", &expected[..10])), "a file's commits carry the same day: {shown}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn change_diffs_cover_names_that_are_not_utf8() {
        let odd = crate::branches::git_path(b"caf\xe9.txt");
        assert_eq!(diff_paths(&[Path::new("a"), Path::new("b c")]), ["a", "b c"]);
        assert_eq!(diff_paths(&[Path::new("a"), &odd]), ["."]);
        assert_eq!(diff_paths(&[Path::new("a"); 257]), ["."]);
    }

    #[test]
    fn graph_icons_preserve_lane_width_and_topology() {
        let ascii = "* |\\ / _- ";
        let icons = graph_icons(ascii);
        assert_eq!(icons, "● │╲ ╱ ── ");
        assert_eq!(
            crate::text::terminal_width(ascii),
            crate::text::terminal_width(&icons)
        );
    }

    #[test]
    fn history_inspects_root_merge_parents_literal_paths_and_binary_changes() {
        let root = std::env::temp_dir().join(format!("status-history-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| git_command(&root, args).unwrap();
        let commit = |message: &str| {
            git(&["add", "."]);
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                message,
            ]);
        };
        git(&["init", "-q", "-b", "main"]);
        let mut cache = Cache::default();
        assert!(cache
            .collect(&root, &Request::default(), 80)
            .iter()
            .all(|row| row.history.is_none()));
        let path = "odd [x]\t界's.txt";
        fs::write(root.join(path), "first\n").unwrap();
        fs::write(root.join("binary.dat"), [0, 1, 2]).unwrap();
        commit("root \x1b[31munsafe");
        let oid = String::from_utf8(git(&["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_owned();
        let request = Request {
            target: Some(Action::Commit {
                oid: oid.clone(),
                parent: 0,
            }),
            ..Request::default()
        };
        let detail = cache.collect(&root, &request, 20);
        assert!(detail
            .iter()
            .all(|row| crate::text::terminal_width(&row.display) <= 20));
        assert!(detail
            .iter()
            .any(|row| row.full_text().contains("\\u{1b}[31munsafe")));
        let patch = detail
            .iter()
            .find_map(|row| match &row.history {
                Some(Action::Patch { path: selected, .. }) if selected == path => {
                    row.history.clone()
                }
                _ => None,
            })
            .unwrap();
        assert!(cache
            .collect(
                &root,
                &Request {
                    target: Some(patch),
                    ..Request::default()
                },
                80
            )
            .iter()
            .any(|row| row.full_text().contains("+first")));
        let binary = detail
            .iter()
            .find_map(|row| match &row.history {
                Some(Action::Patch { path, .. }) if path == "binary.dat" => row.history.clone(),
                _ => None,
            })
            .unwrap();
        assert!(cache
            .collect(
                &root,
                &Request {
                    target: Some(binary),
                    ..Request::default()
                },
                80
            )
            .iter()
            .any(|row| row.full_text().contains("Binary files")));
        git(&["checkout", "-qb", "side"]);
        fs::write(root.join("side.txt"), "side\n").unwrap();
        commit("side work");
        git(&["checkout", "-q", "main"]);
        fs::write(root.join("main.txt"), "main\n").unwrap();
        commit("main work");
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "merge",
            "-qm",
            "merge work",
            "side",
        ]);
        let graph = cache.collect(&root, &Request::default(), 80);
        assert_eq!(graph.iter().filter(|row| row.history.is_some()).count(), 4);
        assert!(graph
            .iter()
            .any(|row| row.full_text().contains("◆") && row.full_text().contains("[wt:")));
        assert!(graph.iter().any(|row| row.full_text().contains("◆") && row.full_text().contains("[wt:")));
        let merge = graph
            .iter()
            .find_map(|row| match &row.history {
                Some(Action::Commit { oid, .. }) if row.full_text().contains("merge work") => {
                    Some(oid.clone())
                }
                _ => None,
            })
            .unwrap();
        for (parent, expected) in [(0, "side.txt"), (1, "main.txt")] {
            let rows = cache.collect(
                &root,
                &Request {
                    target: Some(Action::Commit {
                        oid: merge.clone(),
                        parent,
                    }),
                    ..Request::default()
                },
                80,
            );
            assert_eq!(
                rows.iter()
                    .filter(|row| matches!(row.history, Some(Action::Commit { .. })))
                    .count(),
                2
            );
            assert!(rows.iter().any(
                |row| matches!(&row.history, Some(Action::Patch { path, .. }) if path == expected)
            ));
        }
        let scoped = cache.collect(
            &root,
            &Request {
                scope: Some("refs/heads/side".into()),
                ..Request::default()
            },
            80,
        );
        assert_eq!(scoped.iter().filter(|row| row.history.is_some()).count(), 2);
        let limited = cache.collect(
            &root,
            &Request {
                limit: 1,
                ..Request::default()
            },
            80,
        );
        assert_eq!(
            limited.iter().filter(|row| row.history.is_some()).count(),
            1
        );
        assert!(limited.last().unwrap().full_text().contains("older"));
        fs::remove_dir_all(root).unwrap();
    }
}
