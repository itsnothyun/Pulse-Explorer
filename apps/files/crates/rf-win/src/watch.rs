//! Directory change notifications for one folder (not its subfolders), debounced, with no thread
//! of its own per watch.
//!
//! Every watch's directory handle is tied to ONE I/O completion port and read with overlapped
//! `ReadDirectoryChangesW`. One thread (`rf-watch-port`) waits on the port with no timeout, so it
//! wakes only when some watched folder changed. A second thread (`rf-watch-hub`) gathers each
//! watch's changes into bursts (the debounce), and two delivery threads (`rf-watch-call`) run the
//! callbacks: those may read the disk (the folder view stats the changed names), so one slow
//! network folder never holds up the others. A quiet folder costs no thread and no wake-up.
//!
//! Before this, each watch was a `notify` watcher (a thread that woke every 100 ms) plus a
//! debounce thread: a sidebar with 30 folders open kept 60 threads and 300 wake-ups a second
//! while nothing happened. The idea (one shared port, sleep until something changes, an
//! overflowed buffer means "list again") is the one Arke's file explorer uses; see
//! docs/PERF-ARKE-NOTES.md in Pulse Explorer. The code is our own.
//!
//! When the system's change buffer overflows (thousands of changes at once) the read completes
//! with no records: that is reported as `rescan` and watching goes on.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;
use windows::Win32::Foundation::{CloseHandle, ERROR_NOT_FOUND, ERROR_NOTIFY_ENUM_DIR, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE, FILE_NOTIFY_CHANGE_ATTRIBUTES,
    FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SECURITY, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    ReadDirectoryChangesW,
};
use windows::Win32::System::IO::{CancelIoEx, CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED, PostQueuedCompletionStatus};
use windows::Win32::System::Threading::INFINITE;
use windows::core::PCWSTR;

/// What changed in a watched folder during one burst.
#[derive(Debug, Default, Clone)]
pub struct Changes {
    /// Names (directly in the folder) that were added, removed, renamed from or to, or changed.
    pub names: Vec<String>,
    /// The names can't be told (the system dropped events, too many changed, the folder itself
    /// changed): list the folder again.
    pub rescan: bool,
}

/// More changed names than this in one burst: listing the folder again is cheaper.
const MAX_NAMES: usize = 256;
/// Change buffer of one watch. The kernel keeps a buffer this size for changes made while no read
/// is pending; 64 KB (about 1,500 short names) is the most a network share accepts.
const BUF_BYTES: usize = 64 * 1024;
/// What a watch hears about (the same set `notify` asked for).
const FILTER: FILE_NOTIFY_CHANGE = FILE_NOTIFY_CHANGE(
    FILE_NOTIFY_CHANGE_FILE_NAME.0
        | FILE_NOTIFY_CHANGE_DIR_NAME.0
        | FILE_NOTIFY_CHANGE_ATTRIBUTES.0
        | FILE_NOTIFY_CHANGE_SIZE.0
        | FILE_NOTIFY_CHANGE_LAST_WRITE.0
        | FILE_NOTIFY_CHANGE_CREATION.0
        | FILE_NOTIFY_CHANGE_SECURITY.0,
);
/// Completion key of the port's own wake-ups (a watch to close); watches get keys from 1 up.
const COMMAND_KEY: usize = 0;
/// Reads in a row that came back empty before a watch gives up (a deleted folder can answer
/// every read at once with nothing; a real overflow is followed by real records).
const MAX_EMPTY_IN_A_ROW: u32 = 8;
/// Threads that run the callbacks.
const CALLERS: usize = 2;

/// Keeps the watch alive; drop to stop. Dropping never waits: a burst being delivered right then
/// still arrives, none after it.
pub struct DirWatch {
    id: usize,
    alive: Arc<AtomicBool>,
}

impl Drop for DirWatch {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Some(Ok(sys)) = SYSTEM.get() {
            let _ = sys.hub.send(HubMsg::Gone(self.id));
            sys.port.close(self.id);
        }
    }
}

/// Calls `on_change` (from a background thread) once changes in `dir` pause for `debounce`, and
/// during a burst that never pauses (files renamed in the background without end) at least every
/// `debounce` × 5, so the view never falls behind for long.
pub fn watch_dir(dir: &Path, debounce: Duration, on_change: impl Fn() + Send + Sync + 'static) -> anyhow::Result<DirWatch> {
    watch_dir_changes(dir, debounce, move |_| on_change())
}

