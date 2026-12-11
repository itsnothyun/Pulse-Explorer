//! Google Drive for desktop: where its files are, for the sidebar, and which folders are streamed.
//!
//! Drive for desktop (DriveFS) shows each signed-in account's files on a virtual drive of its own (usually
//! `G:`, but the user and the administrator can pick the letter, or a folder). Its volume is labelled
//! "Google Drive" whichever letter it got, so the drives are found by their label, not by a letter guessed in
//! advance, and only while Drive for desktop is installed for this user (`HKCU\Software\Google\DriveFS`).
//! Folders mirrored to the PC (Drive's "mirror files" mode, by default `%USERPROFILE%\My Drive`) are ordinary
//! local folders and are listed as they are.
//!
//! STREAMED FILES ARE NEVER READ BY BROWSING. On the virtual drive a file's data is downloaded when a program
//! reads it, and listing a folder must not do that: so every file listed there is marked offline
//! (`FILE_ATTRIBUTE_OFFLINE`, [`mark_streamed`]), and everything that would read a file's content without the
//! user asking (thumbnails, the preview pane, property columns, folder labels from `desktop.ini`) already
//! leaves offline files alone. Opening or copying a file still works as usual: that is the user asking.
//!
//! Nothing here writes, and nothing opens a file inside Drive: the registry key is read, and each fixed drive
//! is asked its volume label.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rf_core::{Entry, attrs};
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW};
use windows::core::PCWSTR;

/// The volume label Drive for desktop gives its virtual drive.
pub const LABEL: &str = "Google Drive";
/// How long the list of Drive letters is trusted (Drive for desktop may start, stop or change letter meanwhile).
const FRESH: Duration = Duration::from_secs(10);

/// A place of Google Drive for the sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub title: String,
    pub path: PathBuf,
    /// Drive for desktop is running and the place is there. `false`: Drive is installed but stopped, and
    /// `path` is the drive it mounts when it runs (from its own settings).
    pub live: bool,
}

/// Whether Drive for desktop is installed for this user.
pub fn installed() -> bool {
    windows_registry::CURRENT_USER.open(r"Software\Google\DriveFS").is_ok()
}

/// Google Drive's places on this PC: each virtual drive (one per account it is mounted for, the drive's root
/// with "My Drive" and "Shared drives" in it), a mount point in a folder if one was chosen, and the mirrored
/// "My Drive" folder. Empty when Drive for desktop isn't installed or isn't running (it has no drive then).
/// Blocking but quick (a label read per fixed drive): call it off the UI thread.
pub fn places() -> Vec<Place> {
    if !installed() {
        return Vec::new();
    }
    let letters = refresh_letters();
    let mut out: Vec<Place> = Vec::new();
    for &l in &letters {
        let title = if letters.len() > 1 { format!("{LABEL} ({l}:)") } else { LABEL.to_string() };
        out.push(Place { title, path: PathBuf::from(format!("{l}:\\")), live: true });
    }
    if letters.is_empty() {
        // installed but not running: the drive it will mount, so the place is there to find (opening it says the
        // drive is not there until Drive for desktop runs)
        out.push(Place { title: LABEL.to_string(), path: PathBuf::from(format!("{}:\\", configured_letter())), live: false });
    }
    // a mount point chosen as a folder (DefaultMountPoint, set by the user's or an administrator's policy)
    for hive in [&windows_registry::CURRENT_USER, &windows_registry::LOCAL_MACHINE] {
        if let Some(p) = hive.open(r"Software\Google\DriveFS").ok().and_then(|k| k.get_string("DefaultMountPoint").ok()) {
            let p = p.trim().trim_end_matches('\\').to_string();
            // a bare letter ("G", "G:") is the virtual drive, found above by its label
            if p.len() > 2 && Path::new(&p).is_dir() && !out.iter().any(|o| o.path == Path::new(&p)) {
                out.push(Place { title: LABEL.to_string(), path: PathBuf::from(p), live: true });
            }
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
        let mirror = home.join("My Drive");
        if mirror.is_dir() {
            out.push(Place { title: format!("{LABEL} (My Drive)"), path: mirror, live: true });
        }
    }
    out
}

/// Whether `path` is on one of Drive's virtual drives, where files are streamed (downloaded when read).
pub fn is_stream_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let b = s.as_bytes();
    if b.len() < 2 || b[1] != b':' || !b[0].is_ascii_alphabetic() {
        return false;
    }
    let letter = b[0].to_ascii_uppercase() as char;
    letters().contains(&letter)
}

/// Marks a file listed on a virtual drive as one whose data may not be on this PC, so nothing reads it on its
/// own (folders are left as they are: listing them reads nothing).
pub fn mark_streamed(e: &mut Entry) {
    if !e.is_dir() {
        e.attrs |= attrs::OFFLINE;
    }
}

