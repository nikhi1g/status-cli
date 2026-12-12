//! Live-mode runtime: an event-driven loop over a single owned `Model`.
//!
//! The render thread owns the `Model` exclusively and blocks on one channel, so there is no
//! shared mutable input state, no lock, and no idle timer. Every producer — the key decoder,
//! the resize watcher, the background scanner — is a `Sender<Event>`.

pub(crate) mod input;
pub(crate) mod live;
pub(crate) mod scanner;
pub(crate) mod watch;

use std::{collections::{HashMap, HashSet}, path::PathBuf, sync::Arc};

use crate::model::{GitDelta, SortMode, TreeLine};
use crate::search::SearchMove;

pub(crate) use live::run_live_loop;
pub(crate) use scanner::{spawn_live_scanner, LiveScanConfig, LiveScanner};

/// History request with its Left/Right stacks.
pub(crate) type HistoryState = (crate::history::Request, Vec<HistoryStep>, Vec<HistoryStep>);
pub(crate) type HistoryStep = (crate::history::Request, usize, Option<usize>);

/// Where the file view's highlight sits when it is not on a tree row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Focus {
    /// A cell of the pinned totals (0 is `TOTALS`).
    Totals(usize),
    /// An item of the pinned worktree band (0 is its heading).
    Band(usize),
    /// A line of the left panel: section (`None` is the branch list) and line (0 is its heading).
    Panel(Option<usize>, usize),
}

/// Which pane is displayed. Replaces the former `graph`/`branches`/`worktrees` bool triple, so
/// the "one view at a time" rule cannot be violated by construction.
pub(crate) const VIEW_COUNT: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum View {
    #[default]
    Files,
    Branches,
    Graph,
    Worktrees,
    Processes,
}

impl View {
    /// Index into the per-view row caches and scanner snapshot slots.
    pub(crate) fn index(self) -> usize {
        match self {
            View::Files => 0,
            View::Branches => 1,
            View::Graph => 2,
            View::Worktrees => 3,
            View::Processes => 4,
        }
    }

    /// Toggling the key for the active view returns to files; any other key switches to it.
    pub(crate) fn toggle(self, target: View) -> View {
        if self == target {
            View::Files
        } else {
            target
        }
    }

    /// Views that replace the file tree entirely and therefore skip the filesystem scan.
    pub(crate) fn skips_file_scan(self) -> bool {
        !matches!(self, View::Files)
    }
}

/// One decoded keystroke. The decoder never touches application state; it only names the intent.
/// In particular it does NOT decide what quits: `q` arrives as `Key::Text("q")` so that it can be
/// typed into the search prompt, and only Ctrl-C produces `Event::Quit` directly.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Key {
    /// Printable text, already validated as UTF-8. One keystroke may carry multiple bytes.
    Text(String),
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Escape,
    Backspace,
    /// Forward delete (`ESC [ 3 ~`).
    Delete,
    /// Tab: cycles the sort mode.
    Tab,
    /// Ctrl-U. Clears the prompt when one is open, else scrolls a half page up — the reducer
    /// decides, because the terminal sends one byte for both meanings.
    CtrlU,
    /// Ctrl-W: deletes the previous prompt word.
    CtrlW,
    /// Ctrl-D: scrolls a half page down.
    CtrlD,
    Mouse { column: usize, row: usize, click: bool },
    WheelUp,
    WheelDown,
}

/// Everything that can wake the render thread.
pub(crate) enum Event {
    Key(Key),
    /// A scanner snapshot is ready in its slot; the payload carries which view it belongs to.
    Scanned,
    Resize(usize, usize),
    NameMode(Result<bool, String>),
    Occupancy(HashSet<PathBuf>),
    /// SIGTSTP: restore the terminal and stop until SIGCONT.
    Suspend,
    /// SIGCONT: re-enter live mode and repaint (the shell may have reset the terminal).
    Resume,
    Quit,
}

/// What the loop must do after a reduction. Replaces the hand-maintained `dirty` flag.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Redraw {
    /// State unchanged; nothing to paint.
    No,
    /// Repaint from the current model.
    Frame,
    /// Repaint and ask the scanner for a snapshot matching the new configuration.
    Rescan,
}

impl Redraw {
    pub(crate) fn merge(self, other: Redraw) -> Redraw {
        match (self, other) {
            (Redraw::Rescan, _) | (_, Redraw::Rescan) => Redraw::Rescan,
            (Redraw::Frame, _) | (_, Redraw::Frame) => Redraw::Frame,
            _ => Redraw::No,
        }
    }
}

