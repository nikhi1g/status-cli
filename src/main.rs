//! `status` entry point: argument parsing, output-mode dispatch, and the live runtime.
use std::{
    env,
    ffi::OsStr,
    fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, AtomicI32, Ordering},
        Arc,
    },
};

// Terminal, signal and time structures are declared by hand for these targets only; other Linux
// architectures (powerpc64, mips64, sparc64) have a different termios.
#[cfg(not(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_pointer_width = "64",
)))]
compile_error!("status supports only macOS and Linux on 64-bit x86_64 and aarch64");

mod branches;
mod git;
mod git_process;
mod mermaid;
mod model;
mod render;
mod processes;
mod history;
mod preferences;
mod runtime;
mod search;
mod settings;
mod text;
mod tree;

use branches::{worktree_overview, BranchCache};
use git::{git_notice, git_snapshot_with, registry_containers};
use git_process::git_join;
use mermaid::print_mermaid;
use model::{overview_row, GitDelta, GitSnapshot, LinkMode, MetricsCache, SortMode, TreeLine};
use render::{
    header, render_top_line, render_totals, row_with_delta, terminal_dimensions, visible_deltas,
};
use runtime::run_live_loop;
use text::append_clipped;
use tree::{
    collect_tree, collect_tree_recursive, compute_budgeted_expansions, entries_bounded, fit_depth,
    format_entry, sort_entries, tree_row_count,
};

pub(crate) const SIGHUP: i32 = 1;
pub(crate) const SIGINT: i32 = 2;
pub(crate) const SIGQUIT: i32 = 3;
const SIGPIPE: i32 = 13;
pub(crate) const SIGTERM: i32 = 15;
pub(crate) const SIGWINCH: i32 = 28;
#[cfg(target_os = "linux")]
pub(crate) const SIGTSTP: i32 = 20;
#[cfg(target_os = "linux")]
pub(crate) const SIGCONT: i32 = 18;
#[cfg(not(target_os = "linux"))]
pub(crate) const SIGTSTP: i32 = 18;
#[cfg(not(target_os = "linux"))]
pub(crate) const SIGCONT: i32 = 19;
const SIG_DFL: usize = 0;

unsafe extern "C" {
    fn signal(signal: i32, handler: usize) -> usize;
    fn raise(signal: i32) -> i32;
    fn pipe(fds: *mut i32) -> i32;
    fn fcntl(fd: i32, command: i32, ...) -> i32;
    fn write(fd: i32, buffer: *const u8, length: usize) -> isize;
    #[cfg_attr(target_os = "linux", link_name = "__errno_location")]
    #[cfg_attr(not(target_os = "linux"), link_name = "__error")]
    fn errno_location() -> *mut i32;
}

/// The first quit signal received in live mode; re-raised once the terminal is restored.
static SIGNAL_QUIT: AtomicI32 = AtomicI32::new(0);
/// Self-pipe: handlers write the signal number so the input thread's `poll` wakes even when idle.
static SIGNAL_PIPE: [AtomicI32; 2] = [AtomicI32::new(-1), AtomicI32::new(-1)];

extern "C" fn on_signal(signal: i32) {
    // Async-signal-safe only: atomics and write(2), with errno preserved for the interrupted code.
    if matches!(signal, SIGHUP | SIGINT | SIGQUIT | SIGTERM) {
        let _ = SIGNAL_QUIT.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
    }
    let byte = signal as u8;
    unsafe {
        let errno = *errno_location();
        let _ = write(SIGNAL_PIPE[1].load(Ordering::Relaxed), &byte, 1);
        *errno_location() = errno;
    }
}