/// [`watch_dir`] telling what changed: the names, or that the folder must be listed again.
pub fn watch_dir_changes(dir: &Path, debounce: Duration, on_change: impl Fn(Changes) + Send + Sync + 'static) -> anyhow::Result<DirWatch> {
    let sys = match SYSTEM.get_or_init(System::start) {
        Ok(s) => s,
        Err(e) => anyhow::bail!("change notifications unavailable: {e}"),
    };
    // the long form, so a folder past MAX_PATH is watched too
    let wide = crate::wide::long_path(dir);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .map_err(|e| anyhow::anyhow!("cannot watch {}: {e}", dir.display()))?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    if let Err(e) = unsafe { CreateIoCompletionPort(handle, Some(sys.port.handle()), id, 0) } {
        unsafe {
            let _ = CloseHandle(handle);
        }
        anyhow::bail!("cannot watch {}: {e}", dir.display());
    }
    let alive = Arc::new(AtomicBool::new(true));
    // the hub hears of the watch before its first change can reach it (one channel, in order)
    let _ = sys.hub.send(HubMsg::Add { id, debounce, on_change: Arc::new(on_change), alive: alive.clone() });
    if let Err(e) = sys.port.start(id, handle) {
        alive.store(false, Ordering::SeqCst);
        let _ = sys.hub.send(HubMsg::Gone(id));
        anyhow::bail!("cannot watch {}: {e}", dir.display());
    }
    Ok(DirWatch { id, alive })
}

static SYSTEM: OnceLock<Result<System, String>> = OnceLock::new();
static NEXT_ID: AtomicUsize = AtomicUsize::new(COMMAND_KEY + 1);

/// The shared port and the hub's inbox (both live as long as the process).
struct System {
    port: Arc<Port>,
    hub: Sender<HubMsg>,
}

impl System {
    fn start() -> Result<System, String> {
        let raw = unsafe { CreateIoCompletionPort(HANDLE(-1isize as _), None, 0, 1) }.map_err(|e| e.to_string())?;
        let port = Arc::new(Port { raw: raw.0 as isize, reads: Mutex::new(HashMap::new()), closing: Mutex::new(Vec::new()) });
        let (hub_tx, hub_rx) = crossbeam_channel::unbounded::<HubMsg>();
        let (call_tx, call_rx) = crossbeam_channel::unbounded::<Call>();
        for i in 0..CALLERS {
            let rx = call_rx.clone();
            std::thread::Builder::new().name(format!("rf-watch-call-{i}")).spawn(move || run_caller(rx)).map_err(|e| e.to_string())?;
        }
        std::thread::Builder::new().name("rf-watch-hub".into()).spawn(move || run_hub(hub_rx, call_tx)).map_err(|e| e.to_string())?;
        let (p, tx) = (port.clone(), hub_tx.clone());
        std::thread::Builder::new().name("rf-watch-port".into()).spawn(move || p.run(tx)).map_err(|e| e.to_string())?;
        Ok(System { port, hub: hub_tx })
    }
}

// ------------------------------------------------------------------ the port

/// What one read of a watch found.
enum Found {
    Names(Vec<String>),
    Rescan,
}

/// One watch's directory handle and its pending read. Boxed, so the OVERLAPPED and the buffer
/// stay where the kernel was told they are until the read is over.
struct Read {
    overlapped: OVERLAPPED,
    /// u32s: the buffer must be DWORD-aligned.
    buf: Vec<u32>,
    dir: isize,
    /// Asked to close: the next completion (the cancelled read) frees it.
    closing: bool,
    empty_in_a_row: u32,
}

// SAFETY: the OVERLAPPED holds no pointer of ours (its event is null); the directory handle is a kernel handle,
// usable from any thread. A `Read` is only touched under the port's lock.
unsafe impl Send for Read {}

impl Read {
    fn dir(&self) -> HANDLE {
        HANDLE(self.dir as _)
    }

    fn issue(&mut self) -> windows::core::Result<()> {
        self.overlapped = OVERLAPPED::default();
        unsafe { ReadDirectoryChangesW(self.dir(), self.buf.as_mut_ptr().cast(), BUF_BYTES as u32, false, FILTER, None, Some(&mut self.overlapped), None) }
    }
}

impl Drop for Read {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.dir());
        }
    }
}

struct Port {
    raw: isize,
    reads: Mutex<HashMap<usize, Box<Read>>>,
    closing: Mutex<Vec<usize>>,
}

impl Port {
    fn handle(&self) -> HANDLE {
        HANDLE(self.raw as _)
    }

