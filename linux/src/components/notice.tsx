// The notices that the shell sends with the event `ytray://notice`.
//
// The tray menu "check the update of YTray" is answered by the shell with a
// Chinese message; this component is the last mile of that answer: it shows
// the message in the corner of the window, and forgets it after eight
// seconds.

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from "react";

import {
  NOTICE_TTL_MS,
  createNoticeSubscription,
  nextNotices,
  type Notice,
} from "@/lib/notice";

type NoticeContextValue = {
  /** The notices that are on the screen now. */
  notices: Notice[];
  /** Removes one notice, for example when the user closes it. */
  dismiss: (id: string) => void;
  /** Adds a notice; a text that is already shown is not repeated. */
  push: (message: string) => void;
};

const NoticeContext = createContext<NoticeContextValue | null>(null);

/** The notices of the application; it may only be used under `NoticeProvider`. */
export function useNotices(): NoticeContextValue {
  const value = useContext(NoticeContext);
  if (!value) {
    throw new Error("useNotices 必须在 NoticeProvider 内使用");
  }
  return value;
}

/**
 * Holds the notices of the application.
 *
 * While it is mounted it listens to `ytray://notice`; when it is unmounted
 * the listener and the timers of the notices are released.
 */
export function NoticeProvider({ children }: { children: ReactNode }) {
  const [notices, setNotices] = useState<Notice[]>([]);

  const dismiss = useCallback((id: string) => {
    setNotices((current) => current.filter((notice) => notice.id !== id));
  }, []);

  const push = useCallback((message: string) => {
    const text = message.trim();
    if (!text) return;
    setNotices((current) => nextNotices(current, text, Date.now()));
  }, []);

  // The notices of the shell; the listener is released when the provider goes away.
  useEffect(() => {
    const subscription = createNoticeSubscription(push);
    return () => subscription.dispose();
  }, [push]);

  // Every notice disappears by itself after eight seconds.
  useEffect(() => {
    const timers = notices.map((notice) =>
      window.setTimeout(
        () => dismiss(notice.id),
        Math.max(0, notice.createdAt + NOTICE_TTL_MS - Date.now()),
      ),
    );
    return () => {
      for (const timer of timers) window.clearTimeout(timer);
    };
  }, [notices, dismiss]);

  const value = useMemo<NoticeContextValue>(
    () => ({ notices, dismiss, push }),
    [notices, dismiss, push],
  );

  return <NoticeContext.Provider value={value}>{children}</NoticeContext.Provider>;
}

/** The notices on the screen, in the corner at the bottom right. */
export function Toaster() {
  const { notices, dismiss } = useNotices();

  return (
    <div className="pointer-events-none fixed bottom-4 right-4 z-50 flex w-80 max-w-[calc(100vw-2rem)] flex-col gap-2">
      {notices.map((notice) => (
        <div
          key={notice.id}
          role="status"
          aria-live="polite"
          className="pointer-events-auto flex items-start gap-3 rounded-lg border border-border bg-card px-3 py-2 text-sm text-foreground shadow-lg"
        >
          <span className="flex-1 break-words">{notice.message}</span>
          <button
            type="button"
            aria-label="关闭提示"
            onClick={() => dismiss(notice.id)}
            className="shrink-0 rounded px-1 leading-none text-foreground/60 transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            ×
          </button>
        </div>
      ))}
    </div>
  );
}