/// Routes quit, resize and job-control signals through the self-pipe read by the input thread.
fn install_signal_handlers() {
    const F_SETFD: i32 = 2;
    const F_SETFL: i32 = 4;
    const FD_CLOEXEC: i32 = 1;
    #[cfg(target_os = "linux")]
    const O_NONBLOCK: i32 = 0o4000;
    #[cfg(not(target_os = "linux"))]
    const O_NONBLOCK: i32 = 4;
    let mut fds = [-1; 2];
    if SIGNAL_PIPE[0].load(Ordering::Relaxed) < 0 && unsafe { pipe(fds.as_mut_ptr()) } == 0 {
        for fd in fds {
            // Non-blocking so a full pipe can never stall a handler; close-on-exec so Git children
            // do not inherit it.
            unsafe {
                fcntl(fd, F_SETFD, FD_CLOEXEC);
                fcntl(fd, F_SETFL, O_NONBLOCK);
            }
        }
        SIGNAL_PIPE[0].store(fds[0], Ordering::Relaxed);
        SIGNAL_PIPE[1].store(fds[1], Ordering::Relaxed);
    }
    for signal_number in [SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGWINCH, SIGTSTP, SIGCONT] {
        unsafe { signal(signal_number, on_signal as extern "C" fn(i32) as usize) };
    }
}

pub(crate) fn signal_pipe() -> i32 {
    SIGNAL_PIPE[0].load(Ordering::Relaxed)
}

pub(crate) fn signal_requested() -> bool {
    SIGNAL_QUIT.load(Ordering::Relaxed) != 0
}

/// Job control for live mode once the caller restored the terminal: stop by the default SIGTSTP
/// action, which the kernel discards for an orphaned process group that no shell could resume.
pub(crate) fn stop_self() {
    unsafe {
        signal(SIGTSTP, SIG_DFL);
        raise(SIGTSTP);
        signal(SIGTSTP, on_signal as extern "C" fn(i32) as usize);
    }
}

/// After live mode restored the terminal: default actions again, so a second signal kills.
pub(crate) fn release_signals() {
    for signal_number in [SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGWINCH, SIGTSTP, SIGCONT] {
        unsafe { signal(signal_number, SIG_DFL) };
    }
}

