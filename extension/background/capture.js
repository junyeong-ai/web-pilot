// Page capture: DOM snapshot, screenshots, PDF, accessibility tree.
// Mirrors transport/local/capture.rs.

import { err, exceptionErr, noPageErr, topErr } from "./errors.js";
import { PROBE_MS, activeFrameId, annotationPaintMs, resolveTabForRead, settleMs, sleep } from "./session.js";
import { cdpSend, withCdp } from "./cdp.js";
import { resolveFrameWorld } from "./query.js";
import { ensureBridge, frameVanishedError, sendToContent } from "./content.js";
import { inject } from "./inject.js";
import { navigateBoundTab } from "./navigation.js";
import { readPage, readText } from "./page.js";
import { whileDrawing } from "./rendering.js";
import { requestFollower } from "./settle.js";
import { takeDialogs } from "./state.js";

// ── Capture ────────────────────────────────────────────────────────────────

async function handleCapture(command) {
  const include = new Set(command.include || ["dom"]);
  const opts = command.opts || {};
  // Annotations are drawn at viewport coordinates, so they cannot combine with a
  // full-page shot — reject the pair, matching headless `CaptureOpts::validate`
  // (the same wording) instead of silently producing a misaligned capture.
  if (opts.annotate && opts.full_page) {
    return topErr(
      err(
        "InvalidArgument",
        "`annotate` and `full_page` cannot be combined; annotations are viewport-only",
      ),
    );
  }
  let tabId;
  const requests = requestFollower();

  try {
    if (command.url) {
      // Navigate the bound tab (or pin a fresh one) to the requested URL via the
      // shared path `action navigate` also uses — never whatever tab the user
      // happens to be looking at. It resets the frame scope and re-arms the monitor
      // at settle, so a capture after `frame switch` + `--url` is main-frame
      // scoped, exactly as headless `navigate_reconnect`.
      ({ tabId } = await navigateBoundTab(command.url, { onTab: requests.follow }));
    } else {
      const t = await resolveTabForRead();
      if (!t) return topErr(noPageErr());
      tabId = t.id;
    }
  } catch (e) {
    await requests.stop();
    // A typed failure (e.g. TabNotFound for a vanished pin) keeps its code;
    // only a raw navigation error becomes NavigationFailed.
    if (e?.code) return topErr(exceptionErr(e));
    return topErr(err("NavigationFailed", e.message, { url: command.url || "", reason: e.message }));
  }
  return whileDrawing(tabId, async () => {
    const still_loading = await requests.settle();
    await requests.stop();
    return { ...(await captureTab(tabId, include, opts)), still_loading };
  });
}

