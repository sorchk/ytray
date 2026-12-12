//! The link between the shell and the front end.
//!
//! The shell answers the click of the tray menu "check the update of YTray"
//! with the event `ytray://notice` and a Chinese message as its payload.
//! This module is the only place that knows the name of that event, and it
//! keeps the rules of the notice list (no duplicates, a limited lifetime)
//! in pure functions that can be checked without a browser.

import type { UnlistenFn } from "@tauri-apps/api/event";

/** The event the shell uses to tell the front end that there is something to say. */
export const NOTICE_EVENT = "ytray://notice";

/** How long a notice stays on the screen before it disappears by itself. */
export const NOTICE_TTL_MS = 8000;

/** One notice that is on the screen. */
export type Notice = {
  /** The identity of the notice; it changes when the same text is pushed again. */
  id: string;
  /** The Chinese text that is shown to the user. */
  message: string;
  /** The moment the notice was pushed, in milliseconds since the epoch. */
  createdAt: number;
};

/** Whether the front end runs inside the Tauri window instead of a plain browser. */
export function isTauriRuntime(): boolean {
  if (typeof window === "undefined") return false;
  const internals = (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  return internals !== undefined && internals !== null;
}

/**
 * The text of a notice, as it may be shown to the user.
 *
 * The payload of the event is `unknown`: a string is kept as it is, an empty
 * payload becomes an empty text, and anything else is turned into text so
 * that an object never reaches the screen.
 */
export function toMessage(payload: unknown): string {
  if (typeof payload === "string") return payload;
  if (payload === undefined || payload === null) return "";
  if (typeof payload === "object") {
    try {
      return JSON.stringify(payload);
    } catch {
      return "";
    }
  }
  return String(payload);
}

/**
 * Listen to the notices of the shell.
 *
 * Outside of the Tauri runtime (a browser that opens the front end, `vite
 * dev` or `vite preview`) there is nothing to listen to: a function that
 * does nothing is returned instead of an error, so the preview keeps working.
 */
export async function listenNotice(handler: (message: string) => void): Promise<UnlistenFn> {
  if (!isTauriRuntime()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen<unknown>(NOTICE_EVENT, (event) => {
    handler(toMessage(event.payload));
  });
}

/**
 * The list of notices after a new one is pushed.
 *
 * A text that is already on the screen is not repeated: the old notice with
 * the same text is replaced by the new one, so the column does not grow a
 * copy of the same message every time the shell says it again.
 */
export function nextNotices(list: Notice[], message: string, now: number): Notice[] {
  const kept = list.filter((notice) => notice.message !== message);
  return [...kept, { id: `${now}:${message}`, message, createdAt: now }];
}

/** Whether a notice has outlived the time it may stay on the screen. */
export function isExpired(notice: Notice, now: number): boolean {
  return now - notice.createdAt >= NOTICE_TTL_MS;
}

/** The notices that may still be shown at the given moment. */
export function visibleNotices(list: Notice[], now: number): Notice[] {
  return list.filter((notice) => !isExpired(notice, now));
}

/** The subscription to the notices of the shell, with a way to stop it. */
export type NoticeSubscription = {
  /** Stops the subscription; nothing is pushed after this call. */
  dispose: () => void;
};

/**
 * Subscribe to the notices of the shell and push them into the front end.
 *
 * The subscription can be stopped at any moment: after `dispose` nothing is
 * pushed any more, and the listener of the shell is released. The listener
 * is also released when it arrives after the subscription was stopped, so
 * that a slow start never leaves a listener behind.
 */
export function createNoticeSubscription(
  push: (message: string) => void,
  subscribe: (handler: (message: string) => void) => Promise<UnlistenFn> = listenNotice,
): NoticeSubscription {
  let stopped = false;
  let unlisten: UnlistenFn | null = null;

  subscribe((message) => {
    if (stopped) return;
    push(message);
  })
    .then((stop) => {
      if (stopped) {
        stop();
        return;
      }
      unlisten = stop;
    })
    .catch(() => undefined);

  return {
    dispose() {
      stopped = true;
      if (unlisten) {
        unlisten();
        unlisten = null;
      }
    },
  };
}
