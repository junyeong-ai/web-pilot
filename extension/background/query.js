// Page queries: eval (debugger-routed, CSP-immune), wait, dom get/set, fetch.
// Mirrors transport/local/query.rs.

import { err, exceptionErr, heldFrameErr, lineSafeClip, noPageErr, otherErr, thrown, timeoutErr } from "./errors.js";
import { PROBE_MS, activeFrameId, activeTabId, cdpSendMs, observedDocument, pageLimitMs, resolveActiveTab, resolveTabForRead, sleep } from "./session.js";
import { probeReadyState } from "./navigation.js";
import { cdpSend, cdpSendEffect, cdpEnableRuntime, cdpReemitContexts, isStaleContext, withCdp } from "./cdp.js";
import { ensureBridge, frameVanishedError, sendToContent, sendToContentOnce } from "./content.js";
import { inject } from "./inject.js";
import { readText, textHolds } from "./page.js";
import { whileDrawing } from "./rendering.js";

// ── Eval ───────────────────────────────────────────────────────────────────

// Resolve the CDP execution context of a webNavigation frame's `world`
// ("MAIN" for page eval, "ISOLATED" for the extension's content-script world),
// inside an attached debugger session. Extension frame ids are integers; CDP
// contexts carry opaque frame GUIDs — the bridge between the two id spaces is a
// one-shot nonce: a PRECOMPILED function (no dynamic code, so page CSP cannot
// block it) stamps the chosen world's window, and the context whose global
// carries the stamp is that world's context. URL matching would be ambiguous
// for same-URL sibling frames; the nonce never is, and because the stamp is
// written only in `world`, the matching context is unambiguously that world's
// (no auxData-type guess).
//
// A cross-site iframe renders in a process of its own, which the tab's session
// does not reach. When the frame's process is not the main frame's, the tab's
// debugger attaches each such iframe as a child session — nested ones through
// their parent's — and the stamp is looked for in their contexts too.
//
// Returns `{ contextId, frameId, sessionId, sessions }`: the `uniqueContextId`
// to evaluate in; the CDP `frameId` for frame-scoped calls such as
// Accessibility.getFullAXTree; the child session both belong to (undefined for
// the tab's own); and every child session attached on the way, by id, with its
// parent session and the frame it renders — the chain `framePlacement` walks.
// Null when no context carries the stamp.
async function resolveFrameWorld(tid, tabId, frameId, world) {
  const contexts = [];
  const sessions = new Map();
  const attached = [];
  const onEvent = (source, method, params) => {
    if (source.tabId !== tabId) return;
    if (method === "Runtime.executionContextCreated") {
      contexts.push({ context: params.context, sessionId: source.sessionId });
    } else if (method === "Target.attachedToTarget" && params.targetInfo?.type === "iframe") {
      sessions.set(params.sessionId, { parent: source.sessionId, frameId: params.targetInfo.targetId });
      attached.push(params.sessionId);
    }
  };
  chrome.debugger.onEvent.addListener(onEvent);
  // Both the property KEY and its value are unique per probe: a fixed key
  // would clobber (and on cleanup, delete) a page's own property of that name.
  const nonce = `wp-${Date.now()}-${Math.random().toString(36).slice(2)}`;
  const key = `__wp_probe_${nonce}`;
  try {
    // Toggle the domain so existing contexts re-announce into our listener.
    await cdpReemitContexts(tid);
    try {
      await inject({
        target: { tabId, frameIds: [frameId] },
        world,
        func: (k, n) => { window[k] = n; },
        args: [key, nonce],
      }, PROBE_MS);
    } catch (e) {
      if (e.code === "Timeout") throw thrown(heldFrameErr(tabId, frameId, PROBE_MS));
      // The frame was removed (or its world is unreachable) before we could
      // stamp it — surface as FrameNotFound (null → handleEval), matching the
      // headless boundary, rather than letting the raw scripting error escape
      // as a generic Other/exit 1.
      return null;
    }
    if (await rendersElsewhere(tabId, frameId)) {
      // Off first: Chrome announces an iframe only as it attaches it, and another
      // part of this command may have had them attached.
      await cdpSend(tid, "Target.setAutoAttach", { ...AUTO_ATTACH, autoAttach: false });
      await cdpSend(tid, "Target.setAutoAttach", AUTO_ATTACH);
    }
    const deadline = Date.now() + PROBE_MS;
    const probed = new Set();
    while (Date.now() < deadline) {
      // A child attached since the last pass attaches its own children and
      // announces its contexts. It is not waited for: it may be held.
      for (const sessionId of attached.splice(0)) {
        cdpSend(tid, "Target.setAutoAttach", AUTO_ATTACH, sessionId).catch(() => {});
        cdpEnableRuntime(tid, sessionId).catch(() => {});
      }
      const matches = [];
      for (const { context: c, sessionId } of contexts) {
        // A context with no string uniqueId can't be addressed unambiguously
        // (omitting it would silently target the default context), so skip it —
        // the headless listener applies the same guard before mapping.
        if (typeof c.uniqueId !== "string" || probed.has(c.uniqueId)) continue;
        probed.add(c.uniqueId);
        const r = await cdpSend(tid, "Runtime.evaluate", {
          expression: `window[${JSON.stringify(key)}]`,
          uniqueContextId: c.uniqueId,
          returnByValue: true,
        }, sessionId, deadline - Date.now()).catch(() => null);
        // Return the uniqueContextId, not the reusable integer id: it stays
        // valid across a renderer swap and can never resolve to a different
        // context that reused the integer.
        if (r?.result?.value === nonce) matches.push({ c, sessionId });
      }
      // Exactly one context must carry the nonce. The stamp is written only in
      // the targeted frame+world, so a second match means a same-origin page
      // copied the probe global across windows to spoof the target — refuse to
      // guess which is real rather than returning the wrong frame's context.
      if (matches.length === 1) {
        const { c, sessionId } = matches[0];
        return { contextId: c.uniqueId, frameId: c.auxData?.frameId ?? null, sessionId, sessions };
      }
      if (matches.length > 1) return null;
      await sleep(25);
    }
    return null;
  } finally {
    chrome.debugger.onEvent.removeListener(onEvent);
    inject({
      target: { tabId, frameIds: [frameId] },
      world,
      func: (k) => { delete window[k]; },
      args: [key],
    }).catch(() => {});
  }
}

