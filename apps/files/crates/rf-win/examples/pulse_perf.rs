//! Pulse Explorer's before/after numbers for the performance pass (docs/PERF-ARKE-NOTES.md at the repo root).
//!
//! `cargo run --release -p rf-win --example pulse_perf -- open <rustyfiles.exe> <work dir>`
//!   Starts the file manager as a fresh process on folders of 0, 10,000 and 100,000 files (made in `<work dir>`
//!   once) and on C:\Windows\System32, through the speed test's own measuring (`rf_win::bench::measure_open`):
//!   start to window, start to the list standing still, CPU time, private working set. Median of 3 after a warm-up.
//!
//! `cargo run --release -p rf-win --example pulse_perf -- watch <folders> <seconds>`
//!   Watches that many folders at once (as tabs, the sidebar tree and the desktop do) and, while nothing changes,
//!   counts the threads the watches added and the context switches per second of the whole process.
//!
//! `cargo run --release -p rf-win --example pulse_perf -- offline [\\server\share]`
//!   Lists a share whose server does not answer (default `\\192.0.2.1\share`, an address nothing routes to)
//!   the old way (`list_dir`, until Windows' SMB client gives up) and with the probe beside it
//!   (`netprobe::list_dir_fail_fast`), and times both.
//!
//! `cargo run --release -p rf-win --example pulse_perf -- gdrive`
//!   Google Drive for desktop's places as the sidebar finds them, and the time to list each live one (listing
//!   only: no file is opened); how many files were marked as streamed.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use rf_win::bench::{App, AppKind};

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: u32, buf: *mut u8, len: u32, ret: *mut u32) -> i32;
}

/// (thread id, context switches) of every thread of `pid` (SystemProcessInformation, as the thread_wakes example).
fn threads(pid: u64) -> Vec<(u64, u32)> {
    let mut buf = vec![0u8; 4 << 20];
    loop {
        let mut ret = 0u32;
        let st = unsafe { NtQuerySystemInformation(5, buf.as_mut_ptr(), buf.len() as u32, &mut ret) };
        if st == 0xC0000004u32 as i32 {
            buf = vec![0u8; ret as usize + (1 << 20)];
            continue;
        }
        assert!(st >= 0, "NtQuerySystemInformation failed: {st:#x}");
        break;
    }
    let rd32 = |o: usize| u32::from_le_bytes(buf[o..o + 4].try_into().unwrap());
    let rd64 = |o: usize| u64::from_le_bytes(buf[o..o + 8].try_into().unwrap());
    let (mut off, mut out) = (0usize, vec![]);
    loop {
        let (next, n) = (rd32(off) as usize, rd32(off + 4) as usize);
        if rd64(off + 80) == pid {
            for i in 0..n {
                let t = off + 256 + i * 80;
                out.push((rd64(t + 48), rd32(t + 64)));
            }
            break;
        }
        if next == 0 {
            break;
        }
        off += next;
    }
    out
}

fn switches(pid: u64) -> u64 {
    threads(pid).iter().map(|t| t.1 as u64).sum()
}

fn make_files(dir: &Path, n: usize) {
    let done = dir.join(".pulse-perf-done");
    if done.exists() {
        return;
    }
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let exts = ["txt", "pdf", "docx", "zip", "mp3", "rs", "md", "json", "csv", "log"];
    let body = vec![b'x'; 600];
    for i in 0..n {
        std::fs::write(dir.join(format!("file {i:06}.{}", exts[i % exts.len()])), &body[..(i * 37) % 600]).unwrap();
    }
    std::fs::write(done, b"").unwrap();
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn open(exe: PathBuf, work: PathBuf) {
    let cfg = work.join("settings");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("settings.toml"), "restore_session = false\nrun_in_background = false\nauto_update = false\nstar_asked = true\nstarts = 1\n").unwrap();
    let app = App {
        kind: AppKind::Rustyfiles,
        exe,
        env: vec![
            ("RUSTYFILES_MULTI_INSTANCE".into(), "1".into()),
            ("RUSTYFILES_CONFIG_DIR".into(), cfg.to_string_lossy().into_owned()),
            ("RUSTYFILES_MUTE".into(), "1".into()),
        ],
    };
    let mut folders = vec![];
    for (name, n) in [("pulse-perf empty", 0), ("pulse-perf 10000", 10_000), ("pulse-perf 100000", 100_000)] {
        let d = work.join(name);
        make_files(&d, n);
        folders.push(d);
    }
    folders.push(PathBuf::from(r"C:\Windows\System32"));
    println!("folder | window ms | settled ms | cpu ms | private working set MB");
    for f in &folders {
        let mut runs = vec![];
        for i in 0..4 {
            match rf_win::bench::measure_open(&app, f, Duration::from_secs(45), &AtomicBool::new(false)) {
                Ok(r) if i > 0 => runs.push(r),
                Ok(_) => {}
                Err(e) => eprintln!("{}: {e:#}", f.display()),
            }
        }
        if runs.is_empty() {
            continue;
        }
        let m = |g: &dyn Fn(&rf_win::bench::OpenResult) -> f64| median(runs.iter().map(g).collect());
        println!(
            "{} | {:.0} | {:.0} | {:.0} | {:.1}",
            f.file_name().unwrap().to_string_lossy(),
            m(&|r| r.window_ms),
            m(&|r| r.settled_ms),
            m(&|r| r.cpu_ms),
            m(&|r| r.private_ws as f64 / 1048576.0)
        );
    }
}

