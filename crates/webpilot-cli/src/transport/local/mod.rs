//! Headless transport — speaks CDP directly to a Chrome for Testing instance.
//!
//! `LocalTransport` is the in-process equivalent of the Native Messaging Host
//! plus the extension service worker plus the content bridge. It owns one CDP
//! connection to the browser endpoint and drives the pinned page through a
//! flat-protocol session on it, plus the cached target id and optional
//! browser-context id needed for multi-agent isolation.
//!
//! Bridge.js auto-loads into the `webpilot_bridge` CDP isolated world on every
//! document (`install_bridge_world`) — the headless mirror of the browser
//! content script. Per-frame routing splits in two: `bridge_contexts` (the
//! isolated world, for `__webpilot_handle` calls) and `frame_contexts` (the
//! MAIN world, for page expressions and monitors). Both are set up in `open`
//! and rebound on page swaps (navigation, tab switch). Each context names its
//! host session, the page's or a cross-site iframe's (`frames`).
//!
//! The `do_*` command handlers are split across sibling modules by domain:
//!   - `action`  — page-mutating actions (click/type/scroll/drag/navigate/...)
//!   - `capture` — DOM extraction, screenshot, PDF, accessibility tree
//!   - `query`   — eval, wait, dom get/set, fetch
//!   - `state`   — cookies, console + network monitoring, session
//!   - `browser` — tab list/switch/new/close, frame list/switch, status
//!   - `frames`  — the frame forest across renderer processes
//!   - `device_frames` — the emulated device in cross-site iframes

mod action;
mod browser;
mod capture;
mod device_frames;
mod frames;
mod query;
mod state;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::Mutex;

use webpilot::dirs;
use webpilot::protocol::{Command, ResponseData};
use webpilot::types::{DomSnapshot, Download, DownloadOutcome, PolicyKey};
use webpilot::wait::WaitCondition;
use webpilot::{WebPilotError, WireError};

use crate::cdp::{CdpClient, CdpSession, DialogDesk};
use crate::session;
use device_frames::DeviceFrames;
use frames::{FrameContext, Host, RemoteFrame};

use super::Transport;
use super::local_context;

const BRIDGE_JS: &str = concat!(
    include_str!("../../../../../extension/vendor/semantics.js"),
    "\n",
    include_str!("../../../../../extension/content/bridge.js"),
);

/// Name of the CDP isolated world the bridge runs in — the headless mirror of
/// the browser-mode content-script world. DOM-manipulating bridge calls execute
/// here, off the page's reach, so a hostile page cannot tamper with how an index
/// resolves; page expressions (`eval`, `frame find`) and the console/network
/// monitors stay in the MAIN world, where they belong.
const BRIDGE_WORLD: &str = "webpilot_bridge";

/// Max CDP frame-tree depth any recursive walk descends. The tree is
/// browser-supplied, and Chrome caps real nesting far below this, so a depth
/// limit well above any genuine page lets a pathological or corrupted tree
/// degrade (a shorter list / "not found") instead of overflowing the stack. One
/// source for every frame walk in this module and its siblings.
pub(super) const MAX_FRAME_DEPTH: u32 = 256;

/// frame_id (CDP string) → one world's context in that frame.
type ContextMap = Arc<Mutex<HashMap<String, FrameContext>>>;

pub struct LocalTransport {
    pub(crate) browser: Arc<CdpClient>,
    pub(crate) page: CdpSession,
    pub(crate) browser_context_id: Option<String>,
    pub(crate) target_id: String,
    /// `Some(dead_id)` when the persisted pin named a page that has closed, so
    /// this transport is bound to a fallback survivor instead. `send` then refuses
    /// any command that would ACT on the active page (TabNotFound), so a page
    /// action never silently runs on the retargeted tab, while tab management,
    /// status and the browser-global ops proceed so the agent can re-pin. A
    /// reading of the pin rather than a verdict held across commands:
    /// `reconcile_binding` recomputes it per command, and the report that consumes
    /// it moves the pin onto the fallback.
    pub(crate) pin_vanished: Option<String>,
    /// The bound page did not answer `Page.enable` within `PROBE` when it was
    /// attached: a dialog it raised while no command was attached — which no
    /// later session can answer — or a script that has not finished holds its
    /// renderer. Commands that act on the page re-attach to check again and
    /// fail `TabUnresponsive` while it holds; tab management and status, which
    /// need only the browser, proceed so the agent can close it.
    pub(crate) page_held: bool,
    /// The dialog responder's answer and record, shared by every page session.
    pub(crate) dialogs: DialogDesk,
    /// Top frame id (CDP string). Refreshed on every page swap (`prime_page`, on
    /// open and tab switch), so it always names the bound tab's main frame.
    /// Resolves the bridge context for the main frame when no iframe is switched.
    pub(crate) main_frame_id: String,
    /// frame_id (CDP string) → MAIN-world **`uniqueContextId`**, for page
    /// expressions. Populated by each host's background subscriber from each
    /// frame's default (`isDefault`) `Runtime.executionContextCreated`. The
    /// unique id (not the reusable integer `id`) is stored so a stale entry can
    /// never resolve to a different context after a cross-process navigation.
    pub(crate) frame_contexts: ContextMap,
    /// frame_id (CDP string) → the bridge isolated world's `uniqueContextId`.
    /// Populated by the same subscribers from the `BRIDGE_WORLD`-named context
    /// that `Page.addScriptToEvaluateOnNewDocument` creates per document.
    pub(crate) bridge_contexts: ContextMap,
    /// The cross-site iframes of the bound page this transport has attached,
    /// by frame id (`frames`). Dropped with the binding.
    pub(crate) remote_frames: Mutex<HashMap<String, Arc<RemoteFrame>>>,
    /// Active frame for evaluation. `None` means the page's main world.
    pub(crate) active_frame_id: Arc<Mutex<Option<String>>>,
    /// The device emulation this transport has put on the page it is bound to, so
    /// [`Self::ensure_device_emulation`] can tell an unchanged device (no CDP work)
    /// from one another process has changed under it. A cache, not authority: the
    /// persisted record decides, and a stale entry costs one idempotent re-apply.
    device_applied: Option<DeviceState>,
    /// The emulation of `device_applied` in the page's cross-site iframes.
    device_frames: Option<DeviceFrames>,
    /// Whether the console / network monitors are armed. Their hooks live on
    /// `window` and are wiped by every full-document navigation, so an armed
    /// monitor rides on [`Self::monitor_hooks`] rather than on any one document.
    pub(crate) console_monitoring: Arc<AtomicBool>,
    pub(crate) network_monitoring: Arc<AtomicBool>,
    /// `Page.addScriptToEvaluateOnNewDocument` identifier per armed monitor, so
    /// its hook enters each document BEFORE the document's own scripts — a page's
    /// startup `console.log` / `fetch` is otherwise recorded nowhere. Chrome scopes
    /// the registration to the CDP session and drops it on disconnect, so the
    /// record is meaningful only for `page`'s session: it is re-established per
    /// process and cleared wherever the pinned page is swapped. Reconciled against
    /// the `eval` gate at every command by `ensure_monitor_hooks`, so a deny that
    /// lands mid-session stops the injection instead of riding a stale grant.
    monitor_hooks: Mutex<HashMap<Monitor, String>>,
    /// Shared lock on the named context's liveness file, held for this
    /// transport's whole lifetime (`None` for the default context). It is the
    /// signal a concurrent `gc_expired_contexts` probes with a non-blocking
    /// *exclusive* attempt: while any transport holds the shared lock the sweep
    /// skips the context, so a long-lived session (an MCP server reusing one
    /// transport past the idle TTL) is never disposed out from under itself.
    /// Being shared, it never blocks another resolve — only the GC's disposal.
    /// Dropped with the transport, which frees the context to be reaped once
    /// truly idle.
    _context_lock: Option<std::fs::File>,
    /// The download behavior this command established, or `None` if the browser
    /// would not take it. Re-sent before every command rather than cached:
    /// Chrome drops a download override when the client that set it
    /// disconnects, and every short-lived CLI process is such a client — so a
    /// remembered setting says nothing about what the browser is doing now.
    download_behavior: Option<DownloadBehavior>,
}

/// Chrome's disposition toward a download, chosen by the `download` policy key.
/// `Deny` refuses the transfer in the network stack, so a denied download never
/// reaches the filesystem — the gate is the browser's, not a cancellation race
/// after the bytes have started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DownloadBehavior {
    AllowAndName,
    Deny,
}

impl DownloadBehavior {
    fn from_policy() -> Self {
        if crate::policy::denies(PolicyKey::Download) {
            Self::Deny
        } else {
            Self::AllowAndName
        }
    }

    fn as_cdp(self) -> &'static str {
        match self {
            Self::AllowAndName => "allowAndName",
            Self::Deny => "deny",
        }
    }
}

impl LocalTransport {
    /// Connect to a headless Chrome (launching one if needed) and resolve a
    /// page target. When `context_name` is `Some`, attaches to that context's
    /// page (creating the context on first call).
    pub async fn open(context_name: Option<&str>) -> Result<Self> {
        let ws_url = session::ensure_session().await?;
        // Chrome can exit between `ensure_session`'s liveness check and this
        // connect, leaving a stale URL. A connect failure there means the
        // session is dead, not that the command is impossible — discard it and
        // relaunch once before giving up, so a transient teardown doesn't
        // surface as a hard failure.
        let browser = match CdpClient::connect(&ws_url).await {
            Ok(browser) => browser,
            Err(_) => {
                // Invalidate only if this is still the session we failed on —
                // a concurrent `open` may have already relaunched a fresh one.
                session::invalidate_session_if_current(&ws_url);
                let ws_url = session::ensure_session().await?;
                CdpClient::connect(&ws_url).await?
            }
        };
        let browser = Arc::new(browser);

        // Push-based target discovery: a click-opened popup is correlated by
        // the `Target.targetCreated` event captured during an action's bridge
        // window — the headless mirror of browser mode's `tabs.onCreated`
        // listener. Idempotent per connection.
        browser
            .send(
                "Target.setDiscoverTargets",
                Some(serde_json::json!({"discover": true})),
            )
            .await?;

        let dialogs = DialogDesk::new(webpilot::settings::get().chrome.accept_dialogs);
        let (mut attached, browser_context_id, target_id, context_lock, pin_vanished) =
            resolve_target(&browser, context_name, &dialogs).await?;

        // Prime the page: spawn its context listener, register the bridge world,
        // resolve the main frame, re-emit contexts. `attach_to_page` already
        // enabled Runtime, but its initial `executionContextCreated` events (and
        // the bridge world's) predate the listener's subscription, so the re-emit
        // inside `prime_page` repopulates the maps for every existing context.
        let (frame_contexts, bridge_contexts, main_frame_id) =
            prime_page(&mut attached, &target_id).await?;

        // Restore the bound tab's frame scope across CLI invocations VERBATIM. CLI
        // calls are separate processes, so without persistence `frame switch` would
        // be a no-op — the next `eval` would lose the active frame and silently fall
        // back to the main world. A frame that has since VANISHED is deliberately
        // KEPT, not dropped: a scoped command then resolves it as `FrameNotFound`
        // (exit 4 → recapture / re-switch) instead of SILENTLY running in the main
        // frame, matching browser mode (which keeps `activeFrameId` and
        // FrameNotFounds via `frameVanishedError`). The clear is deferred to the
        // recovery paths that REPORT it — `frame list` re-validates against the
        // live tree and returns the reset, `frame main` / a fresh `frame switch`
        // replace it — so the agent is never silently retargeted on open.
        let restored_active =
            TabRecord::ActiveFrame.read(browser_context_id.as_deref(), &target_id);

        // Restore the armed-monitor state across CLI invocations: `network
        // start` in one process must keep recording through navigations run
        // from later processes, exactly as the browser-mode service worker's
        // per-tab monitoring survives because the worker itself persists.
        let (console_armed, network_armed) = read_persisted_monitors(browser_context_id.as_deref());

        let mut transport = Self {
            browser,
            page: attached.session,
            browser_context_id,
            target_id,
            pin_vanished,
            page_held: attached.held,
            dialogs,
            main_frame_id,
            frame_contexts,
            bridge_contexts,
            remote_frames: Mutex::new(HashMap::new()),
            active_frame_id: Arc::new(Mutex::new(restored_active)),
            device_applied: None,
            device_frames: None,
            console_monitoring: Arc::new(AtomicBool::new(console_armed)),
            network_monitoring: Arc::new(AtomicBool::new(network_armed)),
            _context_lock: context_lock,
            download_behavior: None,
            monitor_hooks: Mutex::new(HashMap::new()),
        };
        // The emulation an agent set is put on the page here rather than waiting
        // for the first command's reconcile: the headless-only commands that reach
        // `page()` directly never pass through `send`.
        transport.ensure_device_emulation().await;
        Ok(transport)
    }

    pub(crate) fn persisted_context_key(&self) -> Option<&str> {
        self.browser_context_id.as_deref()
    }

    pub fn page(&self) -> &CdpSession {
        &self.page
    }

    pub fn browser(&self) -> &CdpClient {
        &self.browser
    }

    // ── Frame routing ────────────────────────────────────────────────────

