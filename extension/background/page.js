// Reading the page for an agent: the frame commands act in and the iframes it shows,
// as one page under one snapshot. Mirrors transport/local/page.rs.
//
// Every frame is read by its own bridge, which alone sees its document. The bridge
// around it says where the `<iframe>` stands, which part of it shows, and which of the
// window's frames it holds; the numbers go on from one frame to the next. The bridge
// the reading started from keeps which frame holds which numbers, so an action finds
// its frame for as long as that document lives.

import { PROBE_MS, activeFrameId, enterFrame, settleMs, sleep } from "./session.js";
import { BRIDGE_FILES, askContent, ensureBridge, sendToContent, sendToContentOnce } from "./content.js";
import { thrown } from "./errors.js";
import { askFrames, tabFrames } from "./inject.js";

const PAGE = { x: 0, y: 0, scaleX: 1, scaleY: 1 };

function originOf(outer, view) {
  return {
    x: outer.x + view.x * outer.scaleX,
    y: outer.y + view.y * outer.scaleY,
    scaleX: outer.scaleX * view.scale_x,
    scaleY: outer.scaleY * view.scale_y,
  };
}

function onPage(origin, { x, y, w, h }) {
  return {
    x: Math.round(origin.x + x * origin.scaleX),
    y: Math.round(origin.y + y * origin.scaleY),
    w: Math.round(w * origin.scaleX),
    h: Math.round(h * origin.scaleY),
  };
}

// Number the controls of the page and read the text around them, in view or
// everywhere.
async function readPage(tabId, { full_page = false, bounds = false, occlusion = false, rows = false } = {}) {
  const { lines, frames, held } = await readFrames(tabId, { type: "readPage", full_page, bounds, occlusion, rows });
  if (held.length > 0) await sendToContent(tabId, { type: "placeFrames", frames: held }, activeFrameId);
  const [{ page }] = frames;
  const inner = frames.slice(1);
  page.lines = lines;
  for (const { origin, page: own } of inner) {
    for (const el of own.elements) if (el.bounds) el.bounds = onPage(origin, el.bounds);
    page.elements.push(...own.elements);
    if (page.outside_view) {
      page.outside_view.controls += own.outside_view.controls;
      page.outside_view.added += own.outside_view.added;
    }
    page.truncated ||= own.truncated;
    page.shadow_truncated ||= own.shadow_truncated;
  }
  page.tab_id = String(tabId);
  return page;
}

// Read all the text of the page.
async function readText(tabId) {
  const { lines, frames } = await readFrames(tabId, { type: "readText" });
  return { lines, truncated: frames.some(({ page }) => page.truncated) };
}

// Whether `condition`, on the text of the page, holds now.
async function textHolds(tabId, { until, value, gone }) {
  const { lines, frames } = await readFrames(tabId, { type: "readText", peek: true });
  if (until === "change") return frames.some(({ page }) => page.changed);
  const normal = (text) => text.replace(/\s+/g, " ").trim().toLowerCase();
  const text = normal(lines.map((line) => (line.parts ?? []).join("")).join(" "));
  return text.includes(normal(value)) !== !!gone;
}

// Wait until the controls of the page answer (`ready` in the bridge). Returns whether it
// was still loading after the longest wait.
async function awaitReady(tabId) {
  // A page that goes away meanwhile leaves the action to find that out.
  const answer = await sendToContent(tabId, { type: "ready", limit_ms: settleMs() }, activeFrameId, settleMs() + PROBE_MS).catch(() => null);
  return answer?.loading === true;
}

// Tell the page that an action begins, and act in the frame that holds element `index`
// of the snapshot until `leaveFrame`.
async function beginAction(tabId, index, snapshot_id) {
  if (index == null) {
    // A key goes to whatever has the focus, also where no bridge runs.
    await sendToContentOnce(tabId, { type: "beginAction" }, activeFrameId).catch(() => {});
    return;
  }
  enterFrame(await frameHolding(tabId, index, snapshot_id));
}

// The frame that holds element `index` of the snapshot taken in the frame commands
// act in.
async function frameHolding(tabId, index, snapshot_id) {
  await ensureBridge(tabId, activeFrameId);
  const { frame } = await askContent(tabId, { type: "beginAction", index, snapshot_id }, activeFrameId);
  return frame ?? activeFrameId;
}

// The frame that a key goes into, or a press at `point` of the page: each document knows
// which of its iframes has the focus, or lies there.
async function pressedFrame(tabId, point) {
  let frame = 0;
  for (;;) {
    const inner = await sendToContentOnce(tabId, { type: "pressedFrame", point }, frame, PROBE_MS).catch(() => null);
    if (!(inner?.position >= 0)) return frame;
    const child = (await framePositions(tabId, frame, new Map([[inner.position, null]]), 0)).get(inner.position);
    if (child === undefined) return frame;
    frame = child;
    ({ point } = inner);
  }
}

