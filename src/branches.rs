use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc},
    thread,
    time::{Duration, Instant},
};

use crate::{
    git::git_snapshot_with,
    git_process::{git_cancelled, git_command, git_join, with_git_cancellation, worktree_registry},
    model::{overview_row, GitDelta, GitSnapshot, GitState, LinkMode, TreeLine, WorktreeIdentity},
    render::{git_color, render_git_delta},
    text::{append_clipped, paint, terminal_width, truncate_label, DIRECTORY_COLOR, MUTED_COLOR},
    tree::render_link,
};

const MAX_DETAIL_WORKERS: usize = 4;
const CHECKOUT_FRESHNESS: Duration = Duration::from_secs(1);
// Freshness only decides whether an inspected checkout must be recollected. Its last observed
// summary remains available to uninspected rows until that checkout or HEAD leaves the registry.

#[derive(Default)]
pub(super) struct BranchCache {
    pub(crate) smart_names: bool,
    pub(crate) worktree_paths: Vec<PathBuf>,
    worktree_rows: Vec<usize>,
    worktree_layout: Option<(Option<usize>, bool)>,
    divergences: HashMap<String, HashMap<String, Divergence>>,
    checkouts: HashMap<PathBuf, CachedCheckout>,
    panel: Option<PanelEntries>,
}

struct PanelEntries {
    worktrees: Vec<PanelWorktree>,
    branches: Vec<CheckoutName>,
    base: String,
}

struct PanelWorktree {
    path: PathBuf,
    name: CheckoutName,
    marker: &'static str,
    flags: String,
    divergence: String,
    local: String,
}

#[derive(Clone)]
struct CheckoutName {
    full: String,
    short: Option<String>,
}

impl BranchCache {
    pub(crate) fn has_repository_panel(&self) -> bool {
        self.panel.is_some()
    }

    pub(crate) fn repository_panel(&self, width: usize, columns: usize, links: LinkMode, snapshot: &GitSnapshot) -> Option<Arc<crate::model::RepositoryPanel>> {
        let entries = self.panel.as_ref()?;
        let terminal = io::stdout().is_terminal();
        let current = fs::canonicalize(&snapshot.root).unwrap_or_else(|_| snapshot.root.clone());
        let current_local = format_checkout_compact(snapshot);
        let local_width = entries.worktrees.iter()
            .map(|entry| terminal_width(if entry.path == current { &current_local } else { &entry.local }))
            .max().unwrap_or(0).max(5);
        let base_heading = format!("vs {}", entries.base);
        let divergence_width = entries.worktrees.iter().map(|entry| terminal_width(&entry.divergence))
            .max().unwrap_or(0).max(terminal_width(&base_heading));
        let identity_width = identity_share(columns.saturating_sub(divergence_width + 4), local_width);
        let local_space = columns.saturating_sub(identity_width + divergence_width + 4);
        let names: Vec<_> = entries.worktrees.iter().map(|entry| (entry.path.as_path(), &entry.name)).collect();
        let names = fitted_names(&names, identity_width.saturating_sub(2), self.smart_names);
        let heading = format!("WORKTREES ({}) [w]", entries.worktrees.len());
        let mut worktrees = vec![format!("{}{}{}{}{}",
            paint(&heading, DIRECTORY_COLOR),
            " ".repeat((identity_width + 2).saturating_sub(terminal_width(&heading))),
            paint(&base_heading, DIRECTORY_COLOR),
            " ".repeat(divergence_width.saturating_sub(terminal_width(&base_heading)) + 2),
            paint("LOCAL", crate::text::DIFF_HEADER_COLOR))];
        let mut worktree_ends = Vec::with_capacity(entries.worktrees.len());
        let mut worktree_identities = vec![None];
        for entry in &entries.worktrees {
            let start = worktrees.len();
            let identity = format!("{} {}{}", entry.marker, names[entry.path.as_path()], entry.flags);
            append_identity(&mut worktrees, &identity, Some(&entry.path), identity_width, links, terminal);
            worktree_identities.extend(worktrees[start..].iter().enumerate().map(|(index, row)| Some(WorktreeIdentity {
                path: entry.path.clone(), end: row.len(), full_end: None,
                marker: (index == 0).then(|| entry.marker.chars().next().unwrap()),
                current: entry.marker == "›", occupied: false,
            })));
            let local = if entry.path == current { &current_local } else { &entry.local };
            let first = &mut worktrees[start];
            first.push_str(&" ".repeat((identity_width + 2).saturating_sub(terminal_width(first))));
            first.push_str(&entry.divergence);
            first.push_str(&" ".repeat(divergence_width.saturating_sub(terminal_width(&entry.divergence)) + 2));
            first.push_str(&fit_local(local, local_space));
            worktree_ends.push(worktrees.len());
        }
        let mut branches = Vec::new();
        if !entries.branches.is_empty() {
            branches.push(paint(&format!("BRANCHES ({}) [b]", entries.branches.len()), DIRECTORY_COLOR));
            if self.smart_names {
                let labels: Vec<_> = entries.branches.iter().map(|name| (Path::new(&name.full), name)).collect();
                let labels = fitted_names(&labels, width.saturating_sub(2), true);
                branches.extend(entries.branches.iter().map(|name| format!("○ {}", labels[Path::new(&name.full)])));
            } else {
                for name in &entries.branches {
                    append_identity(&mut branches, &format!("○ {}", name.full), None, width, LinkMode::Never, false);
                }
            }
        }
        Some(Arc::new(crate::model::RepositoryPanel { width, columns, worktrees, worktree_ends, worktree_identities, branches, sections: Vec::new() }))
    }
}

#[derive(Clone, Copy)]
struct Divergence {
    ahead: usize,
    behind: usize,
}

struct CachedCheckout {
    head: String,
    summary: String,
    compact: String,
    observed_at: Instant,
}

pub(crate) struct WorktreeRecord {
    pub(crate) path: PathBuf,
    head: String,
    branch: String,
    flags: String,
    bare: bool,
}

struct BranchRecord {
    name: String,
    head: String,
}

#[derive(Clone, Copy)]
struct OverviewEntry<'a> {
    branch: &'a str,
    head: &'a str,
    checkout: Option<&'a WorktreeRecord>,
}

struct RenderedEntry<'a> {
    marker: &'static str,
    label: Cow<'a, str>,
    divergence: Cow<'static, str>,
    local: &'a str,
    path: Option<(&'a Path, String)>,
    flags: &'a str,
}

#[derive(Clone, Copy)]
enum DetailTask<'a> {
    Divergence { base: &'a str, head: &'a str },
    Checkout { path: &'a Path, head: &'a str },
}

enum DetailResult {
    Divergence(Option<Divergence>),
    Checkout {
        summary: String,
        compact: String,
        observed_at: Instant,
    },
    Cancelled,
}

fn append_identity(
    rows: &mut Vec<String>, identity: &str, path: Option<&Path>, width: usize, links: LinkMode, terminal: bool,
) {
    use unicode_width::UnicodeWidthChar;
    let mut remaining = identity;
    let mut first = true;
    let active = terminal && identity.starts_with("› ");
    while !remaining.is_empty() {
        let indent = if first { "" } else { "    " };
        let capacity = width.saturating_sub(indent.len()).max(2);
        let mut used = 0;
        let mut end = remaining.len();
        for (index, ch) in remaining.char_indices() {
            let cells = ch.width().unwrap_or(0);
            if used + cells > capacity {
                end = index;
                break;
            }
            used += cells;
        }
        let label = &remaining[..end];
        let row = format!("{indent}{}", path.map_or_else(|| label.to_owned(), |path| render_link(links, path, label, terminal)));
        rows.push(if active { paint(&row, crate::text::ACTIVE_CHECKOUT_COLOR) } else { row });
        remaining = &remaining[end..];
        first = false;
    }
}

/// Names keep at least half the space: a long LOCAL summary is clipped rather than wrapping every name.
fn identity_share(space: usize, local_width: usize) -> usize {
    space.saturating_sub(local_width).max(space / 2)
}

fn fit_local(local: &str, width: usize) -> String {
    if terminal_width(local) <= width { return local.to_owned(); }
    let mut fitted = String::new();
    append_clipped(&mut fitted, local, width.saturating_sub(1));
    fitted.push('…');
    fitted
}

fn name_separator(ch: char) -> bool {
    matches!(ch, '/' | '_' | '-' | '.' | '·') || ch.is_whitespace()
}

