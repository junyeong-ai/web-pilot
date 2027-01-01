// Content-script link: bridge injection and request/response messaging.
// Mirrors the invoke_bridge / isolated-world bridge half of
// transport/local/mod.rs — here the manifest content script is the bridge's
// isolated world; ensureBridge just guarantees it is injected.

import { acceptDialogs, sleep } from "./session.js";
import { askFrames, inject } from "./inject.js";
import { err, heldFrameErr, thrown } from "./errors.js";

// Put the page-side dialog handler (`content/dialogs.js`, which headless runs
// too) into `frames`, answering as `accept` says. Best-effort: a frame that
// refuses injection keeps its native dialogs. A held frame is told too: it must
// not go on accepting once it is free.
async function installDialogHandler(tabId, frames, accept = acceptDialogs()) {
  await askFrames(tabId, frames, [
    { world: "MAIN", files: ["content/dialogs.js"] },
    {
      world: "MAIN",
      func: (answer) => {
        window.__webpilot_accept_dialogs = answer;
      },
      args: [accept],
    },
  ], { skipHeld: false });
}

// A bridge call (capture, wait, dom get/set) routed to a since-vanished iframe
// must read as FrameNotFound (exit 4 → recapture), not the BridgeUnavailable
// (exit 3 → infra) a failed injection into a missing frame would otherwise
// produce. The main frame (0) exists as long as the tab does, so only sub-frames
// are probed. Pass an already-fetched `frames` list to avoid a redundant
// getAllFrames. Mirrors headless `bridge_context_id`, which is FrameNotFound for
// an unmapped active frame.
async function frameVanishedError(tabId, frameId, frames = null) {
  if (frameId === 0) return null;
  // getAllFrames resolves `null` (not a rejection) when the tab is gone, so the
  // `.catch` alone would not guard it — the `list &&` does.
  const list = frames || (await chrome.webNavigation.getAllFrames({ tabId }).catch(() => null));
  if (list && list.some((f) => f.frameId === frameId)) return null;
  // A non-array result means the TAB could not be probed at all — split it the
  // way ensureBridge does (a gone tab makes any frame answer moot): a closed
  // tab is TabNotFound, the root cause the agent must recover from via `tab`,
  // not a FrameNotFound that would send it recapturing frames on a tab that no
  // longer exists. A live tab whose frame list simply no longer carries this
  // frame stays FrameNotFound (exit 4 → recapture); never a thrown TypeError.
  if (!Array.isArray(list)) {
    const tab = await chrome.tabs.get(tabId).catch(() => null);
    if (!tab) {
      return err("TabNotFound", `Tab not found: ${tabId}`, {
        tab_id: String(tabId),
      });
    }
  }
  const sel = `frame ${frameId}`;
  return err("FrameNotFound", `Frame not found: ${sel}`, { selector: sel });
}

async function ensureBridge(tabId, frameId = 0) {
  const start = Date.now();
  let held = false;
  for (let attempt = 0; attempt < 3; attempt++) {
    try {
      await injectBridge(tabId, frameId);
      held = false;
    } catch (e) {
      held = e.code === "Timeout";
    }

    await sleep(50 + attempt * 100);
    try {
      const pong = await Promise.race([
        chrome.tabs.sendMessage(tabId, { type: "ping" }, { frameId }),
        new Promise((_, r) => setTimeout(() => r(new Error("ping timeout")), 2000)),
      ]);
      if (pong?.ok) return;
    } catch {}
    console.warn(`[WebPilot] Bridge verify failed (attempt ${attempt + 1}/3, tab=${tabId}, frame=${frameId})`);
  }
  // Callers resolve the tab and probe the frame BEFORE calling here, but
  // either can vanish in the async gap (the pinned tab closes; an iframe
  // navigates away) — and then every inject/ping above failed for a reason
  // that is NOT infra. Re-probe at the failure point, tab first (a gone tab
  // makes any frame answer moot): a closed tab is TabNotFound and a gone
  // frame is FrameNotFound (both exit 4 → recover). One that exists and does not
  // run the injection is held (exit 5), which leaves BridgeUnavailable (exit 3 →
  // infra) for one that ran it and still has no bridge — the same split the
  // headless transport makes.
  const tab = await chrome.tabs.get(tabId).catch(() => null);
  if (!tab) {
    const te = new Error(`Tab not found: ${tabId}`);
    te.code = "TabNotFound";
    te.data = { tab_id: String(tabId) };
    throw te;
  }
  const gone = await frameVanishedError(tabId, frameId);
  if (gone) throw thrown(gone);
  if (held) throw thrown(heldFrameErr(tabId, frameId, Date.now() - start));
  // Chrome shows its own error page in place of a document that failed to load, and
  // keeps extensions out of it.
  const frame = await chrome.webNavigation.getFrame({ tabId, frameId }).catch(() => null);
  if (frame?.errorOccurred) {
    throw thrown(err("NavigationFailed", "The page did not load", { url: frame.url, reason: "the page did not load" }));
  }
  const e = new Error("Page is not responding — try reloading the page");
  e.code = "BridgeUnavailable";
  throw e;
}

