//! Native change notification for the live scanner. macOS uses FSEvents through CoreServices;
//! other platforms have no watcher, so the scanner polls there.

use std::path::{Path, PathBuf};

/// One delivered batch: directories whose contents changed (FSEvents reports directories, not
/// files), each flagged when only a full rescan resolves it (dropped events, a moved root).
pub(crate) struct Batch {
    pub(crate) paths: Vec<(PathBuf, bool)>,
}

/// Coalescing window: one batch per burst, delivered this long after its first change.
#[cfg(target_os = "macos")]
const LATENCY_SECONDS: f64 = 0.1;

#[cfg(target_os = "macos")]
pub(crate) use native::Watcher;

/// Without a native watcher the caller polls.
#[cfg(not(target_os = "macos"))]
pub(crate) struct Watcher;

#[cfg(not(target_os = "macos"))]
impl Watcher {
    pub(crate) fn new(_paths: &[PathBuf], _notify: impl Fn(Batch) + Send + Sync + 'static) -> Option<Watcher> {
        None
    }
}

/// FSEvents only reports changes made by this machine, so a network volume must be polled.
/// A path that does not exist yet is judged by its nearest existing ancestor.
#[cfg(target_os = "macos")]
pub(crate) fn local_volume(path: &Path) -> bool {
    // Darwin sys/mount.h `struct statfs` (64-bit inode layout, the only one on arm64):
    // u32 bsize, i32 iosize, five u64 counters, fsid_t, uid_t owner, u32 type, then u32 flags.
    const FLAGS_OFFSET: usize = 64;
    const MNT_LOCAL: u32 = 0x1000;
    path.ancestors().find_map(volume_info)
        .is_some_and(|info| u32::from_ne_bytes(info[FLAGS_OFFSET..FLAGS_OFFSET + 4].try_into().unwrap()) & MNT_LOCAL != 0)
}