fn worktree_name(record: &WorktreeRecord, primary: &Path, smart: bool) -> CheckoutName {
    let branch = if record.bare {
        "bare".to_owned()
    } else if record.branch.is_empty() {
        format!("detached@{}", record.head.get(..8).unwrap_or(&record.head))
    } else {
        record.branch.escape_debug().to_string()
    };
    let relative = record.path.strip_prefix(primary).unwrap_or(&record.path);
    let path = if relative.as_os_str().is_empty() { "./".to_owned() }
        else { relative.to_string_lossy().escape_debug().to_string() };
    let full = format!("{path} · {branch}");
    let short = smart.then(|| {
        if record.path == primary { return branch; }
        let leaf = record.path.file_name().unwrap_or(record.path.as_os_str())
            .to_string_lossy().escape_debug().to_string();
        // Separators are not identity: sample_01 and sample/01 name the same work.
        let mut left = leaf.rsplit(name_separator).filter(|part| !part.is_empty());
        let mut right = branch.rsplit(name_separator).filter(|part| !part.is_empty());
        loop {
            match (left.next(), right.next()) {
                (None, None) | (Some(_), None) => return leaf,
                (None, Some(_)) => return branch,
                (Some(a), Some(b)) if a == b => {}
                _ => return format!("{leaf} · {branch}"),
            }
        }
    });
    CheckoutName { full, short }
}

fn fitted_names<'a>(names: &[(&'a Path, &CheckoutName)], width: usize, smart: bool) -> HashMap<&'a Path, String> {
    if !smart {
        return names.iter().map(|(path, name)| (*path, name.full.clone())).collect();
    }
    let candidates: Vec<_> = names.iter().map(|(path, name)| {
        let shown = if terminal_width(&name.full) <= width { name.full.as_str() }
            else { name.short.as_deref().unwrap_or(&name.full) };
        (*path, shown)
    }).collect();
    let mut labels = compact_names(&candidates, width);
    if names.iter().any(|(path, name)| terminal_width(&name.full) <= width && labels[path] != name.full) {
        // A collision among short names must not rename another identity that already fits.
        let mut occupied = HashSet::new();
        let mut shortened = Vec::new();
        for &(path, name) in names {
            if terminal_width(&name.full) <= width {
                labels.insert(path, name.full.clone());
                occupied.insert(name.full.clone());
            } else { shortened.push(path); }
        }
        shortened.sort_unstable();
        let mut next_id = 1;
        for path in shortened {
            let label = labels.get_mut(path).unwrap();
            if occupied.contains(label) {
                let original = std::mem::take(label);
                loop {
                    let id = format!("#{next_id}");
                    next_id += 1;
                    *label = if width > id.len() + 1 {
                        format!("{id} {}", truncate_label(&original, width - id.len() - 1))
                    } else { truncate_label(&id, width) };
                    if id.len() > width || !occupied.contains(label) { break; }
                }
            }
            occupied.insert(label.clone());
        }
    }
    labels
}

/// Linear prefix grouping and fitting; only ambiguous fitted names require a path sort.
/// No pairwise comparisons, filesystem work, or render-frame allocation.
fn compact_names<'a>(names: &[(&'a Path, &str)], width: usize) -> HashMap<&'a Path, String> {
    let family = |name: &str| name.find(name_separator).unwrap_or(name.len());
    let mut groups: HashMap<&str, (&str, usize)> = HashMap::new();
    for &(_, name) in names {
        let group = groups.entry(&name[..family(name)]).or_insert((name, 0));
        let shared = group.0.char_indices().zip(name.chars())
            .take_while(|((_, a), b)| a == b)
            .last().map_or(0, |((index, ch), _)| index + ch.len_utf8());
        group.0 = &group.0[..shared];
        group.1 += 1;
    }
    let mut labels = HashMap::with_capacity(names.len());
    for &(path, name) in names {
        let (prefix, count) = groups[&name[..family(name)]];
        let cut = prefix.char_indices().rev().find(|(_, ch)| name_separator(*ch))
            .map_or(0, |(index, ch)| index + ch.len_utf8());
        let short = if count > 1 && cut < name.len() && terminal_width(name) > width { &name[cut..] } else { name };
        let label = truncate_label(short, width);
        labels.insert(path, label);
    }
    let ambiguous = {
        let mut seen = HashSet::with_capacity(labels.len());
        labels.values().any(|label| !seen.insert(label.as_str()))
    };
    if ambiguous {
        // Stable registry-wide ordinals disambiguate identical basenames and clipping collisions.
        // Number every label in this case so a literal "#1 ..." cannot collide with a generated ID.
        let mut ordered: Vec<_> = names.iter().map(|(path, _)| *path).collect();
        ordered.sort_unstable();
        for (index, path) in ordered.into_iter().enumerate() {
            let label = labels.get_mut(path).unwrap();
            let id = format!("#{}", index + 1);
            *label = if width > id.len() + 1 {
                format!("{id} {}", truncate_label(label, width - id.len() - 1))
            } else {
                truncate_label(&id, width)
            };
        }
    }
    labels
}

pub(super) fn worktree_overview(
    root: &Path,
    worktrees_only: bool,
    columns: Option<usize>,
    links: LinkMode,
    limit: usize,
    inspect: std::ops::Range<usize>,
    cache: &mut BranchCache,
    cancel: Arc<AtomicBool>,
) -> Vec<TreeLine> {
    let installed = Arc::clone(&cancel);
    with_git_cancellation(installed, || {
        worktree_overview_inner(root, worktrees_only, columns, links, limit, inspect, cache, &cancel)
    })
}

