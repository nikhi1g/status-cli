//! Background scanning: filesystem and Git snapshots produced off the render thread.
//!
//! Refreshes are change-driven. On macOS an FSEvents stream over the root, its Git directories,
//! the registered worktrees and the preference directory wakes the worker: a change after a quiet
//! period is scanned as soon as FSEvents delivers it (about 100 ms), sustained change at most once
//! per `REFRESH_GAP`. Without a usable watcher (other platforms, network volumes) the worker polls
//! every `REFRESH_GAP`, backing off to `POLL_LIMIT` while nothing changes.

use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc, Condvar, Mutex, PoisonError,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::branches::{git_path, worktree_overview, BranchCache};
use crate::git::{git_notice, git_snapshot, outside_repository, recent_commits};
use crate::git_process::{git_cancelled, git_command, with_git_cancellation};
use crate::model::{overview_row, DiffCell, GitDelta, GitSnapshot, LinkMode, MetricsCache, RepositoryPanel, SortMode, TreeLine};
use crate::render::{header, render_top_line, render_totals};
use crate::runtime::watch::{local_volume, Batch, Watcher};
use crate::runtime::{Event, View};
use crate::tree::collect_tree;

/// Under sustained change a refresh starts no sooner than this after the previous change-driven
/// one ended: the former fixed cadence, so churn never costs more than it did. Also the shortest
/// polling period and the delay before a confirming refresh.
const REFRESH_GAP: Duration = Duration::from_secs(1);
/// ponytail: while polls find nothing changed their period doubles up to this, so a change after a
/// quiet spell can take that long to show. Upgrade: an inotify watcher.
const POLL_LIMIT: Duration = Duration::from_secs(8);
/// ponytail: FSEvents cannot see changes reached outside the watched paths (symlinked directories,
/// hard links, Git's global config and excludes file); this slow full refresh bounds how long
/// those stay stale. Upgrade: watch symlink targets and Git's config files too.
const SAFETY_NET: Duration = Duration::from_secs(60);
/// A missing root is re-checked with a stat at doubling intervals up to the first bound, an
/// unreadable one with a full scan up to the second; any event checks at once. FSEvents does not
/// report a root moved back into place, so the stat is what brings that case back.
const MISSING_BACKOFF: Duration = Duration::from_secs(5);
const UNREADABLE_BACKOFF: Duration = Duration::from_secs(30);
/// More pending directories than this are summarized as one full rescan.
const CHANGE_LIMIT: usize = 1024;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct LiveScanConfig {
    pub(crate) root: PathBuf,
    pub(crate) requested_depth: Option<usize>,
    pub(crate) rows: usize,
    pub(crate) columns: usize,
    pub(crate) verbose: bool,
    pub(crate) full_scan: bool,
    pub(crate) smart_names: bool,
    pub(crate) sort: SortMode,
    pub(crate) links: LinkMode,
    pub(crate) view: View,
    pub(crate) branch_offset: usize,
    pub(crate) history: crate::history::Request,
}

impl LiveScanConfig {
    pub(crate) fn view_index(&self) -> usize {
        self.view.index()
    }

    pub(crate) fn same_layout(&self, other: &Self) -> bool {
        self.root == other.root && self.requested_depth == other.requested_depth && self.rows == other.rows
            && self.columns == other.columns && self.verbose == other.verbose
            && self.full_scan == other.full_scan && self.sort == other.sort && self.links == other.links
            && self.smart_names == other.smart_names
    }
}

pub(crate) struct LiveScanSnapshot {
    pub(crate) config: LiveScanConfig,
    pub(crate) tree_lines: Vec<TreeLine>,
    pub(crate) top_line: String,
    pub(crate) totals: Vec<String>,
    pub(crate) file_changes: Arc<HashMap<PathBuf, GitDelta>>,
}

pub(crate) struct LiveScanControl {
    config: Option<LiveScanConfig>,
    generation: u64,
    cancel: Arc<AtomicBool>,
    toggle_names: bool,
    watch: WatchState,
}

impl LiveScanControl {
    /// Cancel the scan in flight, including a checkout-detail pass with its own token.
    fn supersede(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some((details, _)) = &self.watch.details { details.store(true, Ordering::Relaxed); }
    }
}

/// What the FSEvents callback shares with the worker, under the control lock.
#[derive(Default)]
struct WatchState {
    /// Changed directories since the worker last looked, quiet ones already dropped.
    changes: Vec<PathBuf>,
    /// A change only a full rescan resolves: dropped events, a moved root, too many changes.
    rescan: bool,
    /// The process continued after a suspension.
    resumed: bool,
    /// The saved naming preference may have changed in another process.
    preference: bool,
    preference_dir: PathBuf,
    quiet: Option<Quiet>,
    /// The checkout-detail pass in flight; a newer change cancels it once it has been slow.
    /// `true` when a change may cancel it; the pass after a cancelled one runs to completion.
    details: Option<(Arc<AtomicBool>, bool)>,
}

/// Folders whose contents cannot change the view: hidden or excluded build folders (the tree walk
/// never enters them) that Git also ignores (so `git status` never reports inside them either).
struct Quiet {
    root: PathBuf,
    full_scan: bool,
    /// Ignored paths relative to the root from the latest snapshot; `None` outside Git.
    ignored: Option<HashSet<PathBuf>>,
    /// Worktrees and Git directories, which stay audible even inside such a folder.
    audible: Vec<PathBuf>,
}

impl Quiet {
    /// `path` is a directory FSEvents reported because its own entries changed.
    fn hides(&self, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(&self.root) else { return false; };
        let mut folder = PathBuf::new();
        for component in relative.components() {
            folder.push(component);
            let name = component.as_os_str().to_string_lossy();
            let hidden = name.starts_with('.');
            if !hidden && (self.full_scan || !crate::tree::is_ignored_dir(&name)) { continue; }
            if !self.ignored.as_ref().is_none_or(|ignored| folder.ancestors().any(|path| ignored.contains(path))) { continue; }
            // An excluded folder's own entries change its listed modification time; a hidden one is not listed.
            if folder.as_os_str().len() == relative.as_os_str().len() && !hidden { return false; }
            let folder = self.root.join(&folder);
            return !self.audible.iter().any(|path| path.starts_with(&folder));
        }
        false
    }
}

#[derive(Clone)]
pub(crate) struct LiveScanner {
    control: Arc<(Mutex<LiveScanControl>, Condvar)>,
    snapshots: Arc<Mutex<[Option<LiveScanSnapshot>; crate::runtime::VIEW_COUNT]>>,
    thread: Arc<Mutex<Option<thread::JoinHandle<()>>>>,
    events: Sender<Event>,
    occupancy: Arc<crate::processes::OccupancyWatcher>,
    /// Full refreshes started (tree, overview, history or process passes).
    #[cfg(test)]
    scans: Arc<std::sync::atomic::AtomicUsize>,
}