/// After live mode restored the terminal, die by the quit signal that ended it, so the parent
/// shell sees the conventional status (e.g. 130 for SIGINT) instead of a normal exit.
fn reraise_quit_signal() {
    let signal_number = SIGNAL_QUIT.load(Ordering::Relaxed);
    if signal_number != 0 {
        unsafe {
            signal(signal_number, SIG_DFL);
            raise(signal_number);
        }
    }
}
fn print_help() {
    println!("NAME");
    println!("      st — fast directory status and tree viewer with Git integration and file metrics.");
    println!();
    println!("SYNOPSIS");
    println!("      st [OPTIONS] [PATH] [DEPTH]");
    println!("      status [OPTIONS] [PATH] [DEPTH]");
    println!();
    println!("DESCRIPTION");
    println!("      Prints a worktree/branch overview, column header, and tree for PATH");
    println!("      (default: current directory). DEPTH caps tree depth: a bare numeric");
    println!("      argument that is not an existing path. --verbose expands to full depth;");
    println!("      otherwise a tty fills the available screen rows and a pipe defaults to depth 1.");
    println!("      Default scans are bounded; ≥ means partial totals and - means not measured.");
    println!("      Defaults: 256 entries/directory, 512 tree rows, 256 metric descendants, 1 MiB reads.");
    println!("      Sorting/search cover retained entries; omission notices identify limited trees.");
    println!("      --full-scan removes filesystem scan limits, including generated directories.");
    println!("      Hidden entries and nested checkouts remain excluded from folder totals.");
    println!("      Line counting skips known binaries and files over 10 MiB, even with --full-scan;");
    println!("      only regular files are counted (never symlinks, FIFOs, or devices).");
    println!();
    println!("OPTIONS");
    println!("      -v, --verbose");
    println!("          Show modified timestamps and full depth within the selected scan policy.");
    println!();
    println!("      -l, --live");
    println!("          Interactive live mode with auto-refresh and fuzzy search.");
    println!("          Needs a terminal on stdin and stdout, not TERM=dumb; otherwise exits with status 2.");
    println!("          Titles the pane with the absolute path; the previous title returns on exit.");
    println!();
    println!("      -m, --mermaid");
    println!("          Generate a Mermaid diagram of the directory (max depth 8, default 3).");
    println!();
    println!("      -s, --sort <MODE>, --sort=<MODE>, -s<MODE>");
    println!("          Sort by MODE: git (g), lines (l, line, lines), disk (d, b, size, bytes),");
    println!("          name (n, alpha), modified (m, t, time, date). Default: git.");
    println!();
    println!("      --lines, -L");
    println!("          Sort by line count (descending). Shorthand for --sort lines.");
    println!();
    println!("      --disk, -D");
    println!("          Sort by disk usage (descending). Shorthand for --sort disk.");
    println!();
    println!("      --git, -G");
    println!("          Sort by git status (changes first). Shorthand for --sort git.");
    println!();
    println!("      --name");
    println!("          Sort by file name. Shorthand for --sort name.");
    println!();
    println!("      --links <MODE>, --links=<MODE>");
    println!("          Link rendering: osc8 (default), semantic, never. By default output that is not a");
    println!("          terminal, TERM=dumb and TERM=linux get no links; --links osc8 forces them there.");
    println!();
    println!("      --full-scan");
    println!("          Exhaustive non-hidden filesystem metrics and tree; may be slow.");
    println!();
    println!("      --history");
    println!("          Show bounded local commit history; with -l, start in interactive Git history.");
    println!("          Right-aligned DATE is in local time (TZ or the timezone setting pins a zone); the 10 newest commits include HH:MM.");
    println!("          Narrow windows shorten it: YYYY-MM-DD HH:MM → MM-DD HH:MM (<62 cols) → MM-DD (<26 cols).");
    println!("          Commit text wraps before DATE; continuation lines leave graph/hash/date columns clear.");
    println!("      --processes");
    println!("          Show repository/worktree processes: CPU, resident RAM, runtime, executable.");
    println!("          With -l, start in the process view. No agent integration required.");
    println!();
    println!("      --settings");
    println!("          Print the settings file path and each value in effect with its source, then exit.");
    println!();
    println!("      -h, --help");
    println!("          Print this man page and exit.");
    println!();
    println!("      --version");
    println!("          Print the version and exit.");
    println!();
    println!("      --");
    println!("          End options; later arguments are PATH and DEPTH even if they start with -.");
    println!();
    println!("LIVE MODE KEYS");
    println!("      Up/Down, k/j                   Move one row; in files, move the highlighted row selector.");
    println!("      Wheel                          Scroll; in files the selector stays on a visible row.");
    println!("      Enter or click in files        Click selects a row; Enter or a second click opens it:");
    println!("                                     a folder (or nested repository) becomes the live view,");
    println!("                                     Left/Esc returns; a file shows its commits newest first, then its");
    println!("                                     uncommitted diff vs HEAD or, when clean, its latest committed change.");
    println!("                                     Enter on a commit opens that commit's patch of the file.");
    println!("                                     Command-click still opens the link in your editor.");
    println!("      Up from the top of the tree    Enters the pinned worktree band: Up/Down pick a worktree, Enter/Right");
    println!("                                     open it in place (Left/Esc returns), Down past the last goes back.");
    println!("                                     Up again reaches the band heading (Enter: worktrees), then the");
    println!("                                     totals: Left/Right pick a cell, Enter lists those changed files");
    println!("                                     with their diff (TOTALS/ADDED/DELETED list every change).");
    println!("      Left from a tree row           Crosses to the panel line beside it (branches, recent commits,");
    println!("                                     recently changed); Up/Down move, Right crosses back, Esc leaves.");
    println!("                                     Enter inspects a commit or file full screen, or opens a heading's");
    println!("                                     view; Esc/Left from the inspection returns to the same item.");
    println!("      Page Up/Page Down, Space       Move one page. Ctrl-D/d and Ctrl-U/u move half a page.");
    println!("      Home/g, End/G                  Jump to top / bottom; Home also resets the fitted view.");
    println!("      Right/Left in files            Open full rows / pan (Left crosses to a shown panel first); Left");
    println!("                                     returns when inspecting a checkout.");
    println!("      /                              Search: exact matches rank first, then fuzzy.");
    println!("      Enter                          Take the best match. n moves next; N, p, or P moves previous.");
    println!("      Esc                            Go back: cancel search editing, diff/inspect → Git → files;");
    println!("                                     never quits. The file selector always stays visible, starting");
    println!("                                     on the shown checkout in the worktree band.");
    println!("      Tab                            Cycle sort: git → lines → disk.");
    println!("      b                              Toggle all branches; only visible checkout details are scanned.");
    println!("      w                              Toggle worktrees alone without files.");
    println!("      Worktree / branch lists        Up/Down or j/k select an available checkout, including main.");
    println!("                                     Enter/Right or a normal row click opens its live file status.");
    println!("                                     Left/Esc in that file view returns to the previous list/selection.");
    println!("                                     Missing/bare worktrees and unchecked-out branches cannot be opened.");
    println!("      h                              Toggle interactive Git history (80 commits initially; up to 1,000).");
    println!("      Left / Right in Git            Back / restore forward path, or inspect selected item like Enter.");
    println!("      Click table headings           GIT / WORKTREE / BRANCH open Git history / worktrees / branches.");
    println!("      Worktree band / branch panel   At >=70 columns, worktrees wrap full-width in a band pinned under");
    println!("                                     the totals (up to a third of the window); branches use empty");
    println!("                                     trailing Git/diff space and shrink below changed rows.");
    println!("                                     Full checkout paths and branch names wrap by default; links stay complete.");
    println!("                                     Slate blue marks the checkout/branch currently shown in the pane.");
    println!("      Live worktree occupancy        Blue-teal + ● marks a checkout occupied by a live process; ◆ means");
    println!("                                     occupied and currently shown. Idle shells count; status and its children do not.");
    println!("                                     Native cwd + descendants, independent of agents; macOS/Linux only.");
    println!("                                     Each terminal job retains its latest observed worktree through read/idle gaps.");
    println!("                                     New tool visits move that association; other live processes still count.");
    println!("                                     Associations clear on job exit, job cwd change, or worktree removal.");
    println!("                                     Absolute-path-only access cannot signal a worktree switch.");
    println!("                                     Checks sleep 200 ms after a change, doubling to 2 s while unchanged; repaint only on change.");
    println!("                                     Unreadable cwd/ancestry may hide occupancy; no highlight is not proof of vacancy.");
    println!("      V                              Toggle smart name shortening (default off), shared by all live sessions.");
    println!("                                     Only names that do not fit are shortened; wide windows keep full identities.");
    println!("                                     Saved in $XDG_CONFIG_HOME/status/smart-names, default ~/.config/status/smart-names.");
    println!("                                     [V] Verbose:on/off shows the state. Search treats V as text; -v is unchanged.");
    println!("                                     Band: vs main shows ↑ahead ↓behind commits; LOCAL shows clean or the");
    println!("                                     tracked +added -deleted diff vs each checkout's HEAD, with conflict warnings.");
    println!("                                     Changed checkouts can show +0 -0 (untracked files or cancelling edits).");
    println!("                                     Click either to open worktrees / branches; w/b open complete lists.");
    println!("                                     Below 50 columns, the compact worktree table omits commit divergence.");
    println!("      Branch panel                   Only branches not checked out appear here (○); b still lists all branches.");
    println!("                                     Hides when empty or during search/panning; narrow windows use the branch strip.");
    println!("      Command bar                    Wraps whole bindings into two rows when needed; narrow windows");
    println!("                                     prioritize key tokens. Search stays on the last row.");
    println!("      Click in Git                   Click an underlined hash, parent, file, or scope to inspect/select.");
    println!("      Enter / Esc in Git             Open commit, parent comparison, or file patch / return.");
    println!("      s / o in Git history           Select branch/worktree scope / load 80 older commits.");
    println!("      r                              Toggle repository/worktree CPU and RAM usage.");
    println!("      b, w, h, r hold one view at a time; repeat returns to files.");
    println!("      q, Q, Ctrl-C                   Exit.");
    println!("      Ctrl-Z                         Suspend with the terminal restored; fg resumes and repaints.");
    println!("                                     Without a job-control shell (e.g. ssh -t host st -l) it continues.");
    println!("                                     Closing the terminal, SIGHUP, SIGTERM, or SIGQUIT also exit cleanly.");
    println!();
    println!("SEARCH EDITING");
    println!("      Left/Right, Home/End, Backspace/Delete, Ctrl-U clear line, Ctrl-W delete word.");
    println!();
    settings::print_help();
    println!("ENVIRONMENT");
    println!("      NO_COLOR        Any non-empty value removes color; labels and values stay.");
    println!("      CLICOLOR_FORCE  Colors output that is not a terminal.");
    println!("      COLORTERM       truecolor or 24bit selects 24-bit color, except in GNU screen; otherwise 256 colors.");
    println!("      TERM            dumb: no color, no links, no -l. linux (kernel console): no links by default.");
    println!("      TZ              Time zone of every date.");
    println!();
    println!("EXIT STATUS");
    println!("      0  Success.");
    println!("      1  Runtime error, such as a missing PATH.");
    println!("      2  Usage error: unknown option, invalid value, or -l without a capable terminal.");
    println!("      A live session ended by SIGINT, SIGTERM, SIGHUP, or SIGQUIT restores the terminal and");
    println!("      then exits by that signal, so shells report 128+N (130 for Ctrl-C).");
    println!("      A closed output pipe (st | head) ends output quietly.");
    println!();
    println!("EXAMPLES");
    println!("      st                       Overview plus tree for the current directory.");
    println!("      st -l                    Interactive live mode.");
    println!("      st --sort lines src 2    First two levels of src, sorted by line count.");
    println!("      st -L .                  Current directory sorted by line count.");
}
fn main() -> ExitCode {
    // Default SIGPIPE: `status | head` ends quietly instead of panicking on a closed pipe.
    unsafe { signal(SIGPIPE, SIG_DFL) };
    let result = run();
    let code = match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = io::Write::write_all(&mut io::stderr(), format!("status: {error}\n").as_bytes());
            ExitCode::from(if error.kind() == io::ErrorKind::InvalidInput { 2 } else { 1 })
        }
    };
    reraise_quit_signal();
    code
}