fn worktree_overview_inner(
    root: &Path,
    worktrees_only: bool,
    columns: Option<usize>,
    links: LinkMode,
    limit: usize,
    inspect: std::ops::Range<usize>,
    cache: &mut BranchCache,
    cancel: &Arc<AtomicBool>,
) -> Vec<TreeLine> {
    cache.panel = None;
    if git_cancelled() {
        return Vec::new();
    }
    let probe = if root.is_file() {
        root.parent().unwrap_or(root)
    } else {
        root
    };
    if crate::git::outside_repository(probe) {
        cache.worktree_paths.clear();
        return Vec::new();
    }
    let (raw, refs) = git_join(
        || worktree_registry(|args| git_command(probe, args)),
        || git_command(
            probe,
            &[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(refname:strip=2)%00%(objectname)",
                "refs/heads/",
            ],
        ),
    );
    let Some(raw) = raw else {
        if !git_cancelled() { cache.worktree_paths.clear(); }
        return crate::git::registry_notice(probe).map(|notice| overview_row(notice, columns)).into_iter().collect();
    };
    if git_cancelled() {
        return Vec::new();
    }
    let records = parse_worktrees(&raw);
    cache.worktree_paths = records.iter().map(|record| record.path.clone()).collect();
    if git_cancelled() {
        return Vec::new();
    }

    let Some(refs) = refs else {
        return if git_cancelled() {
            Vec::new()
        } else {
            vec![overview_row("BRANCHES · unavailable".to_owned(), columns)]
        };
    };
    if git_cancelled() {
        return Vec::new();
    }
    let mut branches = parse_branches(&refs);

    let ref_positions: HashMap<&str, usize> = branches
        .iter()
        .enumerate()
        .map(|(index, branch)| (branch.name.as_str(), index))
        .collect();
    let default_branch = if ref_positions.get(&"main").is_some() {
        None
    } else {
        git_command(
            probe,
            &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
        )
        .and_then(|value| String::from_utf8(value).ok())
        .and_then(|value| {
            value
                .trim()
                .strip_prefix("refs/remotes/origin/")
                .map(str::to_owned)
        })
    };
    if git_cancelled() {
        return Vec::new();
    }
    let base_index = ref_positions
        .get(&"main")
        .copied()
        .or_else(|| {
            default_branch
                .as_deref()
                .and_then(|name| ref_positions.get(&name).copied())
        })
        .or_else(|| ref_positions.get(&"master").copied());
    let base = base_index.map(|index| {
        let branch = &branches[index];
        (branch.name.clone(), branch.head.clone())
    });
    drop(ref_positions);

    // A worktree can name an unborn branch which is not present in refs/heads yet.
    let unborn = {
        let mut branch_names: HashSet<&str> =
            branches.iter().map(|branch| branch.name.as_str()).collect();
        let mut unborn = Vec::new();
        for record in &records {
            if !record.branch.is_empty() && branch_names.insert(record.branch.as_str()) {
                unborn.push((record.branch.as_str(), record.head.as_str()));
            }
        }
        unborn
    };
    branches.reserve(unborn.len());
    branches.extend(unborn.into_iter().map(|(name, head)| BranchRecord {
        name: name.to_owned(),
        head: head.to_owned(),
    }));

    if git_cancelled() {
        return Vec::new();
    }
    let current = fs::canonicalize(probe).unwrap_or_else(|_| probe.to_path_buf());
    let current_path = records
        .iter()
        .filter(|record| current.starts_with(&record.path))
        .max_by_key(|record| record.path.components().count())
        .map(|record| record.path.as_path());

    let mut checkouts_by_branch: HashMap<&str, Vec<&WorktreeRecord>> = HashMap::new();
    for record in &records {
        if !record.branch.is_empty() {
            checkouts_by_branch
                .entry(record.branch.as_str())
                .or_default()
                .push(record);
        }
    }

    let mut entries = Vec::with_capacity(branches.len().saturating_add(records.len()));
    for branch in &branches {
        if let Some(checkouts) = checkouts_by_branch.get(&branch.name.as_str()) {
            for &checkout in checkouts {
                entries.push(OverviewEntry {
                    branch: branch.name.as_str(),
                    head: branch.head.as_str(),
                    checkout: Some(checkout),
                });
            }
        } else {
            entries.push(OverviewEntry {
                branch: branch.name.as_str(),
                head: branch.head.as_str(),
                checkout: None,
            });
        }
    }
    for record in records
        .iter()
        .filter(|record| record.branch.is_empty())
    {
        entries.push(OverviewEntry {
            branch: if record.bare { "bare" } else { "detached" },
            head: record.head.as_str(),
            checkout: Some(record),
        });
    }

    let base_name = base.as_ref().map(|(name, _)| name.as_str());
    let mut unattached: Vec<&str> = Vec::new();
    let layout = (columns, cache.smart_names);
    if worktrees_only && cache.worktree_layout != Some(layout) {
        cache.worktree_rows.clear();
        cache.worktree_layout = Some(layout);
    }
    let sort_by_recency = |entries: &mut Vec<OverviewEntry<'_>>, recency: &HashMap<PathBuf, u128>| {
        entries.sort_by_cached_key(|entry| {
            let path = &entry.checkout.expect("worktree entry").path;
            (
                std::cmp::Reverse(recency.get(path.as_path()).copied().unwrap_or(0)),
                path.clone(),
            )
        });
    };
    let mut overlap_recency = false;
    if worktrees_only {
        // Keep unchecked-out branch inventory separate from actual worktree rows.
        unattached = entries.iter().filter(|entry| entry.checkout.is_none()).map(|entry| entry.branch).collect();
        entries.retain(|entry| entry.checkout.is_some());
        // When every worktree is inspected, recency order cannot change the detail work, so the
        // recency lookup overlaps it instead of delaying it.
        overlap_recency = entries.len() <= limit && cache.worktree_rows.is_empty()
            && inspect.start == 0 && inspect.end >= entries.len() && !entries.is_empty();
        if !overlap_recency {
            sort_by_recency(&mut entries, &checkout_recency(probe, &records));
        }
    } else {
        entries.sort_by(|left, right| {
            entry_rank(*left, current_path, base_name)
                .cmp(&entry_rank(*right, current_path, base_name))
                .then_with(|| left.branch.cmp(right.branch))
        });
    }

    retain_current_cache(
        cache,
        base.as_ref().map(|(_, head)| head.as_str()),
        &entries,
        &records,
    );

    // Bound all per-entry Git work before creating detail tasks.
    let omitted = entries.len().saturating_sub(limit);
    entries.truncate(limit);
    let inspected = if worktrees_only && !cache.worktree_rows.is_empty() && !inspect.is_empty() {
        let start = cache.worktree_rows.get(inspect.start).copied().unwrap_or(entries.len());
        let end = cache.worktree_rows.get(inspect.end - 1).map_or(entries.len(), |index| index + 1);
        start.min(entries.len())..end.min(entries.len())
    } else {
        inspect.start.min(entries.len())..inspect.end.min(entries.len())
    };
    let requested_at = Instant::now();

    if let Some((_, base_head)) = &base {
        if inspected
            .clone()
            .any(|index| entries[index].head == base_head.as_str())
        {
            cache
                .divergences
                .entry(base_head.clone())
                .or_default()
                .entry(base_head.clone())
                .or_insert(Divergence {
                    ahead: 0,
                    behind: 0,
                });
        }
    }

    let mut tasks = Vec::with_capacity(inspected.len().saturating_mul(2));
    let mut requested_divergences = HashSet::new();
    let mut requested_checkouts = HashSet::new();
    for index in inspected.clone() {
        let entry = entries[index];
        if let Some((_, base_head)) = &base {
            let cached = cache
                .divergences
                .get(base_head.as_str())
                .and_then(|heads| heads.get(entry.head))
                .is_some();
            if !cached
                && usable_head(entry.head)
                && requested_divergences.insert(entry.head)
            {
                tasks.push(DetailTask::Divergence {
                    base: base_head.as_str(),
                    head: entry.head,
                });
            }
        }
        if let Some(checkout) = entry.checkout {
            if checkout.bare || checkout.path == current { continue; }
            let fresh = cache.checkouts.get(checkout.path.as_path()).is_some_and(|cached| {
                cached.head.as_str() == entry.head
                    && requested_at.saturating_duration_since(cached.observed_at)
                        < CHECKOUT_FRESHNESS
            });
            if !fresh && requested_checkouts.insert(checkout.path.as_path()) {
                tasks.push(DetailTask::Checkout {
                    path: checkout.path.as_path(),
                    head: entry.head,
                });
            }
        }
    }

    if git_cancelled() {
        return Vec::new();
    }
    let results = if overlap_recency {
        let (results, recency) = git_join(|| collect_details(probe, &tasks, cancel), || checkout_recency(probe, &records));
        sort_by_recency(&mut entries, &recency);
        results
    } else {
        collect_details(probe, &tasks, cancel)
    };
    // Cache what finished even when cancelled: each result is a complete observation, so a pass
    // cut short by churn still makes progress instead of being discarded.
    let mut divergence_updates = Vec::new();
    for (task_index, result) in results {
        match (tasks[task_index], result) {
            (
                DetailTask::Divergence { head, .. },
                DetailResult::Divergence(Some(divergence)),
            ) => divergence_updates.push((head, divergence)),
            (
                DetailTask::Checkout { path, head },
                DetailResult::Checkout {
                    summary,
                    compact,
                    observed_at,
                },
            ) => {
                cache.checkouts.insert(
                    path.to_path_buf(),
                    CachedCheckout {
                        head: head.to_owned(),
                        summary,
                        compact,
                        observed_at,
                    },
                );
            }
            (_, DetailResult::Cancelled | DetailResult::Divergence(None)) => {}
            (DetailTask::Divergence { .. }, DetailResult::Checkout { .. })
            | (DetailTask::Checkout { .. }, DetailResult::Divergence(_)) => unreachable!(),
        }
    }
    if let Some((_, base_head)) = &base {
        if !divergence_updates.is_empty() {
            let cached = cache.divergences.entry(base_head.clone()).or_default();
            for (head, divergence) in divergence_updates {
                cached.insert(head.to_owned(), divergence);
            }
        }
    }

    if git_cancelled() {
        return Vec::new();
    }
    let primary = records
        .first()
        .map(|record| record.path.as_path())
        .unwrap_or(probe);
    let mut rendered_entries = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().copied().enumerate() {
        if git_cancelled() {
            return Vec::new();
        }
        let inspect_entry = inspected.contains(&index);
        let marker = if is_current(entry, current_path) {
            "›"
        } else {
            " "
        };
        let label = if entry.branch == "detached"
            && entry
                .checkout
                .is_some_and(|record| record.branch.is_empty())
        {
            Cow::Owned(format!(
                "detached@{}",
                entry.head.get(..8).unwrap_or(entry.head)
            ))
        } else {
            Cow::Borrowed(entry.branch)
        };
        let divergence = divergence_label(entry, base.as_ref(), cache, inspect_entry);
        let (local, path, flags) = if let Some(checkout) = entry.checkout {
            let local = cache
                .checkouts
                .get(checkout.path.as_path())
                .filter(|cached| cached.head.as_str() == entry.head)
                .map_or_else(
                    || {
                        if inspect_entry {
                            "unavailable"
                        } else {
                            "…"
                        }
                    },
                    |cached| cached.summary.as_str(),
                );
            let local = if checkout.bare { "bare" } else if checkout.path == current { "see above" } else { local };
            let relative = checkout
                .path
                .strip_prefix(primary)
                .unwrap_or(checkout.path.as_path());
            let path_label = if relative.as_os_str().is_empty() {
                "./".to_owned()
            } else {
                relative.to_string_lossy().escape_debug().to_string()
            };
            (
                local,
                Some((checkout.path.as_path(), path_label)),
                checkout.flags.as_str(),
            )
        } else {
            ("—", None, "")
        };
        rendered_entries.push(RenderedEntry {
            marker,
            label,
            divergence,
            local,
            path,
            flags,
        });
    }
    let names: HashMap<_, _> = if worktrees_only && columns.is_some() {
        records.iter().map(|record| (record.path.as_path(), worktree_name(record, primary, cache.smart_names))).collect()
    } else { HashMap::new() };
    if worktrees_only && columns.is_some_and(|width| width >= 70) {
        let mut worktrees = Vec::with_capacity(rendered_entries.len());
        for entry in &rendered_entries {
            let Some((path, _)) = &entry.path else { continue; };
            let marker = if entry.marker == "›" { "›" } else { "•" };
            let local = cache.checkouts.get(*path).map_or(entry.local, |cached| cached.compact.as_str());
            worktrees.push(PanelWorktree {
                path: path.to_path_buf(), name: names[*path].clone(), marker,
                flags: entry.flags.to_owned(), local: local.to_owned(),
                divergence: if entry.divergence == "—" { "↑0 ↓0".to_owned() } else { entry.divergence.to_string() },
            });
        }
        let labels = branches.iter().filter(|branch| !checkouts_by_branch.contains_key(branch.name.as_str()))
            .map(|branch| CheckoutName { full: branch.name.clone(), short: None }).collect();
        cache.panel = Some(PanelEntries { worktrees, branches: labels,
            base: base.as_ref().map_or("main", |(name, _)| name.as_str()).to_owned() });
    }

    // Unbounded rows retain full paths and branch names for search and horizontal inspection.
    let full_path_width = rendered_entries
        .iter()
        .map(|entry| entry.path.as_ref().map_or(1, |(_, label)| terminal_width(label)))
        .max()
        .unwrap_or(1)
        .max(terminal_width("WORKTREE"));
    let local_width = rendered_entries
        .iter()
        .map(|entry| terminal_width(entry.local))
        .max()
        .unwrap_or(5)
        .max(5);
    let base_name = base.as_ref().map_or("unavailable", |(name, _)| name.as_str());
    let base_heading = format!("vs {base_name}");
    let divergence_width = rendered_entries
        .iter()
        .map(|entry| terminal_width(&entry.divergence))
        .max()
        .unwrap_or(0)
        .max(terminal_width(&base_heading));
    let natural_branch_width = rendered_entries
        .iter()
        .map(|entry| terminal_width(&entry.label))
        .max()
        .unwrap_or(6)
        .max(terminal_width("BRANCH"));
    let flags_width = rendered_entries
        .iter()
        .map(|entry| terminal_width(entry.flags))
        .max()
        .unwrap_or(0);
    let path_width = match columns {
        None => full_path_width,
        Some(width) => full_path_width.min(
            width
                .saturating_sub(2 + 2 + divergence_width + 2 + local_width + 2 + flags_width + natural_branch_width.min(24))
                .max(terminal_width("WORKTREE")),
        ),
    };
    let branch_width = match columns {
        None => natural_branch_width,
        Some(width) => width
            .saturating_sub(2 + path_width + 2 + divergence_width + 2 + local_width + 2 + flags_width)
            .min(natural_branch_width),
    };
    let compact_divergence = columns.is_some_and(|width| width >= 50);
    let natural_name_width = names.values().map(|name| terminal_width(&name.full)).max().unwrap_or(0).max(8);
    let compact_width = columns.filter(|_| worktrees_only).map(|width| {
        let space = width.saturating_sub(4 + if compact_divergence { divergence_width + 2 } else { 0 });
        natural_name_width.min(identity_share(space, local_width).max(8))
    });
    let compact = compact_width.map(|width| {
        let labels: Vec<_> = names.iter().map(|(&path, name)| (path, name)).collect();
        fitted_names(&labels, width, cache.smart_names)
    });
    let heading = if let Some(width) = compact_width {
        format!("  {:width$}  {}LOCAL", "WORKTREE",
            if compact_divergence { format!("{base_heading:divergence_width$}  ") } else { String::new() })
    } else {
        format!("  {:path_width$}  {:divergence_width$}  {:local_width$}  BRANCH", "WORKTREE", base_heading, "LOCAL")
    };
    let mut rows = vec![overview_row(paint(&heading, DIRECTORY_COLOR), columns)];
    let branch_start = 2 + path_width + 2 + divergence_width + 2 + local_width + 2;
    let mut navigation = vec![(crate::runtime::View::Worktrees, 2, 10)];
    if compact.is_none() { navigation.push((crate::runtime::View::Branches, branch_start, branch_start + 6)); }
    rows[0].navigation = Some(navigation.into_boxed_slice());
    let terminal = io::stdout().is_terminal();
    if worktrees_only { cache.worktree_rows.clear(); }
    for (entry_index, entry) in rendered_entries.into_iter().enumerate() {
        if git_cancelled() {
            return Vec::new();
        }
        let render = |label: &str, path_width: usize| {
            let (target, shown_width) = entry.path.as_ref().map_or_else(
                || ("—".to_owned(), 1),
                |(path, original)| {
                    let shown = truncate_label(original, path_width);
                    (render_link(links, path, &shown, terminal), terminal_width(&shown))
                },
            );
            format!(
                "{} {target}{}  {}{}  {}{}  {}{}",
                entry.marker,
                " ".repeat(path_width.saturating_sub(shown_width)),
                entry.divergence,
                " ".repeat(
                    divergence_width.saturating_sub(terminal_width(&entry.divergence))
                ),
                entry.local,
                " ".repeat(local_width.saturating_sub(terminal_width(entry.local))),
                paint(label, DIRECTORY_COLOR),
                entry.flags,
            )
        };
        let full = render(&entry.label, full_path_width);
        if columns.is_none() {
            rows.push(overview_row(full, None));
            continue;
        }
        let checkout = entry.path.as_ref()
            .filter(|(path, _)| entry.local != "bare" && path.is_dir())
            .map(|(path, _)| path.to_path_buf());
        // The full/branch representation highlights the path, before divergence and LOCAL.
        let full_identity_end = entry.path.as_ref().map(|(path, label)|
            entry.marker.len() + 1 + render_link(links, path, label, terminal).len());
        if let (Some(names), Some(width), Some((path, _))) = (&compact, compact_width, &entry.path) {
            let mut lines = Vec::new();
            append_identity(&mut lines, &format!("{} {}", entry.marker, names[path]), Some(path), width + 2, links, terminal);
            let identity_ends: Vec<_> = lines.iter().map(|line| overview_row(line.clone(), columns).display.len()).collect();
            let first_width = terminal_width(&lines[0]);
            let _ = write!(&mut lines[0], "{}  {}{}{}", " ".repeat((width + 2).saturating_sub(first_width)),
                if compact_divergence { format!("{}{}  ", entry.divergence,
                    " ".repeat(divergence_width.saturating_sub(terminal_width(&entry.divergence)))) } else { String::new() },
                fit_local(entry.local, columns.unwrap().saturating_sub(width + 4
                    + if compact_divergence { divergence_width + 2 } else { 0 } + terminal_width(entry.flags))), entry.flags);
            let mut full = Some(full);
            for (index, line) in lines.into_iter().enumerate() {
                let mut row = overview_row(line, columns);
                row.checkout = checkout.clone();
                row.checkout_continuation = index > 0;
                // One searchable full row per checkout; continuation rows keep their display links.
                row.full = Some(full.take().unwrap_or_default());
                row.full_width = terminal_width(row.full.as_deref().unwrap());
                row.worktree_identity = Some(Box::new(WorktreeIdentity {
                    path: path.to_path_buf(), end: identity_ends[index],
                    full_end: (index == 0).then_some(full_identity_end).flatten(),
                    marker: (index == 0).then(|| entry.marker.chars().next().unwrap()),
                    current: entry.marker == "›", occupied: false,
                }));
                rows.push(row);
                cache.worktree_rows.push(entry_index);
            }
        } else {
            let fitted = render(&truncate_label(&entry.label, branch_width), path_width);
            let mut row = overview_row(fitted, columns);
            row.checkout = checkout;
            row.full_width = terminal_width(&full);
            row.full = (row.display != full).then_some(full);
            if let Some((path, label)) = &entry.path {
                let identity = format!("{} {}", entry.marker, render_link(links, path, &truncate_label(label, path_width), terminal));
                row.worktree_identity = Some(Box::new(WorktreeIdentity {
                    path: path.to_path_buf(), end: overview_row(identity, columns).display.len(),
                    full_end: full_identity_end, marker: entry.marker.chars().next(),
                    current: entry.marker == "›", occupied: false,
                }));
            }
            rows.push(row);
        }
    }
    if !unattached.is_empty() {
        let text = format!("  BRANCHES · {} not checked out: {}", unattached.len(), unattached.join(", "));
        let mut row = overview_row(paint(&text, MUTED_COLOR), columns);
        if columns.is_some_and(|width| row.full_width > width && width > 0) {
            row.display.clear();
            append_clipped(&mut row.display, &paint(&text, MUTED_COLOR), columns.unwrap() - 1);
            row.display.push('…');
        }
        row.navigation = Some(vec![(crate::runtime::View::Branches, 2, 9)].into_boxed_slice());
        rows.push(row);
    }
    if omitted > 0 {
        rows.push(overview_row(
            format!("… {omitted} more {}", if worktrees_only { "worktrees" } else { "branches" }),
            columns,
        ));
    } else if worktrees_only {
        rows.push(overview_row(
            format!("{} worktree{} · newest → oldest · … = not scanned", entries.len(), if entries.len() == 1 { "" } else { "s" }),
            columns,
        ));
    } else if limit == usize::MAX {
        rows.push(overview_row(
            "b returns to files · … = not scanned · scroll/search loads details".to_owned(),
            columns,
        ));
    }
    if git_cancelled() {
        Vec::new()
    } else {
        rows
    }
}