    /// The MAIN-world execution-context id `expression`s evaluate in: `None`
    /// means the page's default world (no iframe switched). A switched frame
    /// whose context has not announced itself within the probe window — the
    /// listener repopulates the map asynchronously after open/rebind — is a
    /// typed `FrameNotFound`, never a silent fall-through to the main world:
    /// that would run the agent's code in a frame it did not choose.
    async fn active_context_id(&self) -> Result<Option<FrameContext>> {
        let active = self.active_frame_id.lock().await.clone();
        let Some(fid) = active else { return Ok(None) };
        Ok(Some(self.await_context(&self.frame_contexts, &fid).await?))
    }

    /// The bridge isolated-world context for the active frame (the switched
    /// iframe, or the main frame when none is switched). Always explicit — the
    /// bridge never runs in the page's default world — so it polls for the
    /// `BRIDGE_WORLD` context the auto-injected script creates, surfacing a
    /// typed `FrameNotFound` if it never appears rather than silently routing a
    /// bridge call into the page's main world.
    async fn bridge_context_id(&self) -> Result<FrameContext> {
        let fid = self.scoped_frame().await;
        self.await_context(&self.bridge_contexts, &fid).await
    }

    /// The frame commands act in: the switched one, else the main frame.
    async fn scoped_frame(&self) -> String {
        let active = self.active_frame_id.lock().await.clone();
        active.unwrap_or_else(|| self.main_frame_id.clone())
    }

    /// Frame `fid`'s context, as [`Self::await_contexts`] resolves it, or the
    /// typed reason it has none.
    async fn await_context(&self, map: &ContextMap, fid: &str) -> Result<FrameContext> {
        if let Some(context) = self.await_contexts(map, &[fid]).await.pop().flatten() {
            return Ok(context);
        }
        let missing = if !self.page.is_alive() {
            WebPilotError::ConnectionLost {
                detail: format!("CDP session detached before frame {fid} could be reached"),
            }
        } else if self.awaits_a_frame().await {
            frames::held_frame(fid)
        } else {
            WebPilotError::FrameNotFound {
                selector: format!("frame {fid}"),
            }
        };
        Err(self.reclassify_if_tab_gone(missing).await.into())
    }

