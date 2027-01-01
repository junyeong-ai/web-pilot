// Command router: one exhaustive dispatch over the wire `Command` tags —
// the JS twin of LocalTransport::send, guarded by tests/browser_parity.rs.

import { err, exceptionErr, otherErr, topErr } from "./errors.js";
import { activeDocument, ensureRestored, enterTab, leaveTab, recordObservedDocument } from "./session.js";
import { handleAction } from "./action.js";
import { handleCapture } from "./capture.js";
import { handleDomGet, handleDomSet, handleEval, handleFetch, handleWait, handleWaitCancel } from "./query.js";
import { handleConsoleClear, handleConsoleRead, handleConsoleStart, handleCookieDelete, handleCookieList, handleCookieSet, handleNetworkClear, handleNetworkRead, handleNetworkStart, handleSessionExport, handleSessionImport } from "./state.js";
import { handleFrameList, handleFrameSwitch, handleStatus, handleTabClose, handleTabList, handleTabNew, handleTabSwitch } from "./browser.js";

// ── Command dispatch ───────────────────────────────────────────────────────

// Which document of its tab a command shows the agent, the baseline of
// `wait navigation`: the headless `observes` twin. "end" reports the page the
// command leaves the agent on, so a navigation it settled is seen; "start"
// runs in the page and reports none, so one it set off is still unseen.
const OBSERVES_END = new Set(["Capture", "Action", "TabNew", "TabSwitch"]);
const OBSERVES_NOTHING = new Set(["Status", "TabList", "TabClose", "CookieList", "CookieSet", "CookieDelete", "WaitCancel", "Ping"]);

function observes(command) {
  if (command.type === "Wait") return command.condition?.until === "navigation" ? "end" : "start";
  if (OBSERVES_END.has(command.type)) return "end";
  return OBSERVES_NOTHING.has(command.type) ? null : "start";
}

async function processCommand(port, { id, command, tab }) {
  // Reply to the port that delivered this request, not the mutable global
  // `nmPort`. A disconnected port throws — drop the reply rather than risk
  // landing it on a reconnected host (the originating CLI already failed on its
  // dead socket).
  const send = (result) => {
    try {
      port.postMessage({ id, result });
    } catch {}
  };
  // Never act on un-restored state after a service-worker restart. If the
  // restore can't be read, FAIL the command (ConnectionLost — retryable infra)
  // rather than dispatch against default pins, which would silently retarget the
  // agent onto the focused tab. The next command re-attempts the restore.
  try {
    await ensureRestored();
  } catch (e) {
    send({
      type: "Error",
      error: err("ConnectionLost", `session state could not be restored: ${e.message}`, {}),
    });
    return;
  }
  let result;
  try {
    if (tab) await enterTab(tab);
    result = await runCommand(command);
  } catch (e) {
    result = topErr(exceptionErr(e));
  } finally {
    if (tab) leaveTab();
  }
  send(result);
}

// Run `command` in the tab it acts in, and record the document it showed.
async function runCommand(command) {
  const observed = observes(command);
  const startDocument = observed === "start" ? await activeDocument() : null;
  let result;
  try {
    switch (command.type) {
      case "Capture":
        result = await handleCapture(command);
        break;

      case "Action":
        result = await handleAction(command);
        break;

      case "Status":
        result = await handleStatus();
        break;

      case "TabList":
        result = await handleTabList();
        break;

      case "TabSwitch":
        result = await handleTabSwitch(command.tab_id);
        break;

      case "TabNew":
        result = await handleTabNew(command.url);
        break;

      case "TabClose":
        result = await handleTabClose(command.tab_id);
        break;

      case "Eval":
        result = await handleEval(command);
        break;

      case "WaitCancel":
        result = await handleWaitCancel(command);
        break;

      case "Wait":
        result = await handleWait(command);
        break;

      case "DomSet":
        result = await handleDomSet(command);
        break;

      case "DomGet":
        result = await handleDomGet(command);
        break;

      case "Fetch":
        result = await handleFetch(command);
        break;

      case "FrameList":
        result = await handleFrameList();
        break;

      case "FrameSwitch":
        result = await handleFrameSwitch(command.selector);
        break;

      case "CookieList":
        result = await handleCookieList(command.url);
        break;

      case "CookieSet":
        result = await handleCookieSet(command);
        break;

      case "CookieDelete":
        result = await handleCookieDelete(command);
        break;

      case "ConsoleStart":
        result = await handleConsoleStart();
        break;

      case "ConsoleRead":
        result = await handleConsoleRead(command.since);
        break;

      case "ConsoleClear":
        result = await handleConsoleClear();
        break;

      case "NetworkStart":
        result = await handleNetworkStart();
        break;

      case "NetworkRead":
        result = await handleNetworkRead(command.since);
        break;

      case "NetworkClear":
        result = await handleNetworkClear();
        break;

      case "SessionExport":
        result = await handleSessionExport();
        break;

      case "SessionImport":
        result = await handleSessionImport(command.data);
        break;

      case "Ping":
        result = { type: "Pong" };
        break;

      default:
        result = topErr(otherErr(`Unknown command: ${command.type}`));
    }
  } catch (e) {
    result = topErr(exceptionErr(e));
  }
  recordObservedDocument(observed === "end" ? await activeDocument() : startDocument);
  return result;
}

export { processCommand };