/// Newest activity per checkout: its HEAD commit time or the checkout root's own modification
/// time, whichever is later, so both committed work and root-level edits count as recent.
/// ponytail: edits confined to nested files bump neither clock until they are committed ->
/// walk tracked paths or read each worktree's HEAD reflog if per-file recency is ever needed.
fn checkout_recency(probe: &Path, records: &[WorktreeRecord]) -> HashMap<PathBuf, u128> {
    let mut heads: Vec<&str> = records
        .iter()
        .map(|record| record.head.as_str())
        .filter(|head| usable_head(head))
        .collect();
    heads.sort_unstable();
    heads.dedup();
    let mut commits: HashMap<&str, u128> = HashMap::with_capacity(heads.len());
    let raw = if heads.is_empty() {
        Vec::new()
    } else {
        let mut args = Vec::with_capacity(heads.len() + 3);
        args.extend(["show", "-s", "--format=%H %ct"]);
        args.extend(heads.iter().copied());
        git_command(probe, &args).unwrap_or_default()
    };
    let text = String::from_utf8_lossy(&raw);
    for line in text.lines() {
        if let Some((head, seconds)) = line.split_once(' ') {
            if let Ok(seconds) = seconds.trim().parse() {
                commits.insert(head, seconds);
            }
        }
    }
    records
        .iter()
        .map(|record| {
            // Nanoseconds keep checkouts created within the same second in a stable, real order.
            let modified = fs::metadata(&record.path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |age| age.as_nanos());
            let committed = commits
                .get(record.head.as_str())
                .copied()
                .unwrap_or(0)
                .saturating_mul(1_000_000_000);
            (record.path.clone(), modified.max(committed))
        })
        .collect()
}