impl LiveScanner {
    pub(crate) fn toggle_names(&self) {
        let (control_lock, wake) = &*self.control;
        let mut control = control_lock.lock().unwrap_or_else(PoisonError::into_inner);
        control.toggle_names = !control.toggle_names;
        control.supersede();
        control.cancel = Arc::new(AtomicBool::new(false));
        control.generation = control.generation.wrapping_add(1);
        wake.notify_one();
    }

    pub(crate) fn request(&self, config: LiveScanConfig) {
        let (control_lock, wake) = &*self.control;
        let mut control = control_lock.lock().unwrap_or_else(PoisonError::into_inner);
        if control.config.as_ref() != Some(&config) {
            control.supersede();
            control.cancel = Arc::new(AtomicBool::new(false));
            control.config = Some(config);
            control.generation = control.generation.wrapping_add(1);
            wake.notify_one();
        }
    }

    /// The process continued after a suspension; a polling worker refreshes at once.
    pub(crate) fn resumed(&self) {
        let (control_lock, wake) = &*self.control;
        control_lock.lock().unwrap_or_else(PoisonError::into_inner).watch.resumed = true;
        wake.notify_one();
    }

    pub(crate) fn take_snapshots(&self) -> [Option<LiveScanSnapshot>; crate::runtime::VIEW_COUNT] {
        std::mem::take(&mut *self.snapshots.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(crate) fn publish(&self, snapshot: LiveScanSnapshot) {
        let view = snapshot.config.view_index();
        self.snapshots.lock().unwrap_or_else(PoisonError::into_inner)[view] = Some(snapshot);
        let _ = self.events.send(Event::Scanned);
    }

    pub(crate) fn finish(&self) {
        self.control.0.lock().unwrap_or_else(PoisonError::into_inner).supersede();
        self.control.1.notify_one();
        self.occupancy.finish();
        let thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(thread) = thread { let _ = thread.join(); }
    }
}

pub(crate) fn spawn_live_scanner(root: PathBuf, preference: PathBuf, quit: Arc<AtomicBool>, events: Sender<Event>) -> LiveScanner {
    let watch = WatchState { preference_dir: canonical(preference.parent().unwrap_or(&preference)), ..WatchState::default() };
    let scanner = LiveScanner {
        control: Arc::new((
            Mutex::new(LiveScanControl { config: None, generation: 0, cancel: Arc::new(AtomicBool::new(false)), toggle_names: false, watch }),
            Condvar::new(),
        )),
        snapshots: Arc::new(Mutex::new(std::array::from_fn(|_| None))),
        thread: Arc::new(Mutex::new(None)),
        occupancy: crate::processes::OccupancyWatcher::spawn(events.clone()),
        events,
        #[cfg(test)]
        scans: Arc::default(),
    };
    let worker = Worker::new(scanner.clone(), root, preference, quit);
    let notice = PanicNotice(scanner.clone());
    let thread = thread::Builder::new().name("status-scanner".into())
        .spawn(move || { let _notice = notice; worker.run(); })
        .expect("spawn the live scanner thread");
    *scanner.thread.lock().unwrap_or_else(PoisonError::into_inner) = Some(thread);
    scanner
}

/// A scanner that died would otherwise leave its last snapshot on screen as if it were live.
struct PanicNotice(LiveScanner);

impl Drop for PanicNotice {
    fn drop(&mut self) {
        if !thread::panicking() { return; }
        let config = self.0.control.0.lock().unwrap_or_else(PoisonError::into_inner).config.clone();
        if let Some(config) = config {
            let text = "SCANNER STOPPED · an internal error ended background refresh; this view is no longer live · q quits";
            let tree_lines = vec![overview_row(text.to_owned(), Some(config.columns))];
            self.0.publish(LiveScanSnapshot { top_line: missing_top_line(&config.root), config, tree_lines, totals: Vec::new(), file_changes: Arc::default() });
        }
    }
}

#[derive(Clone, Copy)]
enum Wake {
    Request,
    Refresh,
    Labels,
    Preference,
}

/// The latest Files/Worktrees/Branches pass, kept so checkout details and relative ages can be
/// republished without walking the tree or asking Git again.
struct Published {
    config: LiveScanConfig,
    git: Option<GitSnapshot>,
    top_line: String,
    totals: Vec<String>,
    file_changes: Arc<HashMap<PathBuf, GitDelta>>,
    /// Worktree/branch rows above the tree; unused while the wide panel carries them.
    overview: Vec<TreeLine>,
    /// Heading, tree rows and notices, before the wide panel widens them.
    tree: Vec<TreeLine>,
    wide: bool,
    panel: Option<Arc<RepositoryPanel>>,
    files: Vec<(SystemTime, PathBuf)>,
}

struct Worker {
    scanner: LiveScanner,
    quit: Arc<AtomicBool>,
    preference: PathBuf,
    last_preference: Option<Result<bool, String>>,
    observed_generation: u64,
    root: PathBuf,
    metric_cache: MetricsCache,
    branch_cache: BranchCache,
    history_cache: crate::history::Cache,
    /// Keyed by HEAD so `git log` runs only after a commit or checkout.
    commits: (Option<String>, Vec<(String, u64, String)>),
    watcher: Option<Watcher>,
    watched: Vec<PathBuf>,
    polling: bool,
    /// The current polling period, and what the latest refresh showed; a difference resets it.
    poll_gap: Duration,
    observed: Option<u64>,
    /// Canonical root (its directory when it is a file); Git dir and common dir, keyed by
    /// whether the latest scan found Git; registered worktrees.
    canonical_root: PathBuf,
    git_dirs: Option<(bool, Vec<PathBuf>)>,
    checkouts: Vec<PathBuf>,
    /// From the latest Git snapshot, for the quiet-folder filter.
    has_git: bool,
    ignored: Option<HashSet<PathBuf>>,
    full_scan: bool,
    /// A watched change arrived since the last refresh.
    pending: bool,
    /// Visible checkout details may be stale; `details_ready` spaces out slow passes.
    details_due: bool,
    details_ready: Instant,
    last_end: Option<Instant>,
    /// When the last refresh that answered a change ended; spaces out refreshes under churn.
    last_change: Option<Instant>,
    /// The last refresh changed the view (or the watch list): confirm with one more.
    settle: bool,
    /// The refresh in progress only confirms a changed view; it may not arm another.
    confirming: bool,
    /// The previous detail pass was cut short by a change, so this one may not be.
    details_protected: bool,
    /// A preference mismatch was reported; nothing is due until the render thread re-requests.
    awaiting_request: bool,
    fingerprint: Option<u64>,
    published: Option<Published>,
    labels_due: Option<Instant>,
    /// The root is missing or unreadable: next stat, back-off, and the notice shown.
    missing: Option<(Instant, Duration, String)>,
}

impl Worker {
    fn new(scanner: LiveScanner, root: PathBuf, preference: PathBuf, quit: Arc<AtomicBool>) -> Worker {
        Worker {
            scanner, quit, preference, last_preference: None, observed_generation: 0, root,
            metric_cache: MetricsCache::default(), branch_cache: BranchCache::default(),
            history_cache: crate::history::Cache::default(), commits: (None, Vec::new()),
            watcher: None, watched: Vec::new(), polling: true, poll_gap: REFRESH_GAP, observed: None,
            canonical_root: PathBuf::new(), git_dirs: None, checkouts: Vec::new(),
            has_git: false, ignored: None, full_scan: false,
            pending: false, details_due: true, details_ready: Instant::now(), last_end: None, last_change: None,
            settle: false, confirming: false, details_protected: false, awaiting_request: false, fingerprint: None, published: None, labels_due: None, missing: None,
        }
    }

    fn run(mut self) {
        while let Some((wake, config, generation, cancel, toggle_names)) = self.wait() {
            let saved = if toggle_names { crate::preferences::toggle(&self.preference) } else { crate::preferences::load(&self.preference) }
                .map_err(|error| error.to_string());
            if self.last_preference.as_ref() != Some(&saved) || toggle_names {
                let _ = self.scanner.events.send(Event::NameMode(saved.clone()));
                self.last_preference = Some(saved.clone());
            }
            // A queued V must be saved even when the next key immediately exits.
            if self.quit.load(Ordering::Relaxed) { continue; }
            if saved.is_ok_and(|enabled| enabled != config.smart_names) {
                self.observed_generation = generation;
                // The render thread answers NameMode with a new request; until then nothing is due.
                self.awaiting_request = true;
                continue;
            }
            match wake {
                Wake::Preference => continue,
                Wake::Labels => {
                    self.labels_due = None;
                    if let Some(published) = self.published.as_ref().filter(|published| published.config == config) {
                        let (snapshot, due) = compose(published, &self.commits.1);
                        self.scanner.publish(snapshot);
                        self.labels_due = due;
                    }
                    continue;
                }
                Wake::Request | Wake::Refresh => {}
            }
            if self.root != config.root {
                self.root.clone_from(&config.root);
                self.metric_cache = MetricsCache::default();
                self.branch_cache = BranchCache::default();
                self.history_cache = crate::history::Cache::default();
                self.commits = (None, Vec::new());
                self.published = None;
                self.fingerprint = None;
                self.missing = None;
            }
            self.branch_cache.smart_names = config.smart_names;
            let request = generation != self.observed_generation;
            let answering = self.pending;
            with_git_cancellation(Arc::clone(&cancel), || self.refresh(&config, request, &cancel));
            self.observed_generation = generation;
            self.last_end = Some(Instant::now());
            if answering { self.last_change = self.last_end; }
        }
    }

    /// The next poll may be `POLL_LIMIT` away. A watcher reports what changed meanwhile by itself,
    /// and a refresh would only delay the next change by `REFRESH_GAP`.
    fn resume(&mut self) {
        self.pending |= self.polling;
        self.details_due |= self.polling;
    }

    /// Block until something needs doing; `None` means shut down.
    fn wait(&mut self) -> Option<(Wake, LiveScanConfig, u64, Arc<AtomicBool>, bool)> {
        let shared = Arc::clone(&self.scanner.control);
        let (control_lock, wake) = &*shared;
        let mut control = control_lock.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if self.quit.load(Ordering::Relaxed) && !control.toggle_names { return None; }
            if std::mem::take(&mut control.watch.resumed) { self.resume(); }
            if std::mem::take(&mut control.watch.rescan) {
                self.pending = true;
                self.details_due = true;
            }
            for path in std::mem::take(&mut control.watch.changes) {
                let affects = self.affects_details(&path);
                self.pending = true;
                self.details_due |= affects;
            }
            let now = Instant::now();
            if control.generation != self.observed_generation { self.awaiting_request = false; }
            let due = if self.awaiting_request { None } else { self.next_due(control.config.as_ref(), now) };
            let kind = if control.generation != self.observed_generation {
                Some(Wake::Request)
            } else if control.config.is_some() && std::mem::take(&mut control.watch.preference) {
                Some(Wake::Preference)
            } else {
                due.filter(|(at, _)| *at <= now).map(|(_, kind)| kind)
            };
            if let Some(kind) = kind {
                let Some(config) = control.config.clone() else {
                    self.observed_generation = control.generation;
                    continue;
                };
                return Some((kind, config, control.generation, Arc::clone(&control.cancel), std::mem::take(&mut control.toggle_names)));
            }
            control = match due {
                Some((at, _)) => wake.wait_timeout(control, at - now).unwrap_or_else(PoisonError::into_inner).0,
                None => wake.wait(control).unwrap_or_else(PoisonError::into_inner),
            };
        }
    }

    /// The earliest timed wake: pending changes, a confirming refresh, deferred details, the
    /// polling or safety-net period, a missing-root check, or a relative age label turning over.
    /// `now` is the caller's only clock reading: "due now" is compared with that same instant, and
    /// an instant from a second, later reading would never count as reached.
    fn next_due(&mut self, config: Option<&LiveScanConfig>, now: Instant) -> Option<(Instant, Wake)> {
        let config = config?;
        let refresh = if let Some((at, _, _)) = &self.missing {
            if self.pending { now } else { *at }
        } else {
            let after = |gap| self.last_end.map_or(now, |end| end + gap);
            let periodic = after(if config.view == View::Processes { REFRESH_GAP } else if self.polling { self.poll_gap } else { SAFETY_NET });
            let mut at = periodic;
            if self.pending { at = at.min(self.last_change.map_or(now, |end| end + REFRESH_GAP)); }
            if self.settle { at = at.min(after(REFRESH_GAP)); }
            let details = self.has_git && !matches!(config.view, View::Graph | View::Processes);
            if self.details_due && details { at = at.min(self.details_ready.max(after(REFRESH_GAP))); }
            // A periodic refresh exists to catch what nothing reported, details included.
            if at == periodic && periodic <= now { self.details_due = true; }
            at
        };
        Some(match self.labels_due {
            Some(labels) if labels < refresh => (labels, Wake::Labels),
            _ => (refresh, Wake::Refresh),
        })
    }

    /// Checkout details (another worktree's local state, divergence) can only change through
    /// that worktree's files or the Git directories; the root's own checkout uses its snapshot.
    fn affects_details(&self, path: &Path) -> bool {
        self.git_dirs.as_ref().is_some_and(|(_, dirs)| dirs.iter().any(|dir| path.starts_with(dir)))
            || self.checkouts.iter().filter(|checkout| path.starts_with(checkout))
                .max_by_key(|checkout| checkout.as_os_str().len())
                .is_some_and(|checkout| *checkout != self.canonical_root)
    }

    fn refresh(&mut self, config: &LiveScanConfig, request: bool, cancel: &Arc<AtomicBool>) {
        self.confirming = self.settle && !self.pending && !request;
        // Doubled here; `observe` resets it when this refresh turns out to show something new.
        self.poll_gap = if request || self.pending || self.missing.is_some() { REFRESH_GAP } else { (self.poll_gap * 2).min(POLL_LIMIT) };
        self.pending = false;
        self.settle = false;
        if let Err(error) = std::fs::metadata(&self.root) {
            return self.unavailable(config, request, unavailable_text(&self.root, &error), MISSING_BACKOFF);
        }
        if self.missing.is_some() {
            // Back from missing: everything is new, including what the stream may have dropped.
            self.watched.clear();
            self.details_due = true;
        }
        self.details_due |= request;
        #[cfg(test)]
        self.scanner.scans.fetch_add(1, Ordering::Relaxed);
        match config.view {
            View::Graph => {
                // Immutable details need no refresh; graph refs and working-tree changes refresh on change.
                let immutable = config.history.target.as_ref().is_some_and(|target| !matches!(target, crate::history::Action::Working { .. } | crate::history::Action::Changes(_)));
                if !request && (immutable || config.history.scopes) { return; }
                let tree_lines = self.history_cache.collect(&self.root, &config.history, config.columns);
                self.observe(|hasher| hash_lines(&tree_lines, hasher));
                self.publish_plain(config, tree_lines);
            }
            View::Processes => {
                let tree_lines = crate::processes::process_overview(&self.root, config.columns);
                self.publish_plain(config, tree_lines);
            }
            View::Files | View::Branches | View::Worktrees => {
                if !self.scan(config, request, cancel) { return; }
            }
        }
        if git_cancelled() || self.quit.load(Ordering::Relaxed) { return; }
        self.missing = None;
        self.update_watch();
    }

    /// Poll soon again after a refresh that showed something new.
    fn observe(&mut self, content: impl FnOnce(&mut DefaultHasher)) {
        if !self.polling { return; }
        let mut hasher = DefaultHasher::new();
        content(&mut hasher);
        let content = Some(hasher.finish());
        if std::mem::replace(&mut self.observed, content) != content { self.poll_gap = REFRESH_GAP; }
    }

    fn publish_plain(&self, config: &LiveScanConfig, tree_lines: Vec<TreeLine>) {
        if git_cancelled() { return; }
        self.scanner.publish(LiveScanSnapshot {
            config: config.clone(), tree_lines, top_line: render_top_line(&self.root, None),
            totals: Vec::new(), file_changes: Arc::new(HashMap::new()),
        });
    }

    /// Publish an honest notice once (and again for a new request), then back off. Pending
    /// changes describe a tree that is gone; the next event or stat brings it back.
    fn unavailable(&mut self, config: &LiveScanConfig, request: bool, text: String, limit: Duration) {
        let backoff = self.missing.as_ref().map_or(Duration::from_secs(1), |(_, backoff, _)| (*backoff * 2).min(limit));
        if request || self.missing.as_ref().is_none_or(|(_, _, shown)| *shown != text) {
            self.scanner.occupancy.request(&[]);
            self.scanner.publish(LiveScanSnapshot {
                config: config.clone(), tree_lines: vec![overview_row(text.clone(), Some(config.columns))],
                top_line: missing_top_line(&self.root), totals: Vec::new(), file_changes: Arc::new(HashMap::new()),
            });
        }
        self.missing = Some((Instant::now() + backoff, backoff, text));
        self.labels_due = None;
        self.published = None;
        self.fingerprint = None;
    }

    /// Files, worktree and branch views: metadata and the tree first, then checkout details.
    /// Returns false when the pass was superseded or the root could not be read.
    fn scan(&mut self, config: &LiveScanConfig, request: bool, cancel: &Arc<AtomicBool>) -> bool {
        let files = !config.view.skips_file_scan();
        self.metric_cache.full_scan = config.full_scan;
        let mut git = git_snapshot(&self.root);
        let file_changes = Arc::new(git.as_mut().map(|git| std::mem::take(&mut git.file_changes)).unwrap_or_default());
        // Short panes trade the TOTALS table for a one-line summary so worktrees get the rows.
        let tiny = config.rows < crate::render::TINY_LIVE_ROWS;
        let totals = if tiny { Vec::new() } else { render_totals(&self.root, git.as_ref()) };
        let mut top_line = render_top_line(&self.root, git.as_ref());
        if let Some(git) = git.as_ref().filter(|_| tiny) {
            // Leading, so a long location cannot clip the only remaining change summary.
            top_line = format!("{}  {top_line}", crate::branches::format_checkout_compact(git));
        }
        // Registry rows and cached observations only, so one slow checkout cannot hold back the
        // tree: never-inspected details read `…` until the detail pass below fills them in.
        let mut overview = self.overview(config, 0..0, cancel);
        // Without a registry the overview already explains itself; here only the status failed.
        if git.is_none() && !self.branch_cache.worktree_paths.is_empty() {
            overview.splice(0..0, git_notice(&self.root).map(|notice| overview_row(notice, Some(config.columns))));
        }
        let wide = files && git.is_some() && config.columns >= 70 && self.branch_cache.has_repository_panel();
        let mut tree = Vec::new();
        if files {
            self.metric_cache.begin_scan();
            // The tree's row budget counts overview rows above it, as it always has.
            if !wide { tree.extend(overview.iter().map(copy_line)); }
            let mut heading = overview_row(header(Some(config.columns), git.is_some(), config.sort), Some(config.columns));
            if git.is_some() && crate::render::git_columns(Some(config.columns)).0 > 0 {
                heading.navigation = Some(vec![(View::Graph, 0, 3)].into_boxed_slice());
            }
            tree.push(heading);
            let walked = collect_tree(&self.root, "", config.requested_depth.unwrap_or(usize::MAX), Some(config.columns),
                config.verbose, &mut tree, git.as_ref(), config.sort, &mut self.metric_cache, config.links);
            if git_cancelled() || self.quit.load(Ordering::Relaxed) { return false; }
            if let Err(error) = walked {
                match std::fs::metadata(&self.root) {
                    // Something inside vanished mid-walk; its own event follows, so look again soon.
                    Ok(_) if error.kind() == io::ErrorKind::NotFound => self.settle = true,
                    Ok(_) => self.unavailable(config, request, format!("LOCATION UNREADABLE · {error} · retrying · {}", shown(&self.root)), UNREADABLE_BACKOFF),
                    Err(error) => self.unavailable(config, request, unavailable_text(&self.root, &error), MISSING_BACKOFF),
                }
                return false;
            }
            if !wide { tree.drain(..overview.len()); }
            let head = git.as_ref().and_then(|git| git.head.clone());
            if head != self.commits.0 {
                if let Some(list) = head.as_ref().map_or(Some(Vec::new()), |_| recent_commits(&self.root, RECENT_LIMIT)) {
                    self.commits = (head, list);
                }
            }
        }
        if git_cancelled() { return false; }
        self.has_git = git.is_some();
        // Outside Git there are no checkout details to wait for.
        self.details_due &= self.has_git;
        self.ignored = git.as_ref().map(|git| git.ignored.clone());
        self.full_scan = config.full_scan;
        let mut recent = if files { std::mem::take(&mut self.metric_cache.recent_files) } else { Vec::new() };
        recent.sort_unstable_by(|left, right| right.0.cmp(&left.0));
        recent.truncate(RECENT_LIMIT);
        let mut published = Published { config: config.clone(), git, top_line, totals, file_changes, overview, tree, wide, panel: None, files: recent };
        published.panel = self.panel(&published);
        let (snapshot, due) = compose(&published, &self.commits.1);
        self.scanner.publish(snapshot);
        if files {
            self.labels_due = due;
            // Metrics fill in across scans within their per-scan budgets: confirm a changed view once.
            let fingerprint = fingerprint(&published);
            // Only once: per-scan budgets can leave off-screen metrics alternating between passes, and a
            // chained confirmation would turn that into a perpetual refresh.
            self.settle = self.fingerprint.replace(fingerprint) != Some(fingerprint) && !self.confirming;
        }
        // Watch before the detail pass, so a change during a slow one is seen and can cancel it.
        self.update_watch();
        if self.has_git && self.details_due && (request || Instant::now() >= self.details_ready) {
            let start = config.branch_offset.saturating_sub(1);
            let visible = start..start.saturating_add(config.rows.saturating_sub(2 + published.totals.len()).max(1));
            let token = Arc::new(AtomicBool::new(false));
            let started = Instant::now();
            let cancellable = !self.details_protected;
            self.scanner.control.0.lock().unwrap_or_else(PoisonError::into_inner).watch.details = Some((Arc::clone(&token), cancellable));
            if cancel.load(Ordering::Relaxed) { token.store(true, Ordering::Relaxed); }
            let overview = self.overview(config, visible, &token);
            self.scanner.control.0.lock().unwrap_or_else(PoisonError::into_inner).watch.details = None;
            if git_cancelled() { return false; }
            let cut_short = token.load(Ordering::Relaxed);
            self.details_protected = cut_short;
            // Under churn, a pass that was cut short waits nine times its length (a tenth of the time
            // at most); a completed pass only waits for the next refresh gap.
            self.details_ready = Instant::now() + if cut_short { started.elapsed().saturating_mul(9) } else { Duration::ZERO };
            if !cut_short {
                self.details_due = false;
                published.overview = overview;
                published.panel = self.panel(&published);
                let (snapshot, due) = compose(&published, &self.commits.1);
                self.scanner.publish(snapshot);
                if files { self.labels_due = due; }
            }
        }
        // After the detail pass, so another checkout's change counts too. Recent files carry
        // modification times: an edit that leaves every shown count alone is still a change.
        let head = self.commits.0.clone();
        self.observe(|hasher| (fingerprint(&published), &published.files, head).hash(hasher));
        if config.view != View::Branches {
            // Branch metadata is preloaded so `b` swaps in without waiting for Git.
            let tree_lines = worktree_overview(&self.root, false, Some(config.columns), config.links,
                usize::MAX, 0..0, &mut self.branch_cache, Arc::clone(cancel));
            if !git_cancelled() {
                let mut branch_config = config.clone();
                branch_config.view = View::Branches;
                branch_config.branch_offset = 0;
                self.scanner.publish(LiveScanSnapshot {
                    config: branch_config, tree_lines,
                    top_line: published.top_line.clone(),
                    totals: published.totals.clone(), file_changes: Arc::clone(&published.file_changes),
                });
            }
        }
        self.published = files.then_some(published);
        true
    }

    fn overview(&mut self, config: &LiveScanConfig, inspect: std::ops::Range<usize>, cancel: &Arc<AtomicBool>) -> Vec<TreeLine> {
        let mut rows = worktree_overview(&self.root, config.view != View::Branches, Some(config.columns), config.links,
            usize::MAX, inspect, &mut self.branch_cache, Arc::clone(cancel));
        self.scanner.occupancy.request(&self.branch_cache.worktree_paths);
        drop_worktree_summary(&mut rows);
        rows
    }

    /// The wide file view's band and branch panel, from the overview pass just run.
    fn panel(&self, published: &Published) -> Option<Arc<RepositoryPanel>> {
        let git = published.git.as_ref().filter(|_| published.wide)?;
        let mut lines: Vec<TreeLine> = published.tree.iter().map(copy_line).collect();
        let width = crate::render::fit_live_tree_width(&mut lines, published.config.columns);
        self.branch_cache.repository_panel(width, published.config.columns, published.config.links, git)
    }

    /// Watch the root, its Git directories, every registered worktree and the preference
    /// directory; rebuild the stream only when that list changes. Then refresh the quiet filter.
    fn update_watch(&mut self) {
        let base = canonical(if self.root.is_file() { self.root.parent().unwrap_or(&self.root) } else { &self.root });
        // Resolved again when the root changes or a scan finds Git appearing or vanishing (one
        // call); a session starting in the graph view of a linked worktree still finds its refs.
        if self.git_dirs.as_ref().is_none_or(|(git, _)| *git != self.has_git) || self.canonical_root != base {
            let output = if outside_repository(&base) { None } else {
                git_command(&base, &["rev-parse", "--absolute-git-dir", "--git-common-dir"])
            };
            if git_cancelled() { return; }
            let dirs = output.map(|output| output.split(|byte| *byte == b'\n').filter(|line| !line.is_empty())
                .map(|line| canonical(&base.join(git_path(line)))).collect()).unwrap_or_default();
            self.git_dirs = Some((self.has_git, dirs));
        }
        self.canonical_root = base.clone();
        self.checkouts = self.branch_cache.worktree_paths.iter().map(|path| canonical(path)).collect();
        let git_dirs = self.git_dirs.iter().flat_map(|(_, dirs)| dirs.iter().cloned());
        let mut audible: Vec<PathBuf> = self.checkouts.iter().cloned().chain(git_dirs.clone()).collect();
        let quiet = Quiet { root: base.clone(), full_scan: self.full_scan, ignored: self.ignored.clone(), audible: audible.clone() };
        let preference_dir = {
            let mut control = self.scanner.control.0.lock().unwrap_or_else(PoisonError::into_inner);
            control.watch.quiet = Some(quiet);
            control.watch.preference_dir.clone()
        };
        audible.push(base);
        audible.push(preference_dir);
        audible.sort();
        audible.dedup();
        // FSEvents watches whole subtrees; ancestors sort first, so drop their descendants.
        let mut paths: Vec<PathBuf> = Vec::with_capacity(audible.len());
        for path in audible {
            if !paths.iter().any(|ancestor| path.starts_with(ancestor)) { paths.push(path); }
        }
        if paths == self.watched { return; }
        let control = Arc::clone(&self.scanner.control);
        // The new stream starts before the old one stops, so no change falls between them.
        let watcher = Watcher::new(&paths, move |batch| deliver(&control, batch));
        self.polling = watcher.is_none() || !paths.iter().all(|path| local_volume(path));
        self.watcher = watcher;
        self.watched = paths;
        // A change between this pass and the stream starting is only seen by looking once more.
        self.settle = true;
    }
}

/// The FSEvents callback: record what matters and wake the worker.
fn deliver(control: &Arc<(Mutex<LiveScanControl>, Condvar)>, batch: Batch) {
    let (control_lock, wake) = &**control;
    let mut control = control_lock.lock().unwrap_or_else(PoisonError::into_inner);
    let watch = &mut control.watch;
    let mut changed = false;
    for (path, rescan) in batch.paths {
        // Git's fsmonitor daemon writes cookies for every `git status` we run: not a change.
        if path.components().any(|component| component.as_os_str() == "fsmonitor--daemon") { continue; }
        if path.starts_with(&watch.preference_dir) {
            watch.preference = true;
            continue;
        }
        if !rescan && watch.quiet.as_ref().is_some_and(|quiet| quiet.hides(&path)) { continue; }
        changed = true;
        if rescan || watch.changes.len() >= CHANGE_LIMIT {
            watch.rescan = true;
            watch.changes.clear();
        } else if !watch.rescan {
            watch.changes.push(path);
        }
    }
    if changed {
        // Finished results survive a cancel, and the next pass is protected, so a change can
        // never hold back the root's refresh nor starve other checkouts' details.
        if let Some((details, true)) = &watch.details { details.store(true, Ordering::Relaxed); }
    }
    if changed || watch.preference { wake.notify_one(); }
}

/// Build the published rows from a pass, with relative ages as of now, and say when the next
/// age label turns over.
fn compose(published: &Published, commits: &[(String, u64, String)]) -> (LiveScanSnapshot, Option<Instant>) {
    let config = &published.config;
    let mut lines: Vec<TreeLine> = if published.wide { Vec::new() } else { published.overview.iter().map(copy_line).collect() };
    if config.view == View::Branches && lines.is_empty() {
        lines.push(overview_row("No Git branches available · b returns to files".to_owned(), Some(config.columns)));
    }
    lines.extend(published.tree.iter().map(copy_line));
    if published.wide {
        crate::render::fit_live_tree_width(&mut lines, config.columns);
        if let Some(heading) = lines.first_mut() { heading.repository_panel.clone_from(&published.panel); }
    }
    let mut due = None;
    if config.view == View::Files {
        let clock = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let now = clock.as_secs();
        if let Some(first) = lines.first_mut() {
            let panel = first.repository_panel.get_or_insert_with(|| Arc::new(RepositoryPanel {
                width: config.columns, columns: config.columns, worktrees: Vec::new(), worktree_ends: Vec::new(),
                worktree_identities: Vec::new(), branches: Vec::new(), sections: Vec::new(),
            }));
            let width = panel.width;
            Arc::make_mut(panel).sections = crate::render::recent_sections(&config.root, commits, &published.files, width, config.links, now);
        }
        let times = commits.iter().map(|commit| commit.1)
            .chain(published.files.iter().map(|(modified, _)| modified.duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs())));
        // Wake just past the second at which a label changes.
        due = next_label_change(now, times)
            .map(|seconds| Instant::now() + Duration::from_secs(now + seconds).saturating_sub(clock) + Duration::from_millis(5));
    }
    (LiveScanSnapshot { config: config.clone(), tree_lines: lines, top_line: published.top_line.clone(),
        totals: published.totals.clone(), file_changes: Arc::clone(&published.file_changes) }, due)
}