/// The complete live-mode state. One owned value on the render thread.
pub(crate) struct Model {
    pub(crate) root: PathBuf,
    pub(crate) checkout_back: Option<Box<Model>>,
    pub(crate) view: View,
    pub(crate) history: crate::history::Request,
    pub(crate) selected: Option<usize>,
    /// The file view's selected path while another view (or a refresh) replaces its rows.
    pub(crate) file_cursor: Option<PathBuf>,
    /// A highlight outside the tree (totals, worktree band, left panel); the tree selection
    /// waits underneath. `None` means the tree row is highlighted.
    pub(crate) focus: Option<Focus>,
    /// History state set aside while Enter inspects something from the file view; restored when
    /// the inspection returns to files.
    pub(crate) inspect_return: Option<Box<HistoryState>>,
    pub(crate) hovered: Option<usize>,
    pub(crate) hover_range: Option<(usize, usize)>,
    pub(crate) history_back: Vec<HistoryStep>,
    pub(crate) history_forward: Vec<HistoryStep>,
    pub(crate) positions: [usize; VIEW_COUNT],
    /// Set by the reducer when the user asked to exit; the loop stops on it.
    pub(crate) quit: bool,
    /// Retained rows per view, indexed by `View::index`, swapped without waiting for Git.
    pub(crate) cached: [Vec<TreeLine>; VIEW_COUNT],
    pub(crate) rows: Vec<TreeLine>,
    pub(crate) displayed: View,
    pub(crate) offset: usize,
    pub(crate) pan: Option<usize>,
    pub(crate) geometry: (usize, usize),
    pub(crate) sort: SortMode,
    pub(crate) full_scan: bool,
    pub(crate) smart_names: bool,
    pub(crate) toggle_names: bool,
    pub(crate) name_error: Option<String>,
    /// Shown in the command bar until the next key or click.
    pub(crate) notice: Option<String>,
    pub(crate) query: String,
    pub(crate) prompt: Option<String>,
    pub(crate) prompt_cursor: usize,
    pub(crate) prompt_origin: (usize, usize),
    pub(crate) current_match: usize,
    pub(crate) pending_search: Option<SearchMove>,
    pub(crate) top_line: String,
    pub(crate) totals: Vec<String>,
    pub(crate) changes: Arc<HashMap<PathBuf, GitDelta>>,
    pub(crate) occupied: HashSet<PathBuf>,
    /// Bumped whenever `rows` changes, so the search cache knows to recompute.
    pub(crate) revision: u64,
}

impl Model {
    pub(crate) fn new(geometry: (usize, usize), sort: SortMode) -> Model {
        Model {
            root: PathBuf::new(),
            checkout_back: None,
            view: View::Files,
            history: crate::history::Request::default(),
            selected: None,
            hovered: None,
            hover_range: None,
            history_back: Vec::new(),
            history_forward: Vec::new(),
            positions: [0; VIEW_COUNT],
            quit: false,
            cached: std::array::from_fn(|_| Vec::new()),
            rows: Vec::new(),
            displayed: View::Files,
            offset: 0,
            pan: None,
            geometry,
            sort,
            query: String::new(),
            full_scan: false,
            smart_names: false,
            toggle_names: false,
            name_error: None,
            notice: None,
            prompt: None,
            prompt_cursor: 0,
            prompt_origin: (0, 0),
            current_match: 0,
            pending_search: None,
            top_line: String::new(),
            totals: Vec::new(),
            changes: Arc::new(HashMap::new()),
            occupied: HashSet::new(),
            revision: 0,
            file_cursor: None,
            focus: None,
            inspect_return: None,
        }
    }

    pub(crate) fn layout(&self) -> (usize, usize, usize) {
        let commands = crate::render::command_rows(self.geometry.0, self.geometry.1, live::view_commands(self), self.rows.len());
        crate::render::live_layout(self.geometry.0,
            self.totals.len() + crate::render::worktree_band(&self.rows, self.geometry.0, self.geometry.1), commands,
            self.rows.last().is_some_and(|row| crate::render::live_footer(&row.display)))
    }

    /// The pinned band's items top to bottom: its heading (`None`) then each fully shown worktree.
    pub(crate) fn band_items(&self) -> Vec<Option<PathBuf>> {
        let Some(panel) = self.band_panel() else { return Vec::new(); };
        let mut items = vec![None];
        items.extend(crate::render::band_entries(panel, self.band_height()).into_iter()
            .map(|(start, _)| panel.worktree_identities.get(start).cloned().flatten().map(|identity| identity.path)));
        items
    }

    fn band_panel(&self) -> Option<&crate::model::RepositoryPanel> {
        if crate::render::worktree_band(&self.rows, self.geometry.0, self.geometry.1) == 0 { return None; }
        self.rows.first().and_then(|row| row.repository_panel.as_deref())
    }

    fn band_height(&self) -> usize {
        let heading = self.layout().0;
        heading.saturating_sub(1 + self.totals.len().min(heading.saturating_sub(1)))
    }

    /// Shown left-panel lines as (row below the heading rows, section, line), top to bottom.
    pub(crate) fn panel_lines(&self) -> Vec<(usize, Option<usize>, usize)> {
        let mut lines = Vec::new();
        if self.view != View::Files || self.pan.is_some() || !self.active_query().is_empty() { return lines; }
        let Some(panel) = self.rows.first().and_then(|row| row.repository_panel.as_ref())
            .filter(|panel| panel.columns == self.geometry.1) else { return lines; };
        let (_, footer, height) = self.layout();
        let content_end = self.rows.len().saturating_sub(footer);
        let start = self.offset.min(content_end.saturating_sub(height));
        let visible = &self.rows[start..start.saturating_add(height).min(content_end)];
        for (first, rows, section) in crate::render::panel_layout(panel, visible, height) {
            let shown = if section.is_none() { crate::render::section_shown(panel.branches.len(), None, rows) } else { rows };
            lines.extend((0..shown).map(|line| (first + line, section, line)));
        }
        lines
    }

    pub(crate) fn page_rows(&self) -> usize {
        self.layout().2.max(1)
    }

    /// The query being matched right now: the in-progress prompt if editing, else the accepted one.
    pub(crate) fn active_query(&self) -> &str {
        self.prompt.as_deref().unwrap_or(&self.query)
    }
}
