// Keep a page the user does not see drawing while a command works on it.

import { PROBE_MS } from "./session.js";
import { cdpSend, withCdp } from "./cdp.js";
import { askFrames, inject, tabFrames } from "./inject.js";

// Chrome draws no frame of a page in a background tab, or in a window another one
// covers. What the page puts on screen from `requestAnimationFrame` then never
// appears, a transition stays where it was, and a pointer event waits 5 seconds for
// the next frame (measured). Emulating focus makes Chrome draw the page where it
// is; the user's view stays as it is. Nobody takes those frames, though, and on Linux
// the next one then came seconds later, or never for a screenshot (measured). A
// screencast, however small, takes them. Both last until the debugger detaches.
// Headless draws every page (`--disable-backgrounding-occluded-windows`). A page
// that takes no debugger is worked on undrawn.
async function whileDrawing(tabId, fn) {
  if (!(await isHidden(tabId))) return fn();
  let drawing = false;
  try {
    return await withCdp(tabId, async (tid) => {
      await cdpSend(tid, "Emulation.setFocusEmulationEnabled", { enabled: true });
      await cdpSend(tid, "Page.startScreencast", { format: "jpeg", quality: 1, maxWidth: 64, maxHeight: 64 });
      drawing = true;
      await inject({ target: { tabId, frameIds: [0] }, func: catchUp, args: [PROBE_MS] }, PROBE_MS).catch(() => {});
      return fn();
    });
  } catch (e) {
    if (drawing) throw e;
    return fn();
  }
}

async function isHidden(tabId) {
  const main = (await tabFrames(tabId)).filter((f) => f.frameId === 0);
  const [answer] = await askFrames(tabId, main, [{ func: () => document.visibilityState }]);
  return answer?.result === "hidden";
}

// Runs in the page: resolve once it has drawn what waited for a frame, and the
// motion that had stopped has ended.
async function catchUp(limitMs) {
  const frame = () => new Promise((drawn) => requestAnimationFrame(drawn));
  await frame();
  await frame();
  const ending = document
    .getAnimations()
    .filter((a) => a.playState === "running" && Number.isFinite(a.effect?.getComputedTiming().endTime));
  await Promise.race([
    Promise.allSettled(ending.map((a) => a.finished)),
    new Promise((done) => setTimeout(done, limitMs)),
  ]);
}

export { whileDrawing };
