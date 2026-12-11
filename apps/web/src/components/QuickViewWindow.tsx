import { useEffect, useRef, useState } from 'react';
import type { DetectedFile } from '@omniview/shared-types';
import { useWorkspaceStore } from '../stores/useWorkspaceStore';
import {
  closeQuickViewWindow,
  readSystemFile,
  subscribeToQuickViewFiles,
  type QuickViewPayload,
} from '../services/desktopBridge';
import { QuickView } from './QuickView';
import { PulsePlayer, isMediaPayload } from './PulsePlayer';

/**
 * Root of the floating Quick View window. It keeps its own in-memory copy of
 * the files (never persisted). On the desktop it is Pulse Explorer's only window:
 * the file manager (apps/files) is the app, and this is its viewer.
 */
export function QuickViewWindow() {
  const importFiles = useWorkspaceStore((s) => s.importFiles);
  const [queue, setQueue] = useState<string[]>([]);
  const [batch, setBatch] = useState(0);
  /** Video and audio go to Pulse's player, streamed from disk (never read into memory first). */
  const [media, setMedia] = useState<QuickViewPayload[]>([]);
  const paths = useRef(new Map<string, string>());
  /** Bumped by every batch, so a batch still reading files stops once a newer one arrives. */
  const batchGen = useRef(0);

  /**
   * This window stays alive behind the file manager, so nothing it reads may pile up: the files of earlier batches (their
   * bytes, their loaded documents) are let go when new ones come and when the window closes. Only `keep` stays.
   */
  const release = (keep: string[] = []) => {
    const store = useWorkspaceStore.getState();
    const keepSet = new Set(keep);
    for (const f of store.files) {
      if (!keepSet.has(f.id)) store.permanentlyRemoveFile(f.id);
    }
    for (const id of [...paths.current.keys()]) if (!keepSet.has(id)) paths.current.delete(id);
  };

  useEffect(() => {
    const root = document.documentElement;
    // macOS draws the window's frame and traffic lights itself (apps/desktop main.rs show_quickview)
    const mac = /Mac/i.test(navigator.platform);
    root.classList.add('qv-window');
    if (mac) root.classList.add('qv-mac');
    return () => root.classList.remove('qv-window', 'qv-mac');
  }, []);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    const onFiles = async (all: QuickViewPayload[]) => {
      // a batch that starts with a video or a song plays (its media files make the playlist); the rest is viewed
      if (all.length > 0 && isMediaPayload(all[0])) {
        batchGen.current++;
        release();
        setQueue([]);
        setMedia(all.filter(isMediaPayload));
        setBatch((b) => b + 1);
        return;
      }
      setMedia([]);
      const gen = ++batchGen.current;
      const state = useWorkspaceStore.getState();
      const known = all.map((f) => state.files.find((x) => x.originalName === f.filename && x.sizeBytes === f.sizeBytes));
      // every file starts reading from disk at once; the first is shown as soon as it is in, the rest join the
      // queue as they arrive (imports stay one at a time: the store's import is not safe to run concurrently)
      const reads = all.map((f, i) => (known[i] ? null : readSystemFile(f.path).catch((e: unknown) => e)));
      const ids: string[] = [];
      for (let i = 0; i < all.length; i++) {
        const f = all[i];
        const have = known[i];
        if (have) {
          ids.push(have.id);
          paths.current.set(have.id, f.path);
        } else {
          const bytes = await reads[i];
          if (gen !== batchGen.current) return; // a newer batch took over
          if (!(bytes instanceof ArrayBuffer)) {
            console.warn('[Pulse] Quick View could not read', f.path, bytes);
            continue;
          }
          const [created] = await importFiles([{ name: f.filename, bytes }], 'desktop-open-with', false);
          if (gen !== batchGen.current) return;
          if (!created) continue;
          ids.push(created.id);
          paths.current.set(created.id, f.path);
        }
        release(ids);
        setQueue([...ids]);
        if (ids.length === 1) setBatch((b) => b + 1);
      }
    };
    void subscribeToQuickViewFiles((files) => void onFiles(files)).then((fn) => {
      if (cancelled) fn();
      else unlisten = fn;
    });
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [importFiles]);

  // closed (Esc, its close button, the shell): what it showed goes, so the hidden window holds nothing
  useEffect(() => {
    let un: (() => void) | undefined;
    let cancelled = false;
    void import('@tauri-apps/api/event').then(({ listen }) =>
      listen('pulse://quickview-closed', () => {
        batchGen.current++; // a batch still reading stops
        setQueue([]);
        setMedia([]);
        window.setTimeout(() => release(), 0);
      }).then((fn) => {
        if (cancelled) fn();
        else un = fn;
      })
    );
    return () => {
      cancelled = true;
      un?.();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const download = (file: DetectedFile) => {
    const buffer = useWorkspaceStore.getState().fileBuffers[file.id];
    if (!buffer) return;
    const url = URL.createObjectURL(new Blob([buffer], { type: file.detectedMimeType }));
    const a = document.createElement('a');
    a.href = url;
    a.download = file.originalName;
    a.click();
    URL.revokeObjectURL(url);
  };

  if (media.length > 0) {
    return (
      <PulsePlayer
        key={batch}
        items={media}
        onClose={() => {
          setMedia([]);
          void closeQuickViewWindow();
        }}
      />
    );
  }

  if (queue.length === 0) return null;

  return (
    <QuickView
      key={batch}
      standalone
      queue={queue}
      pathOf={(id) => paths.current.get(id)}
      onClose={() => void closeQuickViewWindow()}
      onDownload={download}
    />
  );
}