    /// Issues the first read of a new watch (on the caller's thread, so no change made after
    /// `watch_dir` returns is missed).
    fn start(&self, id: usize, dir: HANDLE) -> windows::core::Result<()> {
        let mut read = Box::new(Read { overlapped: OVERLAPPED::default(), buf: vec![0u32; BUF_BYTES / 4], dir: dir.0 as isize, closing: false, empty_in_a_row: 0 });
        // under the lock: its completion can't be looked for before it is in the table
        let mut reads = self.reads.lock();
        read.issue()?; // on failure `read` drops here and closes the handle
        reads.insert(id, read);
        Ok(())
    }

    /// Stops watch `id` (from any thread; never waits).
    fn close(&self, id: usize) {
        self.closing.lock().push(id);
        unsafe {
            let _ = PostQueuedCompletionStatus(self.handle(), 0, COMMAND_KEY, None);
        }
    }

    fn run(&self, hub: Sender<HubMsg>) {
        loop {
            let (mut bytes, mut key) = (0u32, 0usize);
            let mut ov: *mut OVERLAPPED = std::ptr::null_mut();
            let r = unsafe { GetQueuedCompletionStatus(self.handle(), &mut bytes, &mut key, &mut ov, INFINITE) };
            if ov.is_null() {
                if r.is_err() {
                    log::warn!("change notifications stopped: {r:?}");
                    return;
                }
                if key == COMMAND_KEY {
                    self.close_pending();
                }
                continue;
            }
            let mut reads = self.reads.lock();
            let Some(read) = reads.get_mut(&key) else { continue };
            if read.closing {
                reads.remove(&key);
                continue;
            }
            let (found, keep) = match r {
                Ok(()) if bytes == 0 => {
                    // the buffer overflowed: changes were lost
                    read.empty_in_a_row += 1;
                    (Found::Rescan, read.empty_in_a_row < MAX_EMPTY_IN_A_ROW)
                }
                Ok(()) => {
                    read.empty_in_a_row = 0;
                    let len = (bytes as usize).min(BUF_BYTES);
                    let raw = unsafe { std::slice::from_raw_parts(read.buf.as_ptr().cast::<u8>(), len) };
                    (parse(raw), true)
                }
                Err(e) if e.code() == ERROR_NOTIFY_ENUM_DIR.to_hresult() => (Found::Rescan, true),
                // the folder was deleted, the share went away…: one last "list again", then stop
                Err(_) => (Found::Rescan, false),
            };
            let _ = hub.send(HubMsg::Found(key, found));
            if !keep || read.issue().is_err() {
                if keep {
                    let _ = hub.send(HubMsg::Found(key, Found::Rescan));
                }
                reads.remove(&key);
            }
        }
    }

    fn close_pending(&self) {
        let ids = std::mem::take(&mut *self.closing.lock());
        let mut reads = self.reads.lock();
        for id in ids {
            let Some(read) = reads.get_mut(&id) else { continue };
            read.closing = true;
            match unsafe { CancelIoEx(read.dir(), Some(&read.overlapped)) } {
                // the cancelled read completes and is freed then
                Ok(()) => {}
                // no read in flight (or its completion is already queued, and finds no entry)
                Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => {
                    reads.remove(&id);
                }
                Err(_) => {
                    reads.remove(&id);
                }
            }
        }
    }
}

/// The names in a buffer of `FILE_NOTIFY_INFORMATION` records (`NextEntryOffset`, `Action`,
/// `FileNameLength` in bytes, the name in UTF-16). Anything odd asks for a rescan.
fn parse(raw: &[u8]) -> Found {
    let u32_at = |at: usize| raw.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let mut names = Vec::new();
    let mut at = 0usize;
    loop {
        let (Some(next), Some(len)) = (u32_at(at), u32_at(at + 8)) else { return Found::Rescan };
        let Some(bytes) = raw.get(at + 12..at + 12 + len as usize) else { return Found::Rescan };
        let wide: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        match String::from_utf16(&wide) {
            Ok(name) if !name.is_empty() && !name.contains('\\') => names.push(name),
            _ => return Found::Rescan,
        }
        if next == 0 {
            return Found::Names(names);
        }
        at += next as usize;
    }
}

// ------------------------------------------------------------------ the hub (debounce)

enum HubMsg {
    Add { id: usize, debounce: Duration, on_change: Arc<dyn Fn(Changes) + Send + Sync>, alive: Arc<AtomicBool> },
    Found(usize, Found),
    Gone(usize),
}

