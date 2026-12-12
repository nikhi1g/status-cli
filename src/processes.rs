//! Read-only process attribution by working directory and parentage, independent of agents.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use crate::branches::parse_worktrees;
use crate::git_process::{git_cancelled, git_command, worktree_registry};
use crate::model::{overview_row, TreeLine};

#[derive(Default)]
struct Process {
    pid: u32,
    parent: u32,
    cpu: f64,
    rss_kib: u64,
    elapsed: String,
    executable: String,
    cwd: Option<PathBuf>,
    started: u64,
    foreground_job: bool,
}

#[cfg(any(target_os = "macos", test))]
fn field<'a>(text: &mut &'a str) -> Option<&'a str> {
    *text = text.trim_start();
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    let value = &text[..end];
    *text = &text[end..];
    Some(value)
}

#[cfg(any(target_os = "macos", test))]
fn parse_process(mut text: &str) -> Option<Process> {
    let pid = field(&mut text)?.parse().ok()?;
    let parent = field(&mut text)?.parse().ok()?;
    let cpu: f64 = field(&mut text)?.parse().ok()?;
    let rss_kib = field(&mut text)?.parse().ok()?;
    let elapsed = field(&mut text)?.to_owned();
    if !cpu.is_finite() || cpu < 0.0 || text.trim().is_empty() {
        return None;
    }
    let executable = Path::new(text.trim())
        .file_name()?
        .to_string_lossy()
        .into_owned();
    Some(Process {
        pid,
        parent,
        cpu,
        rss_kib,
        elapsed,
        executable,
        cwd: None,
        ..Process::default()
    })
}

// Directory ancestry, not substring matching: /repo-other must never belong to /repo.
// Direct cwd ownership wins over inherited ownership when a child enters another worktree.
fn attribute(processes: &[Process], roots: &[PathBuf], monitor: u32) -> Vec<Option<usize>> {
    let roots: HashMap<&Path, usize> = roots.iter().enumerate()
        .map(|(index, path)| (path.as_path(), index)).collect();
    let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
    for (index, process) in processes.iter().enumerate() {
        children.entry(process.parent).or_default().push(index);
    }
    let mut excluded = HashSet::from([monitor]);
    let mut pending = VecDeque::from([monitor]);
    while let Some(pid) = pending.pop_front() {
        if let Some(indices) = children.get(&pid) {
            for &index in indices {
                let child = processes[index].pid;
                if excluded.insert(child) {
                    pending.push_back(child);
                }
            }
        }
    }
    let mut owners: Vec<Option<usize>> = processes
        .iter()
        .map(|process| {
            if excluded.contains(&process.pid) {
                return None;
            }
            let cwd = process.cwd.as_ref()?;
            cwd.ancestors().find_map(|path| roots.get(path).copied())
        })
        .collect();
    let mut pending: VecDeque<usize> = owners
        .iter()
        .enumerate()
        .filter_map(|(index, owner)| owner.map(|_| index))
        .collect();
    while let Some(index) = pending.pop_front() {
        if let Some(indices) = children.get(&processes[index].pid) {
            for &child in indices {
                if owners[child].is_none() && !excluded.contains(&processes[child].pid) {
                    owners[child] = owners[index];
                    pending.push_back(child);
                }
            }
        }
    }
    owners
}

#[derive(Default)]
struct Occupancy {
    // Only cross-worktree observations made by a live terminal job's descendants.
    // PID + birth time prevents a reused PID from inheriting a previous job's worktree.
    jobs: HashMap<(u32, u64), JobWorktree>,
    // Each live source's last (owning job, worktree). Unchanged old tools must not
    // reclaim a job that has since visited another worktree.
    visits: HashMap<(u32, u64), ((u32, u64), PathBuf)>,
}

struct JobWorktree {
    cwd: Option<PathBuf>,
    path: PathBuf,
}