pub(crate) fn parse_worktrees(raw: &[u8]) -> Vec<WorktreeRecord> {
    let mut records = Vec::new();
    for field in raw.split(|byte| *byte == 0) {
        if let Some(path) = field.strip_prefix(b"worktree ") {
            records.push(WorktreeRecord {
                path: git_path(path),
                head: String::new(),
                branch: String::new(),
                flags: String::new(),
                bare: false,
            });
        } else if let Some(record) = records.last_mut() {
            if let Some(value) = field.strip_prefix(b"HEAD ") {
                record.head = String::from_utf8_lossy(value).into_owned();
            } else if let Some(value) = field.strip_prefix(b"branch refs/heads/") {
                record.branch = String::from_utf8_lossy(value).into_owned();
            } else if field == b"bare"
                || field.starts_with(b"locked")
                || field.starts_with(b"prunable")
            {
                record.bare |= field == b"bare";
                let escaped = String::from_utf8_lossy(field);
                let _ = write!(&mut record.flags, " · {}", escaped.escape_debug());
            }
        }
    }
    records
}

#[cfg(unix)]
pub(crate) fn git_path(value: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(value))
}

#[cfg(not(unix))]
pub(crate) fn git_path(value: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(value).into_owned())
}

fn parse_branches(raw: &[u8]) -> Vec<BranchRecord> {
    raw.split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|byte| *byte == 0);
            let name = fields.next()?;
            let head = fields.next()?;
            Some(BranchRecord {
                name: String::from_utf8_lossy(name).into_owned(),
                head: String::from_utf8_lossy(head).into_owned(),
            })
        })
        .collect()
}

fn entry_rank(
    entry: OverviewEntry<'_>,
    current_path: Option<&Path>,
    base_name: Option<&str>,
) -> u8 {
    if is_current(entry, current_path) {
        0
    } else if base_name.is_some_and(|base| entry.branch == base) {
        1
    } else if entry.checkout.is_some() {
        2
    } else {
        3
    }
}

fn is_current(entry: OverviewEntry<'_>, current_path: Option<&Path>) -> bool {
    entry
        .checkout
        .is_some_and(|record| Some(record.path.as_path()) == current_path)
}

