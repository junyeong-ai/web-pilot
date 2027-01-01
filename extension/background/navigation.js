// Navigation settle: commit watch, settled-wait, and document readiness.
// Mirrors the navigation half of transport/local/mod.rs.

import { PROBE_MS, activeTabBorrowed, activeTabOrThrow, currentPin, inNamedTab, navigationTimeoutMs, pageLimitMs, pinTab, recordOpenedTab, restorePin, setActiveFrameId, sleep } from "./session.js";
import { cdpSend, withCdp } from "./cdp.js";
import { inject } from "./inject.js";
import { rearmMonitors } from "./state.js";

// ── Navigation settle ───────────────────────────────────────────────────────
// One predicate for every navigation this worker performs, mirroring the
// headless `navigation_settled`: committed — the main frame's URL left
// `beforeUrl`, or a main-frame commit was observed (the reload case, where the
// URL never moves) — AND parsed, readyState past "loading". Deadline-polled,
// no fixed sleeps, and the debugger is never attached (no banner). The commit
// watch must be registered before the navigation is issued.

function watchMainFrameCommit(tabId) {
  const watch = { started: false, committed: false, documentId: null, error: null, dispose: () => {} };
  const listener = (d) => {
    if (d.tabId === tabId && d.frameId === 0) {
      watch.committed = true;
      // The committed document's identity — the equivalent of the headless
      // loaderId. A redirect chain updates it to the latest commit, which is
      // the document worth settling on.
      watch.documentId = d.documentId ?? null;
    }
  };
  // A main-frame navigation that has BEGUN but not yet committed — the headless
  // `frameStartedLoading` signal. A click whose handler sets `location.href`
  // fires this before any commit, so an action that triggered a navigation is
  // recognised (and waited out) even when the commit is still in flight.
  const startedListener = (d) => {
    if (d.tabId === tabId && d.frameId === 0) watch.started = true;
  };
  // A failed navigation surfaces here, never as a commit. ERR_ABORTED is left
  // PENDING (it may still settle — a redirect/abort that proceeds); any other
  // errorText is a hard failure the settle loop fails fast on. This is the
  // headless split read off the Page.navigate response, mirrored.
  // Before this navigation begins, an error is the end of an earlier one that was
  // still loading and that this one replaces.
  const errorListener = (d) => {
    if (d.tabId === tabId && d.frameId === 0 && watch.started) watch.error = d.error || "navigation error";
  };
  // Same-document navigations (pushState history traversal, fragment jumps)
  // commit via their own events, never onCommitted — all three together make
  // every navigation kind observable, including one whose URL doesn't move.
  const events = [
    chrome.webNavigation.onCommitted,
    chrome.webNavigation.onHistoryStateUpdated,
    chrome.webNavigation.onReferenceFragmentUpdated,
  ];
  events.forEach((ev) => ev.addListener(listener));
  chrome.webNavigation.onBeforeNavigate.addListener(startedListener);
  chrome.webNavigation.onErrorOccurred.addListener(errorListener);
  // Self-disposing and idempotent: callers register the watch BEFORE issuing
  // the navigation, so if that issuance throws, `waitNavigationSettled` (which
  // would dispose) is never reached. A backstop timer removes the listeners
  // regardless, bounding the leak to one settle window instead of the worker's
  // lifetime; the explicit dispose on the normal path clears the timer.
  let disposed = false;
  const timer = setTimeout(() => watch.dispose(), navigationTimeoutMs() + 1000);
  watch.dispose = () => {
    if (disposed) return;
    disposed = true;
    clearTimeout(timer);
    events.forEach((ev) => ev.removeListener(listener));
    chrome.webNavigation.onBeforeNavigate.removeListener(startedListener);
    chrome.webNavigation.onErrorOccurred.removeListener(errorListener);
  };
  return watch;
}