/// The letter Drive for desktop mounts its drive at, read from its settings without starting it: the
/// `DefaultMountPoint` policy if it names a letter, else the mount point Drive recorded for its volume (its
/// `root_preference_sqlite.db`, read as bytes, never opened as a database or written), else `G`, its default.
pub fn configured_letter() -> char {
    for hive in [&windows_registry::CURRENT_USER, &windows_registry::LOCAL_MACHINE] {
        if let Some(p) = hive.open(r"Software\Google\DriveFS").ok().and_then(|k| k.get_string("DefaultMountPoint").ok()) {
            let p = p.trim();
            let b = p.as_bytes();
            if !b.is_empty() && b[0].is_ascii_alphabetic() && (b.len() == 1 || (b[1] == b':' && p.len() <= 3)) {
                return b[0].to_ascii_uppercase() as char;
            }
        }
    }
    let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else { return 'G' };
    let db = local.join(r"Google\DriveFS\root_preference_sqlite.db");
    // the write-ahead log holds the newest records; the database file the rest
    for f in [db.with_file_name("root_preference_sqlite.db-wal"), db] {
        if let Some(l) = std::fs::File::open(&f).ok().and_then(|f| {
            use std::io::Read;
            let mut bytes = Vec::new();
            f.take(16 << 20).read_to_end(&mut bytes).ok()?;
            recorded_letter(&bytes)
        }) {
            return l;
        }
    }
    'G'
}

/// The last mount point recorded next to Drive's volume name: the record's text fields lie side by side,
/// `…Google DriveG:\…`.
fn recorded_letter(bytes: &[u8]) -> Option<char> {
    let name = LABEL.as_bytes();
    let mut found = None;
    let mut i = 0;
    while let Some(at) = bytes[i..].windows(name.len()).position(|w| w == name) {
        let after = i + at + name.len();
        if let [l, b':', b'\\', ..] = bytes.get(after..).unwrap_or(&[]) {
            if l.is_ascii_uppercase() {
                found = Some(*l as char);
            }
        }
        i = i + at + 1;
    }
    found
}

fn cache() -> &'static Mutex<Option<(Instant, Vec<char>)>> {
    static C: OnceLock<Mutex<Option<(Instant, Vec<char>)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

/// The letters of Drive's virtual drives, from a cache refreshed every [`FRESH`].
fn letters() -> Vec<char> {
    if let Some((at, l)) = &*cache().lock() {
        if at.elapsed() < FRESH {
            return l.clone();
        }
    }
    refresh_letters()
}

fn refresh_letters() -> Vec<char> {
    let found = if installed() { find_letters() } else { Vec::new() };
    *cache().lock() = Some((Instant::now(), found.clone()));
    found
}

/// Fixed drives labelled "Google Drive". Network, removable and optical drives are not asked (a label read
/// there can wait on a server or spin up a disc).
fn find_letters() -> Vec<char> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = crate::wide::wide(format!("{letter}:\\"));
        // 3 = DRIVE_FIXED (Drive's virtual drive says it is a local disk)
        if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != 3 {
            continue;
        }
        let mut label = [0u16; 64];
        if unsafe { GetVolumeInformationW(PCWSTR(root.as_ptr()), Some(&mut label), None, None, None, None) }.is_ok() {
            let end = label.iter().position(|&c| c == 0).unwrap_or(label.len());
            if is_drive_label(&String::from_utf16_lossy(&label[..end])) {
                out.push(letter);
            }
        }
    }
    out
}

/// "Google Drive", as Drive for desktop labels its volume (compared without case and outer spaces).
fn is_drive_label(label: &str) -> bool {
    label.trim().eq_ignore_ascii_case(LABEL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_label_is_matched_loosely_and_nothing_else_is() {
        assert!(is_drive_label("Google Drive"));
        assert!(is_drive_label(" google drive "));
        assert!(!is_drive_label("Google"));
        assert!(!is_drive_label("Local Disk"));
        assert!(!is_drive_label(""));
    }

    #[test]
    fn local_and_network_paths_are_not_streamed() {
        assert!(!is_stream_path(Path::new(r"\\nas\share\x")));
        assert!(!is_stream_path(Path::new("relative")));
        // C: holds Windows: never Drive's virtual drive
        assert!(!is_stream_path(Path::new(r"C:\Windows")));
        assert!(!is_stream_path(Path::new(r"\\?\C:\Windows")));
    }

    #[test]
    fn a_streamed_file_is_marked_offline_and_a_folder_is_not() {
        let mut f = Entry::new("a.pdf", rf_core::EntryKind::File, 10, 0, 0, attrs::ARCHIVE);
        mark_streamed(&mut f);
        assert!(f.is_cloud_placeholder());
        let mut d = Entry::new("Shared drives", rf_core::EntryKind::Dir, 0, 0, 0, attrs::DIRECTORY);
        mark_streamed(&mut d);
        assert!(!d.is_cloud_placeholder());
    }

    #[test]
    fn the_recorded_letter_is_the_last_one_next_to_the_volume_name() {
        assert_eq!(recorded_letter(b"..media1Google DriveG:\\..media2Google DriveK:\\.."), Some('K'));
        assert_eq!(recorded_letter(b"Google Drive"), None);
        assert_eq!(recorded_letter(b"Google Drive!:\\"), None);
        assert!(configured_letter().is_ascii_uppercase());
    }

    /// On this PC: every place found is a folder that exists, and every virtual drive is one that the label check
    /// accepts (run with Drive for desktop running to see its drive listed).
    #[test]
    fn places_found_exist() {
        for p in places().into_iter().filter(|p| p.live) {
            assert!(p.path.is_dir(), "{p:?}");
        }
    }
}