/// Seconds until the first of these timestamps shows a different `render::compact_age` label.
fn next_label_change(now: u64, times: impl Iterator<Item = u64>) -> Option<u64> {
    times.map(|time| {
        // A timestamp in the future reads "now" until a minute after it.
        if time > now { return time - now + 60; }
        let age = now - time;
        let (unit, end) = match age {
            0..3_600 => (60, 3_600),
            3_600..86_400 => (3_600, 86_400),
            86_400..604_800 => (86_400, 604_800),
            604_800..31_536_000 => (604_800, 31_536_000),
            _ => (31_536_000, u64::MAX),
        };
        (unit - age % unit).min(end - age)
    }).min()
}

/// Detects a refresh that changed what is shown, ignoring relative ages.
fn fingerprint(published: &Published) -> u64 {
    let mut hasher = DefaultHasher::new();
    published.top_line.hash(&mut hasher);
    published.totals.hash(&mut hasher);
    hash_lines(published.overview.iter().chain(&published.tree), &mut hasher);
    if let Some(panel) = &published.panel {
        panel.worktrees.hash(&mut hasher);
        panel.branches.hash(&mut hasher);
    }
    hasher.finish()
}

fn hash_lines<'a>(lines: impl IntoIterator<Item = &'a TreeLine>, hasher: &mut DefaultHasher) {
    for line in lines {
        line.display.hash(hasher);
        line.full.hash(hasher);
    }
}