fn usage_error(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{message} (see status --help)"))
}

fn sort_mode(value: Option<&str>) -> io::Result<SortMode> {
    let value = value.ok_or_else(|| usage_error("--sort requires a mode".into()))?;
    SortMode::from_str(value).ok_or_else(|| usage_error(format!("invalid sort mode '{value}'")))
}

fn run() -> io::Result<()> {
    let mut verbose = false;
    let mut mermaid = false;
    let mut live = false;
    let mut full_scan = false;
    let mut show_settings = false;
    let mut processes = false;
    let mut history = false;
    let mut links = None;
    let mut root = PathBuf::from(".");
    let mut requested_depth = None;
    let mut path_set = false;
    let mut sort = None;
    let mut options_done = false;

    let mut args = env::args_os().skip(1).peekable();
    while let Some(arg) = args.next() {
        let s = arg.to_string_lossy();
        if !options_done && s == "--" {
            options_done = true;
        } else if options_done || !s.starts_with('-') || s == "-" {
            if !path_set {
                if let Ok(depth) = s.parse::<usize>() {
                    if requested_depth.is_none() && !Path::new(&*s).exists() {
                        requested_depth = Some(depth);
                        continue;
                    }
                }
                root = PathBuf::from(arg);
                path_set = true;
            } else if requested_depth.is_none() {
                requested_depth = Some(s.parse::<usize>().map_err(|_| usage_error(format!("invalid depth '{s}'")))?);
            } else {
                return Err(usage_error(format!("unexpected argument '{s}'")));
            }
        } else if s == "-v" || s == "--verbose" {
            verbose = true;
        } else if s == "-m" || s == "--mermaid" {
            mermaid = true;
        } else if s == "-l" || s == "--live" {
            live = true;
        } else if s == "--full-scan" {
            full_scan = true;
        } else if s == "--settings" {
            show_settings = true;
        } else if s == "--history" {
            history = true;
        } else if s == "--processes" {
            processes = true;
        } else if s == "--links" || s.starts_with("--links=") {
            let value = match s.strip_prefix("--links=") {
                Some(value) => value.to_owned(),
                None => args.next().ok_or_else(|| usage_error("--links requires a mode".into()))?.to_string_lossy().into_owned(),
            };
            links = Some(LinkMode::from_str(&value).ok_or_else(|| usage_error(format!("invalid link mode '{value}'")))?);
        } else if s == "-h" || s == "--help" {
            print_help();
            return Ok(());
        } else if s == "--version" {
            println!("status {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        } else if s == "--lines" || s == "-L" {
            sort = Some(SortMode::Lines);
        } else if s == "--disk" || s == "-D" {
            sort = Some(SortMode::Disk);
        } else if s == "--git" || s == "-G" {
            sort = Some(SortMode::Git);
        } else if s == "--name" {
            sort = Some(SortMode::Name);
        } else if s == "-s" || s == "--sort" {
            sort = Some(sort_mode(args.next().as_deref().map(|value| value.to_str().unwrap_or("")))?);
        } else if let Some(value) = s.strip_prefix("--sort=").or_else(|| s.strip_prefix("-s")) {
            sort = Some(sort_mode(Some(value))?);
        } else {
            return Err(usage_error(format!("unknown option '{s}'")));
        }
    }
    if !live || show_settings {
        for problem in settings::problems(if show_settings { usize::MAX } else { 3 }) { eprintln!("status: {problem}"); }
    }
    if show_settings {
        settings::print(links);
        return Ok(());
    }
    if live && !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return Err(usage_error("--live needs an interactive terminal on stdin and stdout".into()));
    }
    let term = env::var_os("TERM");
    if live && term.as_deref() == Some(OsStr::new("dumb")) {
        return Err(usage_error("--live needs a terminal that can move the cursor; TERM is 'dumb'".into()));
    }
    if let Some(zone) = settings::timezone() {
        // Still single-threaded; Git children and the C library's local time both inherit it.
        env::set_var("TZ", zone);
    }
    let links = LinkMode::resolve(links, settings::links(), term.as_deref(), io::stdout().is_terminal());
    if !root.is_absolute() {
        root = env::current_dir()
            .map_err(|error| io::Error::new(error.kind(), format!("current directory: {error}")))?
            .join(root);
    }
    // Lexical only ("." and "./src" leave no "/./" in links or Git arguments): symlinks and ".."
    // keep the location the user named.
    root = root.components().collect();
    fs::metadata(&root).map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", root.display())))?;
    if history && (processes || mermaid) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "--history cannot be combined with --processes or --mermaid"));
    }
    if mermaid {
        print_mermaid(&root, requested_depth.unwrap_or(3).min(8))?;
        return Ok(());
    }

    let sort = sort.unwrap_or(SortMode::Git);
    if live {
        let (rows, columns) = terminal_dimensions();
        let mut preview = Vec::new();
        if history {
            preview.push(overview_row("COMMIT HISTORY · loading…".into(), Some(columns)));
        } else if processes {
            preview.push(overview_row("PROCESSES · loading…".to_owned(), Some(columns)));
        } else {
        preview.push(overview_row(
            header(Some(columns), false, SortMode::Name),
            Some(columns),
        ));
        collect_preview(
            &root,
            rows.saturating_sub(3),
            columns,
            verbose,
            &mut preview,
            None,
            SortMode::Name,
            links,
        )?;
        }
        return run_live_loop(&root, requested_depth, verbose, links, sort, full_scan, processes, history, preview);
    }

    if history {
        let terminal = io::stdout().is_terminal();
        let (rows, columns) = if terminal { terminal_dimensions() } else { (0, 0) };
        println!("{}", render_top_line(&root, None));
        let history_rows = history::Cache::default().collect(&root, &history::Request::default(), if terminal { columns } else { usize::MAX });
        let budget = if terminal { rows.saturating_sub(2) } else { usize::MAX };
        for row in history_rows.iter().take(budget) { println!("{}", row.display); }
        if history_rows.len() > budget { println!("… {} history rows omitted · st -l --history to explore", history_rows.len() - budget); }
        return Ok(());
    }
    if processes {
        let columns = if io::stdout().is_terminal() { terminal_dimensions().1 } else { usize::MAX };
        println!("{}", render_top_line(&root, None));
        for row in processes::process_overview(&root, columns) {
            println!("{}", row.display);
        }
        return Ok(());
    }
    let mut metric_cache = MetricsCache::default();
    metric_cache.full_scan = full_scan;
    let terminal = io::stdout().is_terminal();
    // Only a terminal's size shapes plain output; looking it up for a pipe can spawn stty/tput.
    let (rows, columns) = if terminal { terminal_dimensions() } else { (0, 0) };
    let output_columns = terminal.then_some(columns);
    let fitted = output_columns.is_some() && !verbose && requested_depth.is_none() && !full_scan;
    let overview_limit = |totals: usize| if fitted { rows.saturating_sub(8 + totals) / 2 } else { usize::MAX };
    let overview = |limit: usize, cache: &mut BranchCache| worktree_overview(&root, true, output_columns, links, limit,
        0..limit.min(4), cache, Arc::new(AtomicBool::new(false)));
    // The fitted overview budget depends on the TOTALS rows, which exist whenever a snapshot does.
    let expected_totals = if fitted { rows.saturating_sub(2).min(2) } else { 2 };
    let mut branch_cache = BranchCache::default();
    // The snapshot and the worktree overview are independent: overlap their Git processes, and
    // derive worktree containers from the overview's registry instead of listing it twice.
    let (mut tree_lines, mut git) = git_join(
        || overview(overview_limit(expected_totals), &mut branch_cache),
        || git_snapshot_with(&root, true, false),
    );
    if let Some(git) = git.as_mut() {
        git.worktree_containers = registry_containers(&git.root, &branch_cache.worktree_paths);
    }
    metric_cache.begin_scan();
    let top_line = render_top_line(&root, git.as_ref());
    let mut totals = render_totals(&root, git.as_ref());
    if fitted { totals.truncate(rows.saturating_sub(2)); }
    if overview_limit(totals.len()) != overview_limit(expected_totals) && !branch_cache.worktree_paths.is_empty() {
        // A registry without a status snapshot (a bare repository) has no TOTALS rows.
        tree_lines = overview(overview_limit(totals.len()), &mut BranchCache::default());
    }
    // Without a registry the overview already explains itself; here only the status failed.
    if git.is_none() && !branch_cache.worktree_paths.is_empty() {
        if let Some(notice) = git_notice(&root) { tree_lines.insert(0, overview_row(notice, output_columns)); }
    }
    tree_lines.push(overview_row(header(output_columns, git.is_some(), sort), output_columns));
    if !fitted {
        let depth = if verbose {
            requested_depth.unwrap_or(usize::MAX)
        } else {
            requested_depth.unwrap_or(if full_scan { usize::MAX } else { 1 })
        };
        collect_tree(
            &root,
            "",
            depth,
            output_columns,
            verbose,
            &mut tree_lines,
            git.as_ref(),
            sort,
            &mut metric_cache,
            links,
        )?;
    } else {
        let available_rows = rows.saturating_sub(2 + totals.len() + tree_lines.len());
        collect_tree_budgeted(
            &root,
            "",
            available_rows,
            output_columns,
            verbose,
            &mut tree_lines,
            git.as_ref(),
            sort,
            &mut metric_cache,
            links,
        )?;
    }
    if fitted {
        let available = rows.saturating_sub(2 + totals.len());
        if tree_lines.len() > available {
            tree_lines.truncate(available);
            if let Some(last) = tree_lines.last_mut() {
                *last = overview_row("… more · st -l to explore".to_owned(), output_columns);
            }
        }
    }
    let mut rendered = String::new();
    append_clipped(&mut rendered, &top_line, output_columns.unwrap_or(usize::MAX));
    println!("{rendered}");
    for line in totals {
        rendered.clear();
        append_clipped(&mut rendered, &line, output_columns.unwrap_or(usize::MAX));
        println!("{rendered}");
    }
    let changes = git.as_ref().map(|git| &git.file_changes);
    let deltas = changes.map(|changes| visible_deltas(&tree_lines, changes));
    for (index, line) in tree_lines.iter().enumerate() {
        println!("{}", row_with_delta(line, false, deltas.as_ref().map_or(GitDelta::default(), |deltas| deltas[index]), &mut rendered));
    }
    io::Write::flush(&mut io::stdout())?;
    Ok(())
}

