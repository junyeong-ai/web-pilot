// When a page that was loaded or acted on has shown what it was going to.
// Mirrors transport/local/settle.rs, which says why and by which rule.

import { PROBE_MS, activeFrameId, settleMs, sleep } from "./session.js";
import { cdpSend, withCdp } from "./cdp.js";
import { ensureBridge, sendToContentOnce } from "./content.js";

const STILL_MS = 300;
const STILL_BESIDE_OTHERS_MS = 500;
const STILL_BESIDE_CONTENT_MS = 2000;
const LOOK_AGAIN_MS = 50;

// The requests of the tab a command works in. `follow` goes over to another tab when the
// command does, `late` when its page was loading before, and `stop` lets the last one go.
function requestFollower() {
  let current = null;
  const stop = async () => {
    await current?.stop();
    current = null;
  };
  return {
    async follow(tabId, { late = false } = {}) {
      if (current?.tabId === tabId) return;
      await stop();
      current = await followRequests(tabId, late);
    },
    // Wait until the page has settled, for as long as the `settle` setting allows.
    // Returns whether it was still loading then; a page not followed is read at once.
    settle: async () => (await current?.settle()) ?? false,
    stop,
  };
}

// A tab that takes no debugger is judged by its text alone.
async function followRequests(tabId, late) {
  const content = new Set();
  const others = new Set();
  let contentEnded = -Infinity;
  const onEvent = (source, method, params) => {
    if (source.tabId !== tabId || source.sessionId) return;
    if (method === "Network.requestWillBeSent") {
      const { requestId, type, request } = params;
      if (!["XHR", "Fetch", "Script"].includes(type) || !request.url.startsWith("http")) return;
      (type === "Script" || request.isSameSite ? content : others).add(requestId);
    } else if (method === "Network.loadingFinished" || method === "Network.loadingFailed") {
      others.delete(params.requestId);
      if (content.delete(params.requestId)) contentEnded = Date.now();
    }
  };
  chrome.debugger.onEvent.addListener(onEvent);
  let stop;
  const stopped = new Promise((resolve) => { stop = resolve; });
  let attached;
  await new Promise((ready) => {
    attached = withCdp(tabId, async (tid) => {
      await cdpSend(tid, "Network.enable", { maxTotalBufferSize: 0, maxResourceBufferSize: 0 });
      ready();
      await stopped;
      await cdpSend(tid, "Network.disable").catch(() => {});
    }).catch(ready);
  });

  const settled = (still, blank) => {
    let needed = STILL_MS;
    if (others.size > 0) needed = STILL_BESIDE_OTHERS_MS;
    if (content.size > 0 || late) needed = STILL_BESIDE_CONTENT_MS;
    if (blank) needed = content.size + others.size > 0 ? Infinity : STILL_BESIDE_CONTENT_MS;
    return still >= needed && Date.now() - contentEnded >= STILL_MS;
  };

  return {
    tabId,
    async settle() {
      const began = Date.now();
      for (;;) {
        const asked = Date.now();
        // No answer comes while a document gives way to the next one.
        const text = await ensureBridge(tabId, activeFrameId)
          .then(() => sendToContentOnce(tabId, { type: "textStill" }, activeFrameId, PROBE_MS))
          .catch(() => null);
        if (text && settled(text.for_ms, text.blank)) return false;
        const left = began + settleMs() - Date.now();
        if (left <= 0) return true;
        const pause = Math.min(Math.max(LOOK_AGAIN_MS, 4 * (Date.now() - asked)), 5 * LOOK_AGAIN_MS);
        await sleep(Math.min(pause, left));
      }
    },
    async stop() {
      chrome.debugger.onEvent.removeListener(onEvent);
      stop();
      await attached;
    },
  };
}

export { requestFollower };