impl Occupancy {
    fn observe(&mut self, processes: &[Process], roots: &[PathBuf], monitor: u32) -> HashSet<usize> {
        let owners = attribute(processes, roots, monitor);
        let indices: HashMap<_, _> = processes.iter().enumerate().map(|(i, process)| (process.pid, i)).collect();
        let root_indices: HashMap<_, _> = roots.iter().enumerate().map(|(i, path)| (path.as_path(), i)).collect();
        self.jobs.retain(|&(pid, started), job| {
            let Some(&index) = indices.get(&pid) else { return false; };
            let process = &processes[index];
            process.started == started && process.cwd == job.cwd && root_indices.contains_key(job.path.as_path())
        });
        self.visits.retain(|&(pid, started), _| {
            indices.get(&pid).is_some_and(|&index| processes[index].started == started)
        });

        // Resolve the nearest foreground job once per process. Observations attach to the
        // source's parent job, so a tool's own PTY can exit without losing the association.
        // Never propagate retained associations upward into a shared terminal ancestor.
        let mut jobs = vec![None; processes.len()];
        let mut seen = vec![false; processes.len()];
        let mut chain = Vec::new();
        for start in 0..processes.len() {
            let mut cursor = Some(start);
            while let Some(index) = cursor {
                if seen[index] { break; }
                seen[index] = true;
                chain.push(index);
                cursor = indices.get(&processes[index].parent).copied();
            }
            let mut job = cursor.and_then(|index| jobs[index]);
            while let Some(index) = chain.pop() {
                let process = &processes[index];
                if process.foreground_job && process.started != 0 { job = Some(index); }
                jobs[index] = job;
            }
        }
        let mut latest: Vec<Option<usize>> = vec![None; processes.len()];
        for (index, source) in processes.iter().enumerate() {
            let source_id = (source.pid, source.started);
            let parent_job = indices.get(&source.parent).and_then(|&parent| jobs[parent]);
            let Some((root, job)) = owners[index].zip(parent_job).filter(|&(_, job)| job != index) else {
                self.visits.remove(&source_id);
                continue;
            };
            // Inherited presence still occupies a worktree, but only an observed cwd
            // visit moves the job's association. A temporarily unreadable cwd is no move.
            let Some(cwd) = &source.cwd else { continue; };
            if !cwd.starts_with(&roots[root]) {
                self.visits.remove(&source_id);
                continue;
            }
            let process = &processes[job];
            let job_id = (process.pid, process.started);
            if self.visits.get(&source_id).is_some_and(|(old_job, path)| *old_job == job_id && *path == roots[root]) {
                continue;
            }
            self.visits.insert(source_id, (job_id, roots[root].clone()));
            // Multiple new visits in one snapshot have no observable visit ordering.
            // ponytail: newest birth time (then PID) breaks that tie; exact chdir ordering needs OS events.
            if latest[job].is_none_or(|old| (source.started, source.pid) > (processes[old].started, processes[old].pid)) {
                latest[job] = Some(index);
            }
        }
        for (job, source) in latest.into_iter().enumerate().filter_map(|(job, source)| source.map(|source| (job, source))) {
            let process = &processes[job];
            let job_id = (process.pid, process.started);
            let root = owners[source].unwrap();
            if owners[job] == Some(root) {
                self.jobs.remove(&job_id);
            } else {
                self.jobs.insert(job_id, JobWorktree { cwd: process.cwd.clone(), path: roots[root].clone() });
            }
        }
        let mut occupied: HashSet<_> = owners.into_iter().flatten().collect();
        for job in self.jobs.values() {
            occupied.extend(root_indices.get(job.path.as_path()).copied());
        }
        occupied
    }
}

/// Sleep between occupancy samples after a change, and the most it grows to while nothing changes.
const OCCUPANCY_SLEEP: Duration = Duration::from_millis(200);
const OCCUPANCY_IDLE_SLEEP: Duration = Duration::from_secs(2);

/// A sleeping native sampler, independent of the Git/filesystem worker. No subprocesses,
/// command arguments, metrics, or agent-specific probes are needed for occupancy.
pub(crate) struct OccupancyWatcher {
    roots: Mutex<Vec<PathBuf>>,
    requests: mpsc::Sender<Option<Vec<PathBuf>>>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl OccupancyWatcher {
    pub(crate) fn spawn(events: mpsc::Sender<crate::runtime::Event>) -> Arc<Self> {
        let (requests, receiver) = mpsc::channel();
        let thread = thread::Builder::new().name("status-occupancy".into()).spawn(move || {
            let mut roots: Vec<PathBuf> = Vec::new();
            let mut canonical = Vec::new();
            let mut previous = HashSet::new();
            let mut occupancy = Occupancy::default();
            let mut delay = OCCUPANCY_SLEEP;
            loop {
                let request = if roots.is_empty() { receiver.recv().map_err(mpsc::RecvTimeoutError::from) }
                    else { receiver.recv_timeout(delay) };
                let mut changed = false;
                match request {
                    Ok(Some(next)) => {
                        roots = next;
                        canonical = roots.iter().map(|path| fs::canonicalize(path).unwrap_or_else(|_| path.clone())).collect();
                        changed = true;
                    }
                    Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let started = Instant::now();
                let occupied = if roots.is_empty() {
                    occupancy = Occupancy::default();
                    HashSet::new()
                } else {
                    let Some(processes) = native_processes() else { continue; };
                    let owners = occupancy.observe(&processes, &canonical, std::process::id());
                    owners.into_iter().map(|index| roots[index].clone()).collect()
                };
                // Bound the sampling duty cycle even on unusually large process tables.
                let floor = OCCUPANCY_SLEEP.max(started.elapsed().saturating_mul(49));
                changed |= occupied != previous;
                // ponytail: an unchanged result doubles the sleep up to OCCUPANCY_IDLE_SLEEP, so a
                // new occupant of a quiet registry can take that long to show. Any change resets it.
                delay = if changed { floor } else { delay.saturating_mul(2).clamp(floor, OCCUPANCY_IDLE_SLEEP.max(floor)) };
                if occupied != previous {
                    previous = occupied.clone();
                    if events.send(crate::runtime::Event::Occupancy(occupied)).is_err() { return; }
                }
            }
        }).expect("spawn the occupancy thread");
        Arc::new(Self { roots: Mutex::new(Vec::new()), requests, thread: Mutex::new(Some(thread)) })
    }

    pub(crate) fn request(&self, roots: &[PathBuf]) {
        let mut previous = self.roots.lock().unwrap_or_else(|error| error.into_inner());
        if *previous != roots {
            *previous = roots.to_vec();
            let _ = self.requests.send(Some(roots.to_vec()));
        }
    }

    pub(crate) fn finish(&self) {
        let _ = self.requests.send(None);
        if let Some(thread) = self.thread.lock().unwrap_or_else(|error| error.into_inner()).take() {
            let _ = thread.join();
        }
    }
}

#[cfg(target_os = "macos")]
fn native_processes() -> Option<Vec<Process>> {
    use std::ffi::c_void;
    // Darwin sys/proc_info.h: proc_bsdinfo (PROC_PIDTBSDINFO), including job control
    // and birth time. Read executable metadata only; never inspect command arguments.
    #[repr(C)]
    struct BsdInfo {
        flags: u32, status: u32, exit_status: u32, pid: u32, parent: u32,
        ids: [u32; 7], command: [u8; 16], name: [u8; 32],
        files: u32, group: u32, jobs: u32, tty: u32, foreground: u32, nice: i32,
        started_seconds: u64, started_micros: u64,
    }
    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_listallpids(buffer: *mut c_void, size: i32) -> i32;
        fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, size: i32) -> i32;
    }
    let count = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 { return None; }
    let mut pids = vec![0_i32; count as usize + 128];
    loop {
        let bytes = i32::try_from(pids.len().checked_mul(std::mem::size_of::<i32>())?).ok()?;
        let count = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        if count <= 0 { return None; }
        if (count as usize) < pids.len() { pids.truncate(count as usize); break; }
        pids.resize(pids.len().checked_mul(2)?, 0);
    }
    let mut processes = Vec::with_capacity(pids.len());
    for pid in pids {
        if pid <= 0 { continue; }
        let mut info = std::mem::MaybeUninit::<BsdInfo>::zeroed();
        let size = std::mem::size_of::<BsdInfo>() as i32;
        if unsafe { proc_pidinfo(pid, 3, 0, info.as_mut_ptr().cast(), size) } != size { continue; }
        let info = unsafe { info.assume_init() };
        // SZOMB and PROC_FLAG_INEXIT: exited processes cannot occupy a checkout.
        if info.status == 5 || info.flags & 4 != 0 { continue; }
        processes.push(Process { pid: info.pid, parent: info.parent,
            started: info.started_seconds.saturating_mul(1_000_000).saturating_add(info.started_micros),
            foreground_job: info.tty != u32::MAX && info.pid == info.group && info.group == info.foreground,
            cwd: process_cwd(info.pid), ..Process::default() });
    }
    Some(processes)
}