// Put `request` to the frame commands act in and, where an iframe stands in its
// lines, to that one in turn.
async function readFrames(tabId, request) {
  await ensureBridge(tabId, activeFrameId);
  const first = await readFrame(tabId, activeFrameId, request);
  const lines = [];
  const held = [];
  const frames = [{ origin: PAGE, page: first }];
  let nextIndex = first.next_index;
  // `wait` looks again by itself.
  const limitMs = request.peek ? 0 : PROBE_MS;
  const positions = new Map([[activeFrameId, await framePositions(tabId, activeFrameId, iframesIn(first.lines), limitMs)]]);
  const queue = first.lines.map((line) => ({ line, frame: activeFrameId, depth: 0, origin: PAGE }));
  while (queue.length > 0) {
    const { line: { parts, heading, iframe: view }, frame, depth, origin } = queue.shift();
    if (!view) {
      lines.push({ parts, heading, depth });
      continue;
    }
    const snapshot = { id: first.snapshot_id, first_index: nextIndex };
    const { child, page, unread } = await readInside(tabId, positions.get(frame), view, { ...request, area: view.area, snapshot, since: first.last_command_at });
    lines.push({ parts, heading, depth, iframe: { url: page?.page_url ?? view.url, title: view.title, unread } });
    if (!page) continue;
    const inner = originOf(origin, view);
    held.push({ frame: child, first: nextIndex, next: page.next_index });
    nextIndex = page.next_index;
    frames.push({ origin: inner, page });
    positions.set(child, await framePositions(tabId, child, iframesIn(page.lines), limitMs));
    queue.unshift(...page.lines.map((line) => ({ line, frame: child, depth: depth + 1, origin: inner })));
  }
  return { lines, frames, held };
}

// A failed reading is a typed error, never an empty page: an agent that reads "no
// controls" on a full page decides on that.
async function readFrame(tabId, frameId, request) {
  const page = await sendToContent(tabId, request, frameId);
  if (page.success === false) throw thrown(page.error);
  return page;
}

// Read the frame `view` shows, one of those at `positions`, or say why it cannot be.
async function readInside(tabId, positions, view, request) {
  if (view.position < 0) return { unread: "it is inside a web component; enter it with frame" };
  const child = positions.get(view.position);
  if (child === undefined) return { unread: "it did not load or does not answer" };
  if (child === null) return { unread: view.loads === "later" ? "it loads once it is scrolled into view" : "it has not loaded yet" };
  try {
    return { child, page: await readFrame(tabId, child, request) };
  } catch (e) {
    return { unread: e.message };
  }
}

// When each iframe in `lines` loads, by its position among the frames of its window.
function iframesIn(lines) {
  return new Map(lines.flatMap(({ iframe }) => (iframe?.position >= 0 ? [[iframe.position, iframe.loads]] : [])));
}

// Ask each frame that `holder` embeds which of its window's frames it is: a map from
// each position in `loads` to its frame, or to null while it is empty and its document
// still to come.
//
// An iframe starts on an empty document and commits its own a moment later, so a page
// read as soon as it has loaded can run ahead of it: one that loads now is waited for,
// up to `limitMs`.
async function framePositions(tabId, holder, loads, limitMs) {
  if (loads.size === 0) return new Map();
  const deadline = Date.now() + limitMs;
  for (;;) {
    const children = (await tabFrames(tabId)).filter((f) => f.parentFrameId === holder);
    const answers = await askFrames(tabId, children, [
      { files: BRIDGE_FILES },
      { func: () => window.__webpilot_handle({ type: "framePosition" }) },
    ]);
    const positions = new Map();
    let loading = false;
    answers.forEach(({ answered, result }, i) => {
      const { frameId, url, errorOccurred } = children[i];
      if (!result) {
        // A held one is not waited for again, nor one that takes no script: an error
        // page, or a page of another extension.
        loading ||= answered && !errorOccurred && /^(https?:|about:|$)/.test(url);
      } else if (loads.has(result.position)) {
        const when = loads.get(result.position);
        const empty = url === "about:blank" && when !== null;
        loading ||= result.loading || (empty && when === "now");
        positions.set(result.position, empty ? null : frameId);
      }
    });
    if (!loading || Date.now() >= deadline) return positions;
    await sleep(50);
  }
}

export { awaitReady, beginAction, frameHolding, pressedFrame, readPage, readText, textHolds };