async function captureTab(tabId, include, opts) {

  // Annotation overlays use page-viewport coordinates, so they only line up on
  // the main frame. Refuse `--annotate` while an iframe is active rather than
  // returning an unannotated screenshot with no signal — headless parity
  // (`require_main_frame`); both fail loud, identically.
  if (opts.annotate && activeFrameId !== 0) {
    return topErr(err("InvalidArgument", "'capture --annotate' targets the main frame only and an iframe is active. Switch back to the main frame first."));
  }
  // `Page.printToPDF` is inherently a top-level operation — there is no
  // frame-scoped print — so a PDF taken while an iframe is active would silently
  // capture the TOP page, not the iframe the agent switched into (while the
  // DOM/header describe the iframe). Refuse it like `--annotate` (headless
  // parity), so the agent switches back to main rather than getting the wrong page.
  if (include.has("pdf") && activeFrameId !== 0) {
    return topErr(err("InvalidArgument", "'capture --include pdf' targets the main frame only and an iframe is active. Switch back to the main frame first."));
  }
  // A screenshot-ONLY capture while an iframe is active refuses loud (success
  // with no artifact would be a lie); with frame-scoped outputs alongside it
  // degrades instead — handled at the screenshot step below (headless parity).
  if (
    include.has("screenshot") && activeFrameId !== 0
    && !include.has("dom") && !include.has("text") && !include.has("accessibility")
  ) {
    return topErr(err("InvalidArgument", "'capture --include screenshot' targets the main frame only and an iframe is active. Switch back to the main frame first."));
  }
  const result = {
    type: "Capture",
    tab_id: String(tabId),
    page_url: "",
    page_title: "",
  };

  // A capture whose frame has since been removed is FrameNotFound in every mode.
  const frameGone = await frameVanishedError(tabId, activeFrameId);
  if (frameGone) return topErr(frameGone);

  // `--annotate` draws on what is listed, so it lists even when the caller asked only
  // for the picture.
  try {
    // Ahead of the reading, which a picture that arrives would move.
    if ((include.has("screenshot") || include.has("pdf")) && !opts.selector && activeFrameId === 0) {
      await ensureBridge(tabId, 0);
      const full_page = opts.full_page || include.has("pdf");
      await sendToContent(tabId, { type: "loadPictures", full_page, limit_ms: settleMs() }, 0, settleMs() + PROBE_MS);
    }
    if (include.has("dom") || opts.annotate) {
      result.dom = await readPage(tabId, { ...opts, bounds: opts.bounds || opts.annotate });
    }
    if (include.has("text")) result.text = await readText(tabId);
  } catch (e) {
    return topErr(exceptionErr(e));
  }
  result.page_url = result.dom?.page_url ?? "";
  result.page_title = result.dom?.page_title ?? "";

  // Accessibility tree (CDP). Fatal on failure (headless parity).
  if (include.has("accessibility")) {
    try {
      // Stringify the WHOLE CDP response (`{ nodes: [...] }`), pretty-printed,
      // not just the inner `nodes` array — headless serializes the full response
      // with `to_string_pretty`, so an agent parsing the tree must see the same
      // wrapper object and shape in both modes.
      const ax = await withCdp(tabId, async (tid) => {
        // Scope the AX tree to the active frame, like the DOM/screenshot/metadata
        // do: an unscoped getFullAXTree returns the ROOT document's tree while the
        // footer/URL report the iframe. Resolve the active frame's CDP frameId via
        // the same nonce path eval uses (unambiguous for same-URL siblings).
        let params;
        let sessionId;
        if (activeFrameId !== 0) {
          const resolved = await resolveFrameWorld(tid, tabId, activeFrameId, "MAIN");
          // A frame whose context does not resolve has no CDP frameId to scope
          // by. Fail like eval/find do — an unscoped tree here would be the ROOT
          // under an iframe-scoped envelope: coherent but factually wrong. `null`
          // is the sentinel the caller maps to that error.
          if (!resolved?.frameId) return null;
          params = { frameId: resolved.frameId };
          sessionId = resolved.sessionId;
        }
        return cdpSend(tid, "Accessibility.getFullAXTree", params, sessionId);
      });
      if (ax === null) {
        return topErr(
          err("FrameNotFound", `frame ${activeFrameId} has no reachable execution context`, {
            frame_id: String(activeFrameId),
          }),
        );
      }
      result.accessibility_tree = JSON.stringify(ax, null, 2);
    } catch (e) {
      return topErr(exceptionErr(e));
    }
  }

  // Annotated overlay before screenshot. Overlay coordinates are page-viewport
  // relative, so they only line up when capture is scoped to the main frame.
  // Fatal on failure (headless parity); the overlay is stripped right after
  // the shot below, so an error past this point cannot leave it in the page.
  if (opts.annotate && activeFrameId === 0 && result.dom?.elements) {
    try {
      const annotations = result.dom.elements
        .filter((el) => el.in_viewport && el.bounds && el.bounds.w > 0 && el.bounds.h > 0)
        .map((el) => ({ index: el.index, x: el.bounds.x, y: el.bounds.y, w: el.bounds.w, h: el.bounds.h }));
      if (annotations.length > 0) {
        await ensureBridge(tabId, 0);
        await sendToContent(tabId, { type: "addAnnotations", elements: annotations }, 0);
        await sleep(annotationPaintMs());
      }
    } catch (e) {
      return topErr(exceptionErr(e));
    }
  }

  // `Page.captureScreenshot` is top-level (no frame-scoped capture), so a shot
  // while an iframe is active would be TOP-page pixels under an iframe-labelled
  // header. Screenshot-ONLY requests were already refused loud up front; here
  // the screenshot rides along a frame-scoped DOM/text/AX request, so it
  // degrades through `screenshot_error` and the valid outputs still return
  // (headless parity). `--annotate` in a frame was refused above too.
  if (include.has("screenshot") && activeFrameId !== 0) {
    result.screenshot_error =
      "screenshots are main-frame only and an iframe is active. Switch back to the main frame first.";
  } else if (include.has("screenshot")) {
    let element = null;
    if (opts.selector) {
      try {
        await ensureBridge(tabId, 0);
        const request = { type: "revealElement", selector: opts.selector, limit_ms: settleMs() };
        element = await sendToContent(tabId, request, 0, settleMs() + PROBE_MS);
      } catch (e) {
        return topErr(exceptionErr(e));
      }
      if (element.success === false) return topErr(element.error);
    }
    try {
      // CDP captures the target's own surface, so a screenshot never depends
      // on the tab being the active tab of a foreground window. That is what
      // lets a backgrounded workbench tab be captured while the user looks at
      // another window or app — `chrome.tabs.captureVisibleTab` would grab
      // whatever is visible (or fail), and on macOS raising the window can't
      // be forced anyway. It also needs no `<all_urls>` host grant, only the
      // debugger this path already holds. `CdpSession::screenshot` says when it
      // reaches beyond the viewport.
      result.screenshot_b64 = await withCdp(tabId, async (tid) => {
        const params = { format: "png" };
        if (opts.full_page) params.captureBeyondViewport = true;
        if (element) {
          const { x, y, width, height, exceeds_viewport } = element;
          params.captureBeyondViewport = exceeds_viewport;
          params.clip = { x, y, width, height, scale: 1 };
        }
        const r = await cdpSend(tid, "Page.captureScreenshot", params);
        return r.data;
      });
      // The host saves the image, and has to know how large, and how many of its pixels
      // one of the page is.
      result.full_size = opts.full_size === true;
      result.device_scale = (await sendToContent(tabId, { type: "viewport" }, 0)).scale;
    } catch (e) {
      // A screenshot that failed because the TAB CLOSED mid-command is tab-gone
      // truth, not a degradable capture error — reporting "success, no image" for
      // a page that no longer exists is the lie headless refuses (TabNotFound,
      // exit 4 → recover via `tab`, capture.rs). A live page whose image pipeline
      // failed still degrades explicitly through `screenshot_error`.
      if (!(await chrome.tabs.get(tabId).catch(() => null))) {
        return topErr(err("TabNotFound", `Tab not found: ${tabId}`, { tab_id: String(tabId) }));
      }
      result.screenshot_error = e.message;
    }
  }

  // Put the page back as soon as the shot is taken — before anything that can
  // fail below — so no overlay and no scroll outlives the capture that made it
  // (headless parity).
  if (opts.annotate || (opts.selector && activeFrameId === 0)) {
    try {
      await sendToContent(tabId, { type: opts.annotate ? "removeAnnotations" : "restoreScroll" }, 0, 3000);
    } catch {}
  }

  // PDF. Fatal on failure (headless parity). The base64 bytes ride the wire;
  // the CLI is the single writer and persists them to a file.
  if (include.has("pdf")) {
    try {
      result.pdf_b64 = await withCdp(tabId, async (tid) => {
        const r = await cdpSend(tid, "Page.printToPDF", {
          landscape: false, printBackground: true, preferCSSPageSize: true,
        });
        return r.data;
      });
    } catch (e) {
      return topErr(exceptionErr(e));
    }
  }

  // A capture with no DOM pass (screenshot/pdf/AX-only) still reports where it
  // ran — from the ACTIVE FRAME, not the tab, so a frame-scoped capture shows the
  // frame's own URL and title. Headless derives both via `eval_in_active`; a bare
  // `tab.title` would mislabel an iframe capture with the top page's title.
  if (!result.page_url || !result.page_title) {
    try {
      // One probe for EVERY frame, the main frame included: the document's own
      // location/title are the authority. `tab.title` is never consulted — for
      // an untitled page Chrome synthesizes a tab title (≈ the URL), which
      // would paper over the honest "" headless reports (it reads
      // document.title the same way).
      const [hit] = await inject({
        target: { tabId, frameIds: [activeFrameId] },
        func: () => [location.href, document.title],
      });
      const [u, t] = hit?.result || ["", ""];
      result.page_url = result.page_url || u || "";
      if (!result.page_title && typeof t === "string") {
        result.page_title = t;
      }
    } catch {}
  }

  const dialogs = await takeDialogs(tabId);
  if (dialogs.length) result.dialogs = dialogs;

  return result;
}

export { handleCapture };
