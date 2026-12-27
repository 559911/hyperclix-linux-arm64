import { useEffect, useRef, type MutableRefObject } from 'react';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { api, type ScreenConfigEventPayload, type ViewerBootstrap } from '../../lib/api';
import {
  detectResizeAnchor,
  didOrientationFlip,
  isAspectSynced,
  type Dimensions,
} from '../../lib/viewerGeometry';

interface UseViewerAspectOptions {
  streamId: string;
  bootstrap: ViewerBootstrap | null;
  hasFrame: boolean;
  isAppWindow: boolean;
  phoneDims: Dimensions;
  phoneDimsRef: MutableRefObject<Dimensions>;
  viewportSize: Dimensions;
  setPhoneDims: (dims: Dimensions) => void;
  setIsFullscreen: (fs: boolean) => void;
}

export function useViewerAspect({
  streamId,
  bootstrap,
  hasFrame,
  isAppWindow,
  phoneDims,
  phoneDimsRef,
  viewportSize,
  setPhoneDims,
  setIsFullscreen,
}: UseViewerAspectOptions) {
  const lastSettledViewportRef = useRef<Dimensions>({
    width: window.innerWidth,
    height: Math.max(140, window.innerHeight - 34),
  });

  // Rotation / resize updates pushed from phone/tablet (`ScreenConfigChanged`).
  // The virtual display direction on the phone/tablet is authoritative (a landscape
  // tablet renders apps in a landscape virtual display, a portrait phone in a portrait
  // one), so the desktop window always follows the actual stream dimensions.
  useEffect(() => {
    const unlistenPromise = listen<ScreenConfigEventPayload>(
      'daemon://screen-config',
      (event) => {
        if (event.payload.stream_id !== streamId) return;
        const cfg = event.payload.config;
        const w = cfg.width || cfg.real_width;
        const h = cfg.height || cfg.real_height;
        if (w > 0 && h > 0) {
          const next = { width: w, height: h };
          const flipped = didOrientationFlip(phoneDimsRef.current, next);
          setPhoneDims(next);
          void api
            .fitViewerAspect(streamId, w, h, flipped ? 'orientation' : 'contain')
            .catch(() => {});
        }
      },
    );
    return () => {
      void unlistenPromise.then((fn) => fn()).catch(() => {});
    };
  }, [phoneDimsRef, setPhoneDims, streamId]);

  // Every viewer window (desktop, camera, and standalone App) locks to the actual
  // video aspect ratio. We never push a resize command back to the phone/tablet's
  // virtual display, avoiding orientation tug-of-war and square-dimension corruption.
  useEffect(() => {
    if (!bootstrap || !hasFrame) return;
    if (
      phoneDims.width <= 0 ||
      phoneDims.height <= 0 ||
      viewportSize.width <= 0 ||
      viewportSize.height <= 0
    ) {
      return;
    }

    const timer = window.setTimeout(() => {
      void (async () => {
        const win = getCurrentWindow();
        const [fs, max] = await Promise.all([
          win.isFullscreen().catch(() => false),
          win.isMaximized().catch(() => false),
        ]);
        setIsFullscreen(fs);
        if (fs || max || isAspectSynced(viewportSize, phoneDims)) {
          lastSettledViewportRef.current = viewportSize;
          return;
        }
        const anchor = didOrientationFlip(viewportSize, phoneDims)
          ? 'orientation'
          : detectResizeAnchor(lastSettledViewportRef.current, viewportSize);
        lastSettledViewportRef.current = viewportSize;
        await api.fitViewerAspect(streamId, phoneDims.width, phoneDims.height, anchor).catch(() => {});
      })();
    }, isAppWindow ? 300 : 180);

    return () => window.clearTimeout(timer);
  }, [bootstrap, hasFrame, isAppWindow, phoneDims, setIsFullscreen, streamId, viewportSize]);
}
