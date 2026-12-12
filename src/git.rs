//! Git porcelain parsing: working-tree snapshots, worktree probing, and the commit graph.

use std::{
    collections::{HashMap, HashSet}, env, fs, io, path::{Path, PathBuf},
    sync::{Mutex, PoisonError}, time::{Duration, Instant},
};

use crate::branches::git_path;
use crate::git_process::{git_cancelled, git_command, git_failure, git_join, worktree_registry};
use crate::model::{GitCounts, GitDelta, GitSnapshot, GitState};
use crate::tree::entries;

const STATUS_ARGS: [&str; 8] = [
    "status", "--porcelain=v2", "--branch", "--untracked-files=all", "--ignored=matching", "-z", "--", ".",
];

pub(crate) fn git_snapshot(path: &Path) -> Option<GitSnapshot> {
    git_snapshot_with(path, true, true)
}

/// `locate` resolves the probe inside its checkout (path prefix, linked-worktree flag) while
/// status runs; `registry` also reads the worktree registry for container rows. A checkout
/// summary needs neither: `-- .` already confines status to the probe, so its counts and
/// `--relative` diff are unchanged and only its state keys stay repository-relative.
pub(crate) fn git_snapshot_with(path: &Path, locate: bool, registry: bool) -> Option<GitSnapshot> {
    let probe = if fs::metadata(path).ok()?.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()?.to_path_buf()
    };
    if outside_repository(&probe) {
        return None;
    }
    let (output, location) = if locate {
        git_join(|| git_command(&probe, &STATUS_ARGS), || locate_probe(&probe, registry))
    } else {
        (git_command(&probe, &STATUS_ARGS), Some((PathBuf::new(), false, HashMap::new())))
    };
    let output = output?;
    let (prefix, worktree, worktree_containers) = location?;
    let mut snapshot = GitSnapshot {
        root: probe.clone(),
        branch: "detached".to_owned(),
        head: None,
        worktree,
        worktree_containers,
        ahead: 0,
        behind: 0,
        states: HashMap::new(),
        ignored: HashSet::new(),
        changes: HashMap::new(),
        file_changes: HashMap::new(),
        diff_available: false,
        counts: GitCounts::default(),
    };

    let mut paths = StoredPaths::new(locate.then_some(&probe));
    parse_status(&output, &prefix, &mut snapshot, &mut paths);
    if snapshot.counts.staged
        + snapshot.counts.modified
        + snapshot.counts.untracked
        + snapshot.counts.deleted
        + snapshot.counts.renamed
        + snapshot.counts.conflicts
        > 0
    {
        let diff_args = [
            "diff", "--no-ext-diff", "--no-textconv", "--find-renames",
            "--relative", "--numstat", "-z",
        ];
        let read_diff = |revision: &str| {
            let mut args = diff_args.to_vec();
            args.extend([revision, "--", "."]);
            git_command(&probe, &args)
        };
        // An unborn branch has no HEAD; compare its tracked worktree to the empty tree.
        let diff = read_diff("HEAD").or_else(|| {
            if git_command(&probe, &["rev-parse", "--verify", "HEAD"]).is_some() {
                return None;
            }
            let empty = git_command(&probe, &["hash-object", "-t", "tree", "--stdin"])?;
            read_diff(String::from_utf8_lossy(&empty).trim())
        });
        if let Some(diff) = diff {
            snapshot.diff_available = true;
            parse_numstat(&diff, &mut snapshot, &mut paths);
        }
    }
    Some(snapshot)
}

/// Reads `git status --porcelain=v2 -z` records; paths keep their exact bytes, as `read_dir` does.
fn parse_status(output: &[u8], prefix: &Path, snapshot: &mut GitSnapshot, paths: &mut StoredPaths) {
    let mut records = output.split(|byte| *byte == 0);
    while let Some(record) = records.next() {
        if let Some(oid) = record.strip_prefix(b"# branch.oid ") {
            snapshot.head = Some(String::from_utf8_lossy(oid).into_owned()).filter(|oid| oid != "(initial)");
        } else if record.starts_with(b"# branch.head ") {
            snapshot.branch = String::from_utf8_lossy(&record[14..]).into_owned();
        } else if record.starts_with(b"# branch.ab ") {
            let mut values = record[12..].split(|byte| *byte == b' ');
            snapshot.ahead = values
                .next()
                .and_then(|value| value.strip_prefix(b"+"))
                .and_then(|value| String::from_utf8_lossy(value).parse().ok())
                .unwrap_or(0);
            snapshot.behind = values
                .next()
                .and_then(|value| value.strip_prefix(b"-"))
                .and_then(|value| String::from_utf8_lossy(value).parse().ok())
                .unwrap_or(0);
        } else if record.starts_with(b"? ") {
            let path = git_path(&record[2..]);
            let Ok(path) = path.strip_prefix(prefix) else {
                continue;
            };
            snapshot.counts.untracked += 1;
            insert_git_state(&mut snapshot.states, paths.resolve_listed(path), GitState::Untracked);
        } else if let Some(path) = record.strip_prefix(b"! ") {
            // Matching mode reports ignored directories without descending into them.
            let path = git_path(path.strip_suffix(b"/").unwrap_or(path));
            if let Ok(path) = path.strip_prefix(prefix) {
                snapshot.ignored.insert(paths.resolve_listed(path));
            } else if prefix.starts_with(&path) {
                snapshot.ignored.insert(PathBuf::new()); // The probe lies inside an ignored folder.
            }
        } else if record
            .first()
            .is_some_and(|kind| matches!(kind, b'1' | b'2' | b'u'))
        {
            let fields = match record[0] {
                b'1' => 9,
                b'2' => 10,
                b'u' => 12,
                _ => unreachable!(),
            };
            let mut parts = record.splitn(fields, |byte| *byte == b' ');
            let kind = parts.next().unwrap_or_default();
            let xy = parts.next().unwrap_or_default();
            if kind == b"2" {
                records.next(); // The second NUL field is the old path, not a status record.
            }
            let Some(path) = parts.last().map(git_path) else {
                continue;
            };
            let Ok(path) = path.strip_prefix(prefix) else {
                continue;
            };
            let state = if kind == b"u" {
                GitState::Conflict
            } else {
                git_state(xy, kind == b"2")
            };
            match state {
                GitState::Staged => snapshot.counts.staged += 1,
                GitState::Modified => snapshot.counts.modified += 1,
                GitState::Both => {
                    snapshot.counts.staged += 1;
                    snapshot.counts.modified += 1;
                }
                GitState::Deleted => snapshot.counts.deleted += 1,
                GitState::Renamed => snapshot.counts.renamed += 1,
                GitState::Conflict => snapshot.counts.conflicts += 1,
                GitState::Clean | GitState::Untracked | GitState::Subtree => {}
            }
            insert_git_state(&mut snapshot.states, paths.resolve(path), state);
        }
    }
}