struct Watch {
    debounce: Duration,
    on_change: Arc<dyn Fn(Changes) + Send + Sync>,
    alive: Arc<AtomicBool>,
    /// One delivery of this watch at a time.
    turn: Arc<Mutex<()>>,
    burst: Option<Burst>,
}

struct Burst {
    changes: Changes,
    seen: HashSet<String>,
    started: Instant,
    last: Instant,
}

impl Watch {
    /// When the burst going on is due: `debounce` after its last change, and no later than
    /// `debounce` × 5 after its first.
    fn due(&self) -> Option<Instant> {
        self.burst.as_ref().map(|b| (b.last + self.debounce).min(b.started + self.debounce * 5))
    }

    fn take(&mut self, found: Found) {
        let now = Instant::now();
        let b = self.burst.get_or_insert_with(|| Burst { changes: Changes::default(), seen: HashSet::new(), started: now, last: now });
        b.last = now;
        match found {
            Found::Rescan => b.changes.rescan = true,
            Found::Names(_) if b.changes.rescan => {}
            Found::Names(names) => {
                for n in names {
                    if b.seen.insert(n.clone()) {
                        b.changes.names.push(n);
                    }
                }
                if b.changes.names.len() > MAX_NAMES {
                    b.changes.rescan = true;
                }
            }
        }
    }
}

struct Call {
    on_change: Arc<dyn Fn(Changes) + Send + Sync>,
    alive: Arc<AtomicBool>,
    turn: Arc<Mutex<()>>,
    changes: Changes,
}

fn run_hub(rx: Receiver<HubMsg>, calls: Sender<Call>) {
    let mut watches: HashMap<usize, Watch> = HashMap::new();
    loop {
        let next = watches.values().filter_map(Watch::due).min();
        let msg = match next {
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => return,
            },
            Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            },
        };
        match msg {
            Some(HubMsg::Add { id, debounce, on_change, alive }) => {
                watches.insert(id, Watch { debounce, on_change, alive, turn: Arc::new(Mutex::new(())), burst: None });
            }
            Some(HubMsg::Found(id, found)) => {
                if let Some(w) = watches.get_mut(&id) {
                    w.take(found);
                }
            }
            Some(HubMsg::Gone(id)) => {
                watches.remove(&id);
            }
            None => {}
        }
        let now = Instant::now();
        for w in watches.values_mut() {
            if w.due().is_some_and(|at| at <= now) {
                let Some(mut b) = w.burst.take() else { continue };
                if b.changes.rescan {
                    b.changes.names.clear();
                }
                let _ = calls.send(Call { on_change: w.on_change.clone(), alive: w.alive.clone(), turn: w.turn.clone(), changes: b.changes });
            }
        }
    }
}