const AUTO_ATTACH = { autoAttach: true, waitForDebuggerOnStart: false, flatten: true };

// Whether another process than the main frame's renders `frameId` or a frame it
// sits in. Chrome then gives it a session of its own, even one that is back on the
// main frame's site.
async function rendersElsewhere(tabId, frameId) {
  const frames = await chrome.webNavigation.getAllFrames({ tabId }).catch(() => null) ?? [];
  const byId = new Map(frames.map((frame) => [frame.frameId, frame]));
  const main = byId.get(0)?.processId;
  for (let frame = byId.get(frameId); frame; frame = byId.get(frame.parentFrameId)) {
    if (frame.processId !== main) return true;
  }
  return false;
}

// The `<iframe>` that holds `frameId`, as the session of the document it is in
// reports it: its backendNodeId, and the corners of its content box.
async function iframeBox(tid, frameId, sessionId) {
  const owner = (await cdpSend(tid, "DOM.getFrameOwner", { frameId }, sessionId)).backendNodeId;
  const content = (await cdpSend(tid, "DOM.getBoxModel", { backendNodeId: owner }, sessionId))?.model?.content;
  if (!Array.isArray(content) || content.length !== 8) {
    throw thrown(err("InvalidArgument", "the frame's <iframe> has no layout box"));
  }
  return { owner, content };
}

