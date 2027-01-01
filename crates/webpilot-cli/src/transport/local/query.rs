//! Page query operations: evaluate, wait, dom get/set, fetch.

use anyhow::Result;
use serde_json::{Value, json};
use webpilot::WebPilotError;
use webpilot::protocol::{DomProperty, ResponseData};
use webpilot::wait::WaitCondition;

use super::action::main_frame_navigated;
use super::{LocalTransport, PROBE, TabRecord};

/// Cap on the response body `fetch` reads into memory, in both modes. A safety
/// ceiling, not an operational tunable: an API response never approaches it,
/// and a body that does is failed loud rather than read unbounded.
const FETCH_MAX_BODY_BYTES: u64 = 10 * 1024 * 1024;

/// The event rule of `wait navigation`: a document the previous command did
/// not leave the tab on fires `load`. `navigated` says the main frame already
/// holds one when the wait begins; otherwise the main frame must commit one
/// first, so the pending `load` of the document the agent already saw, such as
/// one held by a slow image, is no navigation. A document restored from the
/// back/forward cache is already loaded and fires no `load`, so its commit
/// settles the wait.
fn next_document_loaded(navigated: bool) -> impl FnMut(&Value) -> bool {
    let mut committed = navigated;
    move |event| {
        if main_frame_navigated(event).is_some() {
            committed = true;
            return event.pointer("/params/type").and_then(Value::as_str)
                == Some("BackForwardCacheRestore");
        }
        committed && event.get("method").and_then(Value::as_str) == Some("Page.loadEventFired")
    }
}

/// What the main frame holds when `wait navigation` begins, against the document
/// the previous command left the tab on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DocumentSincePrevious {
    /// The same document, or none recorded or readable: only a document the
    /// main frame commits during the wait counts.
    NoneKnown,
    /// Another document, whose `load` has not fired yet.
    Loading,
    /// Another document, loaded: the navigation already finished.
    Loaded,
}

/// A wait that ended with its condition.
fn waited(already: bool) -> ResponseData {
    ResponseData::Wait {
        success: true,
        already,
        error: None,
    }
}

fn wait_failed(error: WebPilotError) -> ResponseData {
    ResponseData::Wait {
        success: false,
        already: false,
        error: Some(error),
    }
}

impl LocalTransport {
    async fn document_since_previous_command(
        &self,
        until: std::time::Instant,
    ) -> DocumentSincePrevious {
        let probe = || PROBE.min(until.saturating_duration_since(std::time::Instant::now()));
        let Some(seen) =
            TabRecord::ObservedDocument.read(self.persisted_context_key(), &self.target_id)
        else {
            return DocumentSincePrevious::NoneKnown;
        };
        if self
            .main_document(probe())
            .await
            .is_none_or(|now| now == seen)
        {
            return DocumentSincePrevious::NoneKnown;
        }
        match tokio::time::timeout(probe(), self.page.evaluate("document.readyState")).await {
            Ok(Ok(state)) if state.as_str() == Some("complete") => DocumentSincePrevious::Loaded,
            _ => DocumentSincePrevious::Loading,
        }
    }

    /// Whether `code` compiles as a single expression. Decided by COMPILING —
    /// never by executing and retrying: a runtime `throw new SyntaxError(...)`
    /// thrown from a perfectly valid expression must not trigger a second run
    /// of the code (duplicated side effects), and error-message inspection is
    /// banned project-wide. `compileScript` with `persistScript: false`
    /// parses without evaluating anything.
    async fn parses_as_expression(&self, code: &str) -> Result<bool> {
        // Pure syntax probe: whether `(code)` parses as an expression is the
        // same in every execution context, so it runs in the default one
        // (`compileScript` takes only the reusable integer `executionContextId`,
        // not a `uniqueContextId`, and the frame context is irrelevant to a
        // parse anyway). The actual evaluation still targets the active frame.
        let params = json!({
            "expression": format!("({code})"),
            "sourceURL": "webpilot://eval-form-probe",
            "persistScript": false,
        });
        let r = self
            .page
            .send("Runtime.compileScript", Some(params))
            .await?;
        Ok(r.get("exceptionDetails").is_none())
    }

