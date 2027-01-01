// Worker session state: the active tab/frame pins, the armed-monitor flag, and
// host-pushed config — persisted across MV3 suspensions and restored before
// any command runs. Mirrors the persisted-pin state in transport/local/mod.rs.

// A module cycle (session -> state -> session), safe because `rearmNetworkMonitor` is a
// hoisted function declaration that is only called after both modules evaluated.
import { rearmNetworkMonitor } from "./state.js";

// The tab the running command acts in, and its frame scope: the pinned tab, or the
// one the command's request names (`enterTab`). Each tab keeps its scope in
// `frameScopes`, so returning to it acts in the frame it was switched into, as
// headless keeps one record per tab.
let activeFrameId = 0;
const frameScopes = {};
// The main-frame document each tab held when the agent's last command there
// finished: `wait navigation` settles on any other document, so a navigation
// between two commands is not lost to the gap. The headless twin is
// `TabRecord::ObservedDocument`.
const observedDocuments = {};
let activeTabId = null;
let activeTabBorrowed = false;
// The pinned tab, where a command that names no tab acts. A borrowed pin is the
// tab the user was viewing, taken by a read while nothing was pinned: commands act
// on it, but loading a URL opens a tab of the agent's own rather than replacing the
// user's page.
let pin = { tabId: null, borrowed: false };
// Whether the running command acts in a tab its request names: the pin is then
// other callers' to rely on, and nothing this command does moves it.
let inNamedTab = false;
// The tabs agents opened. An agent works there without the tab being pinned, so a
// document it loads between two commands is looked after as the pinned tab's are.
const openedTabs = new Set();
// The armed-monitor intent is AGENT-level, not per-tab — the headless model
// exactly (one persisted flag, re-armed on the pinned tab at every pin move and
// navigation settle). Keying it by tab id would tie the intent to
// one tab's lifetime: closing the pinned tab would silently disarm a monitor
// the agent started and never stopped, and the next `read` would claim
// "monitoring is not active" — a lie about the agent's own state.
const monitoringState = { network: false };

// An MV3 service worker is killed when idle and restarted on the next event,
// losing in-memory state. The pin, the per-tab records and the monitoring
// flag are persisted to session storage and restored here before any command
// runs — otherwise the first command after a restart would silently target the
// wrong tab or the main frame instead of the iframe the agent had switched to.
//
// `ensureRestored()` THROWS if the store is unreadable rather than resolving with
// default (empty) state: a swallowed failure is indistinguishable from "no
// session", so dispatching against it would silently retarget the pin onto the
// focused tab — the very thing the restore exists to prevent. It is memoized once
// it succeeds; a failed attempt is NOT cached, so the next caller retries instead
// of wedging the worker on a transient storage hiccup.
let sessionRestored = false;
let restorePromise = null;

function ensureRestored() {
  if (sessionRestored) return Promise.resolve();
  if (!restorePromise) {
    restorePromise = (async () => {
      const data = await chrome.storage.session.get([
        "pin",
        "openedTabs",
        "frameScopes",
        "observedDocuments",
        "monitoring",
      ]);
      if (data?.pin) pin = data.pin;
      data?.openedTabs?.forEach((id) => openedTabs.add(id));
      Object.assign(frameScopes, data?.frameScopes);
      Object.assign(observedDocuments, data?.observedDocuments);
      actIn(pin);
      monitoringState.network = data?.monitoring?.network === true;
      sessionRestored = true;
    })().finally(() => {
      // Drop the in-flight promise so a rejected attempt re-runs next time;
      // a fulfilled one is gated out by `sessionRestored` above.
      if (!sessionRestored) restorePromise = null;
    });
  }
  return restorePromise;
}

// Scope the running command's tab to frame `id` (0 is its main frame).
function setActiveFrameId(id) {
  activeFrameId = id;
  if (activeTabId == null) return;
  if (id === 0) delete frameScopes[activeTabId];
  else frameScopes[activeTabId] = id;
  chrome.storage.session?.set({ frameScopes });
}

// Drop every record a closed tab kept. The caller has restored the session, so
// the write cannot replace records not yet read back.
function forgetTab(tabId) {
  if (!(tabId in frameScopes) && !(tabId in observedDocuments) && !openedTabs.has(tabId)) return;
  delete frameScopes[tabId];
  delete observedDocuments[tabId];
  openedTabs.delete(tabId);
  chrome.storage.session?.set({ frameScopes, observedDocuments, openedTabs: [...openedTabs] });
}

// The document the agent's last command left `tabId` on, or null.
function observedDocument(tabId) {
  return observedDocuments[tabId] ?? null;
}

// The main-frame document of the running command's tab, or null without one.
async function activeDocument() {
  const tabId = activeTabId;
  if (tabId == null) return null;
  const frame = await chrome.webNavigation.getFrame({ tabId, frameId: 0 }).catch(() => null);
  return frame?.documentId ? { tabId, documentId: frame.documentId } : null;
}