// The URL the main frame settled on after a page action — the browser twin of
// headless `settled_action_url`. A non-navigating action (type, scroll, a click
// that opens no document) returns `beforeUrl` with no wait; an action that began
// a main-frame navigation (a link click, a handler setting `location.href`, an
// Enter that submits a form) waits — bounded — for the new document to parse and
// returns its URL, so a following auto-capture reads the destination, not the
// dying page. Never throws: the action's side effect is already done. The watch
// must be registered BEFORE the action so the start/commit it triggers is seen.
async function settledActionUrl(tabId, beforeUrl, watch, navHint) {
  // The navigation-start signal (`watch.started`, from onBeforeNavigate, or the
  // tab URL having moved) is the decision authority. The `chrome.tabs.get` await
  // yields the event loop so an onBeforeNavigate dispatched during the action is
  // processed before the check — the browser's nearest equivalent of headless's
  // in-order CDP event buffer.
  const navStarted = async () => {
    if (watch.started || watch.committed) return true;
    const t = await chrome.tabs.get(tabId).catch(() => null);
    return Boolean(t?.url && t.url !== beforeUrl);
  };
  let started = await navStarted();
  // A link click QUEUES its navigation (HTML spec), so onBeforeNavigate /
  // onCommitted can land on a LATER task — after the bridge's click response and
  // this check. When the bridge determined the click loads a new TOP document
  // (`navHint`, e.g. a `target=_top` link inside an iframe), poll briefly for that
  // start rather than concluding "nothing navigated" and letting `--capture`
  // snapshot the pre-click page — mirroring headless's PROBE-bound fall-through on
  // `nav_hint`. A genuine queued nav starts within a tick; a mis-hint costs only
  // this probe, never the full navigation timeout. No hint = no wait (the hot
  // path), so a non-navigating action still pays nothing.
  if (!started && navHint) {
    const deadline = Date.now() + PROBE_MS;
    while (!started && Date.now() < deadline) {
      await sleep(25);
      started = await navStarted();
    }
  }
  if (!started) {
    watch.dispose();
    return beforeUrl; // nothing navigated — hot path, no settle wait
  }
  try {
    await waitNavigationSettled(tabId, beforeUrl, watch, "action navigation");
  } catch {
    // Didn't settle within the deadline — report wherever the frame is now
    // rather than failing the action whose side effect already happened.
  }
  const settled = await chrome.tabs.get(tabId).catch(() => null);
  return settled?.url || beforeUrl;
}

// Read a frame's readyState, or null when no answer comes within `limitMs` or the
// renderer is swapped; the caller retries on the next poll.
async function probeReadyState(target, limitMs = PROBE_MS) {
  return inject({ target, func: () => document.readyState }, limitMs)
    .then((r) => r?.[0]?.result ?? null)
    .catch(() => null);
}