    /// The evaluable form of `code`: the IIFE-wrapped expression when it
    /// compiles as one (so `{a:1}` is an object literal and the value is
    /// returned), else the statements verbatim. The single decision every eval
    /// path shares — `eval`, `frame find` predicates, and both modes' bridge —
    /// so a statement-form predicate behaves identically everywhere.
    pub(super) async fn eval_form(&self, code: &str) -> Result<String> {
        Ok(if self.parses_as_expression(code).await? {
            format!("(()=>({code}))()")
        } else {
            code.to_string()
        })
    }

    pub(super) async fn do_eval(&self, code: &str) -> Result<ResponseData> {
        // Prefer the expression form whenever the code COMPILES as one (so
        // `{a: 1}` is read as an object literal, not a labeled statement);
        // everything else runs as a multi-statement script.
        let form = self.eval_form(code).await?;
        // Without a context to run in nothing was sent, so the outcome is known.
        self.active_context_id().await?;
        let limit = self.page_limit(webpilot::settings::timeouts().cdp_send);
        let val = self.eval_in_active_within(&form, limit).await;
        match val {
            Ok(v) => Ok(ResponseData::Eval {
                success: true,
                tab_id: Some(self.target_id.clone()),
                // `v` is a `serde_json::Value`, which always serializes — a silent
                // `"null"` fallback would mask an impossible failure, so `expect`
                // it loud (the project rule: never `unwrap_or_default` a
                // serialization).
                result: Some(serde_json::to_string(&v).expect("a JSON value serializes")),
                error: None,
            }),
            Err(e) => Ok(ResponseData::Eval {
                success: false,
                tab_id: Some(self.target_id.clone()),
                result: None,
                error: Some(super::unconfirmed_effect(e, "eval")),
            }),
        }
    }

    /// Reclassify `err` as the root-cause `TabNotFound` when the page's TARGET
    /// no longer exists: a socket that died (ConnectionLost) or a frame probe
    /// that found nothing (FrameNotFound) because the tab itself closed is
    /// tab-gone truth, not infra or frame scope — the browser client outlives
    /// the page and can say which. The original error is kept for a live tab
    /// (a genuinely dead Chrome stays ConnectionLost; a removed iframe on a
    /// living tab stays FrameNotFound). The browser-mode twin is
    /// `frameVanishedError`'s tab-first split.
    pub(super) async fn reclassify_if_tab_gone(&self, err: WebPilotError) -> WebPilotError {
        if matches!(
            err,
            WebPilotError::ConnectionLost { .. } | WebPilotError::FrameNotFound { .. }
        ) && self.target_absent(self.target_id.as_str()).await
        {
            return WebPilotError::TabNotFound {
                tab_id: self.target_id.clone(),
            };
        }
        err
    }

    pub(super) async fn do_wait(
        &self,
        condition: WaitCondition,
        timeout_ms: u64,
        request_id: Option<&str>,
    ) -> Result<ResponseData> {
        // Clamp at the in-page timer ceiling: `setTimeout`/`setInterval` in the
        // bridge silently overflow past `i32::MAX` ms (~24.8 days) and fire
        // immediately, so a larger `timeout_ms` would make the wait return at once
        // instead of waiting. The same clamp keeps the Rust-side `Instant +
        // Duration` deadline far inside its range, so no pathological `timeout_ms`
        // can push it toward an overflow on any platform. No realistic wait
        // approaches 24 days, so it only ever bounds a degenerate value.
        let timeout_ms = timeout_ms.min(i32::MAX as u64);
        if matches!(condition, WaitCondition::Navigation) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
            // Subscribed before the page is probed, so a `load` between the probe
            // and the wait still settles it.
            let mut events = self.page.subscribe_events();
            let since = self.document_since_previous_command(deadline).await;
            if since == DocumentSincePrevious::Loaded {
                return Ok(waited(true));
            }
            return match self
                .page
                .wait_for_event_matching(
                    &mut events,
                    "navigation",
                    deadline.saturating_duration_since(std::time::Instant::now()),
                    next_document_loaded(since == DocumentSincePrevious::Loading),
                )
                .await
            {
                Ok(_) => Ok(waited(false)),
                Err(e) => {
                    // A typed error from the wait — a dropped CDP socket
                    // (ConnectionLost) or an inconclusive event-buffer overflow
                    // (a Timeout carrying the loss) — is preserved as itself.
                    // Only the untyped deadline expiry collapses to a generic
                    // navigation Timeout; mapping every error there would have
                    // told the agent navigation merely didn't finish when in
                    // fact the connection had died.
                    let err =
                        e.downcast::<WebPilotError>()
                            .unwrap_or_else(|_| WebPilotError::Timeout {
                                kind: "navigation".into(),
                                elapsed_ms: timeout_ms,
                            });
                    Ok(wait_failed(self.reclassify_if_tab_gone(err).await))
                }
            };
        }