fn collect_preview(
    path: &Path,
    limit: usize,
    columns: usize,
    include_modified: bool,
    lines: &mut Vec<TreeLine>,
    git: Option<&GitSnapshot>,
    sort: SortMode,
    links: LinkMode,
) -> io::Result<()> {
    let mut children = entries_bounded(path, limit)?;
    let preview_sort = match sort {
        SortMode::Lines | SortMode::Disk => SortMode::Name,
        mode => mode,
    };
    sort_entries(
        &mut children,
        preview_sort,
        git,
        &mut MetricsCache::default(),
    );

    for (index, entry) in children.iter().enumerate() {
        let branch = if index + 1 == children.len() {
            "└── "
        } else {
            "├── "
        };
        lines.push(format_entry(
            entry,
            "",
            branch,
            "-",
            "-",
            Some(columns),
            include_modified,
            git,
            links,
        ));
    }
    Ok(())
}
fn collect_tree_budgeted(
    root: &Path,
    prefix: &str,
    available_rows: usize,
    columns: Option<usize>,
    include_modified: bool,
    lines: &mut Vec<TreeLine>,
    git: Option<&GitSnapshot>,
    sort: SortMode,
    metrics: &mut MetricsCache,
    links: LinkMode,
) -> io::Result<()> {
    if available_rows == 0 {
        return Ok(());
    }
    let start = lines.len();
    let base_depth = fit_depth(root, available_rows);
    let base_count = tree_row_count(root, base_depth, available_rows.saturating_add(1));
    let remaining_budget = available_rows.saturating_sub(base_count);
    let expanded = compute_budgeted_expansions(
        root,
        base_depth,
        remaining_budget,
        sort,
        git,
        metrics,
    );
    collect_tree_recursive(
        root,
        prefix,
        base_depth,
        &expanded,
        columns,
        include_modified,
        lines,
        git,
        sort,
        metrics,
        links,
        start.saturating_add(available_rows),
        true,
    )?;
    if metrics.tree_truncated && lines.len() > start {
        *lines.last_mut().unwrap() = overview_row("… more · st -l or st PATH to explore".to_owned(), columns);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::git_snapshot;
    use crate::model::{LinkMode, MetricsCache, SortMode};
    use std::path::Path;

    #[test]
    fn test_collect_tree_budgeted_does_not_overflow() {
        let root = Path::new(".");
        let mut metric_cache = MetricsCache::default();
        let git = git_snapshot(root);

        for budget in [5, 10, 15, 20, 30, 45, 60, 100, 200] {
            let mut lines = Vec::new();
            collect_tree_budgeted(
                root,
                "",
                budget,
                Some(80),
                false,
                &mut lines,
                git.as_ref(),
                SortMode::Git,
                &mut metric_cache,
                LinkMode::Osc8,
            ).unwrap();
            println!("budget: {budget} -> generated lines: {}", lines.len());
            assert!(lines.len() <= budget, "Lines {} exceeded budget {}", lines.len(), budget);
        }
    }

}