async function waitNavigationSettled(tabId, beforeUrl, watch, url) {
  const start = Date.now();
  // An ERR_ABORTED is a STAY-PUT (a 204/download/intercepted load), not a
  // failure: it aborts without committing, leaving the previous document live.
  // Bound it by the short PROBE_MS — a TRANSITIONAL abort (a swap) commits within
  // it and settles below; a TERMINAL one never commits, so spinning to the full
  // navigation timeout only delays a false NavigationFailed. Headless parity:
  // navigate_reconnect bounds ERR_ABORTED by PROBE and returns success on the
  // live previous document.
  let abortSeenAt = null;
  const budget = () => {
    if (watch.error !== "net::ERR_ABORTED") return navigationTimeoutMs();
    if (abortSeenAt === null) abortSeenAt = Date.now();
    // PROBE measured from when the abort was OBSERVED (onErrorOccurred can fire
    // late), not from nav start — the stay-put window is "PROBE after the abort",
    // so a TRANSITIONAL abort whose commit follows the abort still settles in the
    // loop above instead of being cut off and returned as the old document.
    return abortSeenAt - start + PROBE_MS;
  };
  try {
    while (Date.now() - start < budget()) {
      const tab = await chrome.tabs.get(tabId).catch(() => null);
      if (!tab) {
        // The tab vanished mid-navigation (closed, or a page `window.close()`).
        // That is a gone pin — a typed TabNotFound the agent re-pins from, the
        // way `resolveActiveTab` already types one — not a full-timeout wait that
        // then surfaces as a misleading NavigationFailed. (`chrome.tabs.get`
        // resolves for a live tab whatever its navigation state, so a null here
        // is a genuine vanish, never a transient mid-nav blip.)
        const e = new Error(`Tab not found: ${tabId}`);
        e.code = "TabNotFound";
        e.data = { tab_id: String(tabId) };
        throw e;
      }
      if (watch.error && watch.error !== "net::ERR_ABORTED") {
        // A hard navigation error (DNS, connection refused) — fail fast and
        // typed, exactly as headless returns immediately for a non-ERR_ABORTED
        // errorText. ERR_ABORTED is left pending below: it may still settle.
        throw await navigationFailed(tabId, url, watch.error);
      }
      if (watch.committed || (tab.url && tab.url !== beforeUrl)) {
        // Bind the readiness probe to the COMMITTED document, not just "the
        // frame right now": on a same-URL reload the old document can still
        // report readyState "complete" in the beat between commit and swap.
        // The frame's live documentId must match the commit we observed (or,
        // when the commit carried none, its URL must have left beforeUrl) —
        // the same discrimination headless gets from its loaderId.
        const frame = await chrome.webNavigation
          .getFrame({ tabId, frameId: 0 })
          .catch(() => null);
        const documentMatches = watch.documentId
          ? frame?.documentId === watch.documentId
          : Boolean(frame?.url && frame.url !== beforeUrl);
        if (documentMatches) {
          // Probe readiness (PROBE-bounded so a wedged renderer can't hang the
          // settle, and never past the budget, which bounds the whole
          // navigation); a probe failing mid renderer swap just retries on the
          // next poll, exactly like the headless time-boxed PROBE.
          const remaining = budget() - (Date.now() - start);
          const ready = await probeReadyState({ tabId, frameIds: [0] }, Math.min(PROBE_MS, remaining));
          if (ready === "interactive" || ready === "complete") return;
        }
      }
      await sleep(150);
    }
  } finally {
    watch.dispose();
  }
  // Deadline expired. A recorded navigation error — an ERR_ABORTED that never
  // settled — is a NavigationFailed; otherwise the navigation started and simply
  // never finished parsing, which is a Timeout (exit 5 → retry), not a failure
  // (exit 8). Headless draws the identical split: `start_error` if present, else
  // a typed Timeout.
  if (watch.error === "net::ERR_ABORTED") {
    // No new document committed within PROBE_MS → a TERMINAL stay-put: the
    // previous document is live and capturable. Settle on it (success), not a
    // false NavigationFailed (headless parity).
    return;
  }
  if (watch.error) {
    throw await navigationFailed(tabId, url, watch.error);
  }
  const e = new Error(`Navigation did not settle within ${navigationTimeoutMs()}ms: ${url}`);
  e.code = "Timeout";
  e.data = { kind: "navigation", elapsed_ms: navigationTimeoutMs() };
  throw e;
}

// What Chrome reports when the server sent an HTTP error and no body, and how its
// error page for that is asked for the status (headless twins
// `EMPTY_ERROR_RESPONSE`, `ERROR_PAGE_STATUS_JS`).
const EMPTY_ERROR_RESPONSE = "net::ERR_HTTP_RESPONSE_CODE_FAILURE";
const ERROR_PAGE_STATUS_JS =
  "location.protocol === 'chrome-error:' && performance.getEntriesByType('navigation')[0]?.responseStatus || null";

async function navigationFailed(tabId, url, reason) {
  if (reason === EMPTY_ERROR_RESPONSE) {
    const status = await errorPageStatus(tabId).catch(() => null);
    if (status) reason += ` (HTTP ${status} with an empty body)`;
  }
  const e = new Error(`Navigation failed: ${url}`);
  e.code = "NavigationFailed";
  e.data = { url, reason };
  return e;
}