        // The bridge runs the poll loop in-page and resolves only at its own
        // `timeout_ms`; give the CDP round-trip that long plus the normal
        // `cdp_send` slack, so a long wait isn't truncated to a false Timeout.
        //
        // A document navigation mid-poll destroys the bridge context and fails
        // the in-flight evaluate with the typed `ContextDestroyedMidFlight` —
        // which does not invalidate the wait's intent: the condition may well
        // be satisfied by the NEW document (a redirect landing on the page the
        // agent is waiting for). Re-arm against it with the REMAINING budget
        // (browser mode re-arms identically; Playwright's selector waits
        // survive navigations the same way) instead of surfacing an untyped
        // infra error. A frame REMOVED mid-wait ends differently: its bridge
        // context never reappears, so the re-arm's `bridge_context_id` is a
        // typed FrameNotFound.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        let mut rearmed = false;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let request = json!({
                "type": "wait",
                "request_id": request_id,
                "condition": &condition,
                "timeout_ms": remaining.as_millis() as u64,
            });
            let limit = remaining.saturating_add(webpilot::settings::timeouts().cdp_send);
            let answer = match condition {
                WaitCondition::Text { .. } | WaitCondition::Change => {
                    self.watch_text(&condition, deadline).await
                }
                _ => self.invoke_bridge_with_timeout(&request, limit).await,
            };
            let raw = match answer {
                Ok(raw) => raw,
                Err(e)
                    if e.downcast_ref::<crate::cdp::ContextDestroyedMidFlight>()
                        .is_some() =>
                {
                    if std::time::Instant::now() < deadline {
                        rearmed = true;
                        continue;
                    }
                    // Destroyed exactly as the budget ran out: the condition
                    // went unsatisfied within the ask — a Timeout, as the
                    // in-page timer would have reported, never an infra error.
                    return Ok(wait_failed(WebPilotError::Timeout {
                        kind: condition.describe(),
                        elapsed_ms: timeout_ms,
                    }));
                }
                Err(e) => {
                    // The poll's failure may be tab-gone truth in disguise:
                    // the socket died, or the re-arm's frame probe found
                    // nothing, because the TAB itself closed mid-wait.
                    // Classify like the navigation arm (exit 4 → recover via
                    // `tab`), keeping the original error for a live tab —
                    // a FrameNotFound here would send the agent recapturing
                    // frames on a tab that no longer exists.
                    let err = match e.downcast::<WebPilotError>() {
                        Ok(typed) => self.reclassify_if_tab_gone(typed).await,
                        Err(e) => return Err(e),
                    };
                    return Ok(wait_failed(err));
                }
            };

            return match Self::parse_bridge_response(raw) {
                Ok(answer) => Ok(waited(!rearmed && answer["already"] == true)),
                Err(e) => {
                    let mut err = e
                        .downcast_ref::<WebPilotError>()
                        .cloned()
                        .unwrap_or_else(|| WebPilotError::Other {
                            detail: e.to_string(),
                        });
                    // One round knows only what was left of the budget; the agent
                    // asked for all of it.
                    if matches!(err, WebPilotError::Timeout { .. }) {
                        err = WebPilotError::Timeout {
                            kind: condition.describe(),
                            elapsed_ms: timeout_ms,
                        };
                    }
                    Ok(wait_failed(err))
                }
            };
        }
    }

    /// Look at the text of the page until `condition` holds, and answer as the bridge
    /// does for what it watches.
    async fn watch_text(
        &self,
        condition: &WaitCondition,
        deadline: std::time::Instant,
    ) -> Result<Value> {
        let mut already = true;
        loop {
            let began = std::time::Instant::now();
            if self.text_holds(condition).await? {
                self.read_text().await?;
                return Ok(json!({ "success": true, "already": already }));
            }
            already = false;
            let now = std::time::Instant::now();
            if now >= deadline {
                let error = WebPilotError::Timeout {
                    kind: "wait".into(),
                    elapsed_ms: 0,
                };
                return Ok(json!({ "success": false, "error": error.to_wire() }));
            }
            let pause = (4 * (now - began)).max(std::time::Duration::from_millis(100));
            tokio::time::sleep(pause.min(deadline - now)).await;
        }
    }

    pub(super) async fn do_dom_get(
        &self,
        selector: &str,
        property: DomProperty,
    ) -> Result<ResponseData> {
        let msg = match property {
            DomProperty::Html => json!({"type": "getHtml", "selector": selector}),
            DomProperty::Text => json!({"type": "getText", "selector": selector}),
            DomProperty::Attr { name } => {
                json!({"type": "getAttr", "selector": selector, "attr": name})
            }
        };
        let raw = self.invoke_bridge(&msg).await?;
        let data = Self::parse_bridge_response(raw)?;
        Ok(ResponseData::CommandResult {
            success: true,
            value: data
                .get("value")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            error: None,
        })
    }

    pub(super) async fn do_dom_set(
        &self,
        selector: &str,
        property: DomProperty,
        value: &str,
    ) -> Result<ResponseData> {
        let msg = match property {
            DomProperty::Html => json!({"type": "setHtml", "selector": selector, "value": value}),
            DomProperty::Text => json!({"type": "setText", "selector": selector, "value": value}),
            DomProperty::Attr { name } => {
                json!({"type": "setAttr", "selector": selector, "attr": name, "value": value})
            }
        };
        self.bridge_context_id().await?;
        let raw = self
            .invoke_bridge(&msg)
            .await
            .map_err(|error| super::unconfirmed_effect(error, "dom_set"))?;
        let _ = Self::parse_bridge_response(raw)?;
        Ok(ResponseData::CommandResult {
            success: true,
            value: None,
            error: None,
        })
    }

    pub(super) async fn do_fetch(
        &self,
        url: &str,
        method: Option<&str>,
        body: Option<&str>,
        headers: &[(String, String)],
    ) -> Result<ResponseData> {
        let body_part = match body {
            Some(b) => format!("body: {},", serde_json::to_string(b)?),
            None => String::new(),
        };
        // Stream the response and fail loud past the cap rather than reading an
        // unbounded body into the renderer and back over CDP — a silently
        // truncated body returned as success would be a lie. Mirrors the
        // browser-mode `fetchExpression`.
        let js = format!(
            r#"(async () => {{
                try {{
                    const r = await fetch({url}, {{method: {method}, credentials: "include", headers: {headers}, {body_part}}});
                    const MAX = {max};
                    const reader = r.body && r.body.getReader();
                    if (!reader) return {{ status: r.status, body: "" }};
                    const parts = []; let total = 0;
                    for (;;) {{
                        const {{ done, value }} = await reader.read();
                        if (done) break;
                        total += value.length;
                        if (total > MAX) {{ try {{ await reader.cancel(); }} catch (e) {{}} return {{ status: r.status, oversize: MAX }}; }}
                        parts.push(value);
                    }}
                    const merged = new Uint8Array(total); let off = 0;
                    for (const p of parts) {{ merged.set(p, off); off += p.length; }}
                    let body;
                    try {{ body = new TextDecoder("utf-8", {{ fatal: true }}).decode(merged); }}
                    catch (e) {{ return {{ status: r.status, binary: total }}; }}
                    return {{ status: r.status, body }};
                }} catch (e) {{
                    // The fetch never completed: refused/unresolved host, a blocked
                    // request, or a CORS denial. The browser collapses all of these
                    // to one opaque message — return THAT (not the V8 stack) as a
                    // typed discriminator the Rust side renders cleanly, exactly as
                    // `oversize`/`binary` are handled.
                    return {{ neterror: String((e && e.message) || e) }};
                }}
            }})()"#,
            url = serde_json::to_string(url)?,
            method = serde_json::to_string(method.unwrap_or("GET"))?,
            // `fetch` accepts an array of `[name, value]` pairs as the headers
            // init directly, so the typed wire shape passes through unchanged.
            headers = serde_json::to_string(headers)?,
            max = FETCH_MAX_BODY_BYTES,
        );
        let result = self
            .page
            .evaluate(&js)
            .await
            .map_err(|error| super::unconfirmed_effect(error, "fetch"))?;
        // A network-level failure (refused/unresolved host, blocked request, CORS
        // denial) caught inside the IIFE. Surface the browser's opaque reason
        // sanitized — never the raw V8 message-with-stack the bare rejection would
        // leak — and keep it the same `Other` class as the oversize/binary guards,
        // so all three fetch failures render consistently.
        if let Some(reason) = result.get("neterror").and_then(|v| v.as_str()) {
            return Err(WebPilotError::Other {
                detail: format!(
                    "fetch could not complete (network failure, blocked request, or CORS denial): {}",
                    webpilot::types::line_safe_clip(reason, 200)
                ),
            }
            .into());
        }
        if let Some(max) = result.get("oversize").and_then(|v| v.as_u64()) {
            return Err(WebPilotError::Other {
                detail: format!("response body exceeds the {max}-byte fetch limit"),
            }
            .into());
        }
        // A body that isn't valid UTF-8 is binary; lossy-decoding it would hand
        // the agent mojibake under a success status. Fail loud with the byte
        // count, mirroring the oversize guard above.
        if let Some(bytes) = result.get("binary").and_then(|v| v.as_u64()) {
            return Err(WebPilotError::Other {
                detail: format!("response body is not valid UTF-8 ({bytes} bytes); fetch returns text, not binary"),
            }
            .into());
        }
        let status = result
            .get("status")
            .and_then(|v| v.as_u64())
            .map(|s| s as u32);
        let body = result
            .get("body")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        Ok(ResponseData::FetchResult {
            success: true,
            status,
            body,
            error: None,
        })
    }
}

