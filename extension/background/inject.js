// Script injection into a tab's frames. `chrome.scripting.executeScript` settles
// only once every frame it targets has answered, which one held by a script that
// never finishes does not, and commands run one at a time (host.js): a wait
// without a limit would hold every command after it.

import { PROBE_MS, within } from "./session.js";

// How long a frame the command needs may take to answer.
const INJECT_MS = 10000;

// Inject into frames the command needs; a typed Timeout past `limitMs`.
function inject(injection, limitMs = INJECT_MS) {
  return within(chrome.scripting.executeScript(injection), limitMs, "page script");
}

// Every frame of the tab, or none once it is gone.
async function tabFrames(tabId) {
  return (await chrome.webNavigation.getAllFrames({ tabId }).catch(() => null)) || [];
}

// The documents that left a question unanswered for PROBE_MS, until they answer.
const heldDocuments = new Set();

// Run `injections` in each of `frames`, for a command that needs none of them in
// particular: a held frame is waited for only once. Returns `{ answered, result }`
// per frame, with the last injection's result, undefined where the frame refuses
// it. `onAnswer` also gets the late result of a held frame, and `skipHeld` sends
// nothing to one already known to be held. Headless `RemoteFrame::exchange` is the
// twin.
async function askFrames(tabId, frames, injections, { skipHeld = true, onAnswer = () => {} } = {}) {
  return Promise.all(frames.map(async ({ frameId, documentId }) => {
    const held = heldDocuments.has(documentId);
    if (held && skipHeld) return { answered: false };
    const target = { tabId, frameIds: [frameId] };
    const answer = Promise.all(injections.map((i) => chrome.scripting.executeScript({ ...i, target })))
      .then((answers) => answers.at(-1)[0]?.result, () => undefined);
    answer.then(onAnswer);
    if (held) return { answered: false };
    try {
      return { answered: true, result: await within(answer, PROBE_MS, "frame") };
    } catch {
      heldDocuments.add(documentId);
      answer.then(() => heldDocuments.delete(documentId));
      return { answered: false };
    }
  }));
}

export { askFrames, inject, tabFrames };