fn retain_current_cache(
    cache: &mut BranchCache,
    base_head: Option<&str>,
    entries: &[OverviewEntry<'_>],
    records: &[WorktreeRecord],
) {
    if let Some(base_head) = base_head {
        let current_heads: HashSet<&str> = entries.iter().map(|entry| entry.head).collect();
        cache.divergences.retain(|cached_base, heads| {
            if cached_base.as_str() != base_head {
                return false;
            }
            heads.retain(|head, _| current_heads.contains(&head.as_str()));
            !heads.is_empty()
        });
    } else {
        cache.divergences.clear();
    }

    let current_checkouts: HashMap<&Path, &str> = records
        .iter()
        .filter(|record| !record.bare)
        .map(|record| (record.path.as_path(), record.head.as_str()))
        .collect();
    cache.checkouts.retain(|path, cached| {
        current_checkouts
            .get(&path.as_path())
            .is_some_and(|head| *head == cached.head.as_str())
    });
}

fn usable_head(head: &str) -> bool {
    !head.is_empty() && head.bytes().any(|byte| byte != b'0')
}

fn collect_details(
    probe: &Path,
    tasks: &[DetailTask<'_>],
    cancel: &Arc<AtomicBool>,
) -> Vec<(usize, DetailResult)> {
    if tasks.is_empty() {
        return Vec::new();
    }
    let workers = thread::available_parallelism()
        .map(|parallelism| parallelism.get())
        .unwrap_or(1)
        .min(MAX_DETAIL_WORKERS)
        .min(tasks.len());
    if workers == 1 {
        let installed = Arc::clone(cancel);
        return with_git_cancellation(installed, || collect_detail_chunk(probe, tasks, 0));
    }

    let chunk_size = tasks.len().saturating_add(workers - 1) / workers;
    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for (chunk_index, chunk) in tasks.chunks(chunk_size).enumerate() {
            let start = chunk_index * chunk_size;
            let installed = Arc::clone(cancel);
            handles.push(scope.spawn(move || {
                with_git_cancellation(installed, || collect_detail_chunk(probe, chunk, start))
            }));
        }
        let mut results = Vec::with_capacity(tasks.len());
        for handle in handles {
            match handle.join() {
                Ok(mut chunk) => results.append(&mut chunk),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        results
    })
}

fn collect_detail_chunk(
    probe: &Path,
    tasks: &[DetailTask<'_>],
    start: usize,
) -> Vec<(usize, DetailResult)> {
    let mut results = Vec::with_capacity(tasks.len());
    for (offset, task) in tasks.iter().copied().enumerate() {
        if git_cancelled() {
            break;
        }
        let result = collect_detail(probe, task);
        let cancelled = matches!(result, DetailResult::Cancelled);
        results.push((start + offset, result));
        if cancelled {
            break;
        }
    }
    results
}

fn collect_detail(probe: &Path, task: DetailTask<'_>) -> DetailResult {
    match task {
        DetailTask::Divergence { base, head } => {
            let comparison = format!("{base}...{head}");
            let divergence = git_command(
                probe,
                &[
                    "rev-list",
                    "--left-right",
                    "--count",
                    comparison.as_str(),
                ],
            )
            .and_then(|output| {
                let text = String::from_utf8_lossy(&output);
                let mut counts = text.split_whitespace();
                let behind = counts.next()?.parse::<usize>().ok()?;
                let ahead = counts.next()?.parse::<usize>().ok()?;
                Some(Divergence { ahead, behind })
            });
            if git_cancelled() {
                DetailResult::Cancelled
            } else {
                DetailResult::Divergence(divergence)
            }
        }
        DetailTask::Checkout { path, .. } => match checkout_summary(path) {
            Some((summary, compact)) if !git_cancelled() => DetailResult::Checkout {
                summary,
                compact,
                observed_at: Instant::now(),
            },
            _ => DetailResult::Cancelled,
        },
    }
}

fn checkout_summary(path: &Path) -> Option<(String, String)> {
    if git_cancelled() {
        return None;
    }
    if !path.is_dir() {
        return Some(("missing".to_owned(), "missing".to_owned()));
    }
    let snapshot = git_snapshot_with(path, false, false);
    if git_cancelled() {
        return None;
    }
    Some(snapshot.map_or_else(
        || ("unavailable".to_owned(), "unavailable".to_owned()),
        |snapshot| (format_checkout_summary(&snapshot, path), format_checkout_compact(&snapshot)),
    ))
}

fn format_checkout_diff(snapshot: &GitSnapshot) -> String {
    let delta = snapshot.delta_for(&snapshot.root)
        .or_else(|| snapshot.states.is_empty().then_some(GitDelta::default()));
    delta.map_or_else(|| "unavailable".to_owned(), |delta| render_git_delta(delta, None))
}

fn checkout_dirty(snapshot: &GitSnapshot) -> bool {
    let counts = &snapshot.counts;
    [
        counts.staged,
        counts.modified,
        counts.deleted,
        counts.renamed,
        counts.untracked,
        counts.conflicts,
    ]
    .into_iter()
    .any(|count| count > 0)
}

pub(crate) fn format_checkout_compact(snapshot: &GitSnapshot) -> String {
    if snapshot.counts.conflicts > 0 {
        format!("{} {}", paint("conflict", git_color(GitState::Conflict)), format_checkout_diff(snapshot))
    } else if checkout_dirty(snapshot) {
        format_checkout_diff(snapshot)
    } else {
        paint("clean", git_color(GitState::Clean))
    }
}

fn format_checkout_summary(snapshot: &GitSnapshot, path: &Path) -> String {
    let counts = &snapshot.counts;
    let mut local = if !checkout_dirty(snapshot) {
        "clean".to_owned()
    } else if let Some(delta) = snapshot.delta_for(path) {
        render_git_delta(delta, None)
    } else {
        "unavailable".to_owned()
    };
    for (count, name) in [
        (counts.conflicts, "conflict"),
        (counts.untracked, "untracked"),
        (counts.staged, "staged"),
        (counts.modified, "modified"),
        (counts.deleted, "deleted"),
        (counts.renamed, "renamed"),
    ] {
        if count > 0 {
            let _ = write!(&mut local, " · {count} {name}");
        }
    }
    local
}

fn divergence_label(
    entry: OverviewEntry<'_>,
    base: Option<&(String, String)>,
    cache: &BranchCache,
    inspected: bool,
) -> Cow<'static, str> {
    let Some((base_name, base_head)) = base else {
        return Cow::Borrowed(if inspected { "unavailable" } else { "…" });
    };
    let Some(divergence) = cache
        .divergences
        .get(base_head.as_str())
        .and_then(|heads| heads.get(entry.head))
    else {
        return Cow::Borrowed(if inspected { "unavailable" } else { "…" });
    };
    if entry.branch == base_name.as_str() && entry.head == base_head.as_str() {
        Cow::Borrowed("—")
    } else {
        Cow::Owned(format!("↑{} ↓{}", divergence.ahead, divergence.behind))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{git_snapshot, history_graph};
    use crate::model::{MetricsCache, SortMode};
    use crate::tree::collect_tree;
    use std::env;

    #[test]
    fn compact_names_preserve_differences_across_prefix_families() {
        let names = [
            (Path::new("/repo"), "main"),
            (Path::new("/repo/cow"), "sample_cow_101"),
            (Path::new("/repo/dog"), "sample_dog_102"),
            (Path::new("/repo/cat"), "sample_cat_103"),
            (Path::new("/other"), "unrelated"),
        ];
        let compact = compact_names(&names, 7);
        for (path, expected) in [("/repo", "main"), ("/repo/cow", "cow_101"),
            ("/repo/dog", "dog_102"), ("/repo/cat", "cat_103")] {
            assert_eq!(compact[Path::new(path)], expected);
        }
        let wide = compact_names(&names, 30);
        assert_eq!(wide[Path::new("/repo/cow")], "sample_cow_101");
        let unicode = [(Path::new("/a"), "sample_界e\u{301}_01"), (Path::new("/b"), "sample_界a_02")];
        let compact = compact_names(&unicode, 7);
        assert_eq!(compact[Path::new("/a")], "界e\u{301}_01");
        assert!(compact.values().all(|label| terminal_width(label) <= 7));
    }

    #[test]
    fn compact_name_collisions_are_unique_and_independent_of_row_order() {
        let mut names = [
            (Path::new("/a"), "same"),
            (Path::new("/b"), "same"),
            (Path::new("/c"), "#1 same"),
            (Path::new("/d"), "longfirstdifferentmiddlesameending"),
            (Path::new("/e"), "longfirstothermiddlesameending"),
        ];
        for width in [8, 12, 24] {
            let compact = compact_names(&names, width);
            assert_eq!(compact.values().collect::<HashSet<_>>().len(), names.len());
            assert!(compact.values().all(|label| terminal_width(label) <= width));
            names.reverse();
            assert_eq!(compact, compact_names(&names, width));
        }
    }

    #[test]
    fn long_local_summaries_clip_instead_of_squeezing_worktree_names() {
        assert_eq!(identity_share(42, 36), 21, "names keep half the row against a long LOCAL summary");
        assert_eq!(identity_share(42, 10), 32, "short summaries leave names the rest of the row");
        let local = fit_local("+197 -5071 · 17 modified", 12);
        assert_eq!((local.as_str(), terminal_width(&local)), ("+197 -5071 …", 12));
        assert_eq!(fit_local("clean", 12), "clean");
    }

    #[test]
    fn line_and_nul_registries_parse_alike() {
        let lines = b"worktree /repo\nHEAD 11\nbranch refs/heads/main\n\nworktree /o ther/caf\xe9\nHEAD 22\ndetached\nlocked why\n\nworktree /bare\nbare\n\n";
        let nul: Vec<u8> = lines.iter().map(|&byte| if byte == b'\n' { 0 } else { byte }).collect();
        let fields = |raw: &[u8]| parse_worktrees(raw).into_iter()
            .map(|record| (record.path, record.head, record.branch, record.flags, record.bare)).collect::<Vec<_>>();
        let parsed = fields(&crate::git_process::registry_records(lines));
        assert_eq!(parsed, fields(&nul));
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0], ("/repo".into(), "11".into(), "main".into(), String::new(), false));
        assert_eq!(parsed[1].0, git_path(b"/o ther/caf\xe9"));
        assert_eq!((parsed[1].3.as_str(), parsed[2].4), (" · locked why", true));
        // Only line output quotes a reason, so the text is dropped rather than shown mangled.
        let quoted = fields(&crate::git_process::registry_records(b"worktree /repo\nHEAD 11\nlocked \"caf\\303\\251 why\"\nprunable gone\n\n"));
        assert_eq!(quoted[0].3, " · locked · prunable gone");
    }

    #[test]
    fn worktree_names_merge_redundant_branch_tokens_but_keep_distinct_context() {
        let mut record = WorktreeRecord { path: "/repo/worktrees/sample_cow_01".into(),
            branch: "sample/cow/01".into(), head: "0123456789".into(), flags: String::new(), bare: false };
        assert_eq!(worktree_name(&record, Path::new("/repo"), true).short.as_deref(), Some("sample_cow_01"));
        record.branch = "feature/other".into();
        let name = worktree_name(&record, Path::new("/repo"), true).short.unwrap();
        assert!(name.contains("sample_cow_01") && name.contains("feature/other"));
        record.branch.clear();
        assert!(worktree_name(&record, Path::new("/repo"), true).short.unwrap().contains("detached@01234567"));
        record.branch = "main".into();
        record.path = "/repo".into();
        assert_eq!(worktree_name(&record, Path::new("/repo"), true).short.as_deref(), Some("main"));
    }

    #[test]
    fn shortening_is_opt_in_and_never_changes_an_identity_that_fits() {
        let record = WorktreeRecord { path: "/repo/worktrees/sample_cow_01".into(),
            branch: "sample/cow/01".into(), head: "0123456789".into(), flags: String::new(), bare: false };
        let name = worktree_name(&record, Path::new("/repo"), true);
        let names = [(record.path.as_path(), &name)];
        let full_width = terminal_width(&name.full);
        assert_eq!(fitted_names(&names, full_width, true)[record.path.as_path()], name.full);
        assert_eq!(fitted_names(&names, 8, false)[record.path.as_path()], name.full);
        let short = fitted_names(&names, 8, true);
        assert_ne!(short[record.path.as_path()], name.full);
        assert!(terminal_width(&short[record.path.as_path()]) <= 8);
        assert!(worktree_name(&record, Path::new("/repo"), false).short.is_none());
        let fixed = CheckoutName { full: "#2 same".into(), short: None };
        let a = CheckoutName { full: "long-left-checkout".into(), short: Some("same".into()) };
        let b = CheckoutName { full: "long-right-checkout".into(), short: Some("same".into()) };
        let labels = fitted_names(&[(Path::new("/a"), &fixed), (Path::new("/b"), &a), (Path::new("/c"), &b)], 8, true);
        assert_eq!(labels[Path::new("/a")], "#2 same");
        assert_eq!(labels.values().collect::<HashSet<_>>().len(), 3);
    }

    #[test]
    fn wrapped_worktree_identities_preserve_complete_unicode_labels_and_targets() {
        let identity = "› worktrees/界e\u{301} spaced checkout · feature/long-name · locked";
        let path = Path::new("/tmp/界 spaced checkout");
        let mut rows = Vec::new();
        append_identity(&mut rows, identity, Some(path), 9, LinkMode::Never, false);
        assert!(rows.iter().all(|row| terminal_width(row) <= 9));
        let restored: String = rows.iter().enumerate()
            .map(|(index, row)| if index == 0 { row.as_str() } else { row.strip_prefix("    ").unwrap() })
            .collect();
        assert_eq!(restored, identity);
        rows.clear();
        append_identity(&mut rows, identity, Some(path), 9, LinkMode::Osc8, true);
        assert!(rows.iter().all(|row| row.contains("\x1b]8;;file:///tmp/%E7%95%8C%20spaced%20checkout\x1b\\")));
    }

    #[test]
    fn worktree_band_diffs_cover_entire_checkouts_without_double_counting() {
        let root = env::temp_dir().join(format!("status-worktree-diffs-{}", std::process::id()));
        fs::create_dir_all(root.join("nested")).unwrap();
        git_command(&root, &["init", "-q", "-b", "main"]).unwrap();
        fs::write(root.join("tracked.txt"), "one\ntwo\nthree\n").unwrap();
        fs::write(root.join("nested/child.txt"), "child\n").unwrap();
        git_command(&root, &["add", "."]).unwrap();
        git_command(&root, &["-c", "user.name=Test", "-c", "user.email=test@example.invalid",
            "commit", "-qm", "fixture"]).unwrap();
        let single = worktree_overview(&root, true, None, LinkMode::Never, usize::MAX, 0..0,
            &mut BranchCache::default(), Arc::new(AtomicBool::new(false)));
        assert!(single.last().unwrap().display.starts_with("1 worktree · newest"));
        let linked = root.join("界 linked checkout");
        git_command(&root, &["worktree", "add", "-qb", "feature", linked.to_str().unwrap()]).unwrap();
        fs::write(root.join("tracked.txt"), "one\n").unwrap();
        fs::write(root.join("nested/child.txt"), "child\nnew\n").unwrap();
        fs::write(linked.join("tracked.txt"), "one\ntwo\nthree\nstaged\n").unwrap();
        git_command(&linked, &["add", "tracked.txt"]).unwrap();
        fs::write(linked.join("tracked.txt"), "one\ntwo\nthree\nstaged\nunstaged\n").unwrap();
        fs::write(linked.join("nested/child.txt"), "child\nextra\n").unwrap();
        fs::write(linked.join("untracked.txt"), "not a tracked line\n").unwrap();
        let snapshot = git_snapshot(&root).unwrap();
        let mut cache = BranchCache::default();
        worktree_overview(&root, true, Some(70), LinkMode::Never, usize::MAX, 0..0,
            &mut cache, Arc::new(AtomicBool::new(false)));
        let panel = cache.repository_panel(20, 70, LinkMode::Never, &snapshot).unwrap();
        assert!(panel.worktrees.iter().any(|row| row.contains("feature") && row.ends_with('…')));
        assert!(panel.branches.is_empty(), "checked-out branches must not duplicate worktrees");
        git_command(&root, &["branch", "unattached"]).unwrap();
        for scope in [&root, &root.join("nested")] {
            let snapshot = git_snapshot(scope).unwrap();
            worktree_overview(scope, true, Some(70), LinkMode::Never, usize::MAX, 0..usize::MAX,
                &mut cache, Arc::new(AtomicBool::new(false)));
            let panel = cache.repository_panel(20, 70, LinkMode::Never, &snapshot).unwrap();
            assert!(panel.worktrees.iter().any(|row| row.contains("main") && row.ends_with("+1 -2")));
            assert!(panel.worktrees.iter().any(|row| row.contains("feature") && row.ends_with("+3 -0")));
            assert!(panel.worktrees.iter().all(|row| terminal_width(row) <= 70));
            assert_eq!(panel.branches.len(), 2, "heading plus the only unchecked-out branch");
            assert!(panel.branches[1].contains("unattached"));
        }
        fs::write(root.join("new-root-file"), "").unwrap();
        let mut wrapped_cache = BranchCache::default();
        let wrapped = worktree_overview(&root, true, Some(20), LinkMode::Never, usize::MAX, 0..0,
            &mut wrapped_cache, Arc::new(AtomicBool::new(false)));
        let linked_path = fs::canonicalize(&linked).unwrap();
        let row_index = wrapped.iter().position(|row|
            row.checkout.as_ref() == Some(&linked_path) && !row.checkout_continuation).unwrap();
        assert!(row_index - 1 >= 2, "wrapping moves the requested row beyond the checkout count");
        let inspected = worktree_overview(&root, true, Some(20), LinkMode::Never, usize::MAX, row_index - 1..row_index,
            &mut wrapped_cache, Arc::new(AtomicBool::new(false)));
        assert!(inspected.iter().any(|row| row.checkout.as_ref() == Some(&linked_path) && row.display.contains("+3 -0")),
            "visible wrapped rows must map back to their checkout's Git detail request");
        // Net staged/unstaged cancellation must not add the two diffs together.
        fs::write(linked.join("tracked.txt"), "one\ntwo\nthree\n").unwrap();
        fs::write(linked.join("nested/child.txt"), "child\n").unwrap();
        assert_eq!(format_checkout_diff(&git_snapshot(&linked).unwrap()), "+0 -0");
        assert_eq!(format_checkout_compact(&git_snapshot(&linked).unwrap()), "+0 -0",
            "staged and unstaged changes can cancel without making a checkout clean");
        git_command(&linked, &["reset", "-q", "HEAD", "--", "tracked.txt"]).unwrap();
        assert_eq!(format_checkout_compact(&git_snapshot(&linked).unwrap()), "+0 -0",
            "untracked-only checkouts are still dirty");
        fs::remove_file(linked.join("untracked.txt")).unwrap();
        assert_eq!(format_checkout_compact(&git_snapshot(&linked).unwrap()), "clean");
        fs::write(linked.join("tracked.txt"), b"\0binary\n").unwrap();
        assert_eq!(format_checkout_diff(&git_snapshot(&linked).unwrap()), "binary");
        let commit = ["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qam", "diverge"];
        fs::write(linked.join("tracked.txt"), "feature\n").unwrap();
        git_command(&linked, &commit).unwrap();
        fs::write(root.join("tracked.txt"), "main\n").unwrap();
        git_command(&root, &commit).unwrap();
        assert!(git_command(&linked, &["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "merge", "main"]).is_none());
        let conflicted = git_snapshot(&linked).unwrap();
        assert_eq!(conflicted.counts.conflicts, 1);
        assert!(format_checkout_compact(&conflicted).starts_with("conflict "));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn worktrees_report_independent_edits_divergence_and_checkout_boundaries() {
        let root = env::temp_dir().join(format!("status-worktrees-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        git_command(&root, &["init", "-q", "-b", "main"]).unwrap();
        fs::write(root.join("tracked.txt"), "original\n").unwrap();
        git_command(&root, &["add", "."]).unwrap();
        let commit = ["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qam", "fixture"];
        git_command(&root, &commit).unwrap();
        git_command(&root, &["branch", "idle"]).unwrap();
        let linked = root.join("agent checkout");
        git_command(&root, &["worktree", "add", "-qb", "agent", linked.to_str().unwrap()]).unwrap();
        fs::write(linked.join("tracked.txt"), "committed\n").unwrap();
        git_command(&linked, &commit).unwrap();
        fs::write(linked.join("tracked.txt"), "committed\nlocal\n").unwrap();
        fs::write(root.join("tracked.txt"), "main change\n").unwrap();
        git_command(&root, &commit).unwrap();
        git_command(&root, &["checkout", "-qb", "primary-other"]).unwrap();
        fs::write(root.join("tracked.txt"), "primary checkout change\n").unwrap();
        git_command(&root, &commit).unwrap();
        let rows = worktree_overview(&root, false, None, LinkMode::Never, usize::MAX, 0..usize::MAX,
            &mut BranchCache::default(), Arc::new(AtomicBool::new(false)));
        let summary = rows.iter().find(|row| row.display.contains("agent checkout")).unwrap();
        assert!(summary.display.contains("+1") && summary.display.contains("1 modified"));
        assert!(summary.display.contains("↑1 ↓1"), "compare with main, not the primary checkout");
        let mut cache = BranchCache::default();
        worktree_overview(&root, true, Some(70), LinkMode::Never, usize::MAX, 0..usize::MAX,
            &mut cache, Arc::new(AtomicBool::new(false)));
        let panel = cache.repository_panel(20, 70, LinkMode::Never, &git_snapshot(&root).unwrap()).unwrap();
        assert!(panel.worktrees.iter().any(|row|
            row.contains("agent") && row.contains("↑1 ↓1") && row.ends_with("+1 -0")));
        assert!(panel.worktrees.iter().all(|row| terminal_width(row) <= 70));
        let idle = rows.iter().find(|row| row.display.split_whitespace().last() == Some("idle")).unwrap();
        assert!(idle.display.contains("↑0 ↓1"));
        assert_eq!(idle.display.matches('—').count(), 2, "no checkout is not a clean checkout");
        assert!(rows[1].display.starts_with("› ") && rows[1].display.trim_end().ends_with("primary-other"));
        assert_eq!(rows[2].display.split_whitespace().last(), Some("main"));
        let compact = worktree_overview(&root, false, None, LinkMode::Never, 2, 0..2,
            &mut BranchCache::default(), Arc::new(AtomicBool::new(false)));
        assert_eq!(compact.len(), 4, "two branches plus headings/omission must leave room for files");
        assert!(compact.last().unwrap().display.contains("2 more branches"));
        assert!(!compact.iter().any(|row| row.display.contains("agent checkout")));
        let deferred = worktree_overview(&root, false, None, LinkMode::Never, usize::MAX, 0..1,
            &mut BranchCache::default(), Arc::new(AtomicBool::new(false)));
        let deferred_agent = deferred.iter().find(|row| row.display.contains("agent checkout")).unwrap();
        assert!(deferred_agent.display.contains('…') && !deferred_agent.display.contains("clean"));
        let page = worktree_overview(&root, false, None, LinkMode::Never, usize::MAX, 2..3,
            &mut BranchCache::default(), Arc::new(AtomicBool::new(false)));
        let inspected_agent = page.iter().find(|row| row.display.contains("agent checkout")).unwrap();
        assert!(inspected_agent.display.contains("↑1 ↓1") && inspected_agent.display.contains("+1"));
        let nested_rows = worktree_overview(&linked, false, Some(40), LinkMode::Never, usize::MAX, 0..usize::MAX,
            &mut BranchCache::default(), Arc::new(AtomicBool::new(false)));
        assert!(nested_rows.iter().any(|row| row.full_text().starts_with("› ") && row.full_text().trim_end().ends_with("agent")));
        let detached = root.join("detached checkout");
        git_command(&root, &["worktree", "add", "--detach", detached.to_str().unwrap(), "idle"]).unwrap();
        fs::write(detached.join("tracked.txt"), "detached change\n").unwrap();
        git_command(&detached, &[
            "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
            "commit", "-qam", "unique detached work",
        ]).unwrap();
        assert!(worktree_overview(&root, false, None, LinkMode::Never, usize::MAX, 0..usize::MAX,
            &mut BranchCache::default(), Arc::new(AtomicBool::new(false))).iter()
            .any(|row| row.display.contains("detached@") && row.display.contains("↑1 ↓1")));
        let graph = history_graph(&root, 100);
        assert!(graph.iter().any(|row| row.full_text().contains("unique detached work")));
        assert!(graph.iter().any(|row| row.full_text().contains("(main)")));
        fs::remove_dir_all(&detached).unwrap();
        let mut tree = Vec::new();
        collect_tree(&root, "", 3, None, false, &mut tree, git_snapshot(&root).as_ref(),
            SortMode::Name, &mut MetricsCache::default(), LinkMode::Never).unwrap();
        assert_eq!(tree.iter().filter(|row| row.display.contains("tracked.txt")).count(), 1);
        assert!(tree.iter().any(|row| row.display.contains("[worktree]") && row.display.contains("agent checkout")));
        let grouped = root.join("worktrees/grouped");
        fs::create_dir_all(grouped.parent().unwrap()).unwrap();
        git_command(&root, &["worktree", "add", "-qb", "grouped", grouped.to_str().unwrap()]).unwrap();
        let render_tree = || {
            let mut rows = Vec::new();
            collect_tree(&root, "", 3, None, false, &mut rows, git_snapshot(&root).as_ref(),
                SortMode::Name, &mut MetricsCache::default(), LinkMode::Never).unwrap();
            rows
        };
        let collapsed = render_tree();
        let container = collapsed.iter().find(|row| row.display.contains("worktrees/")).unwrap();
        assert!(container.display.contains("1 linked worktree"));
        assert!(!container.display.contains("≥0") && !container.display.contains("clean"));
        assert!(!collapsed.iter().any(|row| row.display.contains("grouped/")));
        assert!(collapsed.iter().find(|row| row.display.contains("tracked.txt")).unwrap()
            .display.trim_start().starts_with('├'));
        fs::write(root.join("worktrees/notes.txt"), "keep visible\n").unwrap();
        let mixed = render_tree();
        assert!(mixed.iter().any(|row| row.display.contains("notes.txt")));
        assert!(mixed.iter().any(|row| row.display.contains("grouped/") && row.display.contains("[worktree]")));
        git_command(&root, &["worktree", "lock", linked.to_str().unwrap()]).unwrap();
        assert!(worktree_overview(&root, false, None, LinkMode::Never, usize::MAX, 0..usize::MAX,
            &mut BranchCache::default(), Arc::new(AtomicBool::new(false))).iter().any(|row| row.display.contains("locked")));
        fs::remove_dir_all(&linked).unwrap();
        assert!(worktree_overview(&root, false, None, LinkMode::Never, usize::MAX, 0..usize::MAX,
            &mut BranchCache::default(), Arc::new(AtomicBool::new(false))).iter().any(|row| row.display.contains("missing")));
        for name in ["extra-a", "extra-b"] {
            git_command(&root, &["worktree", "add", "-qb", name, root.join(name).to_str().unwrap()]).unwrap();
        }
        let all = worktree_overview(&root, true, None, LinkMode::Never, usize::MAX, 0..0,
            &mut BranchCache::default(), Arc::new(AtomicBool::new(false)));
        let names: Vec<_> = all[1..all.len() - 1].iter()
            .filter(|row| !row.display.contains("BRANCHES ·"))
            .map(|row| row.display.split(" · ").next().unwrap().split_whitespace().last().unwrap())
            .collect();
        for branch in ["primary-other", "agent", "grouped", "extra-a", "extra-b"] {
            assert!(names.contains(&branch), "missing checkout: {branch}");
        }
        assert!(names.iter().any(|name| name.starts_with("detached@")));
        assert!(!names.contains(&"main") && !names.contains(&"idle"), "unchecked-out branches are not worktrees");
        assert!(names.iter().position(|name| *name == "extra-b") < names.iter().position(|name| *name == "extra-a"),
            "newer worktrees precede older worktrees");
        let order = |inspect: std::ops::Range<usize>| -> Vec<String> {
            worktree_overview(&root, true, None, LinkMode::Never, usize::MAX, inspect,
                &mut BranchCache::default(), Arc::new(AtomicBool::new(false))).iter()
                .map(|row| row.display.split_whitespace().find(|token| *token != "›").unwrap_or_default().to_owned())
                .collect()
        };
        assert_eq!(order(0..usize::MAX), order(0..0), "recency read alongside the details keeps newest-first order");
        fs::remove_dir_all(root).unwrap();
    }
}