// The page takes no script from an extension, so the tab's debugger asks it.
async function errorPageStatus(tabId) {
  const deadline = Date.now() + PROBE_MS;
  return withCdp(tabId, async (tid) => {
    while (Date.now() < deadline) {
      const answer = await cdpSend(tid, "Runtime.evaluate", { expression: ERROR_PAGE_STATUS_JS, returnByValue: true });
      if (answer.result?.value) return answer.result.value;
      await sleep(50);
    }
    return null;
  });
}

// History-traversal commit window — mirrors the headless `back_forward` timeout
// (5s default). A real traversal commits within a tick and returns at once; only
// a genuine no-op waits the full window before surfacing NavigationFailed.
const HISTORY_COMMIT_MS = 5000;

// Wait — bounded — for a history traversal to actually happen: a main-frame
// commit (a new document via onCommitted, or a same-document/bfcache hop via
// onHistoryStateUpdated / onReferenceFragmentUpdated — all recorded on
// `watch.committed`), or the main frame's URL leaving `beforeUrl` (a commit the
// poll raced past). Returns whether it happened. A genuine no-op (already at the
// first/last entry) commits nothing and resolves false — the honest
// NavigationFailed signal that REPLACES the `navigation.canGoBack/Forward`
// probe, which only sees the contiguous same-origin run of session history
// (Navigation API spec) and so falsely denies a cross-origin adjacent entry that
// `history.back()` traverses to fine.
async function waitHistoryTraversed(watch, tabId, beforeUrl) {
  const deadline = Date.now() + pageLimitMs(HISTORY_COMMIT_MS);
  while (Date.now() < deadline) {
    if (watch.committed) return true;
    const tab = await chrome.tabs.get(tabId).catch(() => null);
    if (tab?.url && tab.url !== beforeUrl) return true;
    await sleep(50);
  }
  return false;
}


// Wait — bounded — for a freshly adopted popup to settle on the document the
// click actually opened. A click-opened tab commonly exists first as
// `about:blank` (already `complete`); a bare readyState probe would capture
// that blank page. Register the commit watch BEFORE checking the current URL
// so a commit that fires in between is not missed.
async function adoptedDocumentReady(tabId, timeoutMs) {
  const isReal = (u) => u && u !== "about:blank";
  await new Promise((resolve) => {
    // Every settle path — commit, already-real, error, AND timeout — routes
    // through `done()` so both listeners are always removed; a bare
    // `setTimeout(resolve)` would leak them on the timeout path (a popup that
    // stays blank).
    let timer;
    const done = () => {
      clearTimeout(timer);
      chrome.webNavigation.onCommitted.removeListener(onCommitted);
      chrome.webNavigation.onErrorOccurred.removeListener(onError);
      resolve();
    };
    const onCommitted = (d) => {
      if (d.tabId === tabId && d.frameId === 0 && isReal(d.url)) done();
    };
    // A main-frame load that ERRORED (refused connection, DNS) settles the
    // wait too: the tab is on Chrome's error page, not about:blank, and
    // sitting out the full navigation timeout waiting for a commit that net
    // errors don't always emit is pure latency (the headless settle predicate
    // returns immediately on the same failure). ERR_ABORTED is excluded — it
    // is pending, not terminal (a page can abort-and-recover), exactly as
    // headless navigation treats it.
    const onError = (d) => {
      if (d.tabId === tabId && d.frameId === 0 && d.error !== "net::ERR_ABORTED") done();
    };
    timer = setTimeout(done, timeoutMs);
    chrome.webNavigation.onCommitted.addListener(onCommitted);
    chrome.webNavigation.onErrorOccurred.addListener(onError);
    chrome.tabs.get(tabId).then((tab) => {
      if (tab && isReal(tab.url)) done();
    }).catch(() => {});
  });
  await documentReady(tabId, timeoutMs);
}