// Where the viewport of the active frame sits. The bridge measures points in its
// own frame's viewport, while a session's hit tests take its document's and input
// events the tab's: `inSession` and `onPage` turn the one into the others.
// `boundaries` are the `<iframe>`s between the frame's session and the tab,
// innermost first: for each, the session of the document that holds it (undefined
// for the tab's), its backendNodeId there, and the origin of its content box.
// Headless `FramePlacement` is the twin.
async function framePlacement(tid, tabId) {
  const resolved = await resolveFrameWorld(tid, tabId, activeFrameId, "ISOLATED");
  if (!resolved) throw thrown(err("FrameNotFound", "The frame is unavailable", { selector: String(activeFrameId) }));
  const { frameId, sessionId, sessions } = resolved;
  const root = sessionId ? sessions.get(sessionId).frameId === frameId : activeFrameId === 0;
  const quad = root ? null : (await iframeBox(tid, frameId, sessionId)).content;
  const boundaries = [];
  for (let at = sessionId; at; at = sessions.get(at).parent) {
    const { parent, frameId: child } = sessions.get(at);
    const { owner, content } = await iframeBox(tid, child, parent);
    boundaries.push({ sessionId: parent, owner, x: content[0], y: content[1] });
  }
  // Along the box's own edges, so that a scaled or rotated <iframe> counts.
  const inSession = ({ x, y }, { width, height }) => quad ? {
    x: quad[0] + ((quad[2] - quad[0]) * x) / width + ((quad[6] - quad[0]) * y) / height,
    y: quad[1] + ((quad[3] - quad[1]) * x) / width + ((quad[7] - quad[1]) * y) / height,
  } : { x, y };
  const onPage = (point, viewport) => boundaries.reduce(
    (at, b) => ({ x: at.x + b.x, y: at.y + b.y }),
    inSession(point, viewport),
  );
  return { frameId, sessionId, boundaries, inSession, onPage };
}

// The element at `(x, y)` of a session's viewport, as DOM.getNodeForLocation
// reports it (`backendNodeId`, `frameId`). That call takes document coordinates
// where quads and input events use viewport ones, hence the scroll offset.
async function nodeAt(tid, sessionId, x, y) {
  const metrics = await cdpSend(tid, "Page.getLayoutMetrics", {}, sessionId);
  return cdpSend(tid, "DOM.getNodeForLocation", {
    x: Math.round(x + metrics.cssLayoutViewport.pageX),
    y: Math.round(y + metrics.cssLayoutViewport.pageY),
    includeUserAgentShadowDOM: true,
  }, sessionId);
}

// One evaluation contract for every frame: decide the form by COMPILING
// (`compileScript` parses without evaluating — a runtime
// `throw new SyntaxError(...)` from a valid expression must not run the code
// twice), expression-first so `{a:1}` is an object literal, promise awaited.
// Debugger-routed evaluation is not subject to the page's CSP, so a hardened
// page (`script-src 'self'`) keeps full eval in any frame — headless parity.
// Requires Runtime enabled on the session.
// `frame` is a resolved frame world (`resolveFrameWorld`), or undefined for the
// tab's default context.
async function cdpEval(tid, code, frame) {
  // The form probe compiles WITHOUT a context — a parse (expression vs
  // statements) is context-independent, and compileScript takes only the
  // integer executionContextId, never a uniqueContextId. The real evaluation
  // targets the frame's context by its stable uniqueContextId, on its session.
  const compiled = await cdpSend(tid, "Runtime.compileScript", {
    expression: `(${code})`,
    sourceURL: "webpilot://eval-form-probe",
    persistScript: false,
  });
  const form = compiled.exceptionDetails ? code : `(()=>(${code}))()`;
  const ev = await cdpSendEffect(tid, "Runtime.evaluate", {
    expression: form,
    returnByValue: true,
    awaitPromise: true,
    ...(frame ? { uniqueContextId: frame.contextId } : {}),
  }, "eval", frame?.sessionId, pageLimitMs(cdpSendMs()));
  if (ev.exceptionDetails) {
    const msg = ev.exceptionDetails.exception?.description || ev.exceptionDetails.text || "JS exception";
    return { success: false, error: otherErr(msg) };
  }
  return { success: true, result: JSON.stringify(decodeRemoteObject(ev.result)) };
}

// Faithfully render a CDP RemoteObject. CDP omits `value` for results JSON
// cannot carry — `undefined`, `NaN`/`±Infinity`/`-0`, `BigInt`, functions,
// symbols. Collapsing them to `null` would tell the agent the page returned
// `null` when it did not. Fall back to the engine's own rendering (the
// `unserializableValue` literal, the bare `undefined`, or the `description`),
// and only a genuinely empty object to `null`. Mirrors the headless
// `decode_eval_result`. `"value" in remote` (not truthiness) keeps a real
// `null`/`0`/`false`/`""` intact.
function decodeRemoteObject(remote) {
  if (remote && "value" in remote) return remote.value;
  if (typeof remote?.unserializableValue === "string") return remote.unserializableValue;
  if (remote?.type === "undefined") return "undefined";
  return typeof remote?.description === "string" ? remote.description : null;
}

