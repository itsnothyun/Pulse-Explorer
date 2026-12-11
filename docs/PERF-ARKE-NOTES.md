# Performance pass modelled on Arke

[Arke](https://github.com/Koimsurai/Arke) is a Windows file explorer in Rust and GPUI, "a fast,
beautiful file explorer for Windows that never makes you wait". Pulse Explorer's file manager
(`apps/files`, rustyfiles) is also Rust and GPUI, so most of Arke's techniques map onto it
directly; Quick View and the workspace (`apps/web` in the Tauri shell, `apps/desktop`) are React
in a WebView2, where only the principles carry over.

**License.** Arke is AGPL-3.0-only (`LICENSE`, `Cargo.toml`: `license = "AGPL-3.0-only"`).
Pulse Explorer's file manager is MIT. No Arke code was copied: this pass takes ideas only, and
everything below is written from scratch under Pulse's own names. Arke was read from a temporary
clone (commit at the time of reading: `main`, version 0.12.3), which was deleted afterwards.

## What Arke does, and where it maps

| # | Technique | Where in Arke | Pulse Explorer today | Adopted here? |
|---|---|---|---|---|
| 1 | **Listing with `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)`**: no short names, big batches (one round trip to a file server per few hundred entries) | `crates/core/src/winfs.rs` (`read_dir`) | Same call already (`rf-win/src/listing.rs`, `list_dir`), streamed to the UI in batches with a cancel check between them | Already there |
| 2 | **Streaming results with a generation counter**: each navigation bumps a generation; background threads drop stale results; every request gets its own thread so a stuck share never blocks the next one | `crates/core/src/service.rs` | Same idea (`folder_view.rs`: `watch_gen`, generation of the entries, listing off the UI thread) | Already there |
| 3 | **One completion port for every folder watch**: overlapped `ReadDirectoryChangesW` on one I/O completion port, one thread waiting with no timeout, a separate hub batching changes; an overflowed buffer becomes "list again" and watching goes on. Arke notes that the `notify` crate wakes every 100 ms per watch | `crates/core/src/winfs.rs` (`DirWatcher`, `Port`), `crates/core/src/service.rs` (`watch_hub`) | Each watch was a `notify` watcher (its own thread, waking every 100 ms) plus a debounce thread of its own; the sidebar tree keeps a watch per expanded folder, the desktop, every tab and the organizer one each | **Yes**, `rf-win/src/watch.rs` rewritten (see below) |
| 4 | **Extended change records** (`ReadDirectoryChangesExW` with `ReadDirectoryNotifyExtendedInformation`): size, times and attributes arrive with the change, so nothing is stat'ed afterwards | `crates/core/src/winfs.rs` (`Records::Extended`) | The folder view stats each changed name after a burst (`rf_win::stat_entry`) | Not yet: needs Windows 10 1709+, NTFS only, and a fallback per volume (Arke keeps a "plain only" list for NAS boxes that refuse it). A follow-up on top of the new port |
| 5 | **Virtualised list**: only visible rows are built | GPUI `uniform_list` / `list` (`crates/app/src/explorer/folder_view.rs`) | Same (`uniform_list` for rows, grid and columns in `rf-app/src/folder_view.rs`) | Already there |
| 6 | **Visible-first load queue for icons and thumbnails**: the UI says each frame what it wants, in order; items scrolled away are dropped from the queue; several workers so one dead drive does not block the rest; workers exit when idle | `crates/core/src/loader.rs` | `rf-app/src/image_cache.rs` queues misses to `rf-win`'s low-priority pool; rows draw a symbol until the picture arrives | Already there in substance |
| 7 | **Thumbnail cache on disk, compressed**: JPEG/WebP records in a few large segment files, so a folder seen before fills at once; Windows' own thumbnail cache is not used | `crates/core/src/thumb_cache.rs` | Memory-only LRU (`image_cache.rs`, `rf-core/src/thumbcache.rs`); pictures come from the shell's `IShellItemImageFactory` (`rf-win/src/thumbs.rs`), which has Windows' cache behind it | No: a new on-disk format with its own invalidation and size cap is a project of its own; the shell cache already covers repeat visits |
| 8 | **Thumbnail decoders in a separate process** with a timeout and a job object, so a bad video never hangs or crashes the app | `crates/app/src/thumb_host.rs` | Thumbnails come from the shell on a worker pool (Windows already runs providers in its surrogate) | No: no hangs reported; worth it if one shows up |
| 9 | **Whole-disk index from the NTFS MFT** plus the USN journal to catch up, in an optional service | `crates/indexd/src/mft.rs`, `crates/core/src/index_service.rs` | `rf-win/src/nameindex.rs` (struct-of-arrays index, parallel walk) and `indexer.rs` (USN journal catch-up, `usn.rs`) | Already there apart from the MFT read, which needs administrator rights (a service); not taken |
| 10 | **Fast Recycle Bin**: rename into `$Recycle.Bin\<SID>` plus a `$I` record instead of the shell engine visiting every file (20,000 files: 0.2 s against 47 s) | `crates/platform/src/windows/fast_recycle.rs` | Deletes go through the Windows engine | No: touches users' data and the bin's on-disk format; too risky for a performance pass without its own review |
| 11 | **The UI thread never does I/O, enforced**: every file-system call panics on the UI thread in tests | `crates/core/src/fs.rs` (`mark_ui_thread`) | Followed by convention (`folder_view.rs` opens watch handles on `background_spawn`) | Partly: the same rule applied to the Tauri shell (item 13) |
| 12 | **Offline servers fail fast**: a TCP 445 probe runs beside the listing, so a sleeping NAS says so in a second instead of the 20–60 s SMB timeout | `crates/core/src/net.rs` | Not present: an offline share showed "Loading…" until Windows' SMB client gave up | **Yes**, `rf-win/src/netprobe.rs` (see below) |
| 13 | **Nothing heavy before the first picture**: parsers, previews and decoders load when a file needs them | Arke: one exe, everything lazy (`loader.rs`, `thumb_host.rs`) | Quick View loaded the whole workspace bundle (1.27 MB of script: SheetJS, Mammoth, JSZip, marked, PapaParse, the dashboard) before showing any file; the Tauri shell read files on its main thread | **Yes**, see below |
| 14 | **Cloud files are never downloaded by browsing**: placeholders are not read for thumbnails or previews | `crates/app/src/explorer/cloud.rs`, `crates/core/src/thumbs.rs` (local disks only) | Already true for Cloud Files placeholders (OneDrive); Google Drive for desktop was a guessed `G:`/`H:` "My Drive" and its streamed files were read like local ones | **Yes**, `rf-win/src/gdrive.rs` (see below) |
| 15 | **Show the first result at once, the rest as they come** | `service.rs` (first batch shown before the listing ends), `search.rs` (snapshots while walking) | Quick View read every file of a multi-file open, one after another, before showing the first | **Yes** |

## What changed

### File manager (`apps/files`, Rust)

- **`rf-win/src/watch.rs`: one completion port for all folder watches.** Same API as before
  (`watch_dir`, `watch_dir_changes`, `Changes`, `DirWatch`), so the folder view, sidebar tree,
  desktop, theme window and organizer use it unchanged. Directory handles are opened overlapped
  and tied to one port; `rf-watch-port` waits on it with no timeout. `rf-watch-hub` does the
  debounce for every watch (quiet for `debounce`, or at most `debounce` × 5 into a burst, as
  before), and two `rf-watch-call` threads run the callbacks (they stat files, so one slow share
  cannot hold up the rest). A buffer overflow is reported as `rescan` and watching continues; a
  deleted folder reports `rescan` and stops. The buffer is 64 KB (the most a share accepts),
  against `notify`'s 16 KB, so bursts overflow later. Recursive watches (`tree_watch.rs`, the
  organizer's "include subfolders", the indexer) still use `notify`: few of them exist at once.
- **`rf-win/examples/pulse_perf.rs`**: the measuring probe used below (start and listing through
  the speed test's own `rf_win::bench::measure_open`; idle threads and wake-ups of N watches; an offline share
  with and without the probe; Google Drive's places and listings).

- **`rf-win/src/netprobe.rs`: offline file servers fail fast.** When the folder view lists a network folder
  (a UNC path, or a drive letter mapped to a share: its server comes from `WNetGetConnectionW`, which answers
  from Windows' own table, also for a disconnected mapping), the server is probed at the same time on its own
  thread: TCP 445, then 139, every address at once, within 1.2 s in all. If it clearly does not answer (timed
  out, refused, no route) and the listing has produced nothing yet, the folder shows "The server is offline or
  can't be reached" at once; the listing goes on on its own thread and its result is dropped. When the probe
  can't tell, nothing is decided and the listing is waited for as before: a name that doesn't resolve within
  half the budget or at all (a VPN's DNS, a NetBIOS-only name), a local firewall refusing the probe, WebDAV
  (`server@SSL`), `\\wsl.localhost`, `\\tsclient`, `localhost`. A listing that produced entries is never
  overruled by the probe.
- **`rf-win/src/gdrive.rs`: Google Drive for desktop.** The sidebar's cloud section used to guess
  `G:\My Drive` and `H:\My Drive`. Now, when Drive for desktop is installed for the user
  (`HKCU\Software\Google\DriveFS`), every fixed drive labelled "Google Drive" is listed (whatever its letter;
  one per account), with a chosen mount folder (`DefaultMountPoint`) and the mirrored `%USERPROFILE%\My Drive`
  folder if present. When Drive is installed but not running, the entry still shows, as "Google Drive (not
  running)" with a crossed-out cloud, at the letter Drive mounts (the `DefaultMountPoint` policy, else the
  mount point Drive recorded in its own `root_preference_sqlite.db`, read as bytes and never opened as a
  database or written, else `G:`). On Drive's virtual drive every listed file is marked offline
  (`FILE_ATTRIBUTE_OFFLINE`), so thumbnails, the preview pane, property columns and `desktop.ini` labels leave
  it alone and browsing never downloads a streamed file; opening or copying a file works as usual. Drive's
  drive is a local file system, so listing it runs on the listing thread like any folder and never blocks the
  window, also while Drive is offline or still streaming.

### Quick View and the workspace (`apps/web`, `packages/viewer-adapters`)

- **Parsers load on demand.** `packages/viewer-adapters` imported SheetJS, Mammoth, JSZip, marked
  and PapaParse at the top, and the store imports the adapters, so every window downloaded and
  compiled all of them before drawing anything. Each now loads inside the adapter that needs it.
- **Each window loads only its own root.** `main.tsx` imported both the workspace (`App`) and the
  Quick View window statically; now each is a lazy chunk and the entry is React and a switch.
- **Quick View shows the first file at once.** All files of a multi-file open start reading
  together; the first is shown as soon as it is in and the rest join the queue as they arrive
  (a newer open or closing the window stops a batch still reading). Moving to the next file while
  the rest load no longer jumps back to the first.

### Tauri shell (`apps/desktop`)

- **`read_local_file_bytes` and `save_next_to` run off the main thread.** Plain Tauri commands run
  on the main thread, so reading a large file for Quick View held up the event loop of every
  Pulse window until the last byte was in. Both are now `async` with the disk work on the blocking
  pool.

## Measurements

Before = `main` at b18f42d, after = this branch, same method.

All on one PC (Windows 11, NVIDIA RTX 3060, NVMe), with other work running during most runs (browsers and
other build jobs kept the CPU busy), so wall-clock times move by tens of percent between runs. Where that
mattered, before and after were run alternately and the medians compared. The probes are in the repo:
`apps/files/crates/rf-win/examples/pulse_perf.rs` and `tests/perf/quickview-latency.mjs` (with
`tests/perf/make-fixtures.mts`).

### Folder watches (file manager)

`pulse_perf watch <n> 10`: n folders watched, 10 s with nothing changing.

| Folders watched | Threads added, before | after | Context switches/s while idle, before | after |
|---|--:|--:|--:|--:|
| 1 | 2 | 4 | 11 | 6 |
| 10 | 20 | 4 | 94 | 3 |
| 30 | 60 | 4 | 279 | 2 |

The four threads after are the shared ones (port, hub, two callers), whatever the number of folders. A change
still reaches its callback 50–76 ms after it happens with a 50 ms debounce, as before (54–65 ms).

### Offline file server (file manager)

`pulse_perf offline`: listing `\\192.0.2.1\share` (an address nothing answers on).

| | Before (listing alone) | After (probe beside it) |
|---|--:|--:|
| Time until the folder says it can't be opened | 19,908 ms | 1,305 ms |

### Starting the file manager and listing (file manager)

`pulse_perf open`: a fresh process opening each folder; median of 3 after a warm-up. First baseline (the
quietest run of the day):

| Folder | Window | List standing still | CPU | Private working set |
|---|--:|--:|--:|--:|
| Empty | 149 ms | 773 ms | 2,875 ms | 37.9 MB |
| 10,000 files | 126 ms | 731 ms | 3,266 ms | 42.1 MB |
| 100,000 files | 124 ms | 653 ms | 3,500 ms | 52.8 MB |
| C:\Windows\System32 | 124 ms | 654 ms | 2,641 ms | 41.3 MB |

Before and after were then run alternately three times on a busy machine; the spread between runs of the same
build (window 320–2,900 ms, settled 1.0–5.2 s) was larger than any difference between the builds, and memory
stayed within ±2 MB. Listing and start-up were already Arke-class (same Win32 listing, streamed, off the UI
thread), and this pass did not change them; the watcher change shows in idle cost, not here.

### Google Drive (file manager)

Drive for desktop could not run during the measurements (an update of it is waiting for a Windows restart: its
program folder holds only the uninstaller), so its live listing is not measured. With Drive stopped,
`pulse_perf gdrive` finds it in 0.8 ms as `G:\` (from its settings) and the sidebar shows "Google Drive (not
running)"; before, nothing was shown (the old check needed `G:\My Drive` to exist).

### Quick View opening a file (web, in Edge, the engine of WebView2)

`quickview-latency.mjs`, 5 cold windows per file after a warm-up, two alternating rounds of before and after;
medians. *Script* is the time the page spent compiling and running JavaScript up to the content (CDP
`ScriptDuration`); *JS* is the script it downloaded; *warm* is a second file handed to a window already up.

| File | JS before | JS after | Script before | Script after | Cold before | Cold after | Warm before | Warm after |
|---|--:|--:|--:|--:|--:|--:|--:|--:|
| report.pdf (40 pages) | 2,977 KB | 2,083 KB | 251 ms | 141 ms | 1,073 ms | 1,065 ms | 520 ms | 481 ms |
| letter.docx | 1,268 KB | 678 KB | 172 ms | 104 ms | 759 ms | 863 ms | 40 ms | 33 ms |
| deck.pptx | 1,269 KB | 474 KB | 182 ms | 88 ms | 775 ms | 800 ms | 28 ms | 26 ms |
| sheet.xlsx | 1,269 KB | 794 KB | 184 ms | 76 ms | 774 ms | 845 ms | 32 ms | 27 ms |
| big.csv (20,000 rows) | 1,269 KB | 394 KB | 200 ms | 82 ms | 717 ms | 858 ms | 63 ms | 66 ms |
| code.ts | 1,284 KB | 391 KB | 220 ms | 122 ms | 660 ms | 788 ms | 37 ms | 33 ms |
| logo.png | 1,284 KB | 391 KB | 202 ms | 84 ms | 665 ms | 647 ms | 16 ms | 18 ms |

Entry script: 1,273 KB (401 KB gzip) before, 227 KB (71 KB gzip) after; SheetJS (430 KB) now loads only for
spreadsheets, Mammoth only for Word files, the workspace (`App`, 106 KB) only in the workspace window.

The page runs 40–60% less script for every type, but on this busy machine the cold wall time did not drop:
the split adds steps where one chunk asks for the next (entry, then the Quick View chunk, then the parser once
the file is in), and over the test's local HTTP server each step costs a round trip that ate the saving. In the
app, chunks come from Tauri's own asset protocol in the same process, where those steps are cheaper; and the
CPU saved is the part that grows on slower PCs. Measured honestly here as: less work, same wall time.

### Tauri shell

Reading a 200 MB file with the same call as `read_local_file_bytes` took 148–289 ms (median 159 ms) from the
OS cache, longer from a cold disk or a share. Before, that whole time was spent on the main thread, so every
Pulse window stopped painting and answering input for it; now the main thread spends none of it.

## Did not fit, and why

- **MFT index** (Arke `indexd`): reading the MFT needs administrator rights, so Arke runs it as an
  optional service. Pulse's name index with USN catch-up already answers searches in milliseconds
  once built; a service is a product decision, not a tuning step.
- **Fast Recycle Bin**: writes `$I` records into the bin by hand. Big win for big deletes, but a
  mistake costs users' files; it deserves its own change and review.
- **Persistent thumbnail cache**: a new on-disk format (segments, checksums, eviction). The shell
  cache already serves repeat visits; worth doing if cold thumbnail folders show up as slow.
- **Extended change records** (`ReadDirectoryChangesExW`): the next step on top of the new port,
  saving a stat per changed name; left out to keep this change to one well-tested piece.
- **GPUI patches** (Arke keeps its own GPUI fork in `third_party/`): Pulse already has its own
  fork of GPUI's Windows layer; nothing there was specific enough to port.