fn watch(n: usize, secs: f64) {
    let pid = std::process::id() as u64;
    let root = std::env::temp_dir().join(format!("pulse-perf-watch-{pid}"));
    let _ = std::fs::remove_dir_all(&root);
    let before = threads(pid).len();
    let mut watches = vec![];
    for i in 0..n {
        let d = root.join(format!("d{i}"));
        std::fs::create_dir_all(&d).unwrap();
        watches.push(rf_win::watch::watch_dir_changes(&d, Duration::from_millis(150), |_| {}).unwrap());
    }
    std::thread::sleep(Duration::from_millis(500));
    let during = threads(pid).len();
    let (a, t0) = (switches(pid), Instant::now());
    std::thread::sleep(Duration::from_secs_f64(secs));
    let (b, el) = (switches(pid), t0.elapsed().as_secs_f64());
    println!("{n} folders watched: threads {before} -> {during} (+{}), {:.0} context switches/s while idle", during - before, (b - a) as f64 / el);
    // and they still work: one change in the last folder reaches its callback
    let hit = std::sync::Arc::new(AtomicBool::new(false));
    let h = hit.clone();
    let d = root.join("probe");
    std::fs::create_dir_all(&d).unwrap();
    let w = rf_win::watch::watch_dir_changes(&d, Duration::from_millis(50), move |c| h.store(!c.names.is_empty(), std::sync::atomic::Ordering::SeqCst)).unwrap();
    let t = Instant::now();
    std::fs::write(d.join("x.txt"), b"x").unwrap();
    while !hit.load(std::sync::atomic::Ordering::SeqCst) && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("a change reported after {:.0} ms (debounce 50 ms)", t.elapsed().as_secs_f64() * 1000.0);
    drop((w, watches));
    let _ = std::fs::remove_dir_all(&root);
}

fn offline(share: &str) {
    let p = Path::new(share);
    println!("server of {share}: {:?}", rf_win::netprobe::server_of(p));
    let t = Instant::now();
    let r = rf_win::netprobe::list_dir_fail_fast(p, 512, std::sync::Arc::new(AtomicBool::new(false)), &mut |_| {});
    println!("with the probe: {:?} after {:.0} ms", r.map_err(|e| e.to_string()), t.elapsed().as_secs_f64() * 1000.0);
    let t = Instant::now();
    let r = rf_win::list_dir(p, 512, &|| false, &mut |_| {});
    println!("listing alone: {:?} after {:.0} ms", r.map_err(|e| e.to_string()), t.elapsed().as_secs_f64() * 1000.0);
}

fn gdrive() {
    println!("installed: {}, configured letter: {}", rf_win::gdrive::installed(), rf_win::gdrive::configured_letter());
    let t = Instant::now();
    let places = rf_win::gdrive::places();
    println!("places found in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    for p in places {
        print!("{:?} {} live={}", p.title, p.path.display(), p.live);
        if p.live {
            for sub in [p.path.clone(), p.path.join("My Drive")] {
                if !sub.is_dir() {
                    continue;
                }
                let (mut n, mut marked) = (0usize, 0usize);
                let t = Instant::now();
                let r = rf_win::list_dir(&sub, 512, &|| false, &mut |b| {
                    n += b.len();
                    marked += b.iter().filter(|e| e.is_cloud_placeholder()).count();
                });
                print!(" | {}: {} entries ({} files marked streamed) in {:.1} ms {:?}", sub.display(), n, marked, t.elapsed().as_secs_f64() * 1000.0, r.err());
            }
        }
        println!();
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("open") => open(PathBuf::from(&args[2]), PathBuf::from(&args[3])),
        Some("offline") => offline(args.get(2).map_or(r"\\192.0.2.1\share", String::as_str)),
        Some("gdrive") => gdrive(),
        Some("watch") => watch(args.get(2).and_then(|s| s.parse().ok()).unwrap_or(30), args.get(3).and_then(|s| s.parse().ok()).unwrap_or(10.0)),
        _ => eprintln!("pulse_perf open <rustyfiles.exe> <work dir> | pulse_perf watch <folders> <seconds>"),
    }
}
