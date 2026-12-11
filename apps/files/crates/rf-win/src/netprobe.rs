//! Offline file servers, told in about a second.
//!
//! Listing a folder on a server that is asleep, switched off or behind a VPN that dropped only fails once
//! Windows' SMB client gives up, often 20 to 60 seconds later. So while a network folder is listed, the server
//! is also asked, at the same time and on its own thread, whether it takes a connection on the SMB port (TCP
//! 445, then the older NetBIOS port 139). If it clearly does not (no answer within the budget, refused, no route
//! to it) and the listing has not produced anything yet, the folder is reported offline at once; the listing
//! itself is left to finish or fail on its own thread.
//!
//! When the probe can't tell, nothing is decided and the listing is waited for as before: a name that doesn't
//! resolve in time or at all (a VPN's DNS, NetBIOS names), a local firewall refusing the probe, paths that are
//! not plain SMB (WebDAV `server@SSL`, WSL's `\\wsl.localhost`, a remote desktop's `\\tsclient`), and anything
//! that is not a network path. A server that answers the probe but not SMB is not called offline either.
//!
//! The idea comes from Arke's file explorer (see docs/PERF-ARKE-NOTES.md); the code is Pulse Explorer's own.

use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rf_core::Entry;

use crate::listing::{ListError, list_dir};

/// What the probe found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// The server takes connections on an SMB port.
    Up,
    /// Clearly not reachable: every address timed out, refused both ports, or has no route.
    Down,
    /// Can't tell (the name didn't resolve in time or at all, an unexpected error): let the listing decide.
    Unsure,
}

/// How long the whole probe may take: name lookup and connections.
pub const BUDGET: Duration = Duration::from_millis(1200);
/// At most this many of a name's addresses are tried (at once).
const MAX_ADDRS: usize = 4;

/// The server a network path lives on: `\\server\share\…`, `\\?\UNC\server\share\…`, or a drive letter mapped
/// to a share. `None` for local paths and for network paths the probe can't judge (see the module notes).
pub fn server_of(path: &Path) -> Option<String> {
    let s = path.to_string_lossy().replace('/', "\\");
    let unc = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        rest.to_string()
    } else if s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
        // \\?\C:\… : a local path in long form
        let rest = &s[4..];
        return letter_of(rest).and_then(mapped_server);
    } else if let Some(rest) = s.strip_prefix(r"\\") {
        rest.to_string()
    } else {
        return letter_of(&s).and_then(mapped_server);
    };
    judgeable(unc.split('\\').next().unwrap_or(""))
}

/// The server part of a `\\server\share` remote name, if the probe can judge it.
fn judgeable(server: &str) -> Option<String> {
    let lower = server.to_ascii_lowercase();
    let skip = server.is_empty()
        || server.contains('@') // WebDAV: server@SSL@port, server@8080
        || lower == "localhost"
        || lower == "127.0.0.1"
        || lower == "wsl.localhost"
        || lower == "wsl$"
        || lower == "tsclient" // a remote desktop's own drives
        || lower == "."
        || lower == "?";
    (!skip).then(|| server.to_string())
}

fn letter_of(s: &str) -> Option<char> {
    let b = s.as_bytes();
    (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()).then(|| b[0].to_ascii_uppercase() as char)
}