async function handleEval(command) {
  const tab = await resolveActiveTab();
  if (!tab) return { type: "Eval", success: false, error: noPageErr() };

  try {
    const r = await whileDrawing(tab.id, () => withCdp(tab.id, async (tid) => {
      await cdpEnableRuntime(tid);
      // Main world: no switched frame — evaluate against the default context.
      if (activeFrameId === 0) {
        return cdpEval(tid, command.code, undefined);
      }
      // A switched frame's MAIN-world context id can go stale between resolution
      // and the evaluate if the frame navigates in that window — the evaluate then
      // fails with "Cannot find context with specified id" BEFORE running any code.
      // Re-resolve and retry ONCE (headless `eval_in_active` does the same). A
      // mid-flight "Execution context was destroyed" is NOT retried: user code may
      // have run, so re-issuing would double a side effect.
      for (let attempt = 0; ; attempt++) {
        const frame = await resolveFrameWorld(tid, tab.id, activeFrameId, "MAIN");
        if (frame == null) {
          return {
            success: false,
            error: err(
              "FrameNotFound",
              `frame ${activeFrameId} has no reachable execution context`,
              { frame_id: String(activeFrameId) },
            ),
          };
        }
        try {
          return await cdpEval(tid, command.code, frame);
        } catch (e) {
          if (attempt === 0 && isStaleContext(e)) {
            continue;
          }
          throw e;
        }
      }
    }));
    return { type: "Eval", tab_id: String(tab.id), ...r };
  } catch (e) {
    return { type: "Eval", success: false, error: exceptionErr(e) };
  }
}

// ── Wait ───────────────────────────────────────────────────────────────────

// How to cancel each wait that runs here rather than in the page.
const waits = new Map();
const WAIT_CANCELLED = Symbol("wait-cancelled");
const TAB_CLOSED = Symbol("tab-closed");

async function handleWait(command) {
  const tab = await resolveTabForRead();
  if (!tab) return { type: "Wait", success: false, error: noPageErr() };
  return whileDrawing(tab.id, () => waitIn(tab, command));
}