#[cfg(test)]
mod navigation_wait_tests {
    use super::next_document_loaded;
    use serde_json::{Value, json};

    fn settles_at(navigated: bool, events: &[&Value]) -> Option<usize> {
        let mut settles = next_document_loaded(navigated);
        events.iter().position(|event| settles(event))
    }

    fn committed(frame: Value, kind: &str) -> Value {
        json!({ "method": "Page.frameNavigated", "params": { "frame": frame, "type": kind } })
    }

    #[test]
    fn settles_on_the_load_of_a_document_the_previous_command_did_not_see() {
        let load = &json!({ "method": "Page.loadEventFired", "params": {} });
        let main = &committed(json!({ "id": "main" }), "Navigation");
        let subframe = &committed(json!({ "id": "child", "parentId": "main" }), "Navigation");
        let restored = &committed(json!({ "id": "main" }), "BackForwardCacheRestore");

        assert_eq!(settles_at(false, &[load]), None);
        assert_eq!(settles_at(false, &[subframe, load]), None);
        assert_eq!(settles_at(false, &[load, main, load]), Some(2));
        assert_eq!(settles_at(false, &[main, main, load]), Some(2));
        assert_eq!(settles_at(false, &[restored]), Some(0));
        assert_eq!(settles_at(true, &[load]), Some(0));
    }
}