fn copy_line(line: &TreeLine) -> TreeLine {
    TreeLine {
        display: line.display.clone(),
        full: line.full.clone(),
        full_width: line.full_width,
        diff: line.diff.as_ref().map(|diff| DiffCell { path: diff.path.clone(), fitted: diff.fitted, full: diff.full }),
        history: line.history.clone(),
        checkout: line.checkout.clone(),
        checkout_continuation: line.checkout_continuation,
        worktree_identity: line.worktree_identity.clone(),
        history_hit: line.history_hit,
        navigation: line.navigation.clone(),
        git_occupied: line.git_occupied,
        tree_end: line.tree_end,
        repository_panel: line.repository_panel.clone(),
        path: line.path.clone(),
    }
}

/// The path FSEvents reports for `path`: symlinks resolved, even when its tail does not exist yet.
fn canonical(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(found) = std::fs::canonicalize(ancestor) {
            return found.join(path.strip_prefix(ancestor).unwrap_or(Path::new("")));
        }
    }
    path.to_path_buf()
}

fn unavailable_text(root: &Path, error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::NotFound {
        format!("LOCATION MISSING · it no longer exists; this view resumes if it returns · {}", shown(root))
    } else {
        format!("LOCATION UNAVAILABLE · {error} · retrying · {}", shown(root))
    }
}