async function waitIn(tab, command) {
  const cond = command.condition || { until: "idle" };
  // `?? `, not `|| `: a zero timeout is a valid "poll once, don't wait" request
  // that headless preserves, so coercing 0 to the 10s default here would make
  // the two modes diverge. Clamp at the `setTimeout` ceiling (i32::MAX ms,
  // ~24.8 days): a larger value silently overflows the in-page timer and fires
  // immediately (a false instant timeout) — the headless `do_wait` clamps the
  // same value (where it also prevents an Instant-overflow panic), so the two
  // modes agree on a degenerate timeout too.
  const timeoutMs = Math.min(command.timeout_ms ?? 10000, 0x7fffffff);

  if (cond.until === "navigation") {
    // The headless `next_document_loaded` rule: a document other than the one
    // the previous command left the tab on completes. The main frame may hold
    // one already, committed between the two commands, or commit one during the
    // wait; pairing the completion with that document's `documentId` keeps the
    // pending load of the document the agent already saw, such as one held by a
    // slow image, from passing for a navigation. `webNavigation` reports every
    // scheme, where a `tabs.onUpdated` + `http` filter would miss a non-http
    // document.
    const seen = observedDocument(tab.id);
    let committedListener;
    let completedListener;
    let removedListener;
    let timer;
    try {
      const already = await Promise.race([
        new Promise((resolve) => {
          let awaited = null;
          committedListener = (d) => {
            if (d.tabId === tab.id && d.frameId === 0) awaited = d.documentId;
          };
          completedListener = (d) => {
            if (d.tabId === tab.id && d.frameId === 0 && d.documentId === awaited) resolve(false);
          };
          chrome.webNavigation.onCommitted.addListener(committedListener);
          chrome.webNavigation.onCompleted.addListener(completedListener);
          // Probed once the listeners are on, so a completion between the probe
          // and the wait still settles it.
          if (seen) {
            chrome.webNavigation
              .getFrame({ tabId: tab.id, frameId: 0 })
              .then(async (frame) => {
                const current = frame?.documentId;
                if (!current || current === seen || awaited !== null) return;
                awaited = current;
                if ((await probeReadyState({ tabId: tab.id, documentIds: [current] })) === "complete") resolve(true);
              })
              .catch(() => {});
          }
        }),
        // The pinned tab can CLOSE during the wait (window.close() in a load
        // handler, the user closing it) — the awaited navigation then cannot
        // ever complete, and sitting out the full timeout to report `Timeout`
        // would tell the agent "navigation didn't finish" when the truth is
        // "the tab is gone" (exit 4 → recover via `tab`).
        new Promise((_, rej) => {
          removedListener = (closedId) => {
            if (closedId === tab.id) rej(TAB_CLOSED);
          };
          chrome.tabs.onRemoved.addListener(removedListener);
        }),
        new Promise((_, rej) => { timer = setTimeout(() => rej(Symbol("navigation-timeout")), timeoutMs); }),
        new Promise((_, rej) => {
          if (command.request_id != null) waits.set(command.request_id, () => rej(WAIT_CANCELLED));
        }),
      ]);
      return { type: "Wait", success: true, already };
    } catch (e) {
      if (e === WAIT_CANCELLED) return { type:"Wait", success:false, error:otherErr("Wait cancelled") };
      if (e === TAB_CLOSED) {
        return {
          type: "Wait",
          success: false,
          error: err("TabNotFound", `Tab not found: ${tab.id}`, { tab_id: String(tab.id) }),
        };
      }
      return { type: "Wait", success: false, error: timeoutErr("navigation", timeoutMs) };
    } finally {
      clearTimeout(timer);
      waits.delete(command.request_id);
      if (committedListener) chrome.webNavigation.onCommitted.removeListener(committedListener);
      if (completedListener) chrome.webNavigation.onCompleted.removeListener(completedListener);
      if (removedListener) chrome.tabs.onRemoved.removeListener(removedListener);
    }
  }

  // `selector` and `idle` are watched in the page; text is read here, across the
  // iframes, as a capture reads it. A document navigation mid-poll tears the content script down and
  // rejects the in-flight send — which does not invalidate the wait's intent:
  // the condition may well be satisfied by the NEW document (a redirect landing
  // on the page the agent is waiting for). Re-arm against it with the
  // REMAINING budget (headless re-arms identically; Playwright's selector
  // waits survive navigations the same way). Typed failures from the re-probe
  // — TabNotFound / FrameNotFound / BridgeUnavailable — are root causes and
  // surface immediately; only the untyped port-death class re-arms.
  const deadline = Date.now() + timeoutMs;
  const value = cond.value == null ? "" : ` ${JSON.stringify(cond.value)}`;
  const timedOut = timeoutErr(`wait ${cond.until}${value}${cond.gone ? " --gone" : ""}`, timeoutMs);
  let rearmed = false;
  for (;;) {
    try {
      const frameGone = await frameVanishedError(tab.id, activeFrameId);
      if (frameGone) return { type: "Wait", success: false, error: frameGone };
      let r;
      if (cond.until === "text" || cond.until === "change") {
        r = await watchText(tab.id, cond, deadline, command.request_id);
      } else {
        await ensureBridge(tab.id, activeFrameId);
        const remaining = Math.max(0, deadline - Date.now());
        r = await sendToContentOnce(
          tab.id,
          { type: "wait", request_id: command.request_id, condition: cond, timeout_ms: remaining },
          activeFrameId,
          remaining + 2000,
        );
      }
      if (r.success) return { type: "Wait", success: true, already: r.already && !rearmed };
      // One round knows only what was left of the budget; the agent asked for all of it.
      return { type: "Wait", success: false, error: r.error.code === "Timeout" ? timedOut : r.error };
    } catch (e) {
      // A thrown exception here is the bridge CALL failing, not the wait
      // condition timing out — the real timeout comes back as `r.error` above.
      // Typed = root cause (BridgeUnavailable keeps exit 3, a vanished tab or
      // frame exit 4); untyped past the deadline = the budget is spent, which
      // is the Timeout the in-page timer would have reported. Untyped BEFORE
      // the deadline is the document going away under the poll — re-arm.
      if (e?.code) return { type: "Wait", success: false, error: exceptionErr(e) };
      if (Date.now() >= deadline) return { type: "Wait", success: false, error: timedOut };
      rearmed = true;
    }
  }
}

