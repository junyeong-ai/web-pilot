// Debugger transport: attach and command send.
// Mirrors crates/webpilot-cli/src/cdp.rs.

import { cdpSendMs, within } from "./session.js";

const CDP_VERSION = "1.3";

// Tab id → its attached debugger: how many callers use it, and when it is ready. A
// command that needs it while another part of the same command holds it shares it,
// since Chrome refuses a second attach. Commands run one at a time (host.js), so the
// banner Chrome shows for it goes away between them.
const debuggers = new Map();
const detaching = new Map();

async function withCdp(tabId, fn) {
  let held = debuggers.get(tabId);
  if (!held) {
    const free = detaching.get(tabId) ?? Promise.resolve();
    held = { users: 0, ready: free.then(() => chrome.debugger.attach({ tabId }, CDP_VERSION)) };
    debuggers.set(tabId, held);
  }
  held.users += 1;
  try {
    await held.ready;
    return await fn(tabId);
  } finally {
    held.users -= 1;
    if (held.users === 0) {
      debuggers.delete(tabId);
      const detached = chrome.debugger.detach({ tabId }).catch(() => {});
      detaching.set(tabId, detached);
      await detached;
      detaching.delete(tabId);
    }
  }
}

// `sessionId` addresses a child session the tab's debugger attached — a
// cross-site iframe rendered in a process of its own; without it the command
// goes to the tab's own session. A renderer held by a script never answers, and a
// wait without a limit would hold every later command (inject.js).
async function cdpSend(tabId, method, params = {}, sessionId, limitMs = cdpSendMs()) {
  const target = sessionId ? { tabId, sessionId } : { tabId };
  return within(chrome.debugger.sendCommand(target, method, params), limitMs, method);
}

// The protocol error a command was answered with: `chrome.debugger` rejects with
// the error object serialized as the message. Any other rejection (the session
// detached, the tab closed) means no answer arrived.
function protocolError(error) {
  try {
    const parsed = JSON.parse(error?.message);
    return typeof parsed?.code === "number" && typeof parsed.message === "string" ? parsed : null;
  } catch {
    return null;
  }
}

// The targeted context no longer resolves, so the call never started and may be
// re-issued (headless `ContextGone`).
function isStaleContext(error) {
  return /Cannot find context with specified id/.test(protocolError(error)?.message ?? "");
}

// An effect whose command was rejected either never ran — the browser answered
// with a protocol error — or may have: no answer arrived, or the document was torn
// down mid-call (headless `unconfirmed_effect`). Only the second is OutcomeUnknown.
async function cdpSendEffect(tabId, method, params, operation, sessionId, limitMs) {
  try {
    return await cdpSend(tabId, method, params, sessionId, limitMs);
  } catch (error) {
    const answered = protocolError(error);
    const cutOff = /Execution context was destroyed|Inspected target navigated or closed/.test(answered?.message ?? "");
    if (answered && !cutOff) throw error;
    throw Object.assign(new Error(`Execution outcome unknown for ${operation}; observe before retrying`), {
      code: "OutcomeUnknown", data: { operation, reason: String(error?.message ?? error) },
    });
  }
}

// Enable the Runtime domain with Chrome's native console buffer discarded first.
// `Runtime.enable` REPLAYS that buffer, and Chrome keeps every console argument
// unclipped and unbounded — but WebPilot reads console only through its MAIN-world
// hook (`window.__webpilot_console`), never this buffer, so the replay is pure
// overhead (re-transferred on every enable, plus unbounded Chrome memory). The
// discard is best-effort; the enable is the operation. The browser-mode twin of
// headless `reemit_execution_contexts` / the connect-time prime in mod.rs, so the
// discard-before-enable invariant holds in BOTH modes.
async function cdpEnableRuntime(tabId, sessionId) {
  cdpSend(tabId, "Runtime.discardConsoleEntries", {}, sessionId).catch(() => {});
  await cdpSend(tabId, "Runtime.enable", {}, sessionId);
}

// Toggle the domain so existing contexts re-announce into our listener,
// discarding the console buffer between (see `cdpEnableRuntime`).
async function cdpReemitContexts(tabId) {
  await cdpSend(tabId, "Runtime.disable", {});
  await cdpEnableRuntime(tabId);
}

export { cdpSend, cdpSendEffect, cdpEnableRuntime, cdpReemitContexts, isStaleContext, withCdp };
