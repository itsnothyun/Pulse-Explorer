import React, { Suspense, lazy } from 'react';
import ReactDOM from 'react-dom/client';
import './styles/index.css';

// Each window loads only its own root: the floating Quick View never downloads or compiles the
// workspace (dashboard, library, settings, converters), only the viewer it shows.
const App = lazy(() => import('./App').then((m) => ({ default: m.App })));
const QuickViewWindow = lazy(() => import('./components/QuickViewWindow').then((m) => ({ default: m.QuickViewWindow })));

/** The same test as desktopBridge's `isQuickViewWindow`, kept here so this entry imports nothing else. */
const quickView = (): boolean =>
  (window as unknown as { __TAURI_INTERNALS__?: { metadata?: { currentWindow?: { label?: string } } } }).__TAURI_INTERNALS__?.metadata
    ?.currentWindow?.label === 'quickview';

// The desktop shell opens a second, transparent "quickview" window for files
// launched from File Explorer; it renders only the floating viewer.
ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <Suspense fallback={null}>{quickView() ? <QuickViewWindow /> : <App />}</Suspense>
  </React.StrictMode>
);
