//! Capture: DOM extraction, screenshot, PDF, accessibility tree.

use anyhow::{Context, Result};
use serde_json::json;
use webpilot::WebPilotError;
use webpilot::capture::{CaptureField, CaptureOpts};
use webpilot::dirs;
use webpilot::protocol::ResponseData;
use webpilot::types::DomSnapshot;

use super::LocalTransport;
use super::frames::Host;
use crate::cdp::ShotArea;

impl LocalTransport {
    pub(super) async fn do_capture(
        &mut self,
        include: Vec<CaptureField>,
        opts: CaptureOpts,
        url: Option<String>,
    ) -> Result<ResponseData> {
        opts.validate(&include)
            .map_err(|m| WebPilotError::InvalidArgument {
                detail: m.to_owned(),
            })?;

        let downloads = match url {
            Some(url) => self.navigate_reconnect(&url).await?,
            None => Vec::new(),
        };

        // Annotation overlays use page-viewport coordinates, so they only line
        // up on the main frame. Refuse `--annotate` while an iframe is active
        // rather than drawing boxes at frame-relative coordinates onto a
        // viewport screenshot — browser mode skips them silently; both now
        // fail loud, identically.
        if opts.annotate {
            self.require_main_frame("capture --annotate").await?;
        }
        // `Page.printToPDF` is inherently a top-level operation — CDP has no
        // frame-scoped print — so a PDF taken while an iframe is active would
        // silently capture the TOP page, not the iframe the agent switched into
        // (while the DOM/header describe the iframe). Refuse it like `--annotate`
        // so the agent switches back to main rather than receiving the wrong page.
        if include.contains(&CaptureField::Pdf) {
            self.require_main_frame("capture --include pdf").await?;
        }
        let want = |f: CaptureField| include.contains(&f);
        let want_dom = want(CaptureField::Dom) || opts.annotate;
        let want_text = want(CaptureField::Text);
        let want_screenshot = want(CaptureField::Screenshot) || opts.annotate;
        let want_pdf = want(CaptureField::Pdf);
        let want_ax = want(CaptureField::Accessibility);
        let bounds = opts.bounds || opts.annotate;

        let mut snapshot: Option<DomSnapshot> = None;
        let mut screenshot_path: Option<String> = None;
        let mut screenshot_width: Option<u32> = None;
        let mut screenshot_height: Option<u32> = None;
        let mut screenshot_scale: Option<f64> = None;
        let mut screenshot_error: Option<String> = None;
        let mut text_content: Option<String> = None;
        let mut text_truncated = false;
        let mut pdf_path: Option<String> = None;
        // Captured in memory and committed to disk only at the very end, after
        // every fallible CDP step — so a capture that fails partway never leaves
        // an orphaned artifact file behind.
        let mut screenshot_b64: Option<String> = None;
        let mut pdf_bytes: Option<Vec<u8>> = None;

        if want_dom {
            let dom = self
                .invoke_bridge(&json!({
                    "type": "extractDom",
                    "options": {"bounds": bounds, "occlusion": opts.occlusion},
                }))
                .await?;
            // A bridge-side extraction failure comes back as a typed
            // `{success:false, error}` — surface it rather than feeding it to
            // the snapshot parser as if it were a (suspiciously empty) page.
            let dom = Self::parse_bridge_response(dom)?;
            snapshot = Some(serde_json::from_value(dom).context("Failed to parse DOM snapshot")?);
        }

        if want_text {
            let r = self.invoke_bridge(&json!({"type": "extractText"})).await?;
            if let Some(text) = r.get("text").and_then(|v| v.as_str()) {
                text_content = Some(text.to_string());
                text_truncated = r
                    .get("truncated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            }
        }

        // `Page.captureScreenshot` is top-level (no frame-scoped capture), so a
        // screenshot while an iframe is active would be TOP-page pixels under an
        // iframe-labelled header — the wrong image with correct-looking
        // metadata. When the screenshot is the request's ONLY output, refuse
        // loud (success with no artifact would be a lie); when it rides along a
        // frame-scoped DOM/text/AX request, it degrades through the standing
        // `screenshot_error` channel so the valid outputs still return.
        // (`--annotate` in a frame was already refused above; pdf likewise.)
        let frame_scoped = self.active_frame_id.lock().await.is_some();
        let want_screenshot = want_screenshot && !frame_scoped;
        if want(CaptureField::Screenshot) && frame_scoped {
            if !want_dom && !want_text && !want_ax {
                self.require_main_frame("capture --include screenshot")
                    .await?;
            }
            screenshot_error = Some(
                "screenshots are main-frame only and an iframe is active. Switch back to the main frame first.".into(),
            );
        }

        if want_screenshot {
            if opts.annotate
                && let Some(ref snap) = snapshot
            {
                let annotations: Vec<_> = snap
                    .elements
                    .iter()
                    .filter(|e| e.spatial.in_viewport == Some(true) && e.spatial.bounds.is_some())
                    .filter_map(|e| {
                        let b = e.spatial.bounds.as_ref()?;
                        // Skip a zero-size box: a 0×0 annotation is a degenerate
                        // dot, never a useful target marker. Mirrors browser mode's
                        // `w > 0 && h > 0` keep-filter (capture.js) so the two modes
                        // annotate the identical element set (`w`/`h` are u32, so a
                        // zero dimension is `== 0`).
                        if b.w == 0 || b.h == 0 {
                            return None;
                        }
                        Some(json!({
                            "index": e.index, "x": b.x, "y": b.y, "w": b.w, "h": b.h,
                        }))
                    })
                    .collect();
                if !annotations.is_empty() {
                    // The overlay is attached to the DOM by the bridge before
                    // its response returns, so a transport failure here can
                    // still have drawn it. Clean up before surfacing the error,
                    // honouring the invariant below: no overlay outlives the
                    // capture that drew it.
                    if let Err(e) = self
                        .invoke_bridge(&json!({
                            "type": "addAnnotations", "elements": annotations,
                        }))
                        .await
                    {
                        let _ = self
                            .invoke_bridge(&json!({"type": "removeAnnotations"}))
                            .await;
                        return Err(e);
                    }
                    tokio::time::sleep(webpilot::settings::timeouts().annotation_paint).await;
                }
            }

            let area = match &opts.selector {
                Some(selector) => {
                    let revealed = self
                        .invoke_bridge(&json!({"type": "revealElement", "selector": selector}))
                        .await?;
                    ShotArea::Element(serde_json::from_value(Self::parse_bridge_response(
                        revealed,
                    )?)?)
                }
                None if opts.full_page => ShotArea::FullPage,
                None => ShotArea::Viewport,
            };
            let shot = self.page.screenshot(&area).await;
            // The page goes back to how it was once the shot is taken, failed or
            // not: no overlay and no scroll outlives the capture that made it.
            let restore = match area {
                ShotArea::Element(_) => Some("restoreScroll"),
                _ if opts.annotate => Some("removeAnnotations"),
                _ => None,
            };
            if let Some(kind) = restore {
                let _ = self.invoke_bridge(&json!({ "type": kind })).await;
            }
            match shot {
                // Hold the encoded image; it is written to disk only at the end,
                // after every fallible CDP step, so a later failure can't orphan it.
                Ok(b64) => screenshot_b64 = Some(b64),
                Err(e) => {
                    // A screenshot that failed because the TAB closed mid-command
                    // is tab-gone truth, not a degradable capture error: the
                    // `screenshot_error` note exists for a live page whose image
                    // pipeline failed, and burying a vanished tab there reports
                    // "success, no image" for a page that no longer exists.
                    // Typed TabNotFound (exit 4 → recover via `tab`) instead.
                    if self.target_absent(self.target_id.as_str()).await {
                        return Err(WebPilotError::TabNotFound {
                            tab_id: self.target_id.clone(),
                        }
                        .into());
                    }
                    screenshot_error = Some(e.to_string());
                }
            }
        }

        if want_pdf {
            let r = self
                .page
                .send(
                    "Page.printToPDF",
                    Some(json!({
                        "landscape": false,
                        "printBackground": true,
                        "preferCSSPageSize": true,
                    })),
                )
                .await?;
            let data = r
                .get("data")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("PDF generation failed: no data returned"))?;
            // Decode now (a hard error on malformed data), but defer the disk
            // write to the end so a later AX/metadata CDP failure can't orphan a
            // half-finished capture's PDF.
            pdf_bytes = Some(base64::Engine::decode(
                &base64::engine::general_purpose::STANDARD,
                data,
            )?);
        }

        let mut ax_tree_json: Option<String> = None;
        if want_ax {
            // Scope the AX tree to the active frame, like DOM/screenshot/metadata
            // do: with an iframe switched in, an unscoped getFullAXTree returns the
            // ROOT document's tree while the footer/URL report the iframe — the
            // agent would read accessibility for a frame it isn't looking at.
            // Bind the clone FIRST: a `match` scrutinee's temporaries live for
            // the whole match, so locking inline would hold the frame-pin
            // mutex across `bridge_context_id().await` — which locks it again.
            let active = self.active_frame_id.lock().await.clone();
            let (params, host) = match active {
                Some(fid) => {
                    // Validate the pinned frame through the same resolver every
                    // bridge call uses: a dead pin (the frame navigated away
                    // out-of-band) is a typed FrameNotFound (exit 4 → recapture
                    // or `frame main`), never the generic CDP error a raw
                    // getFullAXTree against a gone frame would surface as
                    // Other — the split browser mode's live context resolution
                    // already makes. Its host is the session that holds its tree.
                    let context = self.bridge_context_id().await?;
                    (Some(json!({ "frameId": fid })), context.host)
                }
                None => (None, Host::Page),
            };
            let r = self
                .require_host_session(&host)
                .await?
                .send("Accessibility.getFullAXTree", params)
                .await?;
            ax_tree_json = Some(serde_json::to_string_pretty(&r)?);
        }

        let (page_url, page_title) = match snapshot.as_ref() {
            Some(s) => (s.page_url.clone(), s.page_title.clone()),
            None => {
                // Stay in the active frame so the URL/title match the scope
                // that DOM extraction would have used. Without this, a
                // text-only or screenshot-only capture in an iframe context
                // would silently surface the main-page URL.
                let url = self.eval_in_active("location.href").await;
                // A scoped (non-main) frame whose metadata read fails has been
                // removed — surface FrameNotFound, not a stale-looking success
                // with empty URL/title. The DOM path already errors on a dead
                // frame; this brings screenshot/PDF/AX-only captures to parity
                // (and matches the browser capture's up-front frame check).
                if url.is_err()
                    && let Some(fid) = self.active_frame_id.lock().await.clone()
                {
                    return Err(WebPilotError::FrameNotFound {
                        selector: format!("frame {fid}"),
                    }
                    .into());
                }
                let u = url
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                let title = self
                    .eval_in_active("document.title")
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                (u, title)
            }
        };

        // Text and accessibility tree are stored on `DomSnapshot`. When a
        // caller asks for *only* those (no DOM), we still need a snapshot
        // shell to carry the data — otherwise the response silently drops it.
        let needs_snapshot_shell =
            snapshot.is_none() && (text_content.is_some() || ax_tree_json.is_some());
        if needs_snapshot_shell {
            snapshot = Some(empty_snapshot(&page_url, &page_title));
        }
        if let Some(s) = snapshot.as_mut() {
            s.text_content = text_content;
            s.text_truncated = text_truncated;
            s.accessibility_tree = ax_tree_json;
            // Capture is scoped to the active frame; surface how many HTTP
            // iframes are nested inside it (and so not shown) so the agent knows
            // `frame switch` is the way deeper. Scoped per active frame inside
            // `count_http_subframes` — correct from the main frame AND a switched
            // one.
            s.subframes = self.count_http_subframes().await;
            s.tab_id = Some(self.target_id.clone());
        }

        // Every fallible CDP step is done — only now commit artifacts to disk, so
        // a capture that failed partway (a PDF/AX/metadata error after the image
        // was taken) never leaves an orphaned file, the same "nothing outlives a
        // failed capture" rule the annotation overlay follows. PDF first (a hard
        // error): writing it before the screenshot means a PDF write failure can't
        // orphan a just-saved image, while the screenshot save still degrades to
        // `screenshot_error` rather than failing the whole capture.
        if let Some(bytes) = pdf_bytes {
            let path = dirs::artifact_path("capture", "pdf");
            std::fs::write(&path, &bytes)?;
            pdf_path = Some(path.to_string_lossy().into_owned());
        }
        if let Some(b64) = screenshot_b64 {
            match save_screenshot(&b64) {
                Ok(info) => {
                    screenshot_path = Some(info.path.to_string_lossy().into_owned());
                    screenshot_width = Some(info.width);
                    screenshot_height = Some(info.height);
                    // Surface the downscale only when one happened — pixel
                    // coordinates on the saved image map to page pixels via
                    // `coord / scale`, and a silent resize breaks that math.
                    if info.scale != 1.0 {
                        screenshot_scale = Some(info.scale);
                    }
                }
                Err(e) => screenshot_error = Some(e.to_string()),
            }
        }

        Ok(ResponseData::Capture {
            dom: snapshot,
            screenshot_path,
            screenshot_width,
            screenshot_height,
            screenshot_scale,
            screenshot_error,
            pdf_path,
            // Headless writes files directly; the inline-bytes path is browser-only.
            pdf_b64: None,
            page_url,
            page_title,
            downloads,
            dialogs: self.take_dialogs().await,
        })
    }

    /// Number of HTTP(S) subframes in the page's frame tree (main excluded).
    /// HTTP iframes nested inside the ACTIVE frame's document but not included in
    /// its capture — the count behind the "N iframe(s) not shown" hint. Scoped to
    /// the active frame: from the main frame it counts every HTTP iframe in the
    /// page; from a switched iframe it counts that frame's own HTTP descendants,
    /// so going deeper stays discoverable.
    ///
    /// An iframe joins the tree on its initial empty document and commits its
    /// own a moment later, so a capture taken as the page parses can run ahead of
    /// it — and of the frames it nests. While a frame still on that initial
    /// document has an owner naming an HTTP(S) URL, the count waits for it,
    /// bounded by `PROBE`; a frame left empty on purpose is never waited for.
    pub(super) async fn count_http_subframes(&self) -> u32 {
        let deadline = tokio::time::Instant::now() + super::PROBE;
        loop {
            let Some(tally) = self.tally_subframes().await else {
                return 0;
            };
            if tokio::time::Instant::now() >= deadline {
                return tally.http;
            }
            let mut uncommitted = false;
            for (frame_id, owner_host) in &tally.initial {
                let named = self.owner_names_http_url(frame_id, owner_host);
                if tokio::time::timeout_at(deadline, named).await == Ok(true) {
                    uncommitted = true;
                    break;
                }
            }
            if !uncommitted {
                return tally.http;
            }
            tokio::time::sleep(webpilot::settings::timeouts().poll_interval).await;
        }
    }

    /// The frames below the active frame, in every process: how many show an
    /// HTTP(S) document, and which still show the initial empty one.
    async fn tally_subframes(&self) -> Option<SubframeTally> {
        let forest = self.frame_forest().await.ok()?;
        let parents: std::collections::HashMap<&str, Option<&str>> = forest
            .iter()
            .map(|f| (f.info.frame_id.as_str(), f.info.parent_frame_id.as_deref()))
            .collect();
        // The frame the capture already shows: the active one, or the main frame.
        let active = self.active_frame_id.lock().await.clone();
        let shown = match &active {
            Some(fid) => fid.as_str(),
            None => forest
                .iter()
                .find(|f| f.info.is_main)?
                .info
                .frame_id
                .as_str(),
        };
        // Strictly below `shown`, bounded like every frame walk: the forest is
        // browser-supplied, so a pathological depth degrades to "not below".
        let below = |frame: &str| {
            let mut parent = parents.get(frame).copied().flatten();
            for _ in 0..=super::MAX_FRAME_DEPTH {
                match parent {
                    Some(p) if p == shown => return true,
                    Some(p) => parent = parents.get(p).copied().flatten(),
                    None => return false,
                }
            }
            false
        };
        let mut into = SubframeTally::default();
        for frame in forest.iter().filter(|f| below(&f.info.frame_id)) {
            let url = frame.info.url.as_str();
            if url.starts_with("http") {
                into.http += 1;
            } else if matches!(url, "" | "about:blank") {
                into.initial
                    .push((frame.info.frame_id.clone(), frame.owner_host.clone()));
            }
        }
        Some(into)
    }

    /// Whether frame `frame_id`'s owner element (`<iframe>`, `<frame>`), in the
    /// document `owner_host` reaches, names an HTTP(S) URL — read from its
    /// resolved `src`, as the browser loads it.
    async fn owner_names_http_url(&self, frame_id: &str, owner_host: &Host) -> bool {
        let Some(session) = self.host_session(owner_host).await else {
            return false;
        };
        let Ok(owner) = session
            .send("DOM.getFrameOwner", Some(json!({ "frameId": frame_id })))
            .await
        else {
            return false;
        };
        let Some(backend_node_id) = owner.get("backendNodeId").cloned() else {
            return false;
        };
        let Ok(resolved) = session
            .send(
                "DOM.resolveNode",
                Some(json!({ "backendNodeId": backend_node_id })),
            )
            .await
        else {
            return false;
        };
        let Some(object_id) = resolved
            .pointer("/object/objectId")
            .and_then(|v| v.as_str())
        else {
            return false;
        };
        let src = session
            .send(
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": object_id,
                    "functionDeclaration": "function () { return this.src; }",
                    "returnByValue": true,
                })),
            )
            .await;
        let _ = session
            .send(
                "Runtime.releaseObject",
                Some(json!({ "objectId": object_id })),
            )
            .await;
        src.ok()
            .and_then(|r| {
                r.pointer("/result/value")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .is_some_and(|src| src.starts_with("http://") || src.starts_with("https://"))
    }
}