#[cfg(target_os = "linux")]
fn native_processes() -> Option<Vec<Process>> {
    linux_processes(|_, _| Some(()))
}

/// Every readable live process; `detail` adds to one from the same `/proc/PID/stat` text.
#[cfg(target_os = "linux")]
fn linux_processes(detail: impl Fn(&mut Process, &[u8]) -> Option<()>) -> Option<Vec<Process>> {
    let mut processes = Vec::new();
    for entry in fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else { continue; };
        let Ok(stat) = fs::read(entry.path().join("stat")) else { continue; };
        let Some((parent, started, foreground_job)) = linux_job_info(pid, &stat) else { continue; };
        let mut process = Process { pid, parent, started, foreground_job, cwd: process_cwd(pid), ..Process::default() };
        if detail(&mut process, &stat).is_some() { processes.push(process); }
    }
    Some(processes)
}

#[cfg(any(target_os = "linux", test))]
fn linux_job_info(pid: u32, stat: &[u8]) -> Option<(u32, u64, bool)> {
    // The kernel cuts comm at 15 bytes, possibly inside a multibyte character.
    let stat = String::from_utf8_lossy(stat);
    // comm is parenthesized and may itself contain spaces or closing parentheses.
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    if matches!(fields.next(), None | Some("Z" | "X" | "x")) { return None; }
    let parent = fields.next()?.parse().ok()?;
    let group: u32 = fields.next()?.parse().ok()?;
    let tty: i32 = fields.nth(1)?.parse().ok()?;
    let foreground: i32 = fields.next()?.parse().ok()?;
    let started = fields.nth(13)?.parse().ok()?;
    Some((parent, started, tty != 0 && group == pid && u32::try_from(foreground).ok() == Some(group)))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn native_processes() -> Option<Vec<Process>> { None }

/// Units of `/proc/PID/stat`, and the clock its start times count from.
#[cfg(any(target_os = "linux", test))]
struct LinuxClock {
    since_boot: f64,
    ticks_per_second: f64,
    page_size: u64,
}

/// CPU time over lifetime in percent (what `ps` reports), resident KiB and `ps`-style elapsed time.
#[cfg(any(target_os = "linux", test))]
fn linux_usage(stat: &[u8], clock: &LinuxClock) -> Option<(f64, u64, String)> {
    let stat = String::from_utf8_lossy(stat);
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    let user: u64 = fields.nth(11)?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    let started: u64 = fields.nth(6)?.parse().ok()?;
    let pages: u64 = fields.nth(1)?.parse().ok()?;
    let lifetime = (clock.since_boot - started as f64 / clock.ticks_per_second).max(0.0);
    // A process younger than one tick has no meaningful average yet.
    let cpu = if lifetime * clock.ticks_per_second < 1.0 { 0.0 }
        else { (user + system) as f64 / clock.ticks_per_second / lifetime * 100.0 };
    let seconds = lifetime as u64;
    let (days, hours, minutes, seconds) = (seconds / 86_400, seconds / 3_600 % 24, seconds / 60 % 60, seconds % 60);
    let elapsed = match (days, hours) {
        (0, 0) => format!("{minutes:02}:{seconds:02}"),
        (0, _) => format!("{hours:02}:{minutes:02}:{seconds:02}"),
        _ => format!("{days}-{hours:02}:{minutes:02}:{seconds:02}"),
    };
    Some((cpu, pages.saturating_mul(clock.page_size) / 1024, elapsed))
}

/// The basename of `/proc/PID/exe`, or comm for kernel threads, processes of other users and
/// multi-call binaries, whose own name does not say which applet runs.
#[cfg(any(target_os = "linux", test))]
fn linux_executable(exe: Option<PathBuf>, stat: &[u8]) -> Option<String> {
    if let Some(name) = exe.as_deref().and_then(Path::file_name) {
        let name = name.to_string_lossy();
        // The kernel marks a binary replaced while it runs, as every package upgrade does.
        let name = name.strip_suffix(" (deleted)").unwrap_or(&name);
        if !matches!(name, "busybox" | "toybox" | "coreutils") { return Some(name.to_owned()); }
    }
    let stat = String::from_utf8_lossy(stat);
    Some(stat[stat.find('(')? + 1..stat.rfind(')')?].to_owned())
}

/// Process statistics for the resource view. Minimal Linux images lack `ps` or ship one without
/// `%cpu`, so `/proc` is read directly; macOS always has `/bin/ps`.
#[cfg(target_os = "linux")]
fn process_statistics() -> Option<Vec<Process>> {
    use std::ffi::{c_int, c_long};
    #[repr(C)]
    struct TimeSpec { seconds: c_long, nanos: c_long }
    unsafe extern "C" {
        fn sysconf(name: c_int) -> c_long;
        fn clock_gettime(clock: c_int, time: *mut TimeSpec) -> c_int;
    }
    // CLOCK_BOOTTIME, the clock of `/proc/PID/stat` start times. Containers may hide
    // `/proc/uptime` or replace it with their own uptime.
    let mut now = TimeSpec { seconds: 0, nanos: 0 };
    if unsafe { clock_gettime(7, &mut now) } != 0 { return None; }
    // _SC_CLK_TCK and _SC_PAGESIZE, the same numbers in glibc and musl.
    let (ticks, page_size) = unsafe { (sysconf(2), sysconf(30)) };
    if ticks <= 0 || page_size <= 0 { return None; }
    let clock = LinuxClock {
        since_boot: now.seconds as f64 + now.nanos as f64 / 1e9,
        ticks_per_second: ticks as f64,
        page_size: page_size as u64,
    };
    linux_processes(|process, stat| {
        (process.cpu, process.rss_kib, process.elapsed) = linux_usage(stat, &clock)?;
        process.executable = linux_executable(fs::read_link(format!("/proc/{}/exe", process.pid)).ok(), stat)?;
        Some(())
    })
}

#[cfg(target_os = "macos")]
fn process_statistics() -> Option<Vec<Process>> {
    use std::process::{Command, Stdio};
    let mut command = Command::new("ps");
    command
        .args(["-axo", "pid=,ppid=,%cpu=,rss=,etime=,comm="])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let raw = crate::git_process::capture_command(command)?;
    let mut processes = Vec::new();
    for line in String::from_utf8_lossy(&raw).lines() {
        if git_cancelled() { break; }
        if let Some(mut process) = parse_process(line) {
            process.cwd = process_cwd(process.pid);
            processes.push(process);
        }
    }
    Some(processes)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_statistics() -> Option<Vec<Process>> { None }

pub(crate) fn process_overview(root: &Path, columns: usize) -> Vec<TreeLine> {
    overview_of(root, columns, process_statistics)
}

fn overview_of(root: &Path, columns: usize, statistics: fn() -> Option<Vec<Process>>) -> Vec<TreeLine> {
    let row = |text: String| overview_row(text, Some(columns));
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        return vec![row(
            "PROCESSES · working-directory attribution unavailable on this platform".to_owned(),
        )];
    }
    let probe = if root.is_file() {
        root.parent().unwrap_or(root)
    } else {
        root
    };
    let canonical = fs::canonicalize(probe).unwrap_or_else(|_| probe.to_path_buf());
    let registry = worktree_registry(|args| git_command(probe, args));
    let mut roots: Vec<PathBuf> = registry
        .as_deref()
        .map(parse_worktrees)
        .unwrap_or_default()
        .into_iter()
        .map(|record| fs::canonicalize(&record.path).unwrap_or(record.path))
        .collect();
    if !roots.iter().any(|path| canonical.starts_with(path)) {
        roots.push(canonical);
    }
    roots.sort();
    roots.dedup();

    let notice = || registry.is_none().then(|| crate::git::registry_notice(probe)).flatten().map(row);
    let Some(processes) = statistics() else {
        let mut rows = vec![row("PROCESSES · process snapshot unavailable".to_owned())];
        rows.extend(notice());
        return rows;
    };
    if git_cancelled() {
        return Vec::new();
    }
    let unreadable = processes.iter().filter(|process| process.cwd.is_none()).count();
    let owners = attribute(&processes, &roots, std::process::id());
    let mut selected: Vec<_> = processes
        .iter()
        .zip(owners)
        .filter_map(|(process, owner)| owner.map(|owner| (process, owner)))
        .collect();
    selected.sort_by(|(a, _), (b, _)| {
        b.cpu
            .total_cmp(&a.cpu)
            .then_with(|| b.rss_kib.cmp(&a.rss_kib))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    // An empty float sum is -0.0, which would print its sign.
    let cpu = 0.0 + selected.iter().map(|(process, _)| process.cpu).sum::<f64>();
    let rss: u64 = selected.iter().map(|(process, _)| process.rss_kib).sum();
    let mut rows = vec![row(format!(
        "PROCESSES · {} · CPU {cpu:.1}% · RSS {:.1} MiB · r returns to files",
        selected.len(),
        rss as f64 / 1024.0
    ))];
    rows.push(row(format!(
        "{:>7} {:>7} {:>10} {:>12}  EXECUTABLE · WORKTREE",
        "PID", "CPU%", "RSS MiB", "ELAPSED"
    )));
    for (process, owner) in selected {
        let prefix = format!(
            "{:>7} {:>7.1} {:>10.1} {:>12}  {} · ",
            process.pid,
            process.cpu,
            process.rss_kib as f64 / 1024.0,
            process.elapsed,
            process.executable.escape_debug()
        );
        let mut rendered = row(format!(
            "{prefix}{}",
            roots[owner].to_string_lossy().escape_debug()
        ));
        if rendered.full.is_some() {
            let label = roots[owner]
                .file_name()
                .unwrap_or(roots[owner].as_os_str())
                .to_string_lossy();
            rendered.display =
                row(format!("{prefix}[{}] {}", owner + 1, label.escape_debug())).display;
        }
        rows.push(rendered);
    }
    if rows.len() == 2 {
        rows.push(row("No attributable processes observed".to_owned()));
    }
    rows.extend(notice());
    rows.push(row(format!("cwd + descendants · OS CPU average · shared RSS may count twice · {unreadable} cwd unavailable")));
    rows
}

#[cfg(target_os = "linux")]
fn process_cwd(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/cwd")).ok().and_then(linux_cwd)
}

/// The kernel appends " (deleted)" to the link of a removed directory, which would otherwise
/// read as a sibling still inside the enclosing checkout. A real directory so named exists.
#[cfg(any(target_os = "linux", test))]
fn linux_cwd(link: PathBuf) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    (!link.as_os_str().as_bytes().ends_with(b" (deleted)") || link.exists()).then_some(link)
}

#[cfg(target_os = "macos")]
fn process_cwd(pid: u32) -> Option<PathBuf> {
    use std::ffi::{c_void, OsStr};
    use std::os::unix::ffi::OsStrExt;

    // Darwin sys/proc_info.h: vinfo_stat, vnode_info_path, proc_vnodepathinfo.
    // Keep C field alignment rather than relying on byte offsets into an opaque buffer.
    #[repr(C)]
    struct VinfoStat {
        dev: u32,
        mode: u16,
        nlink: u16,
        ino: u64,
        uid: u32,
        gid: u32,
        times: [i64; 8],
        size: i64,
        blocks: i64,
        block_size: i32,
        flags: u32,
        generation: u32,
        rdev: u32,
        spare: [i64; 2],
    }
    #[repr(C)]
    struct VnodePath {
        stat: VinfoStat,
        kind: i32,
        pad: i32,
        fsid: [i32; 2],
        path: [u8; 1024],
    }
    #[repr(C)]
    struct VnodePaths {
        cwd: VnodePath,
        root: VnodePath,
    }
    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, size: i32) -> i32;
    }
    let mut info = std::mem::MaybeUninit::<VnodePaths>::zeroed();
    let size = std::mem::size_of::<VnodePaths>() as i32;
    let result = unsafe { proc_pidinfo(pid as i32, 9, 0, info.as_mut_ptr().cast(), size) };
    if result != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    let end = info.cwd.path.iter().position(|byte| *byte == 0)?;
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(OsStr::from_bytes(&info.cwd.path[..end])))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_cwd(_: u32) -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: u32, parent: u32, cwd: Option<&str>) -> Process {
        Process {
            pid,
            parent,
            cpu: 0.0,
            rss_kib: 0,
            elapsed: String::new(),
            executable: String::new(),
            cwd: cwd.map(PathBuf::from),
            ..Process::default()
        }
    }

    #[test]
    fn attribution_respects_boundaries_worktrees_and_monitor_exclusion() {
        let roots = vec![PathBuf::from("/repo"), PathBuf::from("/external/worker")];
        let processes = vec![
            process(10, 1, Some("/repo/src")),
            process(11, 10, Some("/tmp")),
            process(12, 11, None),
            process(20, 1, Some("/repo-other")),
            process(21, 10, Some("/external/worker/src")),
            process(22, 21, None),
            process(30, 10, Some("/repo")),
            process(31, 30, Some("/repo")),
        ];
        assert_eq!(
            attribute(&processes, &roots, 30),
            vec![
                Some(0),
                Some(0),
                Some(0),
                None,
                Some(1),
                Some(1),
                None,
                None
            ]
        );
    }

    #[test]
    fn occupancy_uses_deepest_worktree_and_retains_idle_descendants() {
        let roots = vec!["/repo".into(), "/repo/worktrees/a".into(), "/external/b".into()];
        let processes = vec![
            process(10, 1, Some("/repo/worktrees/a/src")),
            process(11, 10, None),
            process(12, 10, Some("/external/b")),
            process(13, 12, Some("/tmp")),
            process(14, 1, Some("/repo-other")),
            process(20, 1, Some("/repo")),
            process(21, 20, Some("/external/b")),
            process(22, 21, Some("/repo/worktrees/a")),
        ];
        assert_eq!(attribute(&processes, &roots, 20),
            vec![Some(1), Some(1), Some(2), Some(2), None, None, None, None]);
        assert_eq!(attribute(&[process(10, 1, Some("/external/b"))], &roots, 20), vec![Some(2)]);
        assert!(attribute(&[], &roots, 20).is_empty());
    }

    fn terminal_job(pid: u32, parent: u32, cwd: &str) -> Process {
        Process { started: 1000 + u64::from(pid), foreground_job: true, ..process(pid, parent, Some(cwd)) }
    }

    #[test]
    fn occupancy_moves_with_tool_visits_and_retains_only_the_latest_through_idle() {
        let roots = vec!["/repo".into(), "/a".into(), "/b".into()];
        let mut occupancy = Occupancy::default();
        let idle = [terminal_job(10, 1, "/repo")];
        for (pid, path, root) in [(20, "/a", 1), (21, "/b", 2), (22, "/a", 1), (23, "/repo", 0)] {
            let snapshot = [terminal_job(10, 1, "/repo"), process(pid, 10, Some(path))];
            let expected = HashSet::from([0, root]);
            assert_eq!(occupancy.observe(&snapshot, &roots, 99), expected);
            for _ in 0..3 {
                assert_eq!(occupancy.observe(&idle, &roots, 99), expected,
                    "read/idle gaps must retain only the job's latest worktree");
            }
        }
    }

    #[test]
    fn concurrent_tools_keep_direct_occupancy_without_reclaiming_the_job_association() {
        let roots = vec!["/repo".into(), "/a".into(), "/b".into()];
        for reverse in [false, true] {
            let mut occupancy = Occupancy::default();
            // Native birth time, not PID or process enumeration order, breaks ties within a snapshot.
            let old = || Process { started: 2000, ..process(40, 10, Some("/a")) };
            let new = || Process { started: 3000, ..process(20, 10, Some("/b")) };
            let mut snapshot = vec![terminal_job(10, 1, "/repo"), old(), new()];
            if reverse { snapshot.reverse(); }
            assert_eq!(occupancy.observe(&snapshot, &roots, 99), HashSet::from([0, 1, 2]));
            snapshot.reverse();
            assert_eq!(occupancy.observe(&snapshot, &roots, 99), HashSet::from([0, 1, 2]));
            // The newer tool exits first; the older tool must not steal its retained association.
            let remaining = [terminal_job(10, 1, "/repo"), old()];
            assert_eq!(occupancy.observe(&remaining, &roots, 99), HashSet::from([0, 1, 2]));
            let reordered = vec!["/b".into(), "/repo".into(), "/a".into()];
            assert_eq!(occupancy.observe(&remaining, &reordered, 99), HashSet::from([0, 1, 2]));
            assert_eq!(occupancy.observe(&[terminal_job(10, 1, "/repo")], &reordered, 99),
                HashSet::from([0, 1]), "an exited old tool must leave no historical highlight");
        }
    }

    #[test]
    fn occupancy_follows_existing_tool_cwd_changes_without_releasing_other_jobs() {
        let roots = vec!["/repo".into(), "/a".into(), "/b".into()];
        let mut occupancy = Occupancy::default();
        let mut snapshot = vec![terminal_job(10, 1, "/repo"), process(20, 10, Some("/a")),
            terminal_job(11, 1, "/repo"), process(21, 11, Some("/a"))];
        assert_eq!(occupancy.observe(&snapshot, &roots, 99), HashSet::from([0, 1]));
        snapshot[1].cwd = Some("/b".into());
        assert_eq!(occupancy.observe(&snapshot, &roots, 99), HashSet::from([0, 1, 2]));
        let idle = [terminal_job(10, 1, "/repo"), terminal_job(11, 1, "/repo")];
        assert_eq!(occupancy.observe(&idle, &roots, 99), HashSet::from([0, 1, 2]));
        assert_eq!(occupancy.observe(&idle[..1], &roots, 99), HashSet::from([0, 2]));
    }

    #[test]
    fn occupancy_survives_tool_exit_but_expires_with_its_terminal_job() {
        let roots = vec!["/repo".into(), "/repo/worktrees/a".into(), "/external/b".into()];
        let mut occupancy = Occupancy::default();
        // Tool processes may have their own PTY/group and appear before their ancestors.
        let snapshot = vec![process(30, 20, Some("/repo/worktrees/a")),
            terminal_job(20, 10, "/repo/worktrees/a"), terminal_job(10, 1, "/repo")];
        assert_eq!(occupancy.observe(&snapshot, &roots, 99), HashSet::from([0, 1]));
        assert_eq!(occupancy.jobs.len(), 1, "bind to the owning terminal job, not its transient tool PTY");
        let idle = vec![terminal_job(10, 1, "/repo")];
        for _ in 0..3 {
            assert_eq!(occupancy.observe(&idle, &roots, 99), HashSet::from([0, 1]),
                "reads from absolute paths and idle gaps must not erase the observed association");
        }
        assert!(occupancy.observe(&[], &roots, 99).is_empty());
        assert!(occupancy.jobs.is_empty());
    }

    #[test]
    fn occupancy_sessions_prune_reused_pids_changed_directories_and_removed_roots() {
        let roots = vec!["/repo".into(), "/a".into(), "/b".into()];
        let snapshot = || vec![terminal_job(10, 1, "/repo"), process(20, 10, Some("/a")),
            terminal_job(11, 1, "/repo"), process(21, 11, Some("/b"))];
        let mut occupancy = Occupancy::default();
        assert_eq!(occupancy.observe(&snapshot(), &roots, 99), HashSet::from([0, 1, 2]));
        let mut reused = terminal_job(10, 1, "/repo");
        reused.started += 1;
        assert_eq!(occupancy.observe(&[reused, terminal_job(11, 1, "/repo")], &roots, 99), HashSet::from([0, 2]));
        assert_eq!(occupancy.observe(&[terminal_job(11, 1, "/elsewhere")], &roots, 99), HashSet::new());
        occupancy.observe(&snapshot(), &roots, 99);
        assert_eq!(occupancy.observe(&[terminal_job(10, 1, "/repo"), terminal_job(11, 1, "/repo")],
            &["/b".into(), "/repo".into()], 99), HashSet::from([0, 1]));
        assert_eq!(occupancy.jobs.len(), 1);
    }

    #[test]
    fn independent_terminal_jobs_do_not_promote_worktrees_into_their_shared_parent() {
        let roots = vec!["/repo".into(), "/a".into(), "/b".into()];
        let mut occupancy = Occupancy::default();
        let processes = vec![terminal_job(1, 0, "/elsewhere"), terminal_job(10, 1, "/repo"),
            terminal_job(11, 1, "/repo"), process(20, 10, Some("/a")), process(21, 11, Some("/b"))];
        occupancy.observe(&processes, &roots, 99);
        let remaining = [terminal_job(1, 0, "/elsewhere"), terminal_job(11, 1, "/repo")];
        assert_eq!(occupancy.observe(&remaining, &roots, 99), HashSet::from([0, 2]));
        assert_eq!(occupancy.jobs[&(1, 1001)].path, Path::new("/repo"));
    }

    #[test]
    fn occupancy_does_not_retain_monitor_tools_or_unowned_commands() {
        let roots = vec!["/repo".into(), "/a".into()];
        let mut occupancy = Occupancy::default();
        let snapshot = [terminal_job(10, 1, "/repo"), process(99, 10, Some("/repo")), process(20, 99, Some("/a"))];
        assert_eq!(occupancy.observe(&snapshot, &roots, 99), HashSet::from([0]));
        assert!(occupancy.jobs.is_empty());
        assert_eq!(occupancy.observe(&[process(20, 1, Some("/a"))], &roots, 99), HashSet::from([1]));
        assert!(occupancy.observe(&[], &roots, 99).is_empty());
        assert!(occupancy.jobs.is_empty());
    }

    #[test]
    fn linux_job_metadata_handles_parentheses_and_headless_processes() {
        let stat = format!("123 (command ) with spaces) S 10 123 10 34816 123{} 900", " 0".repeat(13));
        assert_eq!(linux_job_info(123, stat.as_bytes()), Some((10, 900, true)));
        assert_eq!(linux_job_info(124, stat.as_bytes()), Some((10, 900, false)));
        assert_eq!(linux_job_info(123, stat.replace("34816 123", "0 -1").as_bytes()), Some((10, 900, false)));
        assert!(linux_job_info(123, stat.replace(") S ", ") Z ").as_bytes()).is_none());
        assert!(linux_job_info(123, b"123 (truncated)").is_none());
        // "ééééééé…" cut at 15 bytes ends inside a character.
        let mut cut = b"123 (".to_vec();
        cut.extend_from_slice(&"é".repeat(8).as_bytes()[..15]);
        cut.extend_from_slice(stat[stat.rfind(')').unwrap()..].as_bytes());
        assert_eq!(linux_job_info(123, &cut), Some((10, 900, true)), "a name cut mid-character must not hide its process");
        assert_eq!(linux_executable(None, &cut).unwrap(), format!("{}\u{fffd}", "é".repeat(7)));
    }

    #[test]
    fn linux_statistics_follow_ps_units_for_any_tick_and_page_size() {
        let stat = b"4242 (task (a) run) R 4000 4242 4000 34817 4242 4194304 5120 0 3 0 750 250 11 12 20 0 4 0 100000 734003200 6400 18446744073709551615 1 1 0 0 0 0 0 4096 0 0 0 0 17 2 0 0 0 0 0";
        let clock = |since_boot, ticks_per_second, page_size| LinuxClock { since_boot, ticks_per_second, page_size };
        // 10 s of CPU (children excluded) over 20 s; 6400 pages of 4 KiB.
        assert_eq!(linux_usage(stat, &clock(1020.0, 100.0, 4096)), Some((50.0, 25_600, "00:20".to_owned())));
        // The same counters at 250 Hz with 64 KiB pages: 4 s over 1 h 1 min 1 s.
        let (cpu, rss, elapsed) = linux_usage(stat, &clock(400.0 + 3_661.0, 250.0, 65_536)).unwrap();
        assert!((cpu - 400.0 / 3_661.0).abs() < 1e-9);
        assert_eq!((rss, elapsed.as_str()), (409_600, "01:01:01"));
        assert_eq!(linux_usage(stat, &clock(1000.0 + 93_784.9, 100.0, 4096)).unwrap().2, "1-02:03:04");
        // Started this instant, or after the clock was read: no division by zero, no negative age.
        for now in [1000.0, 999.0] {
            assert_eq!(linux_usage(stat, &clock(now, 100.0, 4096)), Some((0.0, 25_600, "00:00".to_owned())));
        }
        assert!(linux_usage(b"4242 (cut) R 4000", &clock(1020.0, 100.0, 4096)).is_none());
        assert_eq!(linux_executable(None, stat).unwrap(), "task (a) run");
        assert_eq!(linux_executable(Some("/opt/Some Tool/a-name-longer-than-comm".into()), stat).unwrap(), "a-name-longer-than-comm");
        assert_eq!(linux_executable(Some("/usr/bin/node (deleted)".into()), stat).unwrap(), "node");
        for applets in ["/bin/busybox", "/bin/busybox (deleted)", "/usr/bin/toybox", "/usr/bin/coreutils"] {
            assert_eq!(linux_executable(Some(applets.into()), b"7 (sleep) S 1").unwrap(), "sleep", "{applets}");
        }
    }

    #[test]
    fn linux_removed_cwd_is_not_a_sibling_directory() {
        let real = std::env::temp_dir().join(format!("status-cwd-{} (deleted)", std::process::id()));
        fs::create_dir(&real).unwrap();
        assert_eq!(linux_cwd(real.clone()), Some(real.clone()));
        fs::remove_dir(&real).unwrap();
        assert_eq!(linux_cwd(real), None);
        assert_eq!(linux_cwd("/repo/gone".into()), Some("/repo/gone".into()));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn empty_overview_totals_are_not_negative() {
        let root = std::env::temp_dir().join(format!("status-no-processes-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let rows = process_overview(&root, 200);
        assert!(rows[0].display.contains("PROCESSES · 0 · CPU 0.0% · RSS 0.0 MiB"), "{}", rows[0].display);
        fs::remove_dir(root).unwrap();
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn an_unavailable_snapshot_does_not_hide_a_git_failure() {
        let root = std::env::temp_dir().join(format!("status-no-snapshot-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let rows = |statistics| overview_of(&root, 200, statistics).into_iter().map(|row| row.display).collect::<Vec<_>>();
        assert_eq!(rows(|| None).len(), 1, "nothing to report outside a repository");
        fs::write(root.join(".git"), "gitdir: /nonexistent\n").unwrap();
        let (missing, empty) = (rows(|| None), rows(|| Some(Vec::new())));
        assert_eq!(missing.len(), 2, "{missing:?}");
        assert!(missing[0].contains("snapshot unavailable") && missing[1].contains("unavailable"), "{missing:?}");
        assert!(empty.contains(&missing[1]), "the same notice as with a snapshot: {empty:?}");
        fs::remove_dir_all(root).unwrap();
    }

    /// The native reader end to end: our own process, with plausible values.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn statistics_include_this_process() {
        let processes = process_statistics().unwrap();
        let own = processes.iter().find(|process| process.pid == std::process::id()).unwrap();
        assert!(own.rss_kib > 100 && own.rss_kib < 64 << 20, "{} KiB", own.rss_kib);
        assert!(own.cpu.is_finite() && own.cpu >= 0.0 && own.elapsed.contains(':'));
        assert!(!own.elapsed.contains('-') && own.cwd.is_some(), "a test run lasts less than a day: {}", own.elapsed);
        let exe = std::env::current_exe().unwrap();
        assert_eq!(Some(own.executable.as_str()), exe.file_name().and_then(|name| name.to_str()));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn native_occupancy_follows_cwd_and_exit_without_monitor_children() {
        use std::{io::{BufRead, BufReader, Write}, process::{Command, Stdio}};
        struct Job(std::process::Child);
        impl Drop for Job {
            fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); }
        }
        let root = std::env::temp_dir().join(format!("status-occupancy-{}", std::process::id()));
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let roots = vec![fs::canonicalize(&root).unwrap(), fs::canonicalize(&a).unwrap(), fs::canonicalize(&b).unwrap()];
        let mut job = Job(Command::new("sh").args(["-c", "printf 'ready\\n'; while IFS= read -r next; do cd \"$next\" || exit; printf 'ready\\n'; done"])
            .current_dir(&a).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap());
        let mut output = BufReader::new(job.0.stdout.take().unwrap());
        let mut ready = String::new();
        output.read_line(&mut ready).unwrap();
        let snapshot = native_processes().unwrap();
        let child = snapshot.iter().position(|process| process.pid == job.0.id()).unwrap();
        assert_eq!(attribute(&snapshot, &roots, u32::MAX)[child], Some(1));
        assert!(attribute(&snapshot, &roots, std::process::id()).iter().all(Option::is_none));
        writeln!(job.0.stdin.as_mut().unwrap(), "{}", b.display()).unwrap();
        output.read_line(&mut ready).unwrap();
        let snapshot = native_processes().unwrap();
        let child = snapshot.iter().position(|process| process.pid == job.0.id()).unwrap();
        assert_eq!(attribute(&snapshot, &roots, u32::MAX)[child], Some(2));
        job.0.kill().unwrap();
        job.0.wait().unwrap();
        assert!(!native_processes().unwrap().iter().any(|process| process.pid == job.0.id()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn process_metrics_preserve_spaced_executable_names() {
        let process =
            parse_process(" 42 1 125.5 204800 01:23 /Applications/Some Tool/bin/task runner")
                .unwrap();
        assert_eq!(process.pid, 42);
        assert_eq!(process.cpu, 125.5);
        assert_eq!(process.rss_kib, 204800);
        assert_eq!(process.executable, "task runner");
        assert!(parse_process("42 1 NaN 0 00:00 tool").is_none());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn native_cwd_matches_current_process() {
        let actual =
            fs::canonicalize(process_cwd(std::process::id()).expect("own cwd must be readable"))
                .unwrap();
        assert_eq!(
            actual,
            fs::canonicalize(std::env::current_dir().unwrap()).unwrap()
        );
    }
}