// Wait — bounded — until the tab's main-frame document has parsed, so a
// post-action capture never reads a committed-but-empty page. The listener is
// registered BEFORE the readyState probe: a DOMContentLoaded that fires
// between the two still resolves the wait instead of forcing the timeout.
async function documentReady(tabId, timeoutMs) {
  let settle;
  const settled = new Promise((resolve) => (settle = resolve));
  const timer = setTimeout(settle, timeoutMs);
  const onReady = (d) => {
    if (d.tabId === tabId && d.frameId === 0) settle();
  };
  chrome.webNavigation.onDOMContentLoaded.addListener(onReady);
  try {
    // PROBE-bounded: an unbounded probe on a renderer wedged before
    // DOMContentLoaded would hang here, BEFORE `await settled`, so the timer
    // above could never fire. On a probe timeout, fall through to the
    // event/timer wait, which is itself bounded by `timeoutMs`.
    const ready = await probeReadyState({ tabId });
    if (ready && ready !== "loading") return;
    await settled;
  } finally {
    clearTimeout(timer);
    chrome.webNavigation.onDOMContentLoaded.removeListener(onReady);
  }
}

// After a click navigated the switched iframe, wait — bounded — until that frame
// holds a NEW committed document (its `documentId` differs from `beforeDocId`)
// that has parsed. An iframe-internal navigation never touches the top URL the
// main settle watches, so without this the post-action capture reads the
// pre-click document. The browser analogue of headless
// `await_live_active_frame_context`; the documentId is the SW's stand-in for the
// frame's execution-context identity.
async function waitActiveFrameSettled(tabId, frameId, beforeDocId) {
  const deadline = Date.now() + navigationTimeoutMs();
  while (Date.now() < deadline) {
    const frames = await chrome.webNavigation.getAllFrames({ tabId }).catch(() => null);
    const f = frames?.find((x) => x.frameId === frameId);
    if (f && f.documentId !== beforeDocId) {
      const limitMs = Math.min(PROBE_MS, deadline - Date.now());
      const ready = await probeReadyState({ tabId, frameIds: [frameId] }, limitMs);
      if (ready && ready !== "loading") return;
    }
    await sleep(50);
  }
}