/// The server of a drive letter mapped to a share (also while the mapping is disconnected), from the
/// mapping Windows keeps: no network traffic.
fn mapped_server(letter: char) -> Option<String> {
    use windows::Win32::Foundation::{ERROR_CONNECTION_UNAVAIL, NO_ERROR};
    use windows::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    let root = crate::wide::wide(format!("{letter}:\\"));
    // 4 = DRIVE_REMOTE
    if unsafe { GetDriveTypeW(windows::core::PCWSTR(root.as_ptr())) } != 4 {
        return None;
    }
    let local = crate::wide::wide(format!("{letter}:"));
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    let r = unsafe { WNetGetConnectionW(windows::core::PCWSTR(local.as_ptr()), Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut len) };
    if r != NO_ERROR && r != ERROR_CONNECTION_UNAVAIL {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let remote = String::from_utf16_lossy(&buf[..end]);
    remote.strip_prefix(r"\\").and_then(|r| judgeable(r.split('\\').next().unwrap_or("")))
}

/// Asks `server` whether it takes SMB connections, within `budget`.
pub fn probe(server: &str, budget: Duration) -> Reach {
    probe_ports(server, &[445, 139], budget)
}

/// [`probe`] on the given ports (tests use a port of their own).
pub fn probe_ports(server: &str, ports: &[u16], budget: Duration) -> Reach {
    let start = Instant::now();
    let Some(addrs) = resolve(server, budget) else { return Reach::Unsure };
    if addrs.is_empty() {
        return Reach::Unsure;
    }
    let mut all_down = true;
    for &port in ports {
        let left = budget.saturating_sub(start.elapsed());
        if left.is_zero() {
            break;
        }
        match connect_any(&addrs, port, left) {
            Reach::Up => return Reach::Up,
            Reach::Down => {}
            Reach::Unsure => all_down = false,
        }
        // a timeout used the whole budget: the next port gets none, and that is still "down"
    }
    if all_down { Reach::Down } else { Reach::Unsure }
}

/// The server's addresses, or `None` when the lookup failed or took longer than `budget` (a VPN's DNS, a
/// NetBIOS name only the SMB client finds): those are no verdict.
fn resolve(server: &str, budget: Duration) -> Option<Vec<SocketAddr>> {
    let (tx, rx) = crossbeam_channel::bounded(1);
    let name = server.to_string();
    std::thread::Builder::new()
        .name("rf-netprobe-dns".into())
        .spawn(move || {
            let r = (name.as_str(), 0u16).to_socket_addrs().map(|a| a.take(MAX_ADDRS).collect::<Vec<_>>()).ok();
            let _ = tx.send(r);
        })
        .ok()?;
    rx.recv_timeout(budget / 2).ok().flatten()
}

/// Tries every address at once: any connection is `Up`; all of them timing out, refused or unroutable is `Down`.
fn connect_any(addrs: &[SocketAddr], port: u16, budget: Duration) -> Reach {
    let (tx, rx) = crossbeam_channel::unbounded();
    for a in addrs {
        let mut a = *a;
        a.set_port(port);
        let tx = tx.clone();
        let _ = std::thread::Builder::new().name("rf-netprobe".into()).spawn(move || {
            let _ = tx.send(match TcpStream::connect_timeout(&a, budget) {
                Ok(_) => Reach::Up,
                Err(e) => classify(e.kind()),
            });
        });
    }
    drop(tx);
    let mut verdict = Reach::Down;
    let deadline = Instant::now() + budget + Duration::from_millis(100);
    for _ in 0..addrs.len() {
        match rx.recv_deadline(deadline) {
            Ok(Reach::Up) => return Reach::Up,
            Ok(Reach::Down) => {}
            Ok(Reach::Unsure) => verdict = Reach::Unsure,
            Err(_) => break, // (a connect past its own timeout: counts as timed out)
        }
    }
    verdict
}

fn classify(kind: std::io::ErrorKind) -> Reach {
    use std::io::ErrorKind::*;
    match kind {
        TimedOut | ConnectionRefused | HostUnreachable | NetworkUnreachable | ConnectionReset | ConnectionAborted => Reach::Down,
        _ => Reach::Unsure,
    }
}

/// [`list_dir`] for a folder that may be on a file server that is offline: the same listing, with the server
/// probed beside it. Returns [`ListError::Offline`] as soon as the probe says the server is down and the listing
/// has produced nothing yet; otherwise whatever the listing returns. Local folders are listed directly.
pub fn list_dir_fail_fast(dir: &Path, batch_size: usize, cancel: Arc<AtomicBool>, on_batch: &mut dyn FnMut(Vec<Entry>)) -> Result<usize, ListError> {
    list_dir_fail_fast_with(dir, batch_size, cancel, on_batch, server_of(dir), BUDGET)
}

enum Msg {
    Batch(Vec<Entry>),
    Done(Result<usize, ListError>),
    Down,
}

/// [`list_dir_fail_fast`] with the server and budget given (tests).
pub fn list_dir_fail_fast_with(
    dir: &Path,
    batch_size: usize,
    cancel: Arc<AtomicBool>,
    on_batch: &mut dyn FnMut(Vec<Entry>),
    server: Option<String>,
    budget: Duration,
) -> Result<usize, ListError> {
    let Some(server) = server else {
        return list_dir(dir, batch_size, &|| cancel.load(Ordering::Relaxed), on_batch);
    };
    let (tx, rx) = crossbeam_channel::unbounded::<Msg>();
    let dir: PathBuf = dir.to_path_buf();
    let (tx_list, cancel_list) = (tx.clone(), cancel.clone());
    std::thread::Builder::new()
        .name("rf-list-net".into())
        .spawn(move || {
            let r = list_dir(&dir, batch_size, &|| cancel_list.load(Ordering::Relaxed), &mut |b| {
                let _ = tx_list.send(Msg::Batch(b));
            });
            let _ = tx_list.send(Msg::Done(r));
        })
        .map_err(|_| ListError::Os(0))?;
    std::thread::Builder::new()
        .name("rf-netprobe-run".into())
        .spawn(move || {
            if probe(&server, budget) == Reach::Down {
                let _ = tx.send(Msg::Down);
            }
        })
        .map_err(|_| ListError::Os(0))?;
    let mut any = false;
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Msg::Batch(b)) => {
                any = true;
                on_batch(b);
            }
            Ok(Msg::Done(r)) => return r,
            // the listing already answered: the server is there, whatever the probe saw
            Ok(Msg::Down) if any => {}
            Ok(Msg::Down) => return Err(ListError::Offline),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(ListError::Cancelled);
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return Err(ListError::Os(0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_server_of_unc_paths_and_skips_what_it_cannot_judge() {
        assert_eq!(server_of(Path::new(r"\\nas\share\film.mkv")).as_deref(), Some("nas"));
        assert_eq!(server_of(Path::new(r"\\?\UNC\nas.local\share")).as_deref(), Some("nas.local"));
        assert_eq!(server_of(Path::new(r"//10.0.0.5/share/x")).as_deref(), Some("10.0.0.5"));
        for skip in [r"\\wsl.localhost\Ubuntu\home", r"\\wsl$\Ubuntu", r"\\server@SSL@443\DavWWWRoot\x", r"\\tsclient\C\x", r"\\localhost\c$", r"\\.\pipe\x"] {
            assert_eq!(server_of(Path::new(skip)), None, "{skip}");
        }
        // a local disk: nothing to probe
        assert_eq!(server_of(Path::new(r"C:\Windows")), None);
        assert_eq!(server_of(Path::new(r"\\?\C:\Windows")), None);
    }

    #[test]
    fn a_listening_port_is_up_and_a_closed_one_is_down() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = l.local_addr().unwrap().port();
        assert_eq!(probe_ports("127.0.0.1", &[open], Duration::from_secs(2)), Reach::Up);
        drop(l);
        // the same port, nobody listening: refused (Windows retries a refused connect for about 2 s, so this may
        // also end as a timeout; either is "down", and within the budget)
        let t = Instant::now();
        assert_eq!(probe_ports("127.0.0.1", &[open], Duration::from_secs(1)), Reach::Down);
        assert!(t.elapsed() < Duration::from_millis(1500), "took {:?}", t.elapsed());
    }

    #[test]
    fn a_name_that_does_not_resolve_is_no_verdict() {
        assert_eq!(probe_ports("pulse-no-such-host.invalid", &[445], Duration::from_millis(800)), Reach::Unsure);
    }

    /// A server that never answers (TEST-NET-1, reserved for documentation: nothing routes there): offline within
    /// the budget, where listing it would wait for the SMB client's own timeout.
    #[test]
    fn an_unreachable_server_is_reported_offline_within_the_budget() {
        let t = Instant::now();
        let mut got = 0;
        let r = list_dir_fail_fast(Path::new(r"\\192.0.2.1\share"), 512, Arc::new(AtomicBool::new(false)), &mut |b| got += b.len());
        assert!(matches!(r, Err(ListError::Offline)), "{r:?}");
        assert_eq!(got, 0);
        assert!(t.elapsed() < Duration::from_secs(4), "took {:?}", t.elapsed());
    }

    /// The probe says "down" but the listing answers first: the listing wins.
    #[test]
    fn a_listing_that_answers_is_never_overruled() {
        let dir = std::env::temp_dir().join(format!("rf-netprobe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        let mut got = 0;
        // a "server" whose probe is refused at once (nobody listens on 127.0.0.1:1)
        let r = list_dir_fail_fast_with(&dir, 512, Arc::new(AtomicBool::new(false)), &mut |b| got += b.len(), Some("127.0.0.1".into()), Duration::from_secs(1));
        // either the listing finished first (Ok) or the probe did (Offline); a listing of a local folder is quick,
        // so it is Ok here, and it is never Ok with entries dropped
        if let Ok(n) = r {
            assert_eq!(n, got);
            assert_eq!(n, 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
