// Reading the page for an agent: the frame commands act in and the iframes it shows,
// as one page under one snapshot. Mirrors transport/local/page.rs.
//
// Every frame is read by its own bridge, which alone sees its document. The bridge
// around it says where the `<iframe>` stands, which part of it shows, and which of the
// window's frames it holds; the numbers go on from one frame to the next. The bridge
// the reading started from keeps which frame holds which numbers, so an action finds
// its frame for as long as that document lives.

import { PROBE_MS, activeFrameId, enterFrame, sleep } from "./session.js";
import { BRIDGE_FILES, ensureBridge, sendToContent, sendToContentOnce } from "./content.js";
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
async function readPage(tabId, { full_page = false, bounds = false, occlusion = false } = {}) {
  const { lines, frames, held } = await readFrames(tabId, { type: "readPage", full_page, bounds, occlusion });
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
  const answer = await sendToContent(tabId, { type: "beginAction", index, snapshot_id }, activeFrameId);
  if (answer.success === false) throw thrown(answer.error);
  return answer.frame ?? activeFrameId;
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
  const positions = new Map();
  const queue = first.lines.map((line) => ({ line, frame: activeFrameId, depth: 0, origin: PAGE }));
  while (queue.length > 0) {
    const { line: { parts, heading, iframe: view }, frame, depth, origin } = queue.shift();
    if (!view) {
      lines.push({ parts, heading, depth });
      continue;
    }
    const snapshot = { id: first.snapshot_id, first_index: nextIndex };
    const { child, page, unread } = await readInside(tabId, frame, view, { ...request, area: view.area, snapshot, since: first.last_command_at }, positions);
    lines.push({ parts, heading, depth, iframe: { url: page?.page_url ?? view.url, title: view.title, unread } });
    if (!page) continue;
    const inner = originOf(origin, view);
    held.push({ frame: child, first: nextIndex, next: page.next_index });
    nextIndex = page.next_index;
    frames.push({ origin: inner, page });
    queue.unshift(...page.lines.map((line) => ({ line, frame: child, depth: depth + 1, origin: inner })));
  }
  return { lines, frames, held };
}

// A failed reading is a typed error, never an empty page: an agent that reads "no
// controls" on a full page decides on that.
async function readFrame(tabId, frameId, request) {
  const page = await sendToContent(tabId, request, frameId);
  if (page?.success === false) throw thrown(page.error);
  return page;
}

// Read the frame `view` shows, one of `frame`'s, or say why it cannot be.
async function readInside(tabId, frame, view, request, positions) {
  if (view.position < 0) return { unread: "it is inside a web component; enter it with frame" };
  if (!positions.has(frame)) positions.set(frame, await framePositions(tabId, frame, view));
  const child = positions.get(frame).get(view.position);
  if (child == null) return { unread: "it did not load or does not answer" };
  try {
    return { child, page: await readFrame(tabId, child, request) };
  } catch (e) {
    return { unread: e.message };
  }
}

// Ask each frame that `holder` embeds which of its window's frames it is: a map from
// the position to the frame.
//
// An iframe starts on an empty document and commits its own a moment later, so a page
// read as soon as it has loaded can run ahead of it: while one that `view`'s document
// names a URL for has not loaded, it is waited for, up to PROBE_MS.
async function framePositions(tabId, holder, view) {
  const deadline = Date.now() + PROBE_MS;
  for (;;) {
    const children = (await tabFrames(tabId)).filter((f) => f.parentFrameId === holder);
    const answers = await askFrames(tabId, children, [
      { files: BRIDGE_FILES },
      { func: () => window.__webpilot_handle({ type: "framePosition" }) },
    ]);
    // A held one is not waited for again, nor one that takes no script: an error page,
    // or a page of another extension.
    const loading = answers.some(({ answered, result }, i) => {
      const { url, errorOccurred } = children[i];
      if (result) return result.loading || (url === "about:blank" && !!view.url);
      return answered && !errorOccurred && /^(https?:|about:|$)/.test(url);
    });
    if (!loading || Date.now() >= deadline) {
      return new Map(answers.flatMap(({ result }, i) => (result ? [[result.position, children[i].frameId]] : [])));
    }
    await sleep(50);
  }
}

export { beginAction, frameHolding, readPage, readText, textHolds };