fn run_caller(rx: Receiver<Call>) {
    while let Ok(call) = rx.recv() {
        let _turn = call.turn.lock();
        if call.alive.load(Ordering::SeqCst) {
            (call.on_change)(call.changes);
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    /// The changed names come with the report: an added, a renamed and a deleted file.
    #[test]
    fn reports_the_changed_names() {
        let dir = std::env::temp_dir().join(format!("rf-watch-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("eski.txt"), b"x").unwrap();
        std::fs::write(dir.join("silinecek.txt"), b"x").unwrap();
        let got = Arc::new(std::sync::Mutex::new(Vec::<Changes>::new()));
        let g2 = got.clone();
        let _w = watch_dir_changes(&dir, Duration::from_millis(100), move |c| g2.lock().unwrap().push(c)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(dir.join("yeni şarkı.txt"), b"x").unwrap();
        std::fs::rename(dir.join("eski.txt"), dir.join("Yeni Ad.txt")).unwrap();
        std::fs::remove_file(dir.join("silinecek.txt")).unwrap();
        let start = Instant::now();
        let mut names = std::collections::BTreeSet::new();
        while start.elapsed() < Duration::from_secs(3) {
            for c in got.lock().unwrap().iter() {
                assert!(!c.rescan, "{c:?}");
                names.extend(c.names.iter().cloned());
            }
            if names.len() >= 4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let want: std::collections::BTreeSet<String> = ["yeni şarkı.txt", "eski.txt", "Yeni Ad.txt", "silinecek.txt"].iter().map(|s| s.to_string()).collect();
        assert_eq!(names, want);
        // and each reads back as listed: present or gone
        assert!(crate::stat_entry(&dir, "Yeni Ad.txt").unwrap().is_some());
        assert!(crate::stat_entry(&dir, "silinecek.txt").unwrap().is_none());
        assert_eq!(&*crate::stat_entry(&dir, "yeni ad.txt").unwrap().unwrap().name, "Yeni Ad.txt");
        drop(_w);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_burst_without_pause_still_reports() {
        let dir = std::env::temp_dir().join(format!("rf-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let c2 = calls.clone();
        let _w = watch_dir(&dir, Duration::from_millis(150), move || {
            c2.fetch_add(1, Ordering::Relaxed);
        })
        .unwrap();
        // a change every 30 ms for 2 s: never 150 ms of quiet
        let start = Instant::now();
        let mut i = 0;
        while start.elapsed() < Duration::from_secs(2) {
            std::fs::write(dir.join(format!("f{}.txt", i % 50)), format!("{i}")).unwrap();
            i += 1;
            std::thread::sleep(Duration::from_millis(30));
        }
        let during = calls.load(Ordering::Relaxed);
        assert!(during >= 2, "reported {during} times during a 2 s burst");
        // and once more after it settles
        std::thread::sleep(Duration::from_millis(400));
        assert!(calls.load(Ordering::Relaxed) > during);
        drop(_w);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Many watches share the same few threads, and each still hears about its own folder only.
    #[test]
    fn many_watches_each_report_their_own_folder() {
        let root = std::env::temp_dir().join(format!("rf-watch-many-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let n = 40;
        let got = Arc::new(std::sync::Mutex::new(vec![Vec::<String>::new(); n]));
        let mut watches = Vec::new();
        for i in 0..n {
            let d = root.join(format!("d{i}"));
            std::fs::create_dir_all(&d).unwrap();
            let g = got.clone();
            watches.push(watch_dir_changes(&d, Duration::from_millis(50), move |c| g.lock().unwrap()[i].extend(c.names)).unwrap());
        }
        for i in 0..n {
            std::fs::write(root.join(format!("d{i}")).join(format!("only-in-{i}.txt")), b"x").unwrap();
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) && got.lock().unwrap().iter().any(|v| v.is_empty()) {
            std::thread::sleep(Duration::from_millis(20));
        }
        for (i, names) in got.lock().unwrap().iter().enumerate() {
            assert_eq!(names, &vec![format!("only-in-{i}.txt")], "watch {i}");
        }
        drop(watches);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// After the watch is dropped, nothing more is reported.
    #[test]
    fn a_dropped_watch_stays_quiet() {
        let dir = std::env::temp_dir().join(format!("rf-watch-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let c2 = calls.clone();
        let w = watch_dir(&dir, Duration::from_millis(30), move || {
            c2.fetch_add(1, Ordering::Relaxed);
        })
        .unwrap();
        drop(w);
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(dir.join("after.txt"), b"x").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The watched folder itself deleted: "list again", once or a few times, not without end.
    #[test]
    fn a_deleted_folder_asks_for_a_rescan_and_stops() {
        let dir = std::env::temp_dir().join(format!("rf-watch-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        let got = Arc::new(std::sync::Mutex::new(Vec::<Changes>::new()));
        let g2 = got.clone();
        let _w = watch_dir_changes(&dir, Duration::from_millis(30), move |c| g2.lock().unwrap().push(c)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        std::thread::sleep(Duration::from_millis(600));
        let n = got.lock().unwrap().len();
        assert!(n >= 1, "no report after the folder went away");
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(got.lock().unwrap().len(), n, "still reporting after the folder went away");
    }

    #[test]
    fn parses_records_and_refuses_odd_ones() {
        fn record(next: u32, name: &str) -> Vec<u8> {
            let w: Vec<u8> = name.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
            let mut r = Vec::new();
            r.extend(next.to_le_bytes());
            r.extend(1u32.to_le_bytes());
            r.extend((w.len() as u32).to_le_bytes());
            r.extend(w);
            r
        }
        let mut a = record(0, "şarkı.txt");
        let first_len = record(0, "a.txt").len().next_multiple_of(4);
        let mut buf = record(first_len as u32, "a.txt");
        buf.resize(first_len, 0);
        buf.append(&mut a);
        match parse(&buf) {
            Found::Names(n) => assert_eq!(n, vec!["a.txt".to_string(), "şarkı.txt".to_string()]),
            Found::Rescan => panic!("rescan"),
        }
        // a name running past the end
        assert!(matches!(parse(&record(0, "abc")[..14]), Found::Rescan));
        // a path (not a direct child)
        assert!(matches!(parse(&record(0, r"sub\x.txt")), Found::Rescan));
    }
}