    /// The context `map` holds for each of `fids`, in order. The contexts
    /// populate asynchronously as the listeners observe
    /// `executionContextCreated`, so a just-navigated frame may not be mapped the
    /// instant a command fires: one still missing is polled for, up to `PROBE`,
    /// while the page holds its frame. A frame that is gone gets no context, so
    /// it is not waited for. Looking for a frame also attaches the remote frames,
    /// whose contexts no other session announces.
    pub(super) async fn await_contexts(
        &self,
        map: &ContextMap,
        fids: &[&str],
    ) -> Vec<Option<FrameContext>> {
        let deadline = tokio::time::Instant::now() + PROBE;
        loop {
            let found = self.usable_contexts(map, fids).await;
            let missing: Vec<&str> = fids
                .iter()
                .zip(&found)
                .filter_map(|(fid, context)| context.is_none().then_some(*fid))
                .collect();
            if missing.is_empty() || tokio::time::Instant::now() >= deadline {
                return found;
            }
            // The look attaches a remote frame, whose context arrives while the look
            // may still wait for another frame, or for a busy page.
            let gone = async {
                while self.holds_any_frame(&missing).await {
                    tokio::time::sleep(webpilot::settings::timeouts().poll_interval).await;
                }
            };
            let arrived = async {
                let is_usable = |context: &Option<_>| context.is_some();
                while !(self.usable_contexts(map, &missing).await.iter()).any(is_usable) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            };
            tokio::select! {
                () = gone => return found,
                () = arrived => {}
                () = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    /// The context `map` holds for each of `fids`, but for a held frame: what is
    /// sent there waits for the script that holds it.
    async fn usable_contexts(&self, map: &ContextMap, fids: &[&str]) -> Vec<Option<FrameContext>> {
        let held = self.held_hosts().await;
        let map = map.lock().await;
        fids.iter()
            .map(|fid| map.get(*fid).filter(|c| !held.contains(&c.host)).cloned())
            .collect()
    }

    /// Whether the page still holds any of the frames `fids`. The main frame
    /// lasts as long as the page's session. An unreadable forest counts as
    /// holding them: an uncertain read never declares a frame gone.
    async fn holds_any_frame(&self, fids: &[&str]) -> bool {
        // A frame moving into its parent's process can be missed by one read,
        // which asks the page before the browser, so two in a row decide.
        for _ in 0..2 {
            if !self.page.is_alive() {
                return false;
            }
            if fids.contains(&self.main_frame_id.as_str()) {
                return true;
            }
            match self.frame_forest().await {
                Ok(forest) if fids.iter().all(|fid| frames::rules_out(&forest, fid)) => {}
                _ => return true,
            }
        }
        false
    }

    /// Force the Runtime to re-emit `executionContextCreated` for every existing
    /// context and wait, briefly, until each of `frame_ids` has its MAIN-world
    /// context recorded. The async listener can lag a navigation, so without
    /// this a frame whose context simply hasn't landed yet would be acted on (or
    /// silently skipped) as if it had no MAIN world. Best-effort: returns once
    /// all are present or the short budget expires. Used before a `frame find`
    /// predicate judges every candidate, and after a frame switch.
    async fn settle_frame_contexts(&self, frame_ids: &[String]) {
        // Drop any existing entry for these frames first. After a navigation the
        // map can still hold a *stale* uniqueContextId — the `executionContext\
        // Destroyed` event that prunes it is processed asynchronously — and
        // `Runtime.disable`/`enable` does not emit `executionContextsCleared`, so
        // a bare `contains_key` would treat that dead id as "settled" and the
        // caller would evaluate against a context CDP has already discarded.
        // Clearing makes "settled" mean a context *re-observed* after the re-emit
        // below, not a leftover from before the navigation.
        {
            let mut map = self.frame_contexts.lock().await;
            for fid in frame_ids {
                map.remove(fid);
            }
        }
        reemit_execution_contexts(&self.page).await;
        let remotes: Vec<Arc<RemoteFrame>> =
            self.remote_frames.lock().await.values().cloned().collect();
        let reemits = remotes
            .iter()
            .filter(|remote| !remote.is_held())
            .map(|remote| {
                let session = remote.session();
                remote.exchange(async move { reemit_execution_contexts(&session).await })
            });
        futures_util::future::join_all(reemits).await;
        for _ in 0..20 {
            let all_present = {
                let map = self.frame_contexts.lock().await;
                frame_ids.iter().all(|fid| map.contains_key(fid))
            };
            if all_present {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    /// Evaluate `expression` in `context` (the page's default world when `None`),
    /// on the session of the context's host, returning either its serialized
    /// value or — when `by_value` is false — the `objectId` of the remote result
    /// under `/result/objectId`. `uniqueContextId` (not the reusable integer id)
    /// means a context destroyed between map read and send fails cleanly instead
    /// of landing in a different context that reused the integer; so does one
    /// whose remote frame the binding no longer holds.
    pub(super) async fn eval_in_context(
        &self,
        expression: &str,
        context: Option<&FrameContext>,
        by_value: bool,
    ) -> Result<Value> {
        self.eval_in_context_with_timeout(
            expression,
            context,
            by_value,
            webpilot::settings::timeouts().cdp_send,
        )
        .await
    }

    /// As `eval_in_context`, but bounds the CDP round-trip by an explicit
    /// deadline. A `wait` evaluates a polling loop *inside* the page that
    /// resolves only once its own `timeout_ms` elapses, so the CDP send must
    /// outlive that loop — under the default `cdp_send` a `wait --timeout 60`
    /// would otherwise be cut to a false 30s `Timeout` while the page is still
    /// legitimately waiting (the browser-mode twin runs on the extension's own
    /// timer and waits the full duration; this keeps the two in parity).
    pub(super) async fn eval_in_context_with_timeout(
        &self,
        expression: &str,
        context: Option<&FrameContext>,
        by_value: bool,
        timeout: std::time::Duration,
    ) -> Result<Value> {
        let host = context.map_or(&Host::Page, |c| &c.host);
        let Some(session) = self.host_session(host).await else {
            return Err(crate::cdp::ContextGone.into());
        };
        let context_id = context.map(|c| c.unique_id.as_str());
        evaluate(&session, expression, context_id, by_value, timeout).await
    }

    /// Evaluate a page expression in the active MAIN-world context (`eval`,
    /// `frame find`, readyState/title probes).
    pub(super) async fn eval_in_active(&self, expression: &str) -> Result<Value> {
        let cid = self.active_context_id().await?;
        match self.eval_in_context(expression, cid.as_ref(), true).await {
            Ok(result) => Ok(decode_eval_result(&result)),
            Err(e) if is_stale_context(&e) => {
                // The active frame's MAIN-world context was destroyed by a
                // navigation, but the map can still hand back that dead id until
                // the async `executionContextDestroyed` lands — including right
                // after a structural `frame switch` that bound a since-navigated
                // frame. Drop the stale id and re-resolve (`active_context_id`
                // then waits for the new document's context), retrying once: the
                // MAIN-world mirror of the bridge path's renderer-swap retry.
                if let Some(stale) = &cid {
                    self.frame_contexts
                        .lock()
                        .await
                        .retain(|_, v| v.unique_id != stale.unique_id);
                }
                let fresh = self.active_context_id().await?;
                let result = self
                    .eval_in_context(expression, fresh.as_ref(), true)
                    .await?;
                Ok(decode_eval_result(&result))
            }
            Err(e) => Err(e),
        }
    }

    /// Resolve a bridge-owned reference (`window.__webpilot_state.…`) to a CDP
    /// `objectId` — a live handle CDP can act on directly (e.g.
    /// `DOM.setFileInputFiles`). Runs in the bridge isolated world, where that
    /// state lives. `None` when the result is not an object (a primitive,
    /// `null`, or `undefined`), which the caller maps to its own typed error;
    /// keeping the object by reference (`returnByValue: false`) means identity,
    /// not a serialized copy, crosses to CDP. The object belongs to the host
    /// returned beside it: only that host's session can act on it.
    pub(super) async fn eval_object_id(&self, expression: &str) -> Result<Option<(String, Host)>> {
        let cid = self.bridge_context_id().await?;
        let result = self.eval_in_context(expression, Some(&cid), false).await?;
        Ok(result
            .get("objectId")
            .and_then(|v| v.as_str())
            .map(|id| (id.to_owned(), cid.host)))
    }

    // ── Bridge invocation ────────────────────────────────────────────────

    /// Call `__webpilot_handle(msg)` in the bridge isolated world. The bridge
    /// auto-loads there on every document (`install_bridge_world`), so there is
    /// no per-call injection — only the context to target.
    pub(super) async fn invoke_bridge(&self, msg: &Value) -> Result<Value> {
        self.invoke_bridge_with_timeout(msg, webpilot::settings::timeouts().cdp_send)
            .await
    }

    /// As `invoke_bridge`, but bounds the CDP round-trip by `timeout` instead of
    /// the default `cdp_send`. Used by the `wait` path, whose in-page poll loop
    /// resolves only at its own deadline.
    pub(super) async fn invoke_bridge_with_timeout(
        &self,
        msg: &Value,
        timeout: std::time::Duration,
    ) -> Result<Value> {
        // Hand the message to the bridge via `JSON.parse`, NOT as an inlined
        // object literal: `__webpilot_handle({…})` evaluates the payload as
        // source, where `{"__proto__": v}` is a prototype SETTER that silently
        // drops a real `__proto__` key (a `session import` storage key the page
        // legitimately had), and inlining external data (a session file's
        // values) as code is needlessly injection-adjacent even in the isolated
        // world. `JSON.parse` treats every key as data, `__proto__` included.
        // Double-encode so the JSON string is itself a valid JS string literal.
        let payload = serde_json::to_string(&msg.to_string()).expect("string serializes");
        let js = format!("(async () => __webpilot_handle(JSON.parse({payload})))()");

        let cid = self.bridge_context_id().await?;
        match self
            .eval_in_context_with_timeout(&js, Some(&cid), true, timeout)
            .await
        {
            Ok(result) => Ok(decode_eval_result(&result)),
            Err(e) if is_stale_context(&e) => {
                // A navigation destroyed the isolated world this `cid` named, but
                // the context map can still hand it back until the async
                // `executionContextDestroyed` event is processed (a window the
                // slower the machine, the wider). Drop just that stale id and
                // re-resolve — `bridge_context_id` then waits for the new
                // document's context — and retry once. This is the renderer-swap
                // race Puppeteer/Playwright also retry through.
                self.bridge_contexts
                    .lock()
                    .await
                    .retain(|_, v| v.unique_id != cid.unique_id);
                let fresh = self.bridge_context_id().await?;
                let result = self
                    .eval_in_context_with_timeout(&js, Some(&fresh), true, timeout)
                    .await?;
                Ok(decode_eval_result(&result))
            }
            Err(e) => Err(e),
        }
    }

    pub(super) fn parse_bridge_response(val: Value) -> Result<Value> {
        if val.get("success").and_then(|v| v.as_bool()) == Some(false)
            && let Some(error) = val.get("error")
        {
            let wire: WireError =
                serde_json::from_value(error.clone()).unwrap_or_else(|_| WireError {
                    code: "Other".into(),
                    message: error.to_string(),
                    data: Default::default(),
                });
            return Err(WebPilotError::from_wire(wire).into());
        }
        Ok(val)
    }

    // ── Navigation (with cross-origin renderer swap handling) ────────────

    /// Wait for the bound document to match the committed URL and finish parsing.
    async fn await_live_bridge_context(&self) {
        // The URL the bridge must agree it is live ON must carry the fragment, the
        // way `location.href` does. `Page.getFrameTree`'s `Frame.url` STRIPS the
        // fragment (CDP carries it separately in `urlFragment`), so comparing a
        // frame-tree url against the bridge's `location.href` never matched for a
        // `#fragment` navigation — the only bridge context was evicted every poll
        // until the navigation timeout, after which the capture failed as
        // `FrameNotFound`. `bound_target_url` (Target.getTargets) carries the
        // fragment, exactly as the rest of the transport's URL comparisons do.
        let want = self.bound_target_url().await;
        if want.is_empty() {
            return;
        }
        let deadline = std::time::Instant::now() + webpilot::settings::timeouts().navigation;
        loop {
            if std::time::Instant::now() >= deadline || !self.holds_scoped_frame().await {
                return;
            }
            if let Ok(cid) = self.bridge_context_id().await {
                let live = self
                    .eval_in_context_with_timeout(
                        "JSON.stringify([location.href, document.readyState])",
                        Some(&cid),
                        true,
                        PROBE,
                    )
                    .await
                    .ok()
                    .and_then(|v| decode_eval_result(&v).as_str().map(str::to_owned))
                    .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
                    .is_some_and(|a| a.len() == 2 && a[0] == want && a[1] != "loading");
                if live {
                    return;
                }
            }
            tokio::time::sleep(webpilot::settings::timeouts().poll_interval).await;
        }
    }

    /// After a click navigated the switched iframe, wait until its bridge context
    /// names a NEW, parsed document. The navigation replaced the frame's execution
    /// context, so a context id different from `before` with a `readyState` past
    /// `loading` is the signal the new page is ready — without it the snapshot is
    /// the pre-click document, since an iframe-internal navigation never touches
    /// the top URL the main settle watches. Bounded by the navigation budget.
    async fn await_live_active_frame_context(&self, before: Option<String>) {
        let deadline = std::time::Instant::now() + webpilot::settings::timeouts().navigation;
        loop {
            if std::time::Instant::now() >= deadline || !self.holds_scoped_frame().await {
                return;
            }
            if let Ok(cid) = self.bridge_context_id().await
                && Some(&cid.unique_id) != before.as_ref()
            {
                let parsed = self
                    .eval_in_context_with_timeout("document.readyState", Some(&cid), true, PROBE)
                    .await
                    .ok()
                    .and_then(|v| decode_eval_result(&v).as_str().map(str::to_owned))
                    .is_some_and(|s| s != "loading");
                if parsed {
                    return;
                }
            }
            tokio::time::sleep(webpilot::settings::timeouts().poll_interval).await;
        }
    }

    /// Put the persisted device emulation on the bound page, per command.
    ///
    /// The emulation is one record with two lifetimes: `Emulation.setDeviceMetricsOverride`
    /// outlives the CDP client that set it while `Emulation.setUserAgentOverride`
    /// reverts the moment that client disconnects. So a session that established
    /// it once and never looked again drifts — a `device set` from another process
    /// lands its viewport on the page and not its user agent, leaving a mobile
    /// viewport behind a desktop identity that WebPilot itself created and reports
    /// nowhere, and a `device reset` elsewhere cannot reach the UA override this
    /// session owns. Reconciling here, at the sink every command passes, is what
    /// makes the whole device answer to the persisted record.
    ///
    /// The applied record is a cache, never authority: it only decides whether
    /// there is CDP work to do, so an unchanged device costs one small file read
    /// and nothing else, and a stale cache costs one idempotent re-apply.
    ///
    /// A `device` deny stops the restore, not the emulation already live: refusing
    /// to establish an identity is the gate's job, while clearing one mid-session
    /// would be an effect of its own. The persisted state stays on disk for when
    /// `device` is re-allowed.
    async fn ensure_device_emulation(&mut self) {
        if crate::policy::denies(webpilot::types::PolicyKey::Device) {
            return;
        }
        let desired = read_persisted_device(self.persisted_context_key());
        if desired == self.device_applied {
            return;
        }
        let applied = self.emulate(desired.as_ref()).await;
        // Failing must not be SILENT — the agent set this emulation (UA/viewport
        // are identity-shaping) and a session quietly running without it would lie
        // about what the page sees — and must not fail the command either, which
        // would block the `device reset` that recovers. Warn, and leave the record
        // untouched so the next command tries again.
        match applied {
            Ok(()) => self.device_applied = desired,
            Err(e) => tracing::warn!(
                "device emulation could not be applied: {e} — the page sees the REAL \
                 user agent/viewport; run `webpilot device set …` again or `webpilot \
                 device reset` to clear the persisted emulation"
            ),
        }
    }

    /// Put `device`, or none, on the bound page and its cross-site iframes.
    async fn emulate(&mut self, device: Option<&DeviceState>) -> Result<()> {
        if let Some(frames) = self.device_frames.take() {
            frames.detach(&self.page).await?;
        }
        let Some(device) = device else {
            return DeviceState::clear(&self.page).await;
        };
        device.apply(&self.page).await?;
        self.device_frames = Some(DeviceFrames::attach(&self.browser, &self.page, device).await?);
        Ok(())
    }

    /// Point Chrome's downloads at this context's artifact directory, or refuse
    /// them outright when policy denies the `download` key.
    ///
    /// Called before every command rather than once at open: the policy store is
    /// read from disk each time, so a long-lived transport picks up a rule change
    /// immediately, while the cached verdict keeps the steady state free of CDP
    /// traffic. `allowAndName` is what makes the destination WebPilot's to choose
    /// — Chrome names each file by its download GUID, so a server-supplied
    /// `Content-Disposition` filename never becomes a path.
    async fn ensure_download_behavior(&mut self) {
        let desired = DownloadBehavior::from_policy();
        let mut params = json!({
            "behavior": desired.as_cdp(),
            "eventsEnabled": true,
        });
        if let Some(ctx) = &self.browser_context_id {
            params["browserContextId"] = json!(ctx);
        }
        if desired == DownloadBehavior::AllowAndName {
            params["downloadPath"] = json!(self.downloads_dir().to_string_lossy());
        }
        // Best-effort: a browser that will not take the setting still serves
        // every command that has nothing to do with downloads, and `status` is
        // exactly what someone runs to find out why. The record stays `None`, so
        // a download that happens anyway is reported without claiming a
        // disposition WebPilot did not establish.
        self.download_behavior = match self
            .browser
            .send("Browser.setDownloadBehavior", Some(params))
            .await
        {
            Ok(_) => Some(desired),
            Err(e) => {
                tracing::warn!("could not set Chrome's download behavior: {e}");
                None
            }
        };
    }

    /// The downloads in `sweep` this command is answerable for.
    ///
    /// The subscription is browser-wide, so it also carries downloads this
    /// command had nothing to do with — another tab's, or one Chrome started for
    /// itself. Attributing those would be a lie in the same shape as the silence
    /// it replaced, so a download counts only when it names a frame of the driven
    /// page or of a tab this command opened. The frame tree is fetched only once
    /// something announced, leaving the common no-download path free of the round
    /// trip.
    pub(super) async fn credit_downloads(
        &self,
        sweep: DownloadSweep,
        acted_on: Option<std::collections::HashSet<String>>,
    ) -> Vec<Download> {
        if sweep.watches.is_empty() {
            return Vec::new();
        }
        // `acted_on` is the frame tree of the page the command ACTED on, when
        // that is no longer the pinned one — a click that opened a popup moves
        // the pin, and the download may well have started in the page left
        // behind.
        let mut frames = match acted_on {
            Some(frames) => frames,
            None => self.page_frame_ids().await,
        };
        // A page target's id is its main frame's id — the identity
        // `opened_targets` already turns on — so this restores the acted-on
        // page's top frame for free when the pin has moved to a popup adoption
        // did not anticipate (a `window.open()` from a handler).
        frames.insert(sweep.acted_on);
        frames.extend(sweep.opened_targets);
        // What THIS command applied, so a cancellation can be named as the
        // policy's doing. `None` means the call failed and the browser's
        // disposition is unknown, which makes a plain cancellation the honest
        // reading.
        let denied = self.download_behavior == Some(DownloadBehavior::Deny);
        sweep
            .watches
            .into_iter()
            .filter(|w| frames.contains(&w.frame_id))
            .map(|w| w.into_download(denied))
            .collect()
    }

    /// Collect and credit in one step, for the paths where the driven page is
    /// the only tab a download could have landed in.
    pub(super) async fn downloads_from(
        &self,
        events: &mut tokio::sync::broadcast::Receiver<Value>,
        promised: bool,
    ) -> Vec<Download> {
        let sweep =
            collect_downloads(events, &self.downloads_dir(), &self.target_id, promised).await;
        self.credit_downloads(sweep, None).await
    }

    /// Every frame id of the driven page, main frame included.
    pub(super) async fn page_frame_ids(&self) -> std::collections::HashSet<String> {
        self.frame_forest()
            .await
            .map(|forest| forest.into_iter().map(|f| f.info.frame_id).collect())
            .unwrap_or_default()
    }

    fn downloads_dir(&self) -> PathBuf {
        dirs::downloads_dir(self.browser_context_id.as_deref())
    }

    pub(super) async fn navigate_reconnect(&mut self, url: &str) -> Result<Vec<Download>> {
        let before_url = self.bound_target_url().await;
        let dialog_mark = self.dialog_mark();
        // Subscribed before the navigate: a download Chrome announces while the
        // command is still in flight must not fire into a gap.
        let mut download_events = self.browser.subscribe_events();

        // One budget for the whole navigation, counted from the moment it is
        // sent: the `Page.navigate` reply, each settle probe and each poll wait
        // only for what remains of it, so `timeouts.navigation` is the longest a
        // navigation takes.
        let navigation = webpilot::settings::timeouts().navigation;
        let deadline = std::time::Instant::now() + navigation;

        // `Page.navigate` outcomes:
        // - `errorText` with a concrete net code (DNS, refused, CSP) → fail now.
        // - `errorText == net::ERR_ABORTED` → a cross-site swap superseded the old
        //   renderer's load; usually benign and the new load settles below, but
        //   keep it as the error to report if nothing ever settles.
        // - `Ok` with a `loaderId` → a document load; identifies this navigation
        //   for same-URL reloads, where the URL alone can't.
        // - `Ok` without a `loaderId` → a same-document (fragment) navigation;
        //   already complete, nothing to wait for.
        // - send `Timeout` → the budget ran out before the server answered
        //   (`Page.navigate` replies only once the load has a response).
        // - any other send `Err` → the connection or the session dropped; report
        //   it if the navigation never lands.
        let mut start_error = None;
        let mut is_download = false;
        let loader_id = match self
            .page
            .send_with_timeout(
                "Page.navigate",
                Some(json!({"url": url})),
                deadline.saturating_duration_since(std::time::Instant::now()),
            )
            .await
        {
            Ok(result) => {
                match result.get("errorText").and_then(|v| v.as_str()) {
                    Some("net::ERR_ABORTED") => {
                        start_error = Some(WebPilotError::NavigationFailed {
                            url: url.to_string(),
                            reason: "net::ERR_ABORTED".into(),
                        });
                    }
                    Some(reason) if !reason.is_empty() => {
                        return Err(WebPilotError::NavigationFailed {
                            url: url.to_string(),
                            reason: reason.to_string(),
                        }
                        .into());
                    }
                    _ => {}
                }
                is_download = result
                    .get("isDownload")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let loader = result
                    .get("loaderId")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                // A same-document navigation (no new loader, no error) — a hash
                // or history change — is already complete and leaves the document
                // and its frames intact, so the active frame stays valid.
                if loader.is_none() && start_error.is_none() {
                    return Ok(self.downloads_from(&mut download_events, is_download).await);
                }
                loader
            }
            Err(e) => match crate::into_webpilot_error(e) {
                WebPilotError::Timeout { .. } => {
                    return Err(self.abandon_navigation(navigation).await.into());
                }
                e => {
                    start_error = Some(e);
                    None
                }
            },
        };

        // ERR_ABORTED is a STAY-PUT, not a failure: a 204/download/intercepted
        // load aborts without committing a new document, leaving the previous page
        // live and capturable. Bound its wait by the short PROBE — a TRANSITIONAL
        // abort (a swap that supersedes the load) commits a new document within it
        // and settles below; a TERMINAL one never commits, and spinning to the
        // end of the budget only delays a false NavigationFailed. (A concrete net
        // error already returned above; a send `Err` keeps the whole budget so a
        // real socket drop isn't masked.)
        let mut aborted = matches!(
            &start_error,
            Some(WebPilotError::NavigationFailed { reason, .. }) if reason == "net::ERR_ABORTED"
        );
        let mut settle_by = if aborted {
            deadline.min(std::time::Instant::now() + PROBE)
        } else {
            deadline
        };
        let loader = loader_id.as_deref();
        loop {
            // An unreadable target list is read again on the next poll.
            if let Ok(target) = self.bound_target().await {
                let Some(target_url) = target else {
                    return Err(WebPilotError::NavigationFailed {
                        url: before_url.to_string(),
                        reason: "the tab being navigated was closed".into(),
                    }
                    .into());
                };
                if target_url != before_url {
                    // Cross-site or cross-page navigation: the renderer process
                    // may have swapped, but the flat session is attached to the
                    // TARGET and survives it. Only document-scoped state resets:
                    // the active iframe scope and the bridge-context readiness
                    // gate. (The context listener, the registered bridge world,
                    // and the monitor hooks are session-scoped and carry over.)
                    if navigation_settled(&self.page, loader, &before_url, settle_by).await {
                        self.clear_active_frame().await;
                        // Force the new document's contexts to re-announce
                        // themselves. The new bridge/main-world
                        // `executionContextCreated` events fire once; if that
                        // burst overflowed the event ring, the async listener
                        // dropped them and the context maps would stay empty,
                        // so `await_live_bridge_context` below would poll to its
                        // deadline and every later bridge command fail
                        // `FrameNotFound` on a live page. `reemit` (Runtime
                        // disable/enable) re-fires them deterministically — the
                        // recovery the deleted cross-site socket reconnect used
                        // to get from re-priming a fresh page connection. The
                        // navigation has committed and parsed here, so the
                        // re-emit names the NEW document. The old document's
                        // now-dead contexts prune via their own
                        // `executionContextDestroyed`.
                        reemit_execution_contexts(&self.page).await;
                        self.await_live_bridge_context().await;
                        // A target created blank and now landing its FIRST real load:
                        // drop the synthetic `about:blank` entry `Page.navigate`
                        // appended below it, so a later `back` matches browser mode
                        // (a typed `NavigationFailed`, not a hop to a blank page the
                        // agent never requested). Gated on the from-blank start so a
                        // normal cross-page navigate pays no history probe.
                        if before_url == "about:blank" {
                            self.prune_initial_blank_history().await;
                        }
                        return Ok(self.downloads_from(&mut download_events, is_download).await);
                    }
                } else if navigation_settled(&self.page, loader, &before_url, settle_by).await {
                    // Same-URL navigation: necessarily same-site, so the existing
                    // session stays valid (no renderer swap). The loader match
                    // distinguishes the reloaded document from the previous one.
                    self.clear_active_frame().await;
                    return Ok(self.downloads_from(&mut download_events, is_download).await);
                }
            }

            if std::time::Instant::now() >= settle_by {
                if aborted {
                    // A TRANSITIONAL abort's commit can land in the poll→deadline
                    // gap. Take one more reading before declaring stay-put: if the
                    // main-tab URL moved (a cross-page commit), it was transitional
                    // after all — re-enter the loop on the rest of the budget so the
                    // cross-page branch rebinds the new document. Only a confirmed
                    // no-move is the TERMINAL stay-put (a 204/download/intercepted
                    // load): the main frame stopped without committing, so the
                    // PREVIOUS document is live and capturable — return success on
                    // it, not a 15s spin to a false NavigationFailed.
                    let moved = matches!(
                        self.bound_target().await,
                        Ok(Some(url)) if url != before_url
                    );
                    if moved {
                        aborted = false;
                        settle_by = deadline;
                        continue;
                    }
                    if let Some(refused) = self.left_page_refused(dialog_mark, url) {
                        return Err(refused.into());
                    }
                    self.clear_active_frame().await;
                    return Ok(self.downloads_from(&mut download_events, is_download).await);
                }
                let timed_out = self.abandon_navigation(navigation).await;
                return Err(start_error.unwrap_or(timed_out).into());
            }
            tokio::time::sleep(
                webpilot::settings::timeouts()
                    .poll_interval
                    .min(settle_by.saturating_duration_since(std::time::Instant::now())),
            )
            .await;
        }
    }

    /// End a navigation that outlasted its budget. The load is stopped first: a
    /// load still waiting on its server holds every renderer-bound command —
    /// `Page.getFrameTree` and `Runtime.evaluate` on this session, `Page.enable`
    /// on a later one (measured) — so left pending it would time out each command
    /// after it, while stopped the tab stays on whatever document it holds.
    async fn abandon_navigation(&self, budget: std::time::Duration) -> WebPilotError {
        let _ = self.page.send("Page.stopLoading", None).await;
        WebPilotError::Timeout {
            kind: "navigation".into(),
            elapsed_ms: budget.as_millis() as u64,
        }
    }

    /// Drop the synthetic `about:blank` entry that sits below a freshly-created
    /// target's first real navigation. Headless opens every target blank
    /// (`Target.createTarget("about:blank")`) and drives the load through
    /// `Page.navigate`, which APPENDS — so the first load lands session history
    /// `[about:blank, url]`, and a `back` would traverse to a blank page the agent
    /// never asked for. Browser mode (`chrome.tabs.create({url})`) has no such
    /// entry, so its `back` after the first load is a typed `NavigationFailed`;
    /// this makes headless match. Prunes ONLY the exact fresh-target shape — the
    /// current entry at index 1 of exactly two, entry 0 being `about:blank` — so it
    /// fires on that first load and never on history the agent actually built (once
    /// it has run, the blank is gone before a second entry accumulates, so a
    /// multi-step session stays clean without re-checking). `resetNavigationHistory`
    /// clears the back/forward list while keeping the current document loaded.
    /// Best-effort: a failed probe or reset just leaves the pre-existing entry.
    async fn prune_initial_blank_history(&self) {
        let Ok(hist) = self.page.send("Page.getNavigationHistory", None).await else {
            return;
        };
        let at_first_real = hist.get("currentIndex").and_then(Value::as_i64) == Some(1)
            && hist
                .get("entries")
                .and_then(Value::as_array)
                .is_some_and(|e| {
                    e.len() == 2 && e[0].get("url").and_then(Value::as_str) == Some("about:blank")
                });
        if at_first_real {
            let _ = self.page.send("Page.resetNavigationHistory", None).await;
        }
    }

    /// Attach to `target_id`, prime it, and make it the page this transport acts
    /// on. The swap happens only once priming has succeeded, so a target that
    /// dies mid-bind leaves the current page untouched. Monitor registrations are
    /// dropped with the old page: they name ids on the session that just went
    /// away.
    async fn bind_target(&mut self, target_id: &str) -> Result<()> {
        let mut attached = attach_to_page(&self.browser, target_id, &self.dialogs).await?;
        let (frame_contexts, bridge_contexts, main_frame_id) =
            prime_page(&mut attached, target_id).await?;
        self.page = attached.session;
        self.page_held = attached.held;
        self.target_id = target_id.to_string();
        self.frame_contexts = frame_contexts;
        self.bridge_contexts = bridge_contexts;
        self.main_frame_id = main_frame_id;
        self.monitor_hooks.lock().await.clear();
        self.remote_frames.lock().await.clear();
        self.load_frame_scope().await;
        // A new session carries none of the old one's emulation overrides, so the
        // record of what is applied goes with the page it described. The reconcile
        // then puts the persisted device on this page — before `tab new`'s own load
        // runs, so that load carries the emulated identity rather than the real one.
        self.device_applied = None;
        self.device_frames = None;
        if !self.page_held {
            self.ensure_device_emulation().await;
        }
        Ok(())
    }

    /// Resolve the page this transport acts on, bind it when it is not the page
    /// already held, and keep it its window's active tab — `open`'s resolution,
    /// run per command. A tab opened between two commands, by the page or by
    /// another process, puts a page held across them in the background. A
    /// long-lived transport is left in the state a fresh CLI process would find:
    /// bound to the pin, or to a fallback with the dead pin's id held for `send`
    /// to report once, in the frame scope that page's record holds. The context
    /// anchor is not needed here: it only breaks the tie on a context's first
    /// command, which leaves a pin behind for every command after it.
    async fn reconcile_binding(&mut self) -> Result<()> {
        let (target_id, vanished) =
            pick_active_target(&self.browser, self.browser_context_id.as_deref(), None).await?;
        if target_id == self.target_id {
            self.browser.activate_target(&target_id).await?;
            self.load_frame_scope().await;
        } else {
            self.bind_target(&target_id).await?;
        }
        self.pin_vanished = vanished;
        Ok(())
    }

    /// Read the bound tab's frame scope from its record, which another process
    /// may have switched or cleared since this one last looked. A frame that has
    /// since VANISHED is kept, exactly as `open` keeps it: a scoped command then
    /// resolves it as `FrameNotFound` rather than silently running in the main
    /// frame.
    pub(super) async fn load_frame_scope(&self) {
        *self.active_frame_id.lock().await =
            TabRecord::ActiveFrame.read(self.persisted_context_key(), &self.target_id);
    }

    /// Scope the bound tab's commands to `frame_id`, in memory and on disk.
    pub(super) async fn set_active_frame(&self, frame_id: &str) -> std::io::Result<()> {
        TabRecord::ActiveFrame.write(self.persisted_context_key(), &self.target_id, frame_id)?;
        *self.active_frame_id.lock().await = Some(frame_id.to_string());
        Ok(())
    }

    /// Return the bound tab to its main frame, in memory and on disk, so the next
    /// command does not restore an iframe context the page has left.
    pub(super) async fn clear_active_frame(&self) {
        *self.active_frame_id.lock().await = None;
        TabRecord::ActiveFrame.clear(self.persisted_context_key(), &self.target_id);
    }

    /// The loader of the document the bound tab's main frame holds, or `None`
    /// while the page is held or when `Page.getFrameTree` fails or outlasts
    /// `limit`.
    pub(super) async fn main_document(&self, limit: std::time::Duration) -> Option<String> {
        if self.page_held {
            return None;
        }
        let tree = tokio::time::timeout(limit, self.page.send("Page.getFrameTree", None))
            .await
            .ok()?
            .ok()?;
        tree.pointer("/frameTree/frame/loaderId")
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    /// Record `loader` as the document the agent last saw in the bound tab
    /// (`observes`), so a later `wait navigation` counts a navigation after it.
    /// A probe that came back empty, held or failed, keeps the previous record.
    fn record_observed_document(&self, loader: &str) {
        let context = self.persisted_context_key();
        let record = TabRecord::ObservedDocument;
        if record.read(context, &self.target_id).as_deref() == Some(loader) {
            return;
        }
        if let Err(e) = record.write(context, &self.target_id, loader) {
            tracing::warn!(
                "could not record the document tab {} holds: {e}",
                self.target_id
            );
        }
    }

    /// Whether `target_id` is absent from the live target list — the tab-gone
    /// truth a closed page leaves behind. A failed `get_targets` read returns
    /// `false` (never claim a vanish on an uncertain read), so a caller keeps its
    /// original error for a still-live tab. The single source for the three
    /// tab-gone reclassification sites — a query's `ConnectionLost`/`FrameNotFound`,
    /// a tab op, a screenshot — whose browser-mode twin is `frameVanishedError`'s
    /// tab-first split.
    async fn target_absent(&self, target_id: &str) -> bool {
        matches!(
            self.browser.get_targets().await,
            Ok(targets) if !targets.iter().any(|t| {
                t.get("targetId").and_then(|v| v.as_str()) == Some(target_id)
            })
        )
    }

    /// Whether the frame commands act in can still be reached.
    async fn holds_scoped_frame(&self) -> bool {
        self.holds_any_frame(&[&self.scoped_frame().await]).await
    }

    /// The URL of the page WebPilot is bound to, or `None` when Chrome no longer
    /// lists it: the tab closed. A navigation keeps its tab's target id, even
    /// across processes, so no other page can stand in for it.
    async fn bound_target(&self) -> Result<Option<String>> {
        let targets = self.browser.get_targets().await?;
        Ok(targets
            .iter()
            .find(|t| t.get("targetId").and_then(|v| v.as_str()) == Some(&self.target_id))
            .map(|t| {
                t.get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string()
            }))
    }

    /// URL of the bound page target (empty if it closed or can't be read).
    pub(super) async fn bound_target_url(&self) -> String {
        self.bound_target().await.ok().flatten().unwrap_or_default()
    }
}

/// Decode a CDP `RemoteObject` into a faithful value. CDP omits `value` for
/// results JSON cannot carry — `undefined`, `NaN`/`±Infinity`/`-0`, `BigInt`,
/// functions, symbols. Collapsing all of those to `null` would tell the agent
/// the page returned `null` when it did not (a property read that is `undefined`
/// is not the same as one that is `null`). So fall back to the engine's own
/// rendering: the `unserializableValue` literal (`"NaN"`, `"42n"`), the bare
/// type name for `undefined`, or the object `description` (a function/symbol),
/// and only a genuinely empty object to `null`.
fn decode_eval_result(remote: &Value) -> Value {
    if let Some(value) = remote.get("value") {
        return value.clone();
    }
    if let Some(unserializable) = remote.get("unserializableValue").and_then(Value::as_str) {
        return Value::String(unserializable.to_owned());
    }
    if remote.get("type").and_then(Value::as_str) == Some("undefined") {
        return Value::String("undefined".to_owned());
    }
    remote
        .get("description")
        .filter(|d| d.is_string())
        .cloned()
        .unwrap_or(Value::Null)
}

/// Whether an error is the typed [`crate::cdp::ContextGone`] — the renderer
/// swapped the document out from under a `uniqueContextId` the caller still
/// held. Matched by type (the CDP layer interprets the raw protocol error once),
/// never by re-parsing an error string here.
fn is_stale_context(err: &anyhow::Error) -> bool {
    err.downcast_ref::<crate::cdp::ContextGone>().is_some()
}

/// The typed error for a page effect `operation` whose call failed after it was
/// sent. A lost or timed-out reply and a document torn down mid-call
/// ([`crate::cdp::ContextDestroyedMidFlight`]) leave the effect possibly
/// applied, so they become `OutcomeUnknown`; every other error keeps its type.
pub(super) fn unconfirmed_effect(
    error: anyhow::Error,
    operation: impl Into<String>,
) -> WebPilotError {
    if error
        .downcast_ref::<crate::cdp::ContextDestroyedMidFlight>()
        .is_some()
    {
        return WebPilotError::OutcomeUnknown {
            operation: operation.into(),
            reason: error.to_string(),
        };
    }
    crate::into_webpilot_error(error).with_unknown_outcome(operation)
}

/// Per-probe time box: a context busy with an in-flight renderer swap can stall
/// an evaluate, so each readiness check is bounded and the caller's deadline
/// governs the overall wait.
pub(super) const PROBE: std::time::Duration = std::time::Duration::from_secs(2);

/// How long recording the document a command leaves behind may wait on
/// `Page.getFrameTree`. Unheld, it answers within milliseconds. A load still
/// waiting on its server holds it, and until that load commits the document is
/// the one already recorded, so the command keeps that record rather than
/// taking on the load's wait.
const OBSERVE_PROBE: std::time::Duration = std::time::Duration::from_millis(250);

/// Whether the navigation WebPilot issued has committed on `page` and the
/// document has parsed. Committed = the main frame carries our `loader_id` (set
/// for same-URL reloads, where the URL never moves) OR its URL has left
/// `before_url` (a cross-page navigation, where the loader may differ across a
/// process swap). Parsed = `readyState` is past `loading` — DOMContentLoaded has
/// fired — so the page is usable without waiting on slow trailing subresources.
/// One download Chrome announced, followed until it reaches a terminal state.
///
/// `Browser.downloadWillBegin` names the file and the frame that started it;
/// `Browser.downloadProgress` is what says whether the bytes actually landed.
/// Deriving the outcome from the behavior WebPilot configured instead would
/// report a refused transfer as saved and a half-written file as finished — and
/// the configured behavior is not even reliable, since Chrome drops a download
/// override when the client that set it disconnects.
/// What one command's browser-event window produced: the downloads it saw, and
/// the page targets it opened — a download announced against one of those is the
/// command's doing just as much as one in the page it acted on.
#[derive(Default)]
pub(super) struct DownloadSweep {
    pub(super) watches: Vec<DownloadWatch>,
    pub(super) opened_targets: std::collections::HashSet<String>,
    pub(super) acted_on: String,
}

pub(super) struct DownloadWatch {
    guid: String,
    frame_id: String,
    url: String,
    suggested_filename: String,
    path: String,
    settled: Option<DownloadOutcome>,
}

impl DownloadWatch {
    /// `denied_by_policy` is whether THIS command applied `deny`: a cancellation
    /// under it is the policy doing its job, which is a different thing for an
    /// agent to hear than a transfer that broke.
    fn into_download(self, denied_by_policy: bool) -> Download {
        let outcome = match self.settled {
            Some(DownloadOutcome::Canceled) if denied_by_policy => DownloadOutcome::Denied,
            Some(outcome) => outcome,
            None => DownloadOutcome::InProgress { path: self.path },
        };
        Download {
            url: self.url,
            suggested_filename: self.suggested_filename,
            outcome,
        }
    }
}

/// Downloads Chrome announced on a browser subscription taken **before** the
/// operation that could have started one, followed until the command's download
/// budget (`[timeouts] download_window_ms`) runs out. The budget, not the
/// settlement of what has already been announced, is what ends the watch — see
/// the `awaiting` predicate below.
///
/// `promised` is the browser's own word that a download is coming — `isDownload`
/// from `Page.navigate`, or the Navigation API's `downloadRequest` relayed by the
/// bridge for a click. Without it the drain takes only what is already buffered;
/// with it the first announcement is awaited, because returning early would
/// report a command that downloaded as having downloaded nothing.
pub(super) async fn collect_downloads(
    events: &mut tokio::sync::broadcast::Receiver<Value>,
    dir: &std::path::Path,
    opener: &str,
    promised: bool,
) -> DownloadSweep {
    use tokio::sync::broadcast::error::{RecvError, TryRecvError};

    let deadline = tokio::time::Instant::now() + webpilot::settings::timeouts().download_window;
    let mut sweep = DownloadSweep {
        acted_on: opener.to_string(),
        ..DownloadSweep::default()
    };
    let mut lagged = false;

    loop {
        loop {
            match events.try_recv() {
                Ok(event) => apply_download_event(&mut sweep, &event, dir, opener),
                Err(TryRecvError::Lagged(_)) => lagged = true,
                Err(_) => break,
            }
        }
        // The window belongs to the COMMAND, not to the transfers it has already
        // heard about. `settled` says a transfer finished; it never says the
        // command is done starting them, and one act can start several — a click
        // handler that exports two files, or schedules the second on a timer.
        // Ending on "everything I know of has finished" reads the absence of an
        // announcement as the absence of a download, so a file whose announcement
        // was still coming is dropped for having no record of its own (measured:
        // a second export 300 ms behind the first was missed every time, the
        // command answering with one download at 55 ms). A command that neither
        // expects nor has seen one still returns at once — the no-download path,
        // which is nearly every command, pays nothing.
        let awaiting = promised || !sweep.watches.is_empty();
        let now = tokio::time::Instant::now();
        if !awaiting || now >= deadline {
            break;
        }
        match tokio::time::timeout(deadline - now, events.recv()).await {
            Ok(Ok(event)) => apply_download_event(&mut sweep, &event, dir, opener),
            Ok(Err(RecvError::Lagged(_))) => lagged = true,
            Ok(Err(RecvError::Closed)) | Err(_) => break,
        }
    }

    // A dropped announcement cannot be recovered — CDP has no "list downloads" —
    // so say so rather than let the gap read as "nothing downloaded".
    if lagged {
        tracing::warn!(
            "CDP event backlog overflowed while watching downloads; a download may have gone unreported"
        );
    }
    sweep
}

/// Fold one browser-level event into the sweep.
fn apply_download_event(
    sweep: &mut DownloadSweep,
    event: &Value,
    dir: &std::path::Path,
    opener: &str,
) {
    let Some(method) = event.get("method").and_then(Value::as_str) else {
        return;
    };
    let Some(params) = event.get("params") else {
        return;
    };
    // A page target's id IS its main frame's id, and a download opened with
    // `target="_blank"` is announced against that frame — so a tab the driven
    // page opened is as much this command's doing as the page itself. Keyed on
    // the opener, like popup adoption: the subscription is browser-wide, and a
    // tab another agent opened at the same moment is not this command's.
    if method == "Target.targetCreated"
        && let Some(info) = params.get("targetInfo")
        && info.get("type").and_then(Value::as_str) == Some("page")
        && info.get("openerId").and_then(Value::as_str) == Some(opener)
        && let Some(id) = info.get("targetId").and_then(Value::as_str)
    {
        sweep.opened_targets.insert(id.to_string());
        return;
    }
    let Some(guid) = params.get("guid").and_then(Value::as_str) else {
        return;
    };
    let text = |k: &str| {
        params
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };

    match method {
        "Browser.downloadWillBegin" => {
            // Under `allowAndName` the destination is known before the first
            // byte: Chrome streams into `<dir>/<guid>.crdownload` and renames it
            // to `<dir>/<guid>` only on completion. So this path is worth
            // reporting even unfinished — its appearance is what tells an agent
            // the bytes are all there. `filePath` on the completing event
            // confirms it.
            sweep.watches.push(DownloadWatch {
                guid: guid.to_string(),
                frame_id: text("frameId"),
                url: text("url"),
                suggested_filename: text("suggestedFilename"),
                path: dir.join(guid).to_string_lossy().into_owned(),
                settled: None,
            });
        }
        "Browser.downloadProgress" => {
            let Some(watch) = sweep.watches.iter_mut().find(|w| w.guid == guid) else {
                return;
            };
            match params.get("state").and_then(Value::as_str) {
                Some("completed") => {
                    let path = params
                        .get("filePath")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| watch.path.clone());
                    watch.settled = Some(DownloadOutcome::Saved { path });
                }
                Some("canceled") => watch.settled = Some(DownloadOutcome::Canceled),
                _ => {}
            }
        }
        _ => {}
    }
}

/// Whether the navigation committed (its loader, or a main frame that left
/// `before_url`) and its document has parsed. Each probe is time-boxed by `PROBE`
/// and never runs past `until`: a pending load holds both probes (measured), so
/// an unbounded one would outlast the navigation's budget.
async fn navigation_settled(
    page: &CdpSession,
    loader_id: Option<&str>,
    before_url: &str,
    until: std::time::Instant,
) -> bool {
    let probe = || PROBE.min(until.saturating_duration_since(std::time::Instant::now()));
    let Ok(Ok(tree)) = tokio::time::timeout(probe(), page.send("Page.getFrameTree", None)).await
    else {
        return false;
    };
    let frame = tree.pointer("/frameTree/frame");
    let loader = frame
        .and_then(|f| f.get("loaderId"))
        .and_then(|v| v.as_str());
    let frame_url = frame
        .and_then(|f| f.get("url"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let committed = (loader_id.is_some() && loader == loader_id) || frame_url != before_url;
    if !committed {
        return false;
    }
    matches!(
        tokio::time::timeout(probe(), page.evaluate("document.readyState")).await,
        Ok(Ok(state)) if matches!(state.as_str(), Some("interactive") | Some("complete"))
    )
}

impl Transport for LocalTransport {
    async fn send(&mut self, command: Command) -> Result<ResponseData> {
        crate::policy::enforce(&command)?;
        command.validate()?;
        session::sweep_expired_artifacts();
        // Which page this command acts on is per-command state, like the download
        // behaviour and the monitor hooks below: Chrome outlives every WebPilot
        // process, so between two commands of a session served by ONE transport
        // (`webpilot mcp`, the NM host) the bound tab can close — this session's
        // own `tab close`, another process's, the page's own `window.close()` —
        // and another process can move the pin onto a different tab. Chrome does
        // announce a close, but the announcement arrives after the
        // `Target.closeTarget` that caused it (measured), so a transport reading
        // an event would still serve one command against a tab that is gone.
        // Resolving the pin is the answer, and it is the same resolve `open`
        // runs — which also makes `pin_vanished` a reading of the pin rather than
        // a verdict captured once per process.
        self.reconcile_binding().await?;
        // Downloads answer to the browser's own behavior setting rather than to a
        // command gate: any navigation can resolve into one, so the disposition is
        // established before the command runs instead of being classified per
        // command and inevitably missing a path.
        self.ensure_download_behavior().await;
        if !self.page_held {
            self.ensure_device_emulation().await;
        }
        // The pinned tab closed and this transport attached to a fallback
        // survivor. A command that ACTS on the active page must not SILENTLY run
        // on it — fail loud with TabNotFound, carrying the dead id. Tab management,
        // status and the browser-global cookie/session ops only need the browser
        // connection, so they proceed and let the agent re-pin. This one loud
        // failure is what CONSUMES the signal, and consuming it IS the pin move:
        // the fallback becomes the active page on disk as well as in memory, so
        // the next process acts on the same page rather than deriving its own, and
        // a long-lived transport (the MCP server) does not repeat TabNotFound
        // forever on a flag no later command can clear. One loud signal, then the
        // fallback is the active page — announced, not silent, and the same
        // whichever command arrives first.
        if command_needs_active_page(&command)
            && let Some(dead) = self.pin_vanished.take()
        {
            write_persisted_active_tab(self.persisted_context_key(), &self.target_id)?;
            return Err(WebPilotError::TabNotFound { tab_id: dead }.into());
        }
        // A held page may have been released since it was attached — a script
        // finished — so a command that acts on it attaches again to find out.
        if self.page_held && command_needs_active_page(&command) {
            let target = self.target_id.clone();
            self.bind_target(&target).await?;
            if self.page_held {
                return Err(WebPilotError::TabUnresponsive { tab_id: target }.into());
            }
        }
        // Armed monitors answer to the browser's per-document injection the same
        // way the download behaviour does: their hooks must already be registered
        // when a command builds a new document, and the registration must still
        // match the `eval` verdict this command reads — so it is reconciled per
        // command rather than at arming time, which a later deny or a fresh
        // process would leave behind. AFTER the dead-pin guard above: a command
        // that is about to be refused must not first put MAIN-world hooks on the
        // survivor page the agent has not been told it is on.
        if !self.page_held {
            self.ensure_monitor_hooks().await;
        }

        let observes = observes(&command);
        let start_document = match observes {
            Observes::Start => self.main_document(OBSERVE_PROBE).await,
            Observes::End | Observes::Nothing => None,
        };
        let result = match command {
            Command::Capture {
                include,
                opts,
                url,
                accept_dialogs,
            } => {
                let restore = self.answer_dialogs_for(accept_dialogs).await;
                let result = self.do_capture(include, opts, url).await;
                self.restore_dialog_answer(restore).await;
                result
            }
            Command::Action {
                action,
                capture,
                snapshot_id,
                accept_dialogs,
            } => {
                let restore = self.answer_dialogs_for(accept_dialogs).await;
                let result = self
                    .do_action(action, capture, snapshot_id.as_deref())
                    .await;
                self.restore_dialog_answer(restore).await;
                result
            }
            Command::Eval { code } => self.do_eval(&code).await,
            Command::Wait {
                condition,
                timeout_ms,
                request_id,
            } => {
                self.do_wait(condition, timeout_ms, request_id.as_deref())
                    .await
            }
            Command::WaitCancel { request_id } => {
                Self::parse_bridge_response(
                    self.invoke_bridge(&json!({"type":"cancelWait", "request_id":request_id}))
                        .await?,
                )?;
                Ok(ResponseData::Wait {
                    success: true,
                    error: None,
                })
            }
            Command::Status => self.do_status().await,
            Command::TabList => self.do_tab_list().await,
            Command::TabSwitch { tab_id } => self.do_tab_switch(&tab_id).await,
            Command::TabNew { url } => self.do_tab_new(&url).await,
            Command::TabClose { tab_id } => self.do_tab_close(&tab_id).await,
            Command::DomSet {
                selector,
                property,
                value,
            } => self.do_dom_set(&selector, property, &value).await,
            Command::DomGet { selector, property } => self.do_dom_get(&selector, property).await,
            Command::Fetch {
                url,
                method,
                body,
                headers,
            } => {
                self.do_fetch(&url, method.as_deref(), body.as_deref(), &headers)
                    .await
            }
            Command::FrameList => self.do_frame_list().await,
            Command::FrameSwitch { selector } => self.do_frame_switch(selector).await,
            Command::CookieList { url } => self.do_cookie_list(&url).await,
            Command::CookieSet {
                url,
                name,
                value,
                http_only,
                secure,
                same_site,
                expires,
            } => {
                self.do_cookie_set(state::CookieSetSpec {
                    url: &url,
                    name: &name,
                    value: &value,
                    http_only,
                    secure,
                    same_site,
                    expires,
                })
                .await
            }
            Command::CookieDelete { url, name } => self.do_cookie_delete(&url, &name).await,
            Command::ConsoleStart => self.do_console_start().await,
            Command::ConsoleRead { since } => self.do_console_read(since).await,
            Command::ConsoleClear => self.do_console_clear().await,
            Command::NetworkStart => self.do_network_start().await,
            Command::NetworkRead { since } => self.do_network_read(since).await,
            Command::NetworkClear => self.do_network_clear().await,
            Command::SessionExport => self.do_session_export().await,
            Command::SessionImport { data } => self.do_session_import(&data).await,
            Command::Ping => Ok(ResponseData::Pong),
        };
        let observed = match observes {
            Observes::End => self.main_document(OBSERVE_PROBE).await,
            Observes::Start => start_document,
            Observes::Nothing => None,
        };
        if let Some(loader) = observed {
            self.record_observed_document(&loader);
        }
        result
    }
}

// ── Active-frame persistence (survives across CLI invocations) ────────────
//
/// What a tab keeps between commands, one file per tab rather than a shared
/// map, so two processes driving different tabs never overwrite each other's
/// record. The tab id is a live target id (`tab switch` checks it first), a hex
/// string safe in a file name.
#[derive(Clone, Copy)]
pub(super) enum TabRecord {
    /// The frame an agent switched into, so returning to the tab acts in it
    /// again while another tab is driven.
    ActiveFrame,
    /// The main-frame loader the last command left the tab on: the baseline
    /// `wait navigation` compares the page against.
    ObservedDocument,
}

impl TabRecord {
    const ALL: [Self; 2] = [Self::ActiveFrame, Self::ObservedDocument];

    fn prefix(self, browser_context_id: Option<&str>) -> String {
        let kind = match self {
            Self::ActiveFrame => "active_frame",
            Self::ObservedDocument => "observed_document",
        };
        format!("{kind}_{}_", browser_context_id.unwrap_or("default"))
    }

    fn file(self, browser_context_id: Option<&str>, tab_id: &str) -> PathBuf {
        dirs::runtime_dir().join(format!("{}{tab_id}.json", self.prefix(browser_context_id)))
    }

    pub(super) fn read(self, browser_context_id: Option<&str>, tab_id: &str) -> Option<String> {
        let raw = std::fs::read_to_string(self.file(browser_context_id, tab_id)).ok()?;
        serde_json::from_str::<String>(&raw).ok()
    }

    fn write(
        self,
        browser_context_id: Option<&str>,
        tab_id: &str,
        value: &str,
    ) -> std::io::Result<()> {
        let s = serde_json::to_string(value).expect("an id string serializes");
        dirs::atomic_write(&self.file(browser_context_id, tab_id), s.as_bytes())
    }

    fn clear(self, browser_context_id: Option<&str>, tab_id: &str) {
        let _ = std::fs::remove_file(self.file(browser_context_id, tab_id));
    }

    /// Drop every record a closed tab kept.
    pub(super) fn clear_tab(browser_context_id: Option<&str>, tab_id: &str) {
        for record in Self::ALL {
            record.clear(browser_context_id, tab_id);
        }
    }

    /// Drop every record of every tab in a disposed context.
    fn clear_context(browser_context_id: Option<&str>) {
        let prefixes = Self::ALL.map(|record| record.prefix(browser_context_id));
        let Ok(entries) = std::fs::read_dir(dirs::runtime_dir()) else {
            return;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if prefixes
                .iter()
                .any(|prefix| name.starts_with(prefix.as_str()))
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

// ── Active-tab persistence ────────────────────────────────────────────────

fn active_tab_file(browser_context_id: Option<&str>) -> PathBuf {
    let key = browser_context_id.unwrap_or("default");
    dirs::runtime_dir().join(format!("active_tab_{key}.json"))
}

pub(super) fn read_persisted_active_tab(browser_context_id: Option<&str>) -> Option<String> {
    let path = active_tab_file(browser_context_id);
    let raw = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str::<String>(&raw).ok()
}

pub(super) fn write_persisted_active_tab(
    browser_context_id: Option<&str>,
    target_id: &str,
) -> std::io::Result<()> {
    let path = active_tab_file(browser_context_id);
    let s = serde_json::to_string(target_id).expect("a target-id string serializes");
    // Atomic temp+rename: a concurrent process resolving the active tab
    // (`pick_active_target`) must never read a torn/empty pin — that would parse
    // as `None` and silently retarget. The error is returned, not swallowed: a
    // failed write means the pin a `tab switch` exists to set never landed, so
    // the next process would attach to the wrong tab — the command must say so.
    dirs::atomic_write(&path, s.as_bytes())
}

pub(super) fn clear_persisted_active_tab(browser_context_id: Option<&str>) {
    let _ = std::fs::remove_file(active_tab_file(browser_context_id));
}

// ── Device-emulation persistence ──────────────────────────────────────────
//
// `Emulation.setDeviceMetricsOverride` survives a CDP client disconnect in
// headless Chrome, but `Emulation.setUserAgentOverride` reverts the moment the
// client that set it disconnects. Since every WebPilot CLI invocation is a fresh
// client that re-attaches to the one persistent Chrome, a UA override set in one
// process would silently vanish for the next — the asymmetry a field report
// surfaced. So the full emulation record is persisted per context, and the record
// — never one half of it — is what the bound page answers to:
// `ensure_device_emulation` reconciles against it per command, so the emulation an
// agent set holds across processes, across the tabs a session binds, and across a
// change another process makes under a live one, metrics AND UA together.

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub(crate) struct DeviceState {
    pub width: u32,
    pub height: u32,
    pub mobile: bool,
    pub scale: f64,
    pub user_agent: Option<String>,
}

impl DeviceState {
    /// Apply this emulation to a page session: metrics, touch, AND user agent are
    /// all set unconditionally, so a `device set` fully defines the device and
    /// never leaves a prior override's stale remnant behind.
    pub(crate) async fn apply(&self, page: &CdpSession) -> Result<()> {
        let applied: Result<()> = async {
            page.send(
                "Emulation.setDeviceMetricsOverride",
                Some(json!({
                    "width": self.width,
                    "height": self.height,
                    "deviceScaleFactor": self.scale,
                    "mobile": self.mobile,
                })),
            )
            .await?;
            for (method, params) in self.identity() {
                page.send(method, Some(params)).await?;
            }
            Ok(())
        }
        .await;
        // The three overrides are not a CDP transaction: if the 2nd or 3rd send
        // fails, the earlier one is already LIVE in Chrome, yet the caller errors
        // and persists nothing — so a later `open` would believe no device is set
        // while Chrome keeps emulating a half-applied one. Make `apply`
        // all-or-nothing: on any failure, roll every override back to default
        // before surfacing the error. The rollback is best-effort (a clear fails
        // only when the session is already dead — itself the default state).
        if let Err(e) = applied {
            let _ = page
                .send("Emulation.clearDeviceMetricsOverride", None)
                .await;
            let _ = page
                .send(
                    "Emulation.setTouchEmulationEnabled",
                    Some(json!({"enabled": false})),
                )
                .await;
            let _ = page
                .send(
                    "Emulation.setUserAgentOverride",
                    Some(json!({"userAgent": ""})),
                )
                .await;
            return Err(e);
        }
        Ok(())
    }

    /// The overrides a script reads the device from. Each session sets them for its
    /// own documents, where the page's metrics hold in every frame.
    fn identity(&self) -> [(&'static str, Value); 2] {
        [
            // Touch is a separate override from the metrics `mobile` flag: without
            // it a mobile preset still reports `navigator.maxTouchPoints === 0`, so
            // a page's touch detection serves the desktop layout. Match touch to
            // the device — enabled (multi-touch) for mobile, off for desktop.
            (
                "Emulation.setTouchEmulationEnabled",
                json!({ "enabled": self.mobile, "maxTouchPoints": 5 }),
            ),
            // Always set the UA override, like the metrics and touch above: a
            // `device set` defines the WHOLE device, so an absent `--user-agent`
            // means the default UA and must CLEAR any prior override (`""` clears
            // it, the same value `device reset` sends) — not silently leave a stale
            // one. Going from a UA-bearing preset back to one without it would
            // otherwise keep the old UA active, contradicting the new device.
            (
                "Emulation.setUserAgentOverride",
                json!({ "userAgent": self.user_agent.as_deref().unwrap_or("") }),
            ),
        ]
    }

    /// Return a page session to no emulation at all — the counterpart of `apply`,
    /// and the single definition of it: `device reset` and the per-command
    /// reconcile must leave exactly the same state, or one of them would clear
    /// half a device.
    pub(crate) async fn clear(page: &CdpSession) -> Result<()> {
        // Chrome's `clearDeviceMetricsOverride` removes the override flag but does
        // not trigger a layout pass on its own, so the page can stay at the
        // previously emulated dimensions. Snap the viewport back to the launch size
        // first; the subsequent clear leaves the page in a "no override" state with
        // the natural layout in place.
        let (vw, vh) = crate::session::headless_viewport();
        page.send(
            "Emulation.setDeviceMetricsOverride",
            Some(json!({
                "width": vw,
                "height": vh,
                "deviceScaleFactor": 1.0,
                "mobile": false,
            })),
        )
        .await?;
        page.send("Emulation.clearDeviceMetricsOverride", None)
            .await?;
        page.send(
            "Emulation.setUserAgentOverride",
            Some(json!({"userAgent": ""})),
        )
        .await?;
        // Touch is a separate override; clearing the metrics alone would leave a
        // previously-applied mobile preset's touch emulation on, so a desktop page
        // would still report `maxTouchPoints > 0`.
        page.send(
            "Emulation.setTouchEmulationEnabled",
            Some(json!({"enabled": false})),
        )
        .await?;
        Ok(())
    }
}

fn device_state_file(browser_context_id: Option<&str>) -> PathBuf {
    let key = browser_context_id.unwrap_or("default");
    dirs::runtime_dir().join(format!("device_{key}.json"))
}

fn read_persisted_device(browser_context_id: Option<&str>) -> Option<DeviceState> {
    let raw = std::fs::read_to_string(device_state_file(browser_context_id)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub(crate) fn write_persisted_device(
    browser_context_id: Option<&str>,
    state: &DeviceState,
) -> std::io::Result<()> {
    let s = serde_json::to_string(state).expect("device state serializes");
    dirs::atomic_write(&device_state_file(browser_context_id), s.as_bytes())
}

pub(crate) fn clear_persisted_device(browser_context_id: Option<&str>) -> std::io::Result<()> {
    // A removed file and an already-absent one both mean "no device persisted" —
    // success. Any OTHER error (a permission/IO fault) must surface, or
    // `device reset` would report success while a later `open` re-reads and
    // re-applies the very device the user believed they had cleared.
    match std::fs::remove_file(device_state_file(browser_context_id)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

// ── Armed-monitor persistence ─────────────────────────────────────────────
//
// `console start` / `network start` arm a per-context recording intent that
// must outlive the CLI process that issued it — the hooks live on the page's
// `window` and are wiped by every full-document navigation, so whichever
// later process drives a navigation is the one that has to re-install them.
// One marker file per monitor: file creation is atomic, so two processes
// arming different monitors concurrently can never lose each other's flag
// (a shared read-modify-write JSON could). Arming is monotonic within a
// session — nothing disarms short of `quit`, which removes the markers
// alongside the tab/frame pins.

#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub(super) enum Monitor {
    Console,
    Network,
}

impl Monitor {
    pub(super) fn name(self) -> &'static str {
        match self {
            Monitor::Console => "console",
            Monitor::Network => "network",
        }
    }

    /// The command whose gate governs this monitor's injection — the same one
    /// `start` is enforced against, so re-checking it per command can neither
    /// widen nor narrow what arming was permitted to do.
    pub(super) fn start_command(self) -> Command {
        match self {
            Monitor::Console => Command::ConsoleStart,
            Monitor::Network => Command::NetworkStart,
        }
    }
}

fn monitor_marker(kind: Monitor, browser_context_id: Option<&str>) -> PathBuf {
    let key = browser_context_id.unwrap_or("default");
    dirs::runtime_dir().join(format!("monitor_{}_{key}", kind.name()))
}

fn read_persisted_monitors(browser_context_id: Option<&str>) -> (bool, bool) {
    (
        monitor_marker(Monitor::Console, browser_context_id).exists(),
        monitor_marker(Monitor::Network, browser_context_id).exists(),
    )
}

pub(super) fn persist_monitor_armed(
    kind: Monitor,
    browser_context_id: Option<&str>,
) -> std::io::Result<()> {
    // Presence is the whole signal (an empty file), so the write needs no
    // atomicity — but it must not be swallowed: this marker is what makes later
    // CLI processes re-register the monitor's hook, so a failed write means
    // `console start` didn't persist and the next process would silently run
    // with no monitor.
    std::fs::write(monitor_marker(kind, browser_context_id), b"")
}

fn clear_persisted_monitors(browser_context_id: Option<&str>) {
    let _ = std::fs::remove_file(monitor_marker(Monitor::Console, browser_context_id));
    let _ = std::fs::remove_file(monitor_marker(Monitor::Network, browser_context_id));
}

// ── Module-private helpers ────────────────────────────────────────────────

async fn resolve_target(
    browser: &Arc<CdpClient>,
    context: Option<&str>,
    dialogs: &DialogDesk,
) -> Result<(
    AttachedPage,
    Option<String>,
    String,
    Option<std::fs::File>,
    Option<String>,
)> {
    if let Some(ctx_name) = context {
        // Context mode anchors on the context-entry's target id, but a
        // user-issued `tab switch` may have moved the active tab to a
        // sibling page within the same browser context. Honour the
        // persisted active_tab first when it points to a still-live page.
        // `resolve_context_target` already holds the live lock and knows the
        // browser context it resolved or created, so take its id directly. A
        // re-read of the metadata file here could fail (a torn read, a parse
        // slip) and silently degrade to `None`, which would unlock the
        // any-page fallback in `pick_active_target` and break context isolation.
        let (initial, browser_context_id, context_lock) =
            local_context::resolve_context_target(browser, ctx_name).await?;

        let (target_id, vanished) =
            pick_active_target(browser, Some(&browser_context_id), Some(&initial)).await?;

        let cdp = attach_to_page(browser, &target_id, dialogs).await?;
        Ok((
            cdp,
            Some(browser_context_id),
            target_id,
            Some(context_lock),
            vanished,
        ))
    } else {
        let (target_id, vanished) = pick_active_target(browser, None, None).await?;
        let cdp = attach_to_page(browser, &target_id, dialogs).await?;
        Ok((cdp, None, target_id, None, vanished))
    }
}

/// Whether a command ACTS on the active page target (vs only needing the browser
/// connection). After the pinned tab vanished the transport attaches to a
/// fallback; these must NOT run on it (that is the silent retarget the pin
/// contract forbids). Tab management (list/new/switch/close) and status read only
/// the browser, so they proceed and let the agent re-pin.
fn command_needs_active_page(command: &Command) -> bool {
    match command {
        // Tab management and status resolve via the target list / browser
        // session, not the pinned page, so a vanished pin must not block them (it
        // would block the very recovery). `Ping` is a pure liveness probe — it
        // must ALWAYS answer `Pong`, never be turned into a `TabNotFound` by a
        // vanished pin.
        Command::TabList
        | Command::TabNew { .. }
        | Command::TabSwitch { .. }
        | Command::TabClose { .. }
        | Command::Status
        | Command::Ping => false,
        // The cookie jar is browser-global: list/set/delete take their scope
        // from the URL argument, not from the active page (the Network calls
        // ride whatever target session is attached — same jar either way).
        // Browser mode routes these through `chrome.cookies` with no tab
        // resolution at all; a vanished pin must not block them here either.
        Command::CookieList { .. } | Command::CookieSet { .. } | Command::CookieDelete { .. } => {
            false
        }
        // Cookies are browser-global — set through any target's session they
        // land in the shared jar — so a cookie-only session import must not be
        // blocked by a vanished pin. Only the storage half writes into the
        // ACTIVE page's origin (via the bridge), so the import is page-bound
        // exactly when the payload carries storage: the same `hasStorage` gate
        // the browser worker applies, read through the shared predicate so the
        // two can never disagree. An unparsable payload classifies page-free so
        // the import's own schema error wins over a misleading TabNotFound.
        Command::SessionImport { data } => serde_json::from_str::<Value>(data)
            .map(|v| state::storage_to_import(&v))
            .unwrap_or(false),
        // Everything else reads or mutates the pinned page — listed exhaustively
        // (no `_ => true` wildcard) so a NEW command must classify itself here
        // rather than silently inherit "needs the page", the same exhaustive-match
        // discipline as `policy_key()` and `Cmd::execution()`.
        Command::Capture { .. }
        | Command::Action { .. }
        | Command::Eval { .. }
        | Command::Wait { .. }
        | Command::WaitCancel { .. }
        | Command::DomSet { .. }
        | Command::DomGet { .. }
        | Command::Fetch { .. }
        | Command::FrameList
        | Command::FrameSwitch { .. }
        | Command::ConsoleStart
        | Command::ConsoleRead { .. }
        | Command::ConsoleClear
        | Command::NetworkStart
        | Command::NetworkRead { .. }
        | Command::NetworkClear
        | Command::SessionExport => true,
    }
}

/// Which document of the bound tab a command shows the agent: the baseline
/// `wait navigation` compares the page against (`TabRecord::ObservedDocument`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Observes {
    /// The document the command ends on. It reports the page it leaves the
    /// agent on (a snapshot, a URL change, the tab), so a navigation it settled
    /// is one the agent has seen.
    End,
    /// The document the command ran in. It reports no page, so a navigation it
    /// set off, as `eval` running `location.href = …` does, is still unseen.
    Start,
    /// None: tab management, health checks and the browser-global cookie jar.
    Nothing,
}

/// Listed exhaustively, like `command_needs_active_page`, so a new command
/// states what it shows the agent. The browser-mode twin is `observes` in
/// `router.js`.
fn observes(command: &Command) -> Observes {
    match command {
        Command::Capture { .. }
        | Command::Action { .. }
        | Command::TabNew { .. }
        | Command::TabSwitch { .. }
        | Command::Wait {
            condition: WaitCondition::Navigation,
            ..
        } => Observes::End,
        Command::Wait { .. }
        | Command::Eval { .. }
        | Command::DomSet { .. }
        | Command::DomGet { .. }
        | Command::Fetch { .. }
        | Command::FrameList
        | Command::FrameSwitch { .. }
        | Command::ConsoleStart
        | Command::ConsoleRead { .. }
        | Command::ConsoleClear
        | Command::NetworkStart
        | Command::NetworkRead { .. }
        | Command::NetworkClear
        | Command::SessionExport
        | Command::SessionImport { .. } => Observes::Start,
        Command::Status
        | Command::TabList
        | Command::TabClose { .. }
        | Command::CookieList { .. }
        | Command::CookieSet { .. }
        | Command::CookieDelete { .. }
        | Command::WaitCancel { .. }
        | Command::Ping => Observes::Nothing,
    }
}

/// Returns `(target_id, vanished_pin)`.
///
/// The persisted pin (`runtime/active_tab_<key>.json`) is the session's page
/// IDENTITY and names the bound target at all times, so a DERIVED target is
/// written here — the one place a choice is made. A CLI invocation is a fresh
/// process, so without that write every command would re-derive, and the
/// derivation picks from `Target.getTargets`, which orders pages by Chrome's own
/// map over random target GUIDs (measured: creating a third tab moved it to the
/// front). Two consecutive commands could bind different pages. Browser mode
/// persists its pin too (`pinTab` in `session.js`) but derives one only for a
/// read, since its tabs are the user's.
///
/// `vanished_pin` is `Some(dead_id)` when the pin's page has since closed. The
/// transport still attaches to a fallback survivor so pin-independent commands
/// (tab list/new/switch/close, status, the browser-global cookie and session
/// ops) keep working, while `send` turns `vanished_pin` into a typed
/// `TabNotFound` for any command that would ACT on the now-gone active page. The
/// dead pin is LEFT on disk for that one report to consume: resolving it away
/// here would let whichever command runs first — a `tab` list, a `cookie list` —
/// destroy the signal, leaving the agent's next page action running on a survivor
/// it was never told about, the silent retarget the pin exists to prevent.
async fn pick_active_target(
    browser: &CdpClient,
    browser_context_id: Option<&str>,
    context_anchor: Option<&str>,
) -> Result<(String, Option<String>)> {
    let targets = browser.get_targets().await?;
    let is_page = |t: &&Value| t.get("type").and_then(|v| v.as_str()) == Some("page");
    let alive = |id: &str| -> bool {
        targets
            .iter()
            .any(|t| t.get("targetId").and_then(|v| v.as_str()) == Some(id) && is_page(&t))
    };

    let mut vanished = None;
    if let Some(persisted) = read_persisted_active_tab(browser_context_id) {
        if alive(&persisted) {
            return Ok((persisted, None));
        }
        vanished = Some(persisted);
    }

    let derived = match context_anchor.filter(|anchor| alive(anchor)) {
        Some(anchor) => anchor.to_string(),
        None => {
            // A fresh attach: take the first page in scope. The created-context
            // list is read only here — the persisted-pin and anchor fast paths
            // never need it — and fails closed: a read error aborts rather than
            // widen scope to every context.
            let created = browser.get_browser_contexts().await?;
            let first = targets
                .iter()
                .find(|t| is_page(t) && target_in_context(t, browser_context_id, &created))
                .and_then(|t| {
                    t.get("targetId")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                });
            match first {
                Some(target) => target,
                // Zero pages in scope — the last tab was closed. Failing NoPage
                // here would wedge the session permanently: every command
                // (including the `tab new` and `navigate` that would fix it) needs
                // this attach first, and the NoPage guidance ("navigate") would
                // point at a command that fails the same way. Create a blank page
                // to attach to instead — the exact state a fresh browser starts in
                // — so the recovery commands work; the dead-pin signal still fires
                // its one loud TabNotFound for a page action, so nothing acts on
                // the blank silently.
                None => {
                    browser
                        .create_target("about:blank", browser_context_id)
                        .await?
                }
            }
        }
    };

    // Pin what was derived, so every later process binds this same page instead
    // of re-deriving — unless a dead pin is still owed its report, whose id must
    // survive until `send` announces it.
    if vanished.is_none() {
        write_persisted_active_tab(browser_context_id, &derived)?;
    }
    Ok((derived, vanished))
}

/// Attach to the page commands will drive, making it its window's active tab
/// first: headless Chrome can hold a background tab's renderer commands until
/// the tab is activated (measured: `Page.enable` unanswered past the 30-second
/// CDP timeout), and every command this session sends goes to that renderer.
/// A page session as `attach_to_page` left it.
pub(super) struct AttachedPage {
    pub(super) session: CdpSession,
    /// The page's renderer did not answer `Page.enable` within `PROBE`, so
    /// nothing that needs it was set up (`LocalTransport::page_held`).
    pub(super) held: bool,
}

pub(super) async fn attach_to_page(
    conn: &Arc<CdpClient>,
    target_id: &str,
    dialogs: &DialogDesk,
) -> Result<AttachedPage> {
    conn.activate_target(target_id).await?;
    let mut cdp = conn.attach(target_id).await?;
    // A dialog raised while no client was attached holds the renderer for good:
    // a later session hears no dialog event and cannot answer it, so every
    // renderer-bound call would sit out its whole timeout. Bounding the first
    // one tells such a page apart from one that answers.
    match cdp.send_with_timeout("Page.enable", None, PROBE).await {
        Ok(_) => {}
        Err(error)
            if matches!(
                error.downcast_ref::<WebPilotError>(),
                Some(WebPilotError::Timeout { .. })
            ) =>
        {
            return Ok(AttachedPage {
                session: cdp,
                held: true,
            });
        }
        Err(error) => return Err(error),
    }
    // Page.enable makes dialog responses the attached client's responsibility.
    cdp.spawn_dialog_responder(dialogs.clone());
    // Clear Chrome's native console buffer BEFORE enabling Runtime: `Runtime.enable`
    // REPLAYS the buffer, and Chrome keeps every console argument UNCLIPPED and
    // unbounded — but WebPilot reads console only through its own MAIN-world hook
    // (`window.__webpilot_console`), never this buffer, so the replay is pure
    // overhead. Discarding first means a page's runaway `console.log` can neither
    // re-transfer on every re-attach (a latency cliff) nor grow Chrome's memory
    // without bound across a long session.
    let _ = cdp.send("Runtime.discardConsoleEntries", None).await;
    cdp.send("Runtime.enable", None).await?;
    Ok(AttachedPage {
        session: cdp,
        held: false,
    })
}

/// Toggle the Runtime domain off then on so Chrome re-announces
/// `executionContextCreated` for every existing context — the only way to
/// recover the per-frame context ids after a navigation or a bridge-world
/// reinstall, since `Runtime.disable`/`enable` emits no `executionContextsCleared`.
/// The native console buffer is discarded between: `Runtime.enable` REPLAYS it,
/// and Chrome keeps every console argument UNCLIPPED and unbounded, but WebPilot
/// reads console only through its MAIN-world hook (`window.__webpilot_console`),
/// never this buffer — so the replay is pure overhead (a per-reprime latency
/// cliff + unbounded Chrome memory). This is the SINGLE place the
/// discard-before-enable invariant lives for the re-emit sites, so a new one
/// can't reopen the console-replay wedge by forgetting it. (Browser mode's twin
/// is `cdpReemitContexts` in cdp.js.)
async fn reemit_execution_contexts(page: &CdpSession) {
    let _ = page.send("Runtime.disable", None).await;
    let _ = page.send("Runtime.discardConsoleEntries", None).await;
    let _ = page.send("Runtime.enable", None).await;
}

/// Evaluate `expression` on `session`, in the context `context_id` names (the
/// default one when `None`); see [`LocalTransport::eval_in_context`].
async fn evaluate(
    session: &CdpSession,
    expression: &str,
    context_id: Option<&str>,
    by_value: bool,
    limit: std::time::Duration,
) -> Result<Value> {
    let mut params = json!({
        "expression": expression,
        "returnByValue": by_value,
        "awaitPromise": true,
    });
    if let Some(id) = context_id {
        params["uniqueContextId"] = id.into();
    }
    let result = session
        .send_with_timeout("Runtime.evaluate", Some(params), limit)
        .await?;
    if let Some(exception) = result.get("exceptionDetails") {
        let msg = exception
            .pointer("/exception/description")
            .or_else(|| exception.pointer("/text"))
            .and_then(|v| v.as_str())
            .unwrap_or("JS exception");
        anyhow::bail!("{msg}");
    }
    Ok(result.get("result").cloned().unwrap_or(Value::Null))
}

/// Whether a CDP target belongs to the given browser context. An isolated
/// `--context` matches its own created id; the default (`None`) matches every
/// target NOT in a created context (the `created` ids come from
/// `get_browser_contexts`, which lists every context EXCEPT Chrome's built-in
/// default — and default-context targets DO carry a browserContextId, just one
/// not in that list). Scoping every target lookup by this keeps an agent without
/// `--context` from ever seeing or attaching to a tab an isolated-context agent
/// opened, and the reverse — without it the default scope matched every context's
/// tabs (an isolation breach across multi-agent contexts).
pub(super) fn target_in_context(
    t: &Value,
    browser_context_id: Option<&str>,
    created: &[String],
) -> bool {
    let target_ctx = t.get("browserContextId").and_then(|v| v.as_str());
    match browser_context_id {
        Some(id) => target_ctx == Some(id),
        None => target_ctx.is_none_or(|c| !created.iter().any(|x| x == c)),
    }
}

pub(super) fn action_success(dom: Option<DomSnapshot>) -> ResponseData {
    ResponseData::Action {
        success: true,
        error: None,
        dom,
        url_changed: None,
        new_tab: None,
        capture_error: None,
        downloads: Vec::new(),
        dialogs: Vec::new(),
    }
}

pub(super) fn epoch_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Resolve the page target's top frame id from `Page.getFrameTree`. Stable for
/// the target's lifetime (a cross-origin navigation swaps the document, not the
/// frame id), so the caller caches it once at open.
async fn fetch_main_frame_id(page: &CdpSession) -> Result<String> {
    let tree = page.send("Page.getFrameTree", None).await?;
    tree.pointer("/frameTree/frame/id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| {
            WebPilotError::Other {
                detail: "Page.getFrameTree returned no main frame id".into(),
            }
            .into()
        })
}

/// Register the scripts every document of `session` carries, the current one
/// included: the bridge and the dialog handler. The page's session and each
/// remote frame's go through here, so a frame in a process of its own is set up
/// as the page is.
///
/// Chrome runs a registered script in a later document only while the session's
/// Page domain is enabled; otherwise the document gets the bridge's world empty.
/// The domain is therefore enabled here, and `limit` bounds that first call: a
/// renderer that answers it answers the rest.
async fn install_document_scripts(session: &CdpSession, limit: std::time::Duration) -> Result<()> {
    session
        .send_with_timeout("Page.enable", None, limit)
        .await?;
    install_bridge_world(session).await?;
    state::install_dialog_handler(session).await
}

/// Register `bridge.js` to auto-load into the `BRIDGE_WORLD` isolated world on
/// every document, the current one included (`runImmediately`). The browser
/// content script's declarative injection, expressed for headless — so the
/// bridge is always present in its own world without per-call injection.
async fn install_bridge_world(page: &CdpSession) -> Result<()> {
    page.send(
        "Page.addScriptToEvaluateOnNewDocument",
        Some(json!({
            "source": BRIDGE_JS,
            "worldName": BRIDGE_WORLD,
            "runImmediately": true,
        })),
    )
    .await?;
    Ok(())
}

/// Subscribe to `Runtime.executionContext*` on the given page connection and
/// split each frame's contexts into the two maps the `LocalTransport` routes
/// against: the frame's default (`isDefault`) context is its MAIN world (page
/// expressions); the `BRIDGE_WORLD`-named context is where the bridge runs.
/// `Runtime.enable` is issued by `attach_to_page` before this spawns, so events
/// flow from first connection.
/// Prime a freshly-attached page session into a ready state — spawn its context
/// listener (tracked on the session so `Drop` reaps it), register the bridge
/// world, resolve the main frame id, and force a context re-emit — all WITHOUT
/// touching the transport's bound state. Returns the new MAIN-world and bridge
/// context maps plus the main frame id, so a caller can commit the pin
/// **atomically** only after priming succeeds: a priming failure (a tab that
/// closed mid-switch, so `install_document_scripts`/`fetch_main_frame_id` errors)
/// drops the half-attached page and leaves the current pin intact — never a
/// silent retarget onto a page with no bridge world. `open` and `do_tab_switch`
/// share this so the two priming paths cannot drift.
async fn prime_page(
    attached: &mut AttachedPage,
    target_id: &str,
) -> Result<(ContextMap, ContextMap, String)> {
    let frame_contexts = ContextMap::default();
    let bridge_contexts = ContextMap::default();
    // A held page has no renderer to prime. A page target's id is its main
    // frame's id, so the binding still names its frame.
    if attached.held {
        return Ok((frame_contexts, bridge_contexts, target_id.to_owned()));
    }
    let page = &mut attached.session;
    let listener = spawn_frame_context_listener(
        page,
        Host::Page,
        frame_contexts.clone(),
        bridge_contexts.clone(),
    );
    page.track(listener);
    install_document_scripts(page, PROBE).await?;
    let main_frame_id = fetch_main_frame_id(page).await?;
    reemit_execution_contexts(page).await;
    Ok((frame_contexts, bridge_contexts, main_frame_id))
}

#[must_use = "track the listener on its session so Drop aborts it"]
fn spawn_frame_context_listener(
    session: &CdpSession,
    host: Host,
    main: ContextMap,
    bridge: ContextMap,
) -> tokio::task::JoinHandle<()> {
    let mut events = session.subscribe_events();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(event) => {
                    let method = event.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    match method {
                        "Runtime.executionContextCreated" => {
                            let ctx = event.pointer("/params/context");
                            let frame_id = ctx
                                .and_then(|c| c.pointer("/auxData/frameId"))
                                .and_then(|v| v.as_str())
                                .map(str::to_string);
                            let unique = ctx
                                .and_then(|c| c.get("uniqueId"))
                                .and_then(|v| v.as_str())
                                .map(str::to_string);
                            let is_default = ctx
                                .and_then(|c| c.pointer("/auxData/isDefault"))
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let is_bridge =
                                ctx.and_then(|c| c.get("name")).and_then(|v| v.as_str())
                                    == Some(BRIDGE_WORLD);
                            if let (Some(fid), Some(unique_id)) = (frame_id, unique) {
                                let context = FrameContext {
                                    host: host.clone(),
                                    unique_id,
                                };
                                if is_default {
                                    main.lock().await.insert(fid, context);
                                } else if is_bridge {
                                    bridge.lock().await.insert(fid, context);
                                }
                            }
                        }
                        "Runtime.executionContextDestroyed" => {
                            // CDP identifies the gone context by its unique id;
                            // drop it so a later read can't hand back a context
                            // that no longer exists.
                            if let Some(uid) = event
                                .pointer("/params/executionContextUniqueId")
                                .and_then(|v| v.as_str())
                            {
                                main.lock().await.retain(|_, v| v.unique_id != uid);
                                bridge.lock().await.retain(|_, v| v.unique_id != uid);
                            }
                        }
                        "Runtime.executionContextsCleared" => {
                            main.lock().await.retain(|_, v| v.host != host);
                            bridge.lock().await.retain(|_, v| v.host != host);
                        }
                        _ => {}
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => {
                    // The session detached, and every context it reached with it.
                    main.lock().await.retain(|_, v| v.host != host);
                    bridge.lock().await.retain(|_, v| v.host != host);
                    break;
                }
            }
        }
    })
}

/// Clear all per-context session state (the active tab, every tab's records,
/// armed monitors, device emulation) tied to `browser_context_id`. Callers that
/// dispose the CDP browser context should invoke this so no stale runtime
/// files remain.
pub(crate) fn clear_context_state(browser_context_id: &str) {
    TabRecord::clear_context(Some(browser_context_id));
    clear_persisted_active_tab(Some(browser_context_id));
    clear_persisted_monitors(Some(browser_context_id));
    // Best-effort here: the whole context is being disposed, so a left-behind
    // device file is reclaimed with the rest of its runtime dir. `device reset`
    // (the other caller) DOES surface this error, because there the file's
    // survival would silently re-apply the device on the next session.
    let _ = clear_persisted_device(Some(browser_context_id));
}

#[cfg(test)]
mod navigation_settled_tests {
    use super::*;
    use crate::test_support::{Reply, attach_session, mock_cdp, ok};

    /// A mock that answers `Target.attachToTarget` with a session,
    /// `Page.getFrameTree` with the given main-frame `loaderId`/`url`, and
    /// `Runtime.evaluate` (document.readyState) with `ready`.
    fn serve_frame(
        loader: &'static str,
        url: &'static str,
        ready: &'static str,
    ) -> impl Fn(&Value) -> Reply {
        move |req| {
            let result = match req["method"].as_str() {
                Some("Target.attachToTarget") => json!({ "sessionId": "MOCK" }),
                Some("Page.getFrameTree") => {
                    json!({ "frameTree": { "frame": { "loaderId": loader, "url": url } } })
                }
                Some("Runtime.evaluate") => {
                    json!({ "result": { "type": "string", "value": ready } })
                }
                _ => json!({}),
            };
            Reply::Send(ok(req, result))
        }
    }

    fn one_probe() -> std::time::Instant {
        std::time::Instant::now() + PROBE
    }

    async fn mock_page(url: &str) -> CdpSession {
        let conn = Arc::new(CdpClient::connect(url).await.unwrap());
        attach_session(&conn).await
    }

    #[tokio::test]
    async fn settled_when_loader_matches_and_document_ready() {
        let url = mock_cdp(serve_frame("L1", "https://same", "complete")).await;
        let page = mock_page(&url).await;
        assert!(navigation_settled(&page, Some("L1"), "https://same", one_probe()).await);
    }

    #[tokio::test]
    async fn settled_when_url_left_before_url_even_if_loader_differs() {
        // A cross-page nav: the loader may differ across a process swap, but the
        // URL having moved is enough to count as committed.
        let url = mock_cdp(serve_frame("Lx", "https://new", "interactive")).await;
        let page = mock_page(&url).await;
        assert!(navigation_settled(&page, Some("Lwant"), "https://old", one_probe()).await);
    }

    #[tokio::test]
    async fn not_settled_when_neither_loader_nor_url_committed() {
        let url = mock_cdp(serve_frame("Lx", "https://old", "complete")).await;
        let page = mock_page(&url).await;
        assert!(!navigation_settled(&page, Some("Lwant"), "https://old", one_probe()).await);
    }

    #[tokio::test]
    async fn a_held_probe_ends_at_the_deadline() {
        // A load waiting on its server holds `Page.getFrameTree`: the check must
        // give up when the navigation's budget does, not a whole PROBE later.
        let url = mock_cdp(|req: &Value| match req["method"].as_str() {
            Some("Target.attachToTarget") => Reply::Send(ok(req, json!({ "sessionId": "MOCK" }))),
            _ => Reply::Silent,
        })
        .await;
        let page = mock_page(&url).await;
        let started = std::time::Instant::now();
        let until = started + std::time::Duration::from_millis(100);
        assert!(!navigation_settled(&page, Some("L1"), "https://same", until).await);
        assert!(started.elapsed() < PROBE / 2, "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn not_settled_while_document_still_loading() {
        let url = mock_cdp(serve_frame("L1", "https://same", "loading")).await;
        let page = mock_page(&url).await;
        assert!(!navigation_settled(&page, Some("L1"), "https://same", one_probe()).await);
    }
}

#[cfg(test)]
mod unconfirmed_effect_tests {
    use super::*;

    #[test]
    fn an_effect_cut_off_mid_call_is_an_unknown_outcome() {
        let cut_off = unconfirmed_effect(crate::cdp::ContextDestroyedMidFlight.into(), "eval");
        assert!(
            matches!(cut_off, WebPilotError::OutcomeUnknown { .. }),
            "{cut_off}"
        );
        let lost = unconfirmed_effect(
            WebPilotError::ConnectionLost {
                detail: "socket closed".into(),
            }
            .into(),
            "click",
        );
        assert!(
            matches!(lost, WebPilotError::OutcomeUnknown { .. }),
            "{lost}"
        );
        let definite = unconfirmed_effect(
            WebPilotError::FrameNotFound {
                selector: "frame x".into(),
            }
            .into(),
            "eval",
        );
        assert_eq!(definite.exit_code(), 4, "{definite}");
    }
}