// Record `document` as the one the agent last saw in its tab, unless the command
// has left that tab: a closed tab keeps no record.
function recordObservedDocument(document) {
  if (!document || document.tabId !== activeTabId) return;
  if (observedDocuments[document.tabId] === document.documentId) return;
  observedDocuments[document.tabId] = document.documentId;
  chrome.storage.session?.set({ observedDocuments });
}

// Act in a tab, in its own frame scope.
function actIn({ tabId, borrowed }) {
  activeTabId = tabId;
  activeTabBorrowed = borrowed;
  leaveFrame();
}

// Act in frame `id` of the running command's tab, until `leaveFrame` returns to the
// one the agent chose.
function enterFrame(id) {
  activeFrameId = id;
}

function leaveFrame() {
  activeFrameId = frameScopes[activeTabId] ?? 0;
}

// Act in `tabId` and pin it, so the commands that follow act there. Every pin is
// the agent's own unless a read borrowed the user's viewed tab. A command sent to a
// named tab goes on in `tabId`, a popup it opened, and leaves the pin.
function pinTab(tabId, { borrowed = false } = {}) {
  actIn({ tabId, borrowed });
  if (inNamedTab) return;
  pin = { tabId, borrowed };
  chrome.storage.session?.set({ pin });
}

// Run the next command in the tab its request names, until `leaveTab`: `new` is one that
// `navigateBoundTab` opens for the URL the command loads.
async function enterTab(tabId) {
  if (tabId === "new") {
    inNamedTab = true;
    actIn({ tabId: null, borrowed: false });
    return;
  }
  const tab = /^\d+$/.test(tabId) ? await chrome.tabs.get(Number(tabId)).catch(() => null) : null;
  if (!tab) throw tabGone(tabId);
  inNamedTab = true;
  actIn({ tabId: tab.id, borrowed: false });
  await rearmNetworkMonitor(tab.id);
}

function leaveTab() {
  inNamedTab = false;
  actIn(pin);
}

// A tab an agent opened, by loading a URL or from a page it acted on.
function recordOpenedTab(tabId) {
  openedTabs.add(tabId);
  chrome.storage.session?.set({ openedTabs: [...openedTabs] });
}

// Whether an agent works in `tabId`, as opposed to the user.
function isAgentTab(tabId) {
  return tabId === activeTabId || tabId === pin.tabId || openedTabs.has(tabId);
}

function tabGone(tabId) {
  return Object.assign(new Error(`Tab not found: ${tabId}`), { code: "TabNotFound", data: { tab_id: String(tabId) } });
}

// Release the pin: the next command starts over from first use.
function unpinTab() {
  pinTab(null);
}

// The pin as it stands, for a command that must put it back if it fails.
function currentPin() {
  return { tabId: activeTabId, borrowed: activeTabBorrowed, frameId: activeFrameId };
}

function restorePin(previous) {
  pinTab(previous.tabId, { borrowed: previous.borrowed });
  setActiveFrameId(previous.frameId);
}