/// `location_label` falls back to the parent of a path that is gone; a missing root keeps its own.
fn shown(root: &Path) -> String {
    crate::history::safe(&root.components().collect::<PathBuf>().to_string_lossy())
}

fn missing_top_line(root: &Path) -> String {
    crate::text::paint(&shown(root), crate::text::DIRECTORY_COLOR)
}

/// Enough recent entries to fill a tall pane; the layout shares free rows between sections.
const RECENT_LIMIT: usize = 40;

/// Live mode has no room for the plain-output worktree legend; the pane's own ruler and key
/// hints already carry it.
pub(crate) fn drop_worktree_summary(rows: &mut Vec<TreeLine>) {
    if rows
        .last()
        .is_some_and(|row| row.display.contains("worktrees ·") || row.display.contains("1 worktree ·"))
    {
        rows.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::terminal_escape_end;
    use std::{env, fs};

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

    fn files_config(root: &Path) -> LiveScanConfig {
        LiveScanConfig {
            root: root.to_path_buf(),
            requested_depth: None, rows: 30, columns: 80,
            verbose: false, sort: SortMode::Name, links: LinkMode::Osc8,
            full_scan: false,
            smart_names: false,
            view: View::Files,
            branch_offset: 0,
            history: crate::history::Request::default(),
        }
    }

    /// Wait for a published snapshot of `config` whose rows satisfy `found`.
    fn wait_for(scanner: &LiveScanner, config: &LiveScanConfig, what: &str, found: impl Fn(&LiveScanSnapshot) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if scanner.take_snapshots().into_iter().flatten().any(|snapshot| snapshot.config == *config && found(&snapshot)) { return; }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn mentions(snapshot: &LiveScanSnapshot, text: &str) -> bool {
        snapshot.tree_lines.iter().any(|line| line.full_text().contains(text))
    }

    #[test]
    fn live_scanner_recomputes_width_and_retains_scrollable_rows() {
        let root = env::temp_dir().join(format!("status-resize-{}", std::process::id()));
        for dir in 0..6 {
            let nested = root.join(format!("directory-{dir}/nested"));
            fs::create_dir_all(&nested).unwrap();
            fs::write(nested.join("界-long-file-name.txt"), "one\ntwo\n").unwrap();
        }
        let quit = Arc::new(AtomicBool::new(false));
        let (events, _events_rx) = std::sync::mpsc::channel();
        let scanner = spawn_live_scanner(root.clone(), root.join(".smart-names"), Arc::clone(&quit), events);
        let mut config = files_config(&root);
        for (rows, columns) in [(30, 80), (7, 2), (3, 0), (30, 80)] {
            config.rows = rows;
            config.columns = columns;
            scanner.request(config.clone());
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let snapshot = loop {
                if let Some(snapshot) = scanner.take_snapshots().into_iter().flatten().find(|s| s.config == config) {
                    break snapshot;
                }
                assert!(std::time::Instant::now() < deadline, "resize scan timed out");
                thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(snapshot.tree_lines.iter().filter(|line| line.full_text().contains("界-long-file-name.txt")).count(), 6,
                "resizing must retain every off-screen file");
            assert!(snapshot.tree_lines.iter().all(|line| visible_width(&line.display) <= columns));
        }
        scanner.toggle_names();
        quit.store(true, Ordering::Relaxed);
        scanner.finish();
        assert!(crate::preferences::load(&root.join(".smart-names")).unwrap(), "shutdown must flush a queued toggle");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deleted_root_gets_an_honest_notice_without_rescans_and_recovers() {
        // /tmp rather than $TMPDIR: command sandboxes hide FSEvents outside their allow list.
        let base = canonical(Path::new("/tmp")).join(format!("status-deleted-root-{}", std::process::id()));
        let root = base.join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/before.txt"), "one\n").unwrap();
        let quit = Arc::new(AtomicBool::new(false));
        let (events, _events_rx) = std::sync::mpsc::channel();
        let scanner = spawn_live_scanner(root.clone(), base.join("config/smart-names"), Arc::clone(&quit), events);
        let config = files_config(&root);
        scanner.request(config.clone());
        wait_for(&scanner, &config, "the first tree", |snapshot| mentions(snapshot, "before.txt"));
        fs::remove_dir_all(&root).unwrap();
        wait_for(&scanner, &config, "the missing-root notice", |snapshot| {
            mentions(snapshot, "no longer exists") && snapshot.tree_lines.len() == 1 && visible_text(&snapshot.top_line).ends_with("/root")
        });
        let scans = scanner.scans.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(2_500));
        assert_eq!(scanner.scans.load(Ordering::Relaxed), scans, "no scan runs while the root is missing");
        assert!(scanner.take_snapshots().iter().all(Option::is_none), "the notice is not republished in a loop");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/after.txt"), "two\n").unwrap();
        wait_for(&scanner, &config, "the returned tree", |snapshot| mentions(snapshot, "after.txt"));
        quit.store(true, Ordering::Relaxed);
        scanner.finish();
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn work_that_is_due_now_is_due_at_the_callers_clock_reading() {
        let root = env::temp_dir();
        let (events, _events_rx) = std::sync::mpsc::channel();
        let quit = Arc::new(AtomicBool::new(false));
        let scanner = spawn_live_scanner(root.clone(), root.join("smart-names"), Arc::clone(&quit), events);
        let mut worker = Worker::new(scanner.clone(), root.clone(), root.join("smart-names"), Arc::clone(&quit));
        let config = files_config(&root);
        // Not the current time, so any other clock reading gives a different answer.
        let now = Instant::now() + Duration::from_secs(3_600);
        let due = |worker: &mut Worker| worker.next_due(Some(&config), now).unwrap().0;
        assert_eq!(due(&mut worker), now, "nothing scanned yet");
        worker.polling = false;
        worker.last_end = Some(now);
        worker.pending = true;
        assert_eq!(due(&mut worker), now, "the first change after start-up");
        worker.last_change = Some(now);
        assert_eq!(due(&mut worker), now + REFRESH_GAP, "a later change keeps its distance");
        worker.missing = Some((now + MISSING_BACKOFF, MISSING_BACKOFF, String::new()));
        assert_eq!(due(&mut worker), now, "an event while the root is missing");
        worker.pending = false;
        assert_eq!(due(&mut worker), now + MISSING_BACKOFF, "no event: the next re-check");
        quit.store(true, Ordering::Relaxed);
        scanner.finish();
    }

    #[test]
    fn polling_backs_off_while_unchanged_and_resets_on_change_or_request() {
        let base = canonical(&env::temp_dir()).join(format!("status-poll-gap-{}", std::process::id()));
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.txt"), "one\n").unwrap();
        let (events, _events_rx) = std::sync::mpsc::channel();
        let quit = Arc::new(AtomicBool::new(false));
        let scanner = spawn_live_scanner(root.clone(), base.join("config/smart-names"), Arc::clone(&quit), events);
        let mut worker = Worker::new(scanner.clone(), root.clone(), base.join("config/smart-names"), Arc::clone(&quit));
        let config = files_config(&root);
        let cancel = Arc::new(AtomicBool::new(false));
        // The first pass may start a watcher. Poll anyway and keep the watch list, so every
        // platform then runs the same path as one where no watcher ever started.
        with_git_cancellation(Arc::clone(&cancel), || worker.refresh(&config, true, &cancel));
        worker.polling = true;
        worker.observed = None;
        let mut gap = |request: bool| {
            with_git_cancellation(Arc::clone(&cancel), || worker.refresh(&config, request, &cancel));
            // A location that returns starts a new one.
            worker.watcher = None;
            worker.polling = true;
            worker.settle = false;
            let end = Instant::now();
            worker.last_end = Some(end);
            worker.details_due = false;
            worker.labels_due = None;
            (worker.next_due(Some(&config), end).unwrap().0 - end).as_secs()
        };
        assert_eq!(gap(true), 1, "a request starts at the shortest period");
        assert_eq!([gap(false), gap(false), gap(false), gap(false)], [2, 4, 8, 8], "unchanged polls double up to the limit");
        // Same length and line count: only the modification time tells.
        let file = fs::File::options().write(true).open(root.join("a.txt")).unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(5)).unwrap();
        assert_eq!([gap(false), gap(false)], [1, 2], "a change returns to the shortest period");
        assert_eq!([gap(false), gap(true)], [4, 1], "so does a request");
        fs::remove_dir_all(&root).unwrap();
        gap(false);
        fs::create_dir_all(&root).unwrap();
        assert_eq!(gap(false), 1, "and a location that returns");
        gap(false);
        for polling in [false, true] {
            worker.polling = polling;
            worker.resume();
            let now = Instant::now();
            assert_eq!(worker.next_due(Some(&config), now).unwrap().0 <= now, polling, "only polling needs a refresh after a suspension");
        }
        quit.store(true, Ordering::Relaxed);
        scanner.finish();
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn idle_tree_is_not_rescanned_and_a_change_is_seen_promptly() {
        let base = canonical(Path::new("/tmp")).join(format!("status-idle-root-{}", std::process::id()));
        let root = base.join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("sub/a.txt"), "one\n").unwrap();
        let quit = Arc::new(AtomicBool::new(false));
        let (events, events_rx) = std::sync::mpsc::channel();
        let preference = base.join("config/smart-names");
        let scanner = spawn_live_scanner(root.clone(), preference.clone(), Arc::clone(&quit), events);
        let config = files_config(&root);
        scanner.request(config.clone());
        wait_for(&scanner, &config, "the first tree", |snapshot| mentions(snapshot, "a.txt"));
        // One confirming refresh after start-up, then nothing while nothing changes.
        thread::sleep(Duration::from_millis(2_000));
        let scans = scanner.scans.load(Ordering::Relaxed);
        // Inside an excluded folder (never walked; no Git outside a repository): no refresh either.
        fs::write(root.join("node_modules/pkg/index.js"), "x\n").unwrap();
        thread::sleep(Duration::from_millis(1_500));
        assert_eq!(scanner.scans.load(Ordering::Relaxed), scans, "an unchanged tree is not rescanned");
        let written = Instant::now();
        fs::write(root.join("sub/new.txt"), "two\n").unwrap();
        wait_for(&scanner, &config, "the new file", |snapshot| mentions(snapshot, "new.txt"));
        assert!(written.elapsed() < Duration::from_millis(1_000), "a change after a quiet period shows within a second");
        // Quiet again after the confirming refresh.
        thread::sleep(Duration::from_millis(2_000));
        let scans = scanner.scans.load(Ordering::Relaxed);
        scanner.resumed();
        thread::sleep(Duration::from_millis(500));
        assert_eq!(scanner.scans.load(Ordering::Relaxed), scans, "continuing costs no scan while a watcher reports changes");
        // Another session saving the naming preference (here, into a directory that did not exist).
        while events_rx.try_recv().is_ok() {}
        let toggled = Instant::now();
        assert!(crate::preferences::toggle(&preference).unwrap());
        loop {
            let left = Duration::from_secs(2).checked_sub(toggled.elapsed()).expect("preference change observed within 2 s");
            if matches!(events_rx.recv_timeout(left), Ok(Event::NameMode(Ok(true)))) { break; }
        }
        quit.store(true, Ordering::Relaxed);
        scanner.finish();
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn deliver_ignores_fsmonitor_cookies_and_cancels_only_cancellable_detail_passes() {
        let control = Arc::new((Mutex::new(LiveScanControl {
            config: None, generation: 0, cancel: Arc::new(AtomicBool::new(false)), toggle_names: false,
            watch: WatchState { preference_dir: PathBuf::from("/settings/status"), ..WatchState::default() },
        }), Condvar::new()));
        let batch = |path: &str| Batch { paths: vec![(PathBuf::from(path), false)] };
        let pass = |cancellable: bool| {
            let token = Arc::new(AtomicBool::new(false));
            control.0.lock().unwrap().watch.details = Some((Arc::clone(&token), cancellable));
            token
        };
        let protected = pass(false);
        deliver(&control, batch("/repo/.git/fsmonitor--daemon/cookies/1234-0"));
        assert!(control.0.lock().unwrap().watch.changes.is_empty(), "fsmonitor cookies are not changes");
        deliver(&control, batch("/repo/src"));
        assert!(!protected.load(Ordering::Relaxed), "the pass after a cancelled one must complete");
        let cancellable = pass(true);
        deliver(&control, batch("/repo/src"));
        assert!(cancellable.load(Ordering::Relaxed), "a change cancels a cancellable detail pass at once");
        assert_eq!(control.0.lock().unwrap().watch.changes, vec![PathBuf::from("/repo/src"); 2]);
    }

    #[test]
    fn live_mode_drops_the_worktree_legend_for_one_worktree_or_several() {
        for (last, left) in [("1 worktree · newest → oldest", 1), ("3 worktrees · newest → oldest", 1), ("./  clean  main", 2)] {
            let mut rows: Vec<TreeLine> = ["./  clean", last].map(|text| overview_row(text.to_owned(), None)).into();
            drop_worktree_summary(&mut rows);
            assert_eq!(rows.len(), left, "{last}");
        }
    }

    #[test]
    fn label_turnover_matches_compact_age() {
        let now = 1_000_000_000;
        for age in [0, 1, 59, 60, 61, 119, 3_599, 3_600, 7_199, 86_399, 86_400, 604_799, 604_800, 31_535_999, 31_536_000, 40_000_000] {
            let wait = next_label_change(now, std::iter::once(now - age)).unwrap();
            let label = crate::render::compact_age(age);
            assert_eq!(crate::render::compact_age(age + wait - 1), label, "age {age}: unchanged before the turnover");
            assert_ne!(crate::render::compact_age(age + wait), label, "age {age}: changes at the turnover");
        }
        assert_eq!(next_label_change(now, [now + 5, now - 30, now - 7_200].into_iter()), Some(30));
    }

    #[test]
    fn quiet_folders_are_unwalked_ignored_and_hold_no_worktree() {
        let root = PathBuf::from("/repo");
        let quiet = Quiet {
            root: root.clone(), full_scan: false,
            ignored: Some([PathBuf::from("target"), PathBuf::from(".cache"), PathBuf::from(".worktrees"), PathBuf::from("logs")].into()),
            audible: vec![root.join(".worktrees/feature")],
        };
        assert!(quiet.hides(&root.join("target/debug/deps")), "deep inside an ignored excluded folder");
        assert!(!quiet.hides(&root.join("target")), "its own entries change its listed modification time");
        assert!(quiet.hides(&root.join(".cache")), "a hidden ignored folder is never listed");
        assert!(!quiet.hides(&root.join("logs/today")), "an ignored folder the tree still walks");
        assert!(!quiet.hides(&root.join("node_modules/pkg")), "an excluded folder Git does not ignore");
        assert!(!quiet.hides(&root.join(".worktrees/feature/src")), "a worktree inside a quiet folder stays audible");
        assert!(!quiet.hides(&root.join("src")) && !quiet.hides(Path::new("/elsewhere/target/x")));
        let full = Quiet { full_scan: true, ..quiet };
        assert!(!full.hides(&root.join("target/debug")), "--full-scan walks excluded folders");
    }
}