// Look at the text of the page until `cond` holds, and answer as the bridge does for
// what it watches.
async function watchText(tabId, cond, deadline, request_id) {
  let cancelled = false;
  waits.set(request_id, () => { cancelled = true; });
  try {
    for (let already = true; ; already = false) {
      const began = Date.now();
      if (await textHolds(tabId, cond)) {
        await readText(tabId);
        return { success: true, already };
      }
      if (cancelled) return { success: false, error: otherErr("Wait cancelled") };
      const now = Date.now();
      if (now >= deadline) return { success: false, error: timeoutErr("wait", now - began) };
      await sleep(Math.min(Math.max(100, 4 * (now - began)), deadline - now));
    }
  } finally {
    waits.delete(request_id);
  }
}

// ── DOM property get/set ───────────────────────────────────────────────────

function bridgeMessageForDom(action /* "set"|"get" */, command) {
  const prop = command.property;
  const kind = prop?.kind;
  if (action === "set") {
    if (kind === "html") return { type: "setHtml", selector: command.selector, value: command.value };
    if (kind === "text") return { type: "setText", selector: command.selector, value: command.value };
    if (kind === "attr") return { type: "setAttr", selector: command.selector, attr: prop.name, value: command.value };
  } else {
    if (kind === "html") return { type: "getHtml", selector: command.selector };
    if (kind === "text") return { type: "getText", selector: command.selector };
    if (kind === "attr") return { type: "getAttr", selector: command.selector, attr: prop.name };
  }
  return null;
}

async function handleDomSet(command) {
  const tab = await resolveActiveTab();
  if (!tab) return { type: "CommandResult", success: false, error: noPageErr() };
  const msg = bridgeMessageForDom("set", command);
  if (!msg) return { type: "CommandResult", success: false, error: otherErr("Invalid property") };
  try {
    const frameGone = await frameVanishedError(tab.id, activeFrameId);
    if (frameGone) return { type: "CommandResult", success: false, error: frameGone };
    await ensureBridge(tab.id, activeFrameId);
    const r = await sendToContent(tab.id, msg, activeFrameId);
    return { type: "CommandResult", success: r.success, error: r.error || null };
  } catch (e) {
    return { type: "CommandResult", success: false, error: exceptionErr(e) };
  }
}

async function handleDomGet(command) {
  const tab = await resolveTabForRead();
  if (!tab) return { type: "CommandResult", success: false, error: noPageErr() };
  const msg = bridgeMessageForDom("get", command);
  if (!msg) return { type: "CommandResult", success: false, error: otherErr("Invalid property") };
  try {
    const frameGone = await frameVanishedError(tab.id, activeFrameId);
    if (frameGone) return { type: "CommandResult", success: false, error: frameGone };
    const r = await whileDrawing(tab.id, async () => {
      await ensureBridge(tab.id, activeFrameId);
      return sendToContent(tab.id, msg, activeFrameId);
    });
    return {
      type: "CommandResult",
      // `?? null`, not `|| null`: a DOM value can legitimately be the empty
      // string — `getText` on an empty element, `getAttr` on a present-but-empty
      // attribute (`disabled=""`) — and `""` must survive distinct from `null`
      // (the attribute being absent). `||` would collapse both to `null`, losing
      // the present-empty case and diverging from headless, which keeps `""`.
      success: r.success,
      value: r.value ?? null,
      error: r.error || null,
    };
  } catch (e) {
    return { type: "CommandResult", success: false, error: exceptionErr(e) };
  }
}

// ── Fetch ──────────────────────────────────────────────────────────────────