/// Reads `git diff --numstat -z` records, relative to the snapshot root.
fn parse_numstat(diff: &[u8], snapshot: &mut GitSnapshot, paths: &mut StoredPaths) {
    let mut records = diff.split(|byte| *byte == 0);
    while let Some(record) = records.next() {
        let mut fields = record.splitn(3, |byte| *byte == b'\t');
        let (Some(added), Some(deleted), Some(mut path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if path.is_empty() {
            records.next(); // Rename source.
            let Some(destination) = records.next() else {
                break;
            };
            path = destination;
        }
        let delta = GitDelta {
            added: String::from_utf8_lossy(added).parse().unwrap_or(0),
            deleted: String::from_utf8_lossy(deleted).parse().unwrap_or(0),
            binary: added == b"-" || deleted == b"-",
        };
        let path = paths.resolve(&git_path(path));
        snapshot.file_changes.insert(snapshot.root.join(&path), delta);
        insert_git_change(&mut snapshot.changes, path, delta);
    }
}

/// Respells paths Git printed the way their directories store them, the spelling `read_dir` gives
/// the tree. On macOS the two differ where the volume ignores case or Unicode normalisation: Git
/// prints composed names (`core.precomposeunicode`) and keeps the index's case after a rename.
/// Each folder is listed once and compared by name, because nothing else identifies an entry on
/// every volume: hard links share an inode, ExFAT invents one per listing for empty files, and
/// asked for a stored name it repeats the spelling it was asked with.
#[cfg(target_os = "macos")]
struct StoredPaths {
    /// `None` leaves paths as printed, for checkout summaries that never look them up.
    root: Option<PathBuf>,
    /// By Git's spelling.
    folders: HashMap<PathBuf, StoredFolder>,
}

#[cfg(target_os = "macos")]
struct StoredFolder {
    path: PathBuf,
    names: HashSet<std::ffi::OsString>,
    /// The non-ASCII names by their decomposed spelling, built for the first one not found verbatim.
    decomposed: Option<HashMap<String, std::ffi::OsString>>,
}

#[cfg(target_os = "macos")]
impl StoredPaths {
    fn new(root: Option<&Path>) -> Self {
        Self { root: root.map(Path::to_path_buf), folders: HashMap::new() }
    }

    /// Git found untracked and ignored paths in a directory listing itself and only composes
    /// their Unicode, so an ASCII one is already the stored spelling.
    fn resolve_listed(&mut self, path: &Path) -> PathBuf {
        if path.as_os_str().is_ascii() { path.to_path_buf() } else { self.resolve(path) }
    }

    fn resolve(&mut self, path: &Path) -> PathBuf {
        let (Some(root), Some(parent), Some(name)) = (self.root.clone(), path.parent(), path.file_name()) else {
            return path.to_path_buf();
        };
        if !self.folders.contains_key(parent) {
            let path = self.resolve(parent);
            let names = fs::read_dir(root.join(&path)).into_iter().flatten().flatten().map(|entry| entry.file_name()).collect();
            self.folders.insert(parent.to_path_buf(), StoredFolder { path, names, decomposed: None });
        }
        let Some(folder) = self.folders.get_mut(parent) else { return path.to_path_buf() };
        if folder.names.contains(name) {
            return folder.path.join(name);
        }
        let text = decomposed(&name.to_string_lossy());
        if !text.is_ascii() {
            let names = &folder.names;
            let by_spelling = folder.decomposed.get_or_insert_with(|| {
                // One call for the whole folder: no name contains the separator or composes across it.
                let names: Vec<_> = names.iter().filter(|name| !name.is_ascii()).collect();
                let joined = names.iter().map(|name| name.to_string_lossy()).collect::<Vec<_>>().join("/");
                decomposed(&joined).split('/').map(str::to_owned).zip(names.into_iter().cloned()).collect()
            });
            if let Some(stored) = by_spelling.get(&text) {
                return folder.path.join(stored);
            }
        }
        // A deleted path stays as Git printed it, and only the volume knows whether it ignores case.
        let printed = folder.path.join(name);
        if fs::symlink_metadata(root.join(&printed)).is_err() {
            return printed;
        }
        // ponytail: scans the folder per name renamed only by case; index it if those come in thousands.
        let text = lowercase(&text);
        folder.names.iter().find(|stored| lowercase(&decomposed(&stored.to_string_lossy())) == text)
            .map_or(printed, |stored| folder.path.join(stored))
    }
}

/// Character by character, unlike `str::to_lowercase`, so a letter never depends on its neighbours.
#[cfg(target_os = "macos")]
fn lowercase(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// Unicode canonical decomposition by CoreFoundation, loaded for the first non-ASCII name that
/// needs it rather than linked into every run; without it names are only compared by case.
#[cfg(target_os = "macos")]
fn decomposed(text: &str) -> String {
    use std::{ffi::{c_char, c_void, CStr}, sync::OnceLock};
    type CfRef = *const c_void;
    struct Api {
        create: unsafe extern "C" fn(CfRef, *const u8, isize, u32, u8) -> CfRef,
        copy: unsafe extern "C" fn(CfRef, isize, CfRef) -> CfRef,
        normalize: unsafe extern "C" fn(CfRef, isize),
        text: unsafe extern "C" fn(CfRef, *mut c_char, isize, u32) -> u8,
        release: unsafe extern "C" fn(CfRef),
    }
    unsafe extern "C" {
        fn dlopen(path: *const c_char, mode: i32) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    static API: OnceLock<Option<Api>> = OnceLock::new();
    const UTF8: u32 = 0x0800_0100;
    const FORM_D: isize = 0;

    if text.is_ascii() {
        return text.to_owned();
    }
    let api = API.get_or_init(|| unsafe {
        const RTLD_NOW: i32 = 2;
        let library = dlopen(c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation".as_ptr(), RTLD_NOW);
        if library.is_null() { return None; }
        let find = |name: &CStr| { let symbol = dlsym(library, name.as_ptr()); (!symbol.is_null()).then_some(symbol) };
        Some(Api {
            create: std::mem::transmute(find(c"CFStringCreateWithBytes")?),
            copy: std::mem::transmute(find(c"CFStringCreateMutableCopy")?),
            normalize: std::mem::transmute(find(c"CFStringNormalize")?),
            text: std::mem::transmute(find(c"CFStringGetCString")?),
            release: std::mem::transmute(find(c"CFRelease")?),
        })
    });
    let Some(api) = api else { return text.to_owned() };
    // Canonical decomposition at most triples UTF-8 text.
    let mut buffer = vec![0_u8; text.len() * 3 + 1];
    let written = unsafe {
        let string = (api.create)(std::ptr::null(), text.as_ptr(), text.len() as isize, UTF8, 0);
        if string.is_null() { return text.to_owned(); }
        let copy = (api.copy)(std::ptr::null(), 0, string);
        (api.release)(string);
        if copy.is_null() { return text.to_owned(); }
        (api.normalize)(copy, FORM_D);
        let written = (api.text)(copy, buffer.as_mut_ptr().cast(), buffer.len() as isize, UTF8);
        (api.release)(copy);
        written != 0
    };
    let decomposed = CStr::from_bytes_until_nul(&buffer).ok().filter(|_| written).and_then(|text| text.to_str().ok());
    decomposed.unwrap_or(text).to_owned()
}

/// Elsewhere Git and the directory agree on the bytes.
#[cfg(not(target_os = "macos"))]
struct StoredPaths;

#[cfg(not(target_os = "macos"))]
impl StoredPaths {
    fn new(_root: Option<&Path>) -> Self { Self }
    fn resolve_listed(&mut self, path: &Path) -> PathBuf { path.to_path_buf() }
    fn resolve(&mut self, path: &Path) -> PathBuf { path.to_path_buf() }
}

/// The newest commits reachable from HEAD as (full hash, commit time, subject).
pub(crate) fn recent_commits(root: &Path, limit: usize) -> Option<Vec<(String, u64, String)>> {
    let output = git_command(root, &["log", &format!("-n{limit}"), "--format=%H%x1f%ct%x1f%s"])?;
    Some(output.split(|byte| *byte == b'\n').filter_map(|line| {
        let mut fields = line.splitn(3, |byte| *byte == 0x1f);
        let hash = String::from_utf8_lossy(fields.next()?).into_owned();
        let time = String::from_utf8_lossy(fields.next()?).parse().ok()?;
        Some((hash, time, String::from_utf8_lossy(fields.next()?).into_owned()))
    }).collect())
}

/// True only when Git discovery from `probe` certainly finds no repository, so no Git process is
/// needed to learn that. Discovery walks the physical directory and its ancestors for a `.git`
/// entry or a bare repository (which requires `HEAD`); ceilings and filesystem boundaries only
/// shorten that walk. `GIT_DIR`/`GIT_WORK_TREE`, unreadable entries, or any candidate defer to Git.
pub(crate) fn outside_repository(probe: &Path) -> bool {
    if env::var_os("GIT_DIR").is_some() || env::var_os("GIT_WORK_TREE").is_some() {
        return false;
    }
    let Ok(physical) = fs::canonicalize(probe) else { return false };
    let absent = |path: PathBuf| fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
    physical.ancestors().all(|dir| absent(dir.join(".git")) && absent(dir.join("HEAD")))
}

/// The repository Git would find from `probe`, judged by the folders alone because Git's messages
/// change between versions: `true` for one behind a `.git` entry, `false` for a Git directory
/// itself (a bare repository), which has no work tree. A damaged one still counts.
fn enclosing_repository(probe: &Path) -> Option<bool> {
    let ceilings: Vec<PathBuf> = env::var_os("GIT_CEILING_DIRECTORIES").iter().flat_map(env::split_paths)
        .map(|path| fs::canonicalize(&path).unwrap_or(path)).collect();
    repository_below(&fs::canonicalize(probe).ok()?, &ceilings)
}

/// Like Git, looks at `probe` and then its ancestors up to a ceiling or the edge of the volume.
fn repository_below(probe: &Path, ceilings: &[PathBuf]) -> Option<bool> {
    const PARTS: [&str; 3] = ["HEAD", "objects", "refs"];
    let across = env::var_os("GIT_DISCOVERY_ACROSS_FILESYSTEM").is_some();
    // What cannot be examined counts as present, so that Git gets to say why.
    let present = |path: PathBuf| path.try_exists().unwrap_or(true);
    probe.ancestors()
        .take_while(|dir| *dir == probe || !ceilings.iter().any(|ceiling| ceiling == dir) && (across || same_volume(probe, dir)))
        .find_map(|dir| {
            let entry = dir.join(".git");
            // Git passes over a `.git` directory that holds no repository at all.
            if present(entry.clone()) && (!entry.is_dir() || PARTS.iter().any(|name| present(entry.join(name)))) {
                return Some(true);
            }
            PARTS.iter().all(|name| dir.join(name).exists()).then_some(false)
        })
}

#[cfg(unix)]
fn same_volume(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    matches!((fs::metadata(left), fs::metadata(right)), (Ok(left), Ok(right)) if left.dev() == right.dev())
}

#[cfg(not(unix))]
fn same_volume(_left: &Path, _right: &Path) -> bool {
    true
}

/// Why `git status` failed for a checkout whose registry is readable: nothing outside a
/// repository or where Git has no work tree to report.
pub(crate) fn git_notice(path: &Path) -> Option<String> {
    let probe = if path.is_file() { path.parent()? } else { path };
    if enclosing_repository(probe)? { failure_notice(probe, None) } else { None }
}

/// What a view shows instead of the worktrees it could not list; nothing outside a repository.
pub(crate) fn registry_notice(probe: &Path) -> Option<String> {
    enclosing_repository(probe)?;
    failure_notice(probe, Some("WORKTREES · unavailable"))
}

/// Git's own explanation, escaped. One scan asks from several views and live mode asks again on
/// every refresh, so an answer is reused for a while instead of running Git again each time. A
/// changed reason can thus take these ten seconds plus the wait for the next refresh to show.
/// `unexplained` stands in when Git now finds nothing wrong.
fn failure_notice(probe: &Path, unexplained: Option<&str>) -> Option<String> {
    const FRESH: Duration = Duration::from_secs(10);
    static LATEST: Mutex<Option<(PathBuf, Instant, String)>> = Mutex::new(None);
    if git_cancelled() {
        return None;
    }
    if let Some((path, asked, notice)) = &*LATEST.lock().unwrap_or_else(PoisonError::into_inner) {
        if path == probe && asked.elapsed() < FRESH { return Some(notice.clone()); }
    }
    let failure = match git_failure(probe, &["rev-parse", "--is-inside-work-tree"]) {
        Ok(inside) if inside.starts_with(b"true") => git_failure(probe, &STATUS_ARGS).err(),
        Ok(_) => None,
        Err(failure) => Some(failure),
    };
    if git_cancelled() {
        return None;
    }
    let Some(failure) = failure else { return unexplained.map(str::to_owned) };
    // Git quotes paths and configuration in its messages; never let them drive the terminal.
    let notice = format!("GIT · {}", crate::history::safe(&failure));
    *LATEST.lock().unwrap_or_else(PoisonError::into_inner) = Some((probe.to_path_buf(), Instant::now(), notice.clone()));
    Some(notice)
}

/// Prefix of `probe` within its checkout (porcelain paths are repository-relative even from a
/// subdirectory), whether that checkout is linked, and optionally the worktree containers,
/// from one rev-parse instead of two.
fn locate_probe(probe: &Path, registry: bool) -> Option<(PathBuf, bool, HashMap<PathBuf, usize>)> {
    let output = git_command(probe, &["rev-parse", "--show-prefix", "--git-dir", "--git-common-dir"])?;
    let lines: Vec<&[u8]> = output.strip_suffix(b"\n").unwrap_or(&output).split(|byte| *byte == b'\n').collect();
    let (prefix, worktree) = if let [prefix, git_dir, common_dir] = lines[..] {
        (git_path(prefix), linked_dirs(probe, git_dir, common_dir))
    } else {
        // A newline inside a path makes the combined lines ambiguous; ask for each part alone.
        let prefix = git_command(probe, &["rev-parse", "--show-prefix"])?;
        (git_path(prefix.strip_suffix(b"\n").unwrap_or(&prefix)), linked_worktree(probe))
    };
    Some((prefix, worktree, if registry { worktree_containers(probe) } else { HashMap::new() }))
}

pub(crate) fn linked_worktree(path: &Path) -> bool {
    let Some(output) = git_command(path, &["rev-parse", "--git-dir", "--git-common-dir"]) else {
        return false;
    };
    let mut lines = output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty());
    let Some(git_dir) = lines.next() else {
        return false;
    };
    let Some(common_dir) = lines.next() else {
        return false;
    };
    linked_dirs(path, git_dir, common_dir)
}

fn linked_dirs(path: &Path, git_dir: &[u8], common_dir: &[u8]) -> bool {
    let resolve = |value: &[u8]| {
        let value = git_path(value);
        if value.is_absolute() {
            value
        } else {
            path.join(value)
        }
    };
    fs::canonicalize(resolve(git_dir)).ok() != fs::canonicalize(resolve(common_dir)).ok()
}

// Nested checkouts own their Git state and are represented in the overview.
pub(crate) fn checkout_boundary(path: &Path) -> bool {
    path.join(".git").exists()
}

pub(crate) fn worktree_containers(root: &Path) -> HashMap<PathBuf, usize> {
    let Some(raw) = worktree_registry(|args| git_command(root, args)) else {
        return HashMap::new();
    };
    let paths: Vec<PathBuf> = raw.split(|byte| *byte == 0).filter_map(|field| {
        field.strip_prefix(b"worktree ").map(git_path)
    }).collect();
    registry_containers(root, &paths)
}

/// Folders below `root` that hold only registered worktrees, with their worktree counts.
pub(crate) fn registry_containers(root: &Path, registered: &[PathBuf]) -> HashMap<PathBuf, usize> {
    let mut containers = HashMap::new();
    let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let paths: HashSet<&Path> = registered.iter().map(PathBuf::as_path).collect();
    let mut visited = HashSet::new();
    for path in &paths {
        if git_cancelled() { break; }
        let Some(parent) = path.parent() else { continue };
        let Ok(relative) = parent.strip_prefix(&canonical_root) else { continue };
        if relative.as_os_str().is_empty() { continue; }
        if !visited.insert(parent) { continue; }
        if let Ok(children) = entries(parent) {
            if !children.is_empty() && children.iter().all(|entry| entry.is_dir && paths.contains(entry.path.as_path())) {
                containers.insert(root.join(relative), children.len());
            }
        }
    }
    containers
}

#[cfg(test)]
pub(crate) fn history_graph(root: &Path, columns: usize) -> Vec<crate::model::TreeLine> {
    crate::history::Cache::default().collect(root, &crate::history::Request::default(), columns)
}

pub(crate) fn git_state(xy: &[u8], renamed: bool) -> GitState {
    let x = xy.first().copied().unwrap_or(b'.');
    let y = xy.get(1).copied().unwrap_or(b'.');
    if x == b'U' || y == b'U' {
        GitState::Conflict
    } else if renamed {
        GitState::Renamed
    } else if x == b'D' || y == b'D' {
        GitState::Deleted
    } else if x != b'.' && y != b'.' {
        GitState::Both
    } else if x != b'.' {
        GitState::Staged
    } else {
        GitState::Modified
    }
}

pub(crate) fn insert_git_state(states: &mut HashMap<PathBuf, GitState>, path: PathBuf, state: GitState) {
    states.insert(path.clone(), state);
    let mut parent = path.parent();
    while let Some(path) = parent {
        if path.as_os_str().is_empty() {
            break;
        }
        states
            .entry(path.to_path_buf())
            .and_modify(|state| *state = GitState::Subtree)
            .or_insert(GitState::Subtree);
        parent = path.parent();
    }
}

pub(crate) fn insert_git_change(changes: &mut HashMap<PathBuf, GitDelta>, path: PathBuf, delta: GitDelta) {
    let mut current = Some(path);
    while let Some(path) = current {
        let total = changes.entry(path.clone()).or_default();
        total.added = total.added.saturating_add(delta.added);
        total.deleted = total.deleted.saturating_add(delta.deleted);
        total.binary |= delta.binary;
        current = path.parent().map(Path::to_path_buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_process::git_command;
    use crate::model::{GitDelta, GitState, LinkMode, MetricsCache, SortMode};
    use crate::render::{render_totals, row_with_delta, visible_deltas};
    use crate::text::terminal_escape_end;
    use crate::tree::collect_tree;
    use std::{env, fs};

    #[test]
    fn git_deltas_resolve_subdirectories_renames_and_binary_changes() {
        let root = env::temp_dir().join(format!("status-git-deltas-{}", std::process::id()));
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("tracked.txt"), "a\nb\nc\n").unwrap();
        fs::write(nested.join("? source.txt"), "keep\n".repeat(20)).unwrap();
        fs::write(nested.join("deleted.txt"), "one\ntwo\n").unwrap();
        fs::write(nested.join("binary.dat"), b"\0old").unwrap();
        git_command(&root, &["init", "-q"]).unwrap();
        git_command(&root, &["add", "."]).unwrap();
        git_command(&root, &[
            "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
            "commit", "-qm", "fixture",
        ]).unwrap();
        fs::write(nested.join("tracked.txt"), "a\nchanged\nc\n").unwrap();
        git_command(&root, &["add", "nested/tracked.txt"]).unwrap();
        fs::write(nested.join("tracked.txt"), "a\nchanged\nc\nextra\n").unwrap();
        git_command(&root, &["mv", "nested/? source.txt", "nested/renamed name.txt"]).unwrap();
        fs::write(nested.join("renamed name.txt"), format!("{}extra\n", "keep\n".repeat(20))).unwrap();
        fs::remove_file(nested.join("deleted.txt")).unwrap();
        fs::write(nested.join("binary.dat"), b"\0new").unwrap();
        fs::write(nested.join("untracked.txt"), "not part of HEAD diff\n").unwrap();

        let snapshot = git_snapshot(&nested).unwrap();
        assert_eq!(snapshot.state_for(&nested.join("tracked.txt")), GitState::Both);
        assert_eq!(snapshot.state_for(&nested.join("renamed name.txt")), GitState::Renamed);
        assert_eq!(snapshot.state_for(&nested.join("deleted.txt")), GitState::Deleted);
        assert_eq!(snapshot.counts.untracked, 1, "rename source must not be parsed as another status");
        assert_eq!(snapshot.delta_for(&nested.join("tracked.txt")), Some(GitDelta { added: 2, deleted: 1, binary: false }));
        assert_eq!(snapshot.delta_for(&nested.join("renamed name.txt")), Some(GitDelta { added: 1, deleted: 0, binary: false }));
        assert_eq!(snapshot.delta_for(&nested.join("binary.dat")), Some(GitDelta { added: 0, deleted: 0, binary: true }));
        assert_eq!(snapshot.delta_for(&nested), Some(GitDelta { added: 3, deleted: 3, binary: true }));
        let whole = git_snapshot(&root).unwrap();
        assert_eq!(whole.state_for(&nested), GitState::Subtree);
        assert_eq!(whole.delta_for(&nested), snapshot.delta_for(&nested));
        let mut rows = Vec::new();
        collect_tree(&root, "", 2, None, false, &mut rows, Some(&whole),
            SortMode::Name, &mut MetricsCache::default(), LinkMode::Never).unwrap();
        let deltas = visible_deltas(&rows, &whole.file_changes);
        assert_eq!(deltas, visible_deltas(&rows, &snapshot.file_changes),
            "subdirectory diff paths must identify the same absolute rows");
        let mut rendered = String::new();
        let folder = rows.iter().position(|row| row.diff.as_ref().is_some_and(|cell| cell.path == nested)).unwrap();
        assert_eq!(deltas[folder], GitDelta { added: 0, deleted: 2, binary: false },
            "an expanded folder owns only the deleted file, not its visible children");
        let text = visible_text(row_with_delta(&rows[folder], false, deltas[folder], &mut rendered));
        assert_eq!(text.split_whitespace().take(3).collect::<Vec<_>>(), ["changed", "+0", "-2"]);
        let collapsed = &rows[folder..folder + 1];
        let delta = visible_deltas(collapsed, &whole.file_changes)[0];
        let text = visible_text(row_with_delta(&collapsed[0], false, delta, &mut rendered));
        assert_eq!(text.split_whitespace().take(4).collect::<Vec<_>>(), ["changed", "+3", "-3", "binary"],
            "when the file rows leave the viewport their deltas belong to the lowest visible folder");
        let mut represented = whole.file_changes.clone();
        represented.remove(&nested.join("deleted.txt"));
        assert_eq!(visible_deltas(&rows, &represented)[folder], GitDelta::default(),
            "a fully represented expanded folder must have a blank diff");
        let totals = render_totals(&root, Some(&whole));
        assert_eq!(visible_text(&totals[1]).split_whitespace().take(2).collect::<Vec<_>>(), ["+3", "-3"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unborn_git_diff_includes_staged_and_unstaged_content() {
        let root = env::temp_dir().join(format!("status-git-unborn-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        git_command(&root, &["init", "-q"]).unwrap();
        let path = root.join("new.txt");
        fs::write(&path, "staged\n").unwrap();
        git_command(&root, &["add", "."]).unwrap();
        fs::write(&path, "staged\nunstaged\n").unwrap();
        let snapshot = git_snapshot(&root).unwrap();
        assert_eq!(snapshot.state_for(&path), GitState::Both);
        assert_eq!(snapshot.delta_for(&path), Some(GitDelta { added: 2, deleted: 0, binary: false }));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ignored_paths_follow_git_rules_and_tracked_files_stay_unignored() {
        let root = env::temp_dir().join(format!("status-git-ignored-{}", std::process::id()));
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join("build/sub")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(".gitignore"), "target/\nbuild/\n*.log\n").unwrap();
        fs::write(root.join("target/debug/out"), "x\n").unwrap();
        fs::write(root.join("build/keep.txt"), "x\n").unwrap();
        fs::write(root.join("build/sub/out"), "x\n").unwrap();
        fs::write(root.join("tracked.log"), "x\n").unwrap();
        fs::write(root.join("src/run.log"), "x\n").unwrap();
        fs::write(root.join("src/main.rs"), "x\n").unwrap();
        git_command(&root, &["init", "-q"]).unwrap();
        git_command(&root, &["add", "-f", "build/keep.txt", "tracked.log"]).unwrap();
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::write(root.join(".git/info/exclude"), "excluded.txt\n").unwrap();
        fs::write(root.join("excluded.txt"), "x\n").unwrap();

        let snapshot = git_snapshot(&root).unwrap();
        for path in ["target", "target/debug/out", "build/sub", "build/sub/out", "src/run.log", "excluded.txt"] {
            assert!(snapshot.is_ignored(&root.join(path)), "{path} is ignored");
        }
        for path in ["build", "build/keep.txt", "tracked.log", "src", "src/main.rs"] {
            assert!(!snapshot.is_ignored(&root.join(path)), "{path} is not ignored");
        }
        let nested = git_snapshot(&root.join("src")).unwrap();
        assert!(nested.is_ignored(&root.join("src/run.log")));
        assert!(!nested.is_ignored(&root.join("src/main.rs")));
        let inside = git_snapshot(&root.join("target/debug")).unwrap();
        assert!(inside.is_ignored(&root.join("target/debug/out")), "a probe inside an ignored folder inherits it");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_discovery_skips_git_only_where_no_repository_can_exist() {
        use crate::branches::{worktree_overview, BranchCache};
        use std::sync::{atomic::AtomicBool, Arc};
        let root = env::temp_dir().join(format!("status-git-discovery-{}", std::process::id()));
        let plain = root.join("plain/sub");
        let repo = root.join("repo");
        let linked = root.join("linked");
        let bare = root.join("bare.git");
        fs::create_dir_all(&plain).unwrap();
        fs::create_dir_all(repo.join("nested")).unwrap();
        fs::write(repo.join("nested/file.txt"), "x\n").unwrap();
        git_command(&repo, &["init", "-q"]).unwrap();
        git_command(&repo, &["add", "."]).unwrap();
        git_command(&repo, &["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "fixture"]).unwrap();
        git_command(&repo, &["worktree", "add", "-q", "--detach", linked.to_str().unwrap()]).unwrap();
        git_command(&root, &["init", "-q", "--bare", bare.to_str().unwrap()]).unwrap();

        assert!(outside_repository(&plain), "no .git or HEAD in the directory or its ancestors");
        assert!(git_command(&plain, &["rev-parse", "--git-dir"]).is_none(), "Git agrees there is no repository");
        assert!(git_snapshot(&plain).is_none());
        for dir in [&repo, &repo.join("nested"), &repo.join(".git"), &linked, &bare, &bare.join("refs")] {
            assert!(!outside_repository(dir), "{} must be left to Git", dir.display());
        }
        let nested = git_snapshot(&repo.join("nested")).unwrap();
        assert!(!nested.worktree);
        assert_eq!(nested.counts.untracked, 0);
        assert!(git_snapshot(&linked).unwrap().worktree, "a linked worktree's .git file is discovered");
        assert!(git_snapshot(&bare).is_none(), "a bare repository has no work tree to report");
        let registry = worktree_overview(&bare, true, None, LinkMode::Never, usize::MAX, 0..0,
            &mut BranchCache::default(), Arc::new(AtomicBool::new(false)));
        assert!(registry.iter().any(|row| row.display.contains("bare")), "bare registries stay visible");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failing_status_is_explained_only_inside_a_work_tree() {
        let root = env::temp_dir().join(format!("status-git-notice-{}", std::process::id()));
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("file.txt"), "x\n").unwrap();
        fs::write(root.join("HEAD"), "not a repository\n").unwrap();
        git_command(&repo, &["init", "-q"]).unwrap();
        git_command(&repo, &["add", "."]).unwrap();
        git_command(&root, &["init", "-q", "--bare", "bare.git"]).unwrap();
        for quiet in [&root, &repo, &repo.join(".git"), &root.join("bare.git")] {
            assert_eq!(git_notice(quiet), None, "{}", quiet.display());
        }
        fs::write(repo.join(".git/index"), "damaged").unwrap();
        assert!(git_snapshot(&repo).is_none());
        let notice = git_notice(&repo.join("file.txt")).unwrap();
        // Only our own words are asserted: Git's differ between versions.
        assert!(notice.starts_with("GIT · unavailable: "), "{notice}");
        // Git finds no repository through an empty `.git`.
        let empty = root.join("empty");
        fs::create_dir_all(empty.join(".git")).unwrap();
        assert_eq!((git_notice(&empty), registry_notice(&empty)), (None, None));
        // A checkout whose repository is gone is broken, not absent.
        let orphan = root.join("orphan");
        fs::create_dir_all(&orphan).unwrap();
        fs::write(orphan.join(".git"), "gitdir: /nonexistent/status\n").unwrap();
        let notice = registry_notice(&orphan).unwrap();
        assert!(notice.starts_with("GIT · unavailable: "), "{notice}");
        // So is one whose `.git` directory lost a part.
        let damaged = root.join("damaged");
        fs::create_dir_all(damaged.join("sub")).unwrap();
        git_command(&damaged, &["init", "-q"]).unwrap();
        fs::write(damaged.join(".git/HEAD"), "").unwrap();
        let notice = registry_notice(&damaged.join("sub")).unwrap();
        assert!(notice.starts_with("GIT · unavailable: "), "{notice}");
        // Below a discovery ceiling Git finds nothing, but the ceiling spares the probe itself.
        let (damaged, sub) = (fs::canonicalize(&damaged).unwrap(), fs::canonicalize(damaged.join("sub")).unwrap());
        assert_eq!(repository_below(&sub, &[]), Some(true));
        assert_eq!(repository_below(&sub, &[damaged.clone()]), None);
        assert_eq!(repository_below(&damaged, &[damaged.clone()]), Some(true));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn composed_and_decomposed_names_match_their_directory_entries() {
        let root = env::temp_dir().join(format!("status-git-unicode-{}", std::process::id()));
        let (composed, decomposed) = ("\u{e9}", "e\u{301}");
        for (form, letter) in [("nfc", composed), ("nfd", decomposed)] {
            let folder = root.join(format!("{form}-{letter}"));
            fs::create_dir_all(folder.join("target")).unwrap();
            fs::write(folder.join(format!("{letter}.txt")), "a\n").unwrap();
        }
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        git_command(&root, &["init", "-q"]).unwrap();
        git_command(&root, &["config", "core.precomposeunicode", "true"]).unwrap();
        git_command(&root, &["add", "."]).unwrap();
        git_command(&root, &["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "fixture"]).unwrap();
        for (form, letter) in [("nfc", composed), ("nfd", decomposed)] {
            let folder = root.join(format!("{form}-{letter}"));
            fs::write(folder.join(format!("{letter}.txt")), "a\nb\n").unwrap();
            fs::write(folder.join(format!("new-{letter}")), "n\n").unwrap();
            fs::write(folder.join("target/out"), "x\n").unwrap();
            // A link is named itself, not its target.
            std::os::unix::fs::symlink("target", folder.join(format!("link-{letter}"))).unwrap();
        }
        let mut paths = StoredPaths::new(Some(&root));
        assert_eq!(paths.resolve(Path::new("nfd-\u{e9}/\u{e9}.txt")), Path::new("nfd-e\u{301}/e\u{301}.txt"));
        assert_eq!(paths.resolve(Path::new("nfd-\u{e9}/gone-\u{e9}")), Path::new("nfd-e\u{301}/gone-\u{e9}"));
        let whole = git_snapshot(&root).unwrap();
        let folders: Vec<_> = entries(&root).unwrap().into_iter().filter(|entry| entry.is_dir).collect();
        assert_eq!(folders.len(), 2);
        for folder in folders {
            assert_eq!(whole.state_for(&folder.path), GitState::Subtree);
            assert!(whole.is_ignored(&folder.path.join("target/out")));
            let nested = git_snapshot(&folder.path).unwrap();
            assert!(nested.is_ignored(&folder.path.join("target/out")));
            for entry in entries(&folder.path).unwrap().into_iter().filter(|entry| !entry.is_dir) {
                let name = entry.path.file_name().unwrap().to_string_lossy().into_owned();
                let tracked = name.ends_with(".txt");
                for snapshot in [&whole, &nested] {
                    assert_eq!(snapshot.state_for(&entry.path), if tracked { GitState::Modified } else { GitState::Untracked }, "{name:?}");
                    assert_eq!(snapshot.file_changes.contains_key(&entry.path), tracked, "{name:?}");
                }
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn names_renamed_only_by_case_keep_their_git_state() {
        let root = env::temp_dir().join(format!("status-git-case-{}", std::process::id()));
        fs::create_dir_all(root.join("Docs/Sub")).unwrap();
        for name in ["README.md", "Docs/x.md", "Docs/Sub/y.md", "GONE.md"] { fs::write(root.join(name), "a\n").unwrap(); }
        if !root.join("readme.md").exists() { return fs::remove_dir_all(root).unwrap(); } // Case-sensitive volume.
        git_command(&root, &["init", "-q"]).unwrap();
        git_command(&root, &["add", "."]).unwrap();
        git_command(&root, &["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "fixture"]).unwrap();
        fs::rename(root.join("README.md"), root.join("readme.md")).unwrap();
        fs::rename(root.join("Docs"), root.join("docs")).unwrap();
        fs::hard_link(root.join("readme.md"), root.join("copy.md")).unwrap();
        // Links to one file are told apart by name, whichever sorts first.
        let (decomposed_name, link) = (root.join("a\u{301}"), root.join("zz-o\u{308}"));
        fs::write(&decomposed_name, "a\n").unwrap();
        git_command(&root, &["add", "a\u{301}"]).unwrap();
        fs::hard_link(&decomposed_name, root.join("0-first")).unwrap();
        fs::hard_link(&decomposed_name, &link).unwrap();
        // Empty files have no inode to rely on where ExFAT lists them.
        fs::write(root.join("empty-u\u{308}"), "").unwrap();
        fs::remove_file(root.join("GONE.md")).unwrap();
        fs::write(root.join("docs/new.md"), "n\n").unwrap();
        for name in ["readme.md", "docs/x.md", "docs/Sub/y.md"] { fs::write(root.join(name), "a\nb\n").unwrap(); }
        let snapshot = git_snapshot(&root).unwrap();
        for name in ["readme.md", "docs/x.md", "docs/Sub/y.md"] {
            let path = root.join(name);
            assert_eq!(snapshot.state_for(&path), GitState::Modified, "{name}");
            assert_eq!(snapshot.file_changes.get(&path).map(|delta| delta.added), Some(1), "{name}");
        }
        assert_eq!(snapshot.state_for(&root.join("docs")), GitState::Subtree);
        assert_eq!(snapshot.state_for(&root.join("copy.md")), GitState::Untracked);
        assert_eq!(snapshot.state_for(&root.join("docs/new.md")), GitState::Untracked);
        assert_eq!(snapshot.state_for(&decomposed_name), GitState::Staged);
        for path in [&link, &root.join("0-first"), &root.join("empty-u\u{308}")] {
            assert_eq!(snapshot.state_for(path), GitState::Untracked, "{}", path.display());
        }
        assert_eq!(decomposed("\u{e9}\u{1e69}\u{ac00}"), "e\u{301}s\u{323}\u{307}\u{1100}\u{1161}");
        assert_eq!(decomposed("\u{390}").len(), 6, "the longest expansion fits");
        assert_eq!(snapshot.state_for(&root.join("GONE.md")), GitState::Deleted);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_keep_their_exact_bytes() {
        // Parsed from raw records: APFS refuses to create such names.
        let mut snapshot = GitSnapshot {
            root: "/repo/d\u{e9}p".into(), branch: String::new(), head: None, worktree: false,
            worktree_containers: HashMap::new(), ahead: 0, behind: 0, states: HashMap::new(),
            ignored: HashSet::new(), changes: HashMap::new(), file_changes: HashMap::new(),
            diff_available: true, counts: GitCounts::default(),
        };
        let ordinary = b"N... 100644 100644 100644 aaaa bbbb";
        let records = [
            &b"1 .M "[..], ordinary, b" s\xe9b/caf\xe9.txt\0",
            b"2 R. ", ordinary, b" R100 s\xe9b/new\xe9\0s\xe9b/old\xe9\0",
            b"u UU N... 100644 100644 100644 100644 aaaa bbbb cccc s\xe9b/both\xe9\0",
            b"? s\xe9b/extra\xe9\0! s\xe9b/out\xe9/\0",
        ].concat();
        parse_status(&records, &git_path(b"s\xe9b/"), &mut snapshot, &mut StoredPaths::new(None));
        parse_numstat(b"3\t1\tcaf\xe9.txt\x002\t0\t\0old\xe9\0new\xe9\0", &mut snapshot, &mut StoredPaths::new(None));
        let path = |name: &[u8]| snapshot.root.join(git_path(name));
        assert_eq!(snapshot.state_for(&path(b"caf\xe9.txt")), GitState::Modified);
        assert_eq!(snapshot.state_for(&path(b"new\xe9")), GitState::Renamed);
        assert_eq!(snapshot.state_for(&path(b"both\xe9")), GitState::Conflict);
        assert_eq!(snapshot.state_for(&path(b"extra\xe9")), GitState::Untracked);
        assert!(snapshot.is_ignored(&path(b"out\xe9")));
        assert_eq!(snapshot.delta_for(&path(b"caf\xe9.txt")), Some(GitDelta { added: 3, deleted: 1, binary: false }));
        assert_eq!(snapshot.file_changes.get(&path(b"new\xe9")), Some(&GitDelta { added: 2, deleted: 0, binary: false }));
        assert_eq!(snapshot.state_for(&path("caf\u{fffd}.txt".as_bytes())), GitState::Clean);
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
}