const BRIDGE_FILES = ["vendor/semantics.js", "content/bridge.js"];

function injectBridge(tabId, frameId) {
  return inject({ target: { tabId, frameIds: [frameId] }, files: BRIDGE_FILES }, 3000);
}

async function injectBridgeOnly(tabId, frameId = 0) {
  try {
    await injectBridge(tabId, frameId);
  } catch {}
}

const SEND_TIMEOUT_MSG = "Page did not respond in time";

// One-shot bridge send with NO re-inject retry. The wait re-arm loop in
// query.js runs its own frame-probe + ensureBridge + remaining-budget
// accounting per round, so the generic retry below — which re-sends with the
// FULL original budget — would overshoot the agent's deadline.
async function sendToContentOnce(tabId, message, frameId = 0, timeoutMs = 10000) {
  const answer = await Promise.race([
    chrome.tabs.sendMessage(tabId, message, { frameId }),
    new Promise((_, r) => setTimeout(() => r(new Error(SEND_TIMEOUT_MSG)), timeoutMs)),
  ]);
  // Chrome resolves to nothing when the document goes away before it answers.
  if (answer === undefined) throw new Error("The page went away before it answered");
  return answer;
}

async function sendToContent(tabId, message, frameId = 0, timeoutMs = 10000) {
  const sendOnce = () => sendToContentOnce(tabId, message, frameId, timeoutMs);

  try {
    return await sendOnce();
  } catch (firstError) {
    const replaySafe = new Set(["ping", "readPage", "readText", "textStill", "ready", "placeFrames", "pressedFrame", "beginAction", "focusTakesText", "prepareClick", "watchPress", "finishPress", "prepareUpload", "loadPictures", "elementPoint", "viewport", "scrollSettled", "wait", "getHtml", "getText", "getAttr", "getValue", "exportStorage"]);
    if (!replaySafe.has(message.type)) {
      const operation = message.action?.kind || message.type;
      throw Object.assign(new Error(`Execution outcome unknown for ${operation}; observe before retrying`), {
        code: "OutcomeUnknown", data: { operation, reason: String(firstError) },
      });
    }
    try {
      await ensureBridge(tabId, frameId);
    } catch (e) {
      // A TYPED re-inject failure is the root cause — FrameNotFound (the
      // frame vanished; exit 4 → recapture) or BridgeUnavailable (exit 3) —
      // and outranks the untyped first send error, which would collapse to
      // Other. Only an untyped throw falls back to the original failure.
      if (e?.code) throw e;
      throw firstError;
    }
    return await sendOnce();
  }
}

// The bridge's answer to `message`; what it refuses is thrown.
async function askContent(tabId, message, frameId) {
  const answer = await sendToContent(tabId, message, frameId);
  if (answer.success === false) throw thrown(answer.error);
  return answer;
}

export { BRIDGE_FILES, askContent, ensureBridge, frameVanishedError, injectBridgeOnly, installDialogHandler, sendToContent, sendToContentOnce };