// The fetch expression, shared in spirit with headless `do_fetch`: it streams
// the response and FAILS LOUD past the byte cap rather than reading an
// unbounded body into the worker (and the NM pipe) — a truncated body returned
// as success would be a silent lie. Returns `{oversize}` when over the limit.
const FETCH_MAX_BODY_BYTES = 10 * 1024 * 1024;
function fetchExpression(command) {
  return `(async () => {
    try {
      const r = await fetch(${JSON.stringify(command.url)}, {
        method: ${JSON.stringify(command.method ?? "GET")},
        // The caller's headers as [name, value] pairs — fetch takes them verbatim;
        // no implied content type. credentials:include keeps the session contract.
        headers: ${JSON.stringify(command.headers ?? [])},
        credentials: "include",
        ${command.body != null ? `body: ${JSON.stringify(command.body)},` : ""}
      });
      const MAX = ${FETCH_MAX_BODY_BYTES};
      const reader = r.body && r.body.getReader();
      if (!reader) return { status: r.status, body: "" };
      const parts = []; let total = 0;
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        total += value.length;
        if (total > MAX) { try { await reader.cancel(); } catch (e) {} return { status: r.status, oversize: MAX }; }
        parts.push(value);
      }
      const merged = new Uint8Array(total); let off = 0;
      for (const p of parts) { merged.set(p, off); off += p.length; }
      let body;
      try { body = new TextDecoder("utf-8", { fatal: true }).decode(merged); }
      catch (e) { return { status: r.status, binary: total }; }
      return { status: r.status, body };
    } catch (e) {
      // The fetch never completed: refused/unresolved host, a blocked request,
      // or a CORS denial. The browser collapses all of these to one opaque
      // message — return THAT (not the V8 stack) as a typed discriminator the
      // handler renders cleanly, exactly as oversize/binary are handled.
      return { neterror: String((e && e.message) || e) };
    }
  })()`;
}

async function handleFetch(command) {
  const tab = await resolveActiveTab();
  if (!tab) return { type: "FetchResult", success: false, error: noPageErr() };
  try {
    const r = await withCdp(tab.id, async (tid) => {
      const code = fetchExpression(command);
      const ev = await cdpSendEffect(tid, "Runtime.evaluate", {
        expression: code, awaitPromise: true, returnByValue: true,
      }, "fetch");
      // The IIFE catches a rejected fetch itself and returns `{ neterror }`, so
      // a surfacing eval exception here is an UNEXPECTED engine-level failure
      // (not the request failing) — raise it rather than returning `undefined`
      // and reporting the misleading "no result". Headless's `evaluate(...)?`
      // propagates the same way.
      if (ev.exceptionDetails) {
        throw new Error(
          ev.exceptionDetails.exception?.description ||
            ev.exceptionDetails.text ||
            "fetch failed",
        );
      }
      return ev.result?.value;
    });
    // A network-level failure (refused/unresolved host, blocked request, CORS
    // denial) caught inside the IIFE. Surface the browser's opaque reason
    // sanitized — never the raw V8 message-with-stack — and keep it the same
    // `Other` class as the oversize/binary guards, so all three render alike.
    if (r.neterror != null) {
      return { type: "FetchResult", success: false, error: err("Other", `fetch could not complete (network failure, blocked request, or CORS denial): ${lineSafeClip(r.neterror)}`) };
    }
    if (r.oversize) {
      return { type: "FetchResult", success: false, error: err("Other", `response body exceeds the ${r.oversize}-byte fetch limit`) };
    }
    // A body that isn't valid UTF-8 is binary; a lossy-decoded string under a
    // success status would be mojibake the agent can't tell from text. Fail
    // loud with the byte count — headless parity.
    if (r.binary != null) {
      return { type: "FetchResult", success: false, error: err("Other", `response body is not valid UTF-8 (${r.binary} bytes); fetch returns text, not binary`) };
    }
    return { type: "FetchResult", success: true, status: r.status, body: r.body };
  } catch (e) {
    return { type: "FetchResult", success: false, error: exceptionErr(e) };
  }
}

async function handleWaitCancel(command) {
  if (waits.has(command.request_id)) {
    waits.get(command.request_id)();
    return { type:"Wait", success:true };
  }
  // Without a live pinned tab there is no wait to cancel: it ran in that tab.
  const tab = activeTabId == null ? null : await chrome.tabs.get(activeTabId).catch(() => null);
  if (tab?.url?.startsWith("http")) await sendToContentOnce(tab.id, { type:"cancelWait", request_id:command.request_id }, activeFrameId);
  return { type:"Wait", success:true };
}

export { cdpEval, framePlacement, handleDomGet, handleDomSet, handleEval, handleFetch, handleWait, handleWaitCancel, nodeAt, resolveFrameWorld };