// Load `url` in the agent's own tab, the pinned one or the one the command names,
// or open and pin a tab of its own when nothing is pinned, the pin is borrowed, or
// `newTab` asks for one — a URL load never replaces a page the user is browsing.
// This is the single path for a top-level URL load, shared by `action navigate`,
// `capture --url` and `tab new` so they can't drift: navigate is how an agent
// REACHES an http page, so it must succeed from a non-http start exactly as
// headless navigates its bound about:blank — never a `NoPage`. Resets the frame
// scope and re-arms monitors at settle, mirroring the headless
// `navigate_reconnect`. A tab it opened is closed again, and the pin put back, when
// the navigation fails. Returns the settled tab id and whether the tab is new.
async function navigateBoundTab(url, { newTab = false } = {}) {
  // Chrome keeps an extension out of `data:` pages: it aborts an open tab's
  // navigation to one (`ERR_ABORTED`, which the stay-put rule below would
  // settle as success on the old page), and a tab opened on one refuses the
  // bridge, so nothing there could be read or acted on.
  if (/^data:/i.test(url)) {
    const e = new Error("Browser mode cannot load data: URLs: Chrome keeps extensions out of data: pages. Load it in headless mode, or serve it over http(s)");
    e.code = "InvalidArgument";
    e.data = { detail: e.message };
    throw e;
  }
  // The agent's own tab is reused whatever its URL: navigate needs no bridge, and
  // headless navigates its bound target in place even from about:blank. `tab new`
  // always opens a tab, so it reads no pin, not even a vanished one it may be
  // replacing.
  const current = newTab ? null : await activeTabOrThrow();
  const existing = current && !activeTabBorrowed ? current : null;
  const previous = currentPin();
  let tabId;
  let beforeUrl = "";
  let beforeDocId = null;
  let watch;
  if (existing) {
    tabId = existing.id;
    beforeUrl = existing.url || "";
    // The main frame's document identity BEFORE the navigation — the browser's
    // loaderId equivalent. Comparing it to the post-settle id tells cross- from
    // same-document without depending on observing onCommitted (which can lose a
    // race to the settle's URL-change fallback).
    const beforeFrame = await chrome.webNavigation.getFrame({ tabId, frameId: 0 }).catch(() => null);
    beforeDocId = beforeFrame?.documentId ?? null;
    watch = watchMainFrameCommit(tabId);
    // A tab the command names is one of several agents', and bringing each to the
    // front in turn would take the window over from the user.
    await chrome.tabs.update(tabId, inNamedTab ? { url } : { url, active: true });
  } else {
    // No own tab — create one already pointed at `url`. Here the commit watch is
    // registered AFTER the create (the create IS the navigation), so a very fast
    // load's `onCommitted` can land before the watch attaches. That is safe:
    // `beforeUrl` is "", so the settle's URL-change fallback fires on ANY real URL
    // the new tab reaches, and a fresh tab has no prior frame scope for the
    // documentId check to mis-decide. A load error has no such fallback, and a
    // refused connection fails within milliseconds, so errors are buffered from
    // before the tab exists and the watch is seeded with this tab's.
    const early = [];
    const onEarlyError = (d) => {
      if (d.frameId === 0) early.push(d);
    };
    chrome.webNavigation.onErrorOccurred.addListener(onEarlyError);
    try {
      const t = await chrome.tabs.create({ url, active: true });
      tabId = t.id;
      recordOpenedTab(tabId);
      pinTab(tabId);
      watch = watchMainFrameCommit(tabId);
      watch.started = true;
      const failed = early.find((d) => d.tabId === tabId);
      if (failed && !watch.error) watch.error = failed.error || "navigation error";
    } finally {
      chrome.webNavigation.onErrorOccurred.removeListener(onEarlyError);
    }
  }
  try {
    await waitNavigationSettled(tabId, beforeUrl, watch, url);
  } catch (e) {
    if (!existing) {
      await chrome.tabs.remove(tabId).catch(() => {});
      restorePin(previous);
      const pinned = previous.tabId == null ? null : await chrome.tabs.get(previous.tabId).catch(() => null);
      e.data = { ...e.data, closed_tab: String(tabId), pinned_tab: pinned && String(pinned.id) };
    }
    throw e;
  }
  // Drop the frame scope only for a CROSS-document navigation — its frame tree is
  // replaced, so a capture after `frame switch` then a navigate is main-scoped. A
  // same-document nav (hash/pushState) keeps the document AND its documentId, so a
  // frame the agent switched into stays valid (headless returns early for that
  // case without clearing the active frame). Decide by the main-frame documentId
  // across the navigation: reset unless both ids are known AND equal — a fresh
  // tab, an unreadable id, or a changed id all mean "not the same document".
  let sameDocument = false;
  if (existing && beforeDocId) {
    const afterFrame = await chrome.webNavigation.getFrame({ tabId, frameId: 0 }).catch(() => null);
    sameDocument = afterFrame?.documentId === beforeDocId;
  }
  if (!sameDocument) setActiveFrameId(0);
  // Re-arm console/network hooks at settle (headless parity) so traffic the new
  // page fires before `load` is captured, not lost to the `onCompleted` gap.
  await rearmMonitors(tabId);
  return { tabId, opened: !existing };
}

export {
  adoptedDocumentReady,
  documentReady,
  navigateBoundTab,
  probeReadyState,
  settledActionUrl,
  waitActiveFrameSettled,
  waitHistoryTraversed,
  waitNavigationSettled,
  watchMainFrameCommit,
};