function saveMonitoringState() {
  chrome.storage.session?.set({ monitoring: monitoringState });
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

// What `promise` settles to, or a typed Timeout naming `kind` once `limitMs` has
// passed. Only the wait ends: what it waited for goes on.
function within(promise, limitMs, kind) {
  let timer;
  const limit = new Promise((_, reject) => {
    timer = setTimeout(() => {
      const error = new Error(`${kind} timed out after ${limitMs}ms`);
      reject(Object.assign(error, { code: "Timeout", data: { kind, elapsed_ms: limitMs } }));
    }, limitMs);
  });
  return Promise.race([promise, limit]).finally(() => clearTimeout(timer));
}

// Resolved host settings, pushed alongside every Pong — an MV3 worker is
// routinely suspended and restarted with empty state, and re-Pings on wake,
// which re-delivers this. The defaults here equal the host's own defaults, so
// behaviour before the first Config (or under an untuned install) is
// unchanged; only an operator-tuned value diverges, and then both modes move
// together. Unknown fields are ignored for forward compatibility.
// Defaults match the headless settings defaults; the host overwrites them on
// connect (and after an SW restart) with the operator's resolved settings, so a
// single source of truth tunes both modes.
const hostConfig = { acceptDialogs: false, navigationTimeoutMs: 15000, cdpSendMs: 30000, annotationPaintMs: 200, settleMs: 5000 };

function applyHostConfig(cfg) {
  if (typeof cfg?.accept_dialogs === "boolean") hostConfig.acceptDialogs = cfg.accept_dialogs;
  const nav = cfg?.timeouts?.navigation_ms;
  if (Number.isFinite(nav) && nav > 0) hostConfig.navigationTimeoutMs = nav;
  const send = cfg?.timeouts?.cdp_send_ms;
  if (Number.isFinite(send) && send > 0) hostConfig.cdpSendMs = send;
  const paint = cfg?.timeouts?.annotation_paint_ms;
  if (Number.isFinite(paint) && paint >= 0) hostConfig.annotationPaintMs = paint;
  const settle = cfg?.timeouts?.settle_ms;
  if (Number.isFinite(settle) && settle >= 0) hostConfig.settleMs = settle;
}

// The limit the running command's caller set, as `LocalTransport::time_limit`.
let commandLimitMs = null;

function setCommandLimit(limitMs) {
  commandLimitMs = limitMs ?? null;
}

// How long the running command waits for a page: as long as its caller said, or
// else as configured.
function pageLimitMs(configuredMs) {
  return commandLimitMs ?? configuredMs;
}

function navigationTimeoutMs() {
  return pageLimitMs(hostConfig.navigationTimeoutMs);
}

// How long one debugger command may go unanswered.
function cdpSendMs() {
  return hostConfig.cdpSendMs;
}

// Time to let the annotation overlay paint before the screenshot — the same
// settings value headless uses (`timeouts.annotation_paint`), so the two modes
// can never drift on a hardcoded magic number.
function acceptDialogs() {
  return hostConfig.acceptDialogs;
}

function annotationPaintMs() {
  return hostConfig.annotationPaintMs;
}

// The longest a page may take to settle before it is read.
function settleMs() {
  return hostConfig.settleMs;
}

// Bounded window for an async browser event to be observed — a document to
// parse after a navigation, or a frame's execution context to appear. The
// browser twin of the headless `PROBE` constant (also 2s). A miss degrades to a
// best-effort result (a slightly-early capture, a typed FrameNotFound), never a
// wrong one, so it is a fixed structural bound, not an operator knob.
const PROBE_MS = 2000;

// ── Active tab ──────────────────────────────────────────────────────────────
// A command acts in the tab its request names, or else in the pinned one, as in
// headless. Browser mode shares Chrome with its user, so the pin records how it
// was chosen. With nothing pinned, loading a URL opens a tab of the agent's own, a
// read borrows the tab the user is viewing, and any other command is refused
// (NoPinnedTab):
// an effect never lands on a page the agent has neither opened nor observed.
// Effects act on a borrowed tab, but loading a URL opens a new tab rather than
// replacing the user's page. Once set, the pin moves only by `tab new` /
// `tab switch` / a tab a URL load or the acted-on page opened, and `tab close`
// on it releases it. A tab that vanishes any other way is a typed
// TabNotFound — never a silent retarget to whatever tab is focused. There is one
// pin per extension: agents that share the browser name their tab with each
// command, and separate cookies and storage are a headless `--context` feature.
// The pin lives as long as the browser session (storage.session): tab ids mean
// nothing across a restart, so a fresh session starts unpinned like a first run.

// The running command's tab, or the typed TabNotFound one that vanished raises;
// `null` when nothing is pinned. No http filtering here: the resolvers below apply
// it.
async function activeTabOrThrow() {
  if (activeTabId == null) return null;
  const tab = await chrome.tabs.get(activeTabId).catch(() => null);
  if (!tab) throw tabGone(activeTabId);
  return tab;
}

// The tab the user is viewing: the active tab of the last focused window.
async function viewedTab() {
  const [tab] = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
  return tab ?? null;
}

// The tab an effect acts on. `null` when the pinned tab is not an http(s) page:
// it has no bridge, so the caller reports NoPage (navigate first) rather than a
// confusing BridgeUnavailable from a failed inject.
async function resolveActiveTab() {
  const tab = await activeTabOrThrow();
  if (!tab) {
    const e = new Error("No tab is pinned yet");
    e.code = "NoPinnedTab";
    throw e;
  }
  return tab.url?.startsWith("http") ? tab : null;
}

// The tab a read observes. With nothing pinned it borrows the tab the user is
// viewing, so the commands that follow act on the page this read reported. A
// borrow is a pin move, so an armed monitor follows it as it follows every other.
async function resolveTabForRead() {
  const tab = await activeTabOrThrow();
  if (tab) return tab.url?.startsWith("http") ? tab : null;
  const viewed = await viewedTab();
  if (!viewed?.url?.startsWith("http")) return null;
  pinTab(viewed.id, { borrowed: true });
  await rearmNetworkMonitor(viewed.id);
  return viewed;
}

export {
  acceptDialogs,
  PROBE_MS,
  activeDocument,
  activeFrameId,
  activeTabBorrowed,
  activeTabId,
  activeTabOrThrow,
  annotationPaintMs,
  applyHostConfig,
  cdpSendMs,
  currentPin,
  enterTab,
  enterFrame,
  ensureRestored,
  forgetTab,
  inNamedTab,
  leaveFrame,
  isAgentTab,
  leaveTab,
  monitoringState,
  navigationTimeoutMs,
  observedDocument,
  pageLimitMs,
  pin,
  pinTab,
  recordObservedDocument,
  recordOpenedTab,
  resolveActiveTab,
  resolveTabForRead,
  restorePin,
  saveMonitoringState,
  setActiveFrameId,
  setCommandLimit,
  settleMs,
  sleep,
  unpinTab,
  viewedTab,
  within,
};