#[derive(Default)]
struct SubframeTally {
    http: u32,
    /// Each frame still on its initial document, with the host of the document
    /// holding its `<iframe>`.
    initial: Vec<(String, Host)>,
}

fn empty_snapshot(page_url: &str, page_title: &str) -> DomSnapshot {
    DomSnapshot {
        snapshot_id: None,
        elements: Vec::new(),
        total_nodes: 0,
        page_url: page_url.to_string(),
        page_title: page_title.to_string(),
        tab_id: None,
        scroll: None,
        scroll_percent: 0,
        extraction_ms: 0,
        subframes: 0,
        shadow_truncated: false,
        elements_truncated: false,
        offscreen_omitted: 0,
        text_content: None,
        text_truncated: false,
        accessibility_tree: None,
    }
}

/// Resize via the same pipeline browser-mode uses (long-edge clamp at
/// MAX_LONG_EDGE), so headless and browser screenshots are tokenwise
/// interchangeable. Returns the full result — the caller surfaces the saved
/// dimensions (and any downscale ratio) to the agent, not just the path.
fn save_screenshot(b64: &str) -> Result<webpilot::screenshot::ScreenshotResult> {
    let info = webpilot::screenshot::process_and_save(b64, &dirs::artifact_path("capture", "png"))
        .map_err(|e| anyhow::anyhow!("screenshot save failed: {e}"))?;
    tracing::debug!(
        path = %info.path.display(),
        width = info.width,
        height = info.height,
        kb = info.bytes / 1024,
        tokens = info.estimated_tokens,
        "screenshot saved",
    );
    Ok(info)
}