#[cfg(target_os = "macos")]
fn volume_info(path: &Path) -> Option<Box<[u8; 4096]>> {
    use std::os::unix::ffi::OsStrExt;
    #[repr(C, align(8))]
    struct StatFs([u8; 4096]);
    unsafe extern "C" {
        #[cfg_attr(target_arch = "x86_64", link_name = "statfs$INODE64")]
        fn statfs(path: *const std::ffi::c_char, buffer: *mut StatFs) -> i32;
    }
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buffer = Box::new(StatFs([0; 4096]));
    (unsafe { statfs(path.as_ptr(), &mut *buffer) } == 0).then(|| Box::new(buffer.0))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn local_volume(_path: &Path) -> bool {
    false
}

#[cfg(target_os = "macos")]
mod native {
    use super::{Batch, LATENCY_SECONDS};
    use std::{
        ffi::{c_char, c_void, CStr, CString},
        os::unix::ffi::{OsStrExt, OsStringExt},
        path::PathBuf,
        ptr,
    };

    type CfRef = *const c_void;
    type Callback = extern "C" fn(CfRef, *mut c_void, usize, *mut c_void, *const u32, *const u64);

    #[repr(C)]
    struct StreamContext {
        version: isize,
        info: *mut c_void,
        retain: *const c_void,
        release: *const c_void,
        describe: *const c_void,
    }

    #[repr(C)]
    struct ArrayCallBacks {
        version: isize,
        retain: *const c_void,
        release: *const c_void,
        describe: *const c_void,
        equal: *const c_void,
    }

    // libdispatch is part of libSystem, like the dynamic loader.
    unsafe extern "C" {
        fn dispatch_queue_create(label: *const c_char, attributes: *const c_void) -> *mut c_void;
        fn dispatch_sync_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
        fn dispatch_release(object: *mut c_void);
        fn dlopen(path: *const c_char, mode: i32) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    /// CoreServices and CoreFoundation, loaded on the first live watcher rather than linked:
    /// linking them makes dyld load the frameworks for every plain `status` run too.
    struct Api {
        create: unsafe extern "C" fn(CfRef, Callback, *const StreamContext, CfRef, u64, f64, u32) -> CfRef,
        set_queue: unsafe extern "C" fn(CfRef, *mut c_void),
        start: unsafe extern "C" fn(CfRef) -> u8,
        stop: unsafe extern "C" fn(CfRef),
        invalidate: unsafe extern "C" fn(CfRef),
        release: unsafe extern "C" fn(CfRef),
        array: unsafe extern "C" fn(CfRef, *const CfRef, isize, *const ArrayCallBacks) -> CfRef,
        string: unsafe extern "C" fn(CfRef, *const c_char) -> CfRef,
        cf_release: unsafe extern "C" fn(CfRef),
        callbacks: *const ArrayCallBacks,
    }

    // Function and constant addresses inside system frameworks that are never unloaded.
    unsafe impl Send for Api {}
    unsafe impl Sync for Api {}

    fn api() -> Option<&'static Api> {
        static API: std::sync::OnceLock<Option<Api>> = std::sync::OnceLock::new();
        API.get_or_init(|| unsafe {
            const RTLD_NOW: i32 = 2;
            let services = dlopen(c"/System/Library/Frameworks/CoreServices.framework/CoreServices".as_ptr(), RTLD_NOW);
            let foundation = dlopen(c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation".as_ptr(), RTLD_NOW);
            if services.is_null() || foundation.is_null() { return None; }
            let find = |handle, name: &std::ffi::CStr| { let symbol = dlsym(handle, name.as_ptr()); (!symbol.is_null()).then_some(symbol) };
            Some(Api {
                create: std::mem::transmute(find(services, c"FSEventStreamCreate")?),
                set_queue: std::mem::transmute(find(services, c"FSEventStreamSetDispatchQueue")?),
                start: std::mem::transmute(find(services, c"FSEventStreamStart")?),
                stop: std::mem::transmute(find(services, c"FSEventStreamStop")?),
                invalidate: std::mem::transmute(find(services, c"FSEventStreamInvalidate")?),
                release: std::mem::transmute(find(services, c"FSEventStreamRelease")?),
                array: std::mem::transmute(find(foundation, c"CFArrayCreate")?),
                string: std::mem::transmute(find(foundation, c"CFStringCreateWithFileSystemRepresentation")?),
                cf_release: std::mem::transmute(find(foundation, c"CFRelease")?),
                callbacks: find(foundation, c"kCFTypeArrayCallBacks")?.cast(),
            })
        }).as_ref()
    }

    // WatchRoot reports the watched path itself being moved, deleted or recreated.
    const CREATE_FLAGS: u32 = 0x04;
    // UserDropped, KernelDropped, EventIdsWrapped, RootChanged, Mount, Unmount: the reported
    // paths no longer describe what changed. MustScanSubDirs (0x01) keeps a meaningful path,
    // whose subtree the caller treats like any other changed directory.
    const RESCAN_FLAGS: u32 = 0x02 | 0x04 | 0x08 | 0x20 | 0x40 | 0x80;
    const SINCE_NOW: u64 = u64::MAX;

    type Notify = Box<dyn Fn(Batch) + Send + Sync>;

    /// A running FSEvents stream; dropping it stops delivery before the callback is freed.
    pub(crate) struct Watcher {
        api: &'static Api,
        stream: CfRef,
        queue: *mut c_void,
        notify: *mut Notify,
    }

    // The stream and queue are only touched again in `drop`, which FSEvents permits from any thread.
    unsafe impl Send for Watcher {}

    extern "C" fn deliver(_stream: CfRef, info: *mut c_void, count: usize, paths: *mut c_void, flags: *const u32, _ids: *const u64) {
        let notify = unsafe { &*(info as *const Notify) };
        let paths = unsafe { std::slice::from_raw_parts(paths as *const *const c_char, count) };
        let flags = unsafe { std::slice::from_raw_parts(flags, count) };
        let mut batch = Batch { paths: Vec::with_capacity(count) };
        for (&path, &flag) in paths.iter().zip(flags) {
            let bytes = unsafe { CStr::from_ptr(path) }.to_bytes().to_vec();
            batch.paths.push((PathBuf::from(std::ffi::OsString::from_vec(bytes)), flag & RESCAN_FLAGS != 0));
        }
        notify(batch);
    }

    extern "C" fn drained(_context: *mut c_void) {}

    impl Watcher {
        pub(crate) fn new(paths: &[PathBuf], notify: impl Fn(Batch) + Send + Sync + 'static) -> Option<Watcher> {
            let api = api()?;
            let strings: Vec<CfRef> = paths.iter().filter_map(|path| {
                let path = CString::new(path.as_os_str().as_bytes()).ok()?;
                let string = unsafe { (api.string)(ptr::null(), path.as_ptr()) };
                (!string.is_null()).then_some(string)
            }).collect();
            if strings.is_empty() || strings.len() != paths.len() {
                for string in strings { unsafe { (api.cf_release)(string) }; }
                return None;
            }
            let array = unsafe { (api.array)(ptr::null(), strings.as_ptr(), strings.len() as isize, api.callbacks) };
            for string in strings { unsafe { (api.cf_release)(string) }; }
            if array.is_null() { return None; }
            let notify: *mut Notify = Box::into_raw(Box::new(Box::new(notify)));
            let context = StreamContext { version: 0, info: notify.cast(), retain: ptr::null(), release: ptr::null(), describe: ptr::null() };
            let stream = unsafe { (api.create)(ptr::null(), deliver, &context, array, SINCE_NOW, LATENCY_SECONDS, CREATE_FLAGS) };
            unsafe { (api.cf_release)(array) };
            if stream.is_null() {
                drop(unsafe { Box::from_raw(notify) });
                return None;
            }
            let queue = unsafe { dispatch_queue_create(c"status.watch".as_ptr(), ptr::null()) };
            unsafe { (api.set_queue)(stream, queue) };
            if unsafe { (api.start)(stream) } == 0 {
                unsafe {
                    (api.invalidate)(stream);
                    (api.release)(stream);
                    dispatch_release(queue);
                    drop(Box::from_raw(notify));
                }
                return None;
            }
            Some(Watcher { api, stream, queue, notify })
        }
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            unsafe {
                (self.api.stop)(self.stream);
                (self.api.invalidate)(self.stream);
                // A callback already queued finishes before its closure is freed.
                dispatch_sync_f(self.queue, ptr::null_mut(), drained);
                (self.api.release)(self.stream);
                dispatch_release(self.queue);
                drop(Box::from_raw(self.notify));
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::{fs, sync::mpsc, time::{Duration, Instant}};

    fn wait_for(batches: &mpsc::Receiver<Batch>, what: &str, found: impl Fn(&Batch) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            if batches.recv_timeout(left).is_ok_and(|batch| found(&batch)) { return; }
        }
        panic!("FSEvents did not report {what} within 5 s");
    }

    #[test]
    fn watcher_reports_changed_directories_and_root_changes() {
        // /tmp rather than $TMPDIR: command sandboxes hide FSEvents for paths outside their allow list.
        let base = fs::canonicalize("/tmp").unwrap().join(format!("status-watch-{}", std::process::id()));
        let root = base.join("root");
        let absent = base.join("absent");
        fs::create_dir_all(root.join("sub")).unwrap();
        assert!(local_volume(&root) && local_volume(&root.join("not/yet")), "the temporary directory is on a local volume");
        // The type name follows flags and subtype: proves the flags offset matches this SDK.
        assert_eq!(&volume_info(Path::new("/")).unwrap()[72..77], b"apfs\0");
        let (sender, batches) = mpsc::channel();
        let watcher = Watcher::new(&[root.clone(), absent.clone()], move |batch| { let _ = sender.send(batch); })
            .expect("FSEvents stream starts, including for a path that does not exist yet");
        fs::write(root.join("sub/file.txt"), "x\n").unwrap();
        wait_for(&batches, "a changed subdirectory", |batch| batch.paths.iter().any(|(path, _)| path == &root.join("sub")));
        fs::create_dir(&absent).unwrap();
        fs::write(absent.join("file.txt"), "x\n").unwrap();
        wait_for(&batches, "a path created after the stream started", |batch| batch.paths.iter().any(|(path, _)| path.starts_with(&absent)));
        fs::rename(&root, base.join("moved")).unwrap();
        wait_for(&batches, "the root moving away", |batch| batch.paths.iter().any(|(path, rescan)| *rescan && path == &root));
        // A root moved back is not itself reported, but the stream follows the path again.
        fs::rename(base.join("moved"), &root).unwrap();
        fs::write(root.join("sub/again.txt"), "x\n").unwrap();
        wait_for(&batches, "a change in the returned root", |batch| batch.paths.iter().any(|(path, _)| path == &root.join("sub")));
        drop(watcher);
        fs::remove_dir_all(base).unwrap();
    }
}
