//! The bound page's frames across renderer processes.
//!
//! Site isolation renders a cross-site iframe in a process of its own, and the
//! page's session sees such a frame only from outside: `Page.getFrameTree`
//! leaves it out, and its documents' execution contexts never reach the page's
//! `Runtime`. Chrome lists each one as a target of type `iframe` whose id is its
//! frame id, naming its parent target, and a session attached to that target
//! reaches its frames the way the page's session reaches the page's. So every
//! frame has a [`Host`] — the page's session, or the session of the remote frame
//! whose process renders it — and a command that acts in a frame sends to its
//! host: its contexts, the objects they hand out and their coordinates all
//! belong to that session.
//!
//! Remote sessions are attached when a command needs them — the frame forest
//! (a listing, a switch, the subframe count) or a scoped command whose frame no
//! known context names — and live as long as the page binding. A dialog a
//! remote frame raises still reaches the page's session, whose responder
//! answers it.
//!
//! A script that never finishes holds a remote frame's renderer while the page
//! goes on. A command that asks every frame something, without needing that one,
//! asks through [`RemoteFrame::exchange`], which waits for it only once.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};
use tokio::task::AbortHandle;
use tokio::time::Instant;
use webpilot::WebPilotError;
use webpilot::types::FrameInfo;

use super::{LocalTransport, MAX_FRAME_DEPTH};
use crate::cdp::CdpSession;

/// The session a frame's documents are reached through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Host {
    /// The bound page's own session.
    Page,
    /// The session attached to the remote frame with this id, which is also its
    /// target id.
    Remote(String),
}

/// A frame's execution context and the host that reaches it.
#[derive(Debug, Clone)]
pub(crate) struct FrameContext {
    pub(crate) host: Host,
    pub(crate) unique_id: String,
}

/// A cross-site iframe rendered in a process of its own.
pub(crate) struct RemoteFrame {
    session: Arc<CdpSession>,
    /// The host of the document that holds this frame's `<iframe>`.
    parent: Host,
    /// The exchanges its renderer has not finished answering, oldest first, with
    /// when each began.
    unfinished: std::sync::Mutex<Vec<(Instant, AbortHandle)>>,
}

/// The limit of a send inside [`RemoteFrame::exchange`]: it ends with the answer
/// or with the session, so a frame that answers late is still heard.
pub(super) const UNTIL_ANSWERED: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

impl RemoteFrame {
    fn new(session: CdpSession, parent: Host) -> Self {
        Self {
            session: Arc::new(session),
            parent,
            unfinished: std::sync::Mutex::default(),
        }
    }

    pub(super) fn session(&self) -> Arc<CdpSession> {
        self.session.clone()
    }

    /// When the oldest exchange the renderer has not finished answering began.
    fn unanswered_since(&self) -> Option<Instant> {
        let mut unfinished = self.unfinished.lock().expect("exchange list lock");
        unfinished.retain(|(_, exchange)| !exchange.is_finished());
        unfinished.first().map(|(began, _)| *began)
    }

    /// Whether the renderer has left an exchange unanswered for `PROBE`. One whose
    /// caller stopped waiting sooner says nothing yet.
    pub(super) fn is_held(&self) -> bool {
        self.unanswered_since()
            .is_some_and(|began| began.elapsed() >= super::PROBE)
    }

    /// Run `work` on this frame's session and return its result, or `None` once the
    /// renderer has been silent for `PROBE` — at once when it is already held. The
    /// work goes on either way, so what it sends reaches the renderer, in order,
    /// once it is free.
    pub(super) async fn exchange<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Option<T> {
        let began = Instant::now();
        let silent_since = self.unanswered_since().unwrap_or(began);
        let task = tokio::spawn(work);
        self.unfinished
            .lock()
            .expect("exchange list lock")
            .push((began, task.abort_handle()));
        tokio::time::timeout_at(silent_since + super::PROBE, task)
            .await
            .ok()?
            .ok()
    }
}

impl Drop for RemoteFrame {
    /// An unfinished exchange keeps the session attached, so it ends with the
    /// binding that started it.
    fn drop(&mut self) {
        for (_, exchange) in self.unfinished.get_mut().expect("exchange list lock") {
            exchange.abort();
        }
    }
}

/// One frame of the forest, with the host of the document that embeds it.
pub(super) struct HostedFrame {
    pub(super) info: FrameInfo,
    pub(super) owner_host: Host,
    /// The frame's renderer does not answer: it is listed from the browser's
    /// record of it, without its name or the frames its own process renders.
    pub(super) held: bool,
}

/// Whether `forest` shows that frame `id` is gone; a held frame may have it below.
pub(super) fn rules_out(forest: &[HostedFrame], id: &str) -> bool {
    !forest.iter().any(|f| f.held || f.info.frame_id == id)
}

/// The failure of a command that needs frame `id` while it, or a frame it may be
/// below, does not answer.
pub(super) fn held_frame(id: &str) -> WebPilotError {
    WebPilotError::Timeout {
        kind: format!("frame {id}, held by an unfinished script or dialog,"),
        elapsed_ms: super::PROBE.as_millis() as u64,
    }
}

/// A remote frame as the browser's target list names it.
struct ListedRemote {
    id: String,
    url: String,
    parent_frame_id: Option<String>,
    frame: Arc<RemoteFrame>,
}

/// The `<iframe>` of a remote frame, seen from the document that holds it.
pub(super) struct Boundary {
    /// The host of that document.
    pub(super) host: Host,
    /// The `<iframe>` element's `backendNodeId` there.
    pub(super) owner: Value,
    /// The origin of the `<iframe>`'s content box in that host's viewport,
    /// which is where the remote frame's own viewport starts.
    pub(super) origin: (f64, f64),
}

/// A frame's place on the page. The bridge measures points in its own frame's
/// viewport, while a session's hit tests take its host's and input events the page's.
pub(super) struct FramePlacement {
    pub(super) frame: String,
    pub(super) host: Host,
    /// The corners of the `<iframe>`'s content box in the host's viewport, unless the
    /// frame is the document the host is for.
    iframe: Option<Vec<f64>>,
    pub(super) boundaries: Vec<Boundary>,
}

/// The size of the viewport a point was measured in.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
pub(super) struct Viewport {
    width: f64,
    height: f64,
}

impl FramePlacement {
    pub(super) fn in_host(&self, (x, y): (f64, f64), viewport: Viewport) -> (f64, f64) {
        let Some(q) = &self.iframe else {
            return (x, y);
        };
        // Along the box's own edges, so that a scaled or rotated <iframe> counts.
        let (along, down) = (x / viewport.width, y / viewport.height);
        (
            q[0] + (q[2] - q[0]) * along + (q[6] - q[0]) * down,
            q[1] + (q[3] - q[1]) * along + (q[7] - q[1]) * down,
        )
    }

    pub(super) fn on_page(&self, point: (f64, f64), viewport: Viewport) -> (f64, f64) {
        self.boundaries
            .iter()
            .fold(self.in_host(point, viewport), |(x, y), boundary| {
                (x + boundary.origin.0, y + boundary.origin.1)
            })
    }
}

/// A host's session: borrowed for the page, shared for a remote frame.
pub(super) enum HostSession<'a> {
    Page(&'a CdpSession),
    Remote(Arc<RemoteFrame>),
}

impl std::ops::Deref for HostSession<'_> {
    type Target = CdpSession;

    fn deref(&self) -> &CdpSession {
        match self {
            Self::Page(session) => session,
            Self::Remote(frame) => &frame.session,
        }
    }
}

impl LocalTransport {
    /// The session that reaches `host`, or `None` once the binding no longer
    /// holds that remote frame — its iframe went away, or now renders in its
    /// parent's process.
    pub(super) async fn host_session(&self, host: &Host) -> Option<HostSession<'_>> {
        match host {
            Host::Page => Some(HostSession::Page(&self.page)),
            Host::Remote(id) => self
                .remote_frames
                .lock()
                .await
                .get(id)
                .filter(|frame| frame.session.is_alive())
                .cloned()
                .map(HostSession::Remote),
        }
    }

    /// As [`Self::host_session`], for a command that cannot act without it.
    pub(super) async fn require_host_session(&self, host: &Host) -> Result<HostSession<'_>> {
        self.host_session(host).await.ok_or_else(|| {
            let Host::Remote(id) = host else {
                unreachable!("the page's session is always held")
            };
            WebPilotError::FrameNotFound {
                selector: format!("frame {id}"),
            }
            .into()
        })
    }

    /// Every frame of the bound page, each listed after its parent.
    pub(super) async fn frame_forest(&self) -> Result<Vec<HostedFrame>> {
        let tree = self.page.send("Page.getFrameTree", None).await?;
        let mut frames = Vec::new();
        if let Some(root) = tree.get("frameTree") {
            collect_hosted(root, &Host::Page, &Host::Page, 0, &mut frames);
        }
        let read = self
            .sync_remote_frames()
            .await?
            .into_iter()
            .map(|remote| async {
                let tree = if remote.frame.is_held() {
                    None
                } else {
                    let session = remote.frame.session();
                    remote
                        .frame
                        .exchange(async move {
                            session
                                .send_with_timeout("Page.getFrameTree", None, UNTIL_ANSWERED)
                                .await
                        })
                        .await
                };
                (remote, tree)
            });
        for (remote, tree) in futures_util::future::join_all(read).await {
            match tree {
                Some(Ok(tree)) => {
                    if let Some(root) = tree.get("frameTree") {
                        let parent = &remote.frame.parent;
                        collect_hosted(root, &Host::Remote(remote.id), parent, 0, &mut frames);
                    }
                }
                // A frame that went away since the target list was read.
                Some(Err(_)) => {}
                None => frames.push(HostedFrame {
                    info: FrameInfo {
                        frame_id: remote.id,
                        url: remote.url,
                        name: None,
                        parent_frame_id: remote.parent_frame_id,
                        is_main: false,
                    },
                    owner_host: remote.frame.parent.clone(),
                    held: true,
                }),
            }
        }
        Ok(in_tree_order(frames))
    }

    /// Attach each remote frame below the bound page that the binding does not
    /// hold yet, and drop the ones that went away; returns the rest. Chrome's
    /// target list decides: an `iframe` target belongs to this page when its
    /// chain of parent targets reaches the page.
    async fn sync_remote_frames(&self) -> Result<Vec<ListedRemote>> {
        let targets = self.browser.get_targets().await?;
        let text =
            |target: &Value, key: &str| target.get(key).and_then(Value::as_str).map(str::to_owned);
        let listed: HashMap<String, (String, &Value)> = targets
            .iter()
            .filter(|t| t.get("type").and_then(Value::as_str) == Some("iframe"))
            .filter_map(|t| Some((text(t, "targetId")?, (text(t, "parentId")?, t))))
            .collect();
        let below_page = |id: &str| {
            let mut current = id;
            for _ in 0..=MAX_FRAME_DEPTH {
                match listed.get(current) {
                    Some((parent, _)) if *parent == self.target_id => return true,
                    Some((parent, _)) => current = parent,
                    None => return false,
                }
            }
            false
        };

        let mut remotes = self.remote_frames.lock().await;
        let gone: Vec<String> = remotes
            .iter()
            .filter(|(id, frame)| !frame.session.is_alive() || !below_page(id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &gone {
            remotes.remove(id);
            self.forget_host_contexts(&Host::Remote(id.clone())).await;
        }
        let mut attached = Vec::new();
        for (id, (parent, _)) in &listed {
            if remotes.contains_key(id) || !below_page(id) {
                continue;
            }
            let parent = if *parent == self.target_id {
                Host::Page
            } else {
                Host::Remote(parent.clone())
            };
            // A frame that went away between the list and the attach has nothing
            // to attach to.
            if let Ok(frame) = self.attach_remote_frame(id, parent).await {
                let frame = Arc::new(frame);
                remotes.insert(id.clone(), frame.clone());
                attached.push((id, frame));
            }
        }
        let present = remotes
            .iter()
            .filter_map(|(id, frame)| {
                let (_, target) = listed.get(id)?;
                Some(ListedRemote {
                    id: id.clone(),
                    url: text(target, "url").unwrap_or_default(),
                    parent_frame_id: text(target, "parentFrameId"),
                    frame: frame.clone(),
                })
            })
            .collect();
        // A command may go on with the frame it needs while another is held.
        drop(remotes);
        let prepared = attached.iter().map(|(id, frame)| async move {
            let session = frame.session();
            let prepared = frame
                .exchange(async move {
                    super::install_document_scripts(&session, UNTIL_ANSWERED).await?;
                    super::reemit_execution_contexts(&session).await;
                    Ok::<_, anyhow::Error>(())
                })
                .await;
            (id, prepared)
        });
        for (id, prepared) in futures_util::future::join_all(prepared).await {
            if let Some(Err(_)) = prepared {
                self.remote_frames.lock().await.remove(*id);
            }
        }
        Ok(present)
    }

    /// Attach to remote frame `id`, its contexts feeding the shared maps under
    /// its own host. `sync_remote_frames` then sets its documents up as the
    /// page's are.
    async fn attach_remote_frame(&self, id: &str, parent: Host) -> Result<RemoteFrame> {
        let mut session = self.browser.attach(id).await?;
        let listener = super::spawn_frame_context_listener(
            &session,
            Host::Remote(id.to_owned()),
            self.frame_contexts.clone(),
            self.bridge_contexts.clone(),
        );
        session.track(listener);
        Ok(RemoteFrame::new(session, parent))
    }

    /// The remote frames the binding holds whose renderer does not answer.
    pub(super) async fn held_hosts(&self) -> Vec<Host> {
        self.remote_frames
            .lock()
            .await
            .iter()
            .filter(|(_, frame)| frame.is_held())
            .map(|(id, _)| Host::Remote(id.clone()))
            .collect()
    }

    /// Whether some remote frame still owes an answer.
    pub(super) async fn awaits_a_frame(&self) -> bool {
        let remotes = self.remote_frames.lock().await;
        remotes
            .values()
            .any(|frame| frame.unanswered_since().is_some())
    }

    /// Evaluate `expression` in every document the page holds and pass each value
    /// to `on_value`, late ones of a held frame included. `skip_held` leaves out a
    /// frame already known to be held.
    pub(super) async fn eval_in_every_document(
        &self,
        expression: &str,
        skip_held: bool,
        on_value: impl Fn(Value) + Clone + Send + 'static,
    ) {
        let contexts: Vec<FrameContext> =
            self.frame_contexts.lock().await.values().cloned().collect();
        let (own, remote): (Vec<_>, Vec<_>) =
            contexts.into_iter().partition(|c| c.host == Host::Page);
        for context in &own {
            if let Ok(value) = self.eval_in_context(expression, Some(context), true).await {
                on_value(value);
            }
        }
        let remotes: Vec<(Host, Arc<RemoteFrame>)> = self
            .remote_frames
            .lock()
            .await
            .iter()
            .filter(|(_, frame)| !(skip_held && frame.is_held()))
            .map(|(id, frame)| (Host::Remote(id.clone()), frame.clone()))
            .collect();
        let evaluations = remotes.iter().map(|(host, frame)| {
            let ids: Vec<String> = remote
                .iter()
                .filter(|c| c.host == *host)
                .map(|c| c.unique_id.clone())
                .collect();
            let (session, expression) = (frame.session(), expression.to_owned());
            let on_value = on_value.clone();
            async move {
                if ids.is_empty() {
                    return;
                }
                frame
                    .exchange(async move {
                        for id in ids {
                            let value = super::evaluate(
                                &session,
                                &expression,
                                Some(&id),
                                true,
                                UNTIL_ANSWERED,
                            )
                            .await;
                            if let Ok(value) = value {
                                on_value(value);
                            }
                        }
                    })
                    .await;
            }
        });
        futures_util::future::join_all(evaluations).await;
    }

    /// Drop every known context `host` reached.
    pub(super) async fn forget_host_contexts(&self, host: &Host) {
        self.frame_contexts
            .lock()
            .await
            .retain(|_, context| &context.host != host);
        self.bridge_contexts
            .lock()
            .await
            .retain(|_, context| &context.host != host);
    }

    /// The `<iframe>` boundaries between `host` and the page, innermost first.
    async fn frame_boundaries(&self, host: &Host) -> Result<Vec<Boundary>> {
        let mut boundaries = Vec::new();
        let mut current = host.clone();
        while let Host::Remote(id) = current {
            let parent = {
                let remotes = self.remote_frames.lock().await;
                let frame = remotes
                    .get(&id)
                    .ok_or_else(|| WebPilotError::FrameNotFound {
                        selector: format!("frame {id}"),
                    })?;
                frame.parent.clone()
            };
            let session = self.require_host_session(&parent).await?;
            let (owner, content) = iframe_box(&session, &id).await?;
            boundaries.push(Boundary {
                host: parent.clone(),
                owner,
                origin: (content[0], content[1]),
            });
            current = parent;
        }
        Ok(boundaries)
    }

    /// Where the viewport of the frame commands act in sits.
    pub(super) async fn frame_placement(&self) -> Result<FramePlacement> {
        let frame = self.scoped_frame().await;
        let host = self.bridge_context_id().await?.host;
        let root = match &host {
            Host::Page => &self.main_frame_id,
            Host::Remote(id) => id,
        };
        let iframe = if &frame == root {
            None
        } else {
            let session = self.require_host_session(&host).await?;
            Some(iframe_box(&session, &frame).await?.1)
        };
        let boundaries = self.frame_boundaries(&host).await?;
        Ok(FramePlacement {
            frame,
            host,
            iframe,
            boundaries,
        })
    }
}

/// The `<iframe>` that holds `frame`, as the session of the document it is in
/// reports it: its `backendNodeId`, and the corners of its content box.
async fn iframe_box(session: &CdpSession, frame: &str) -> Result<(Value, Vec<f64>)> {
    let owner = session
        .send("DOM.getFrameOwner", Some(json!({ "frameId": frame })))
        .await?
        .get("backendNodeId")
        .cloned()
        .ok_or_else(|| WebPilotError::FrameNotFound {
            selector: format!("frame {frame}"),
        })?;
    let model = session
        .send("DOM.getBoxModel", Some(json!({ "backendNodeId": owner })))
        .await?;
    let content: Vec<f64> = model
        .pointer("/model/content")
        .cloned()
        .and_then(|quad| serde_json::from_value(quad).ok())
        .filter(|quad: &Vec<f64>| quad.len() == 8)
        .ok_or_else(|| WebPilotError::InvalidArgument {
            detail: "the frame's <iframe> has no layout box".into(),
        })?;
    Ok((owner, content))
}

/// The element at `(x, y)` of `session`'s viewport, as `DOM.getNodeForLocation`
/// reports it (`backendNodeId`, `frameId`). That call takes document coordinates
/// where quads and input events use viewport ones, hence the scroll offset.
pub(super) async fn node_at(session: &CdpSession, x: f64, y: f64) -> Result<Value> {
    let metrics = session.send("Page.getLayoutMetrics", None).await?;
    let scroll = |key: &str| {
        metrics["cssLayoutViewport"][key]
            .as_f64()
            .ok_or_else(|| anyhow::anyhow!("Page.getLayoutMetrics omitted cssLayoutViewport.{key}"))
    };
    let (page_x, page_y) = (scroll("pageX")?, scroll("pageY")?);
    session
        .send(
            "DOM.getNodeForLocation",
            Some(json!({
                "x": (x + page_x).round() as i64,
                "y": (y + page_y).round() as i64,
                "includeUserAgentShadowDOM": true,
            })),
        )
        .await
}

fn collect_hosted(
    node: &Value,
    host: &Host,
    root_owner_host: &Host,
    depth: u32,
    out: &mut Vec<HostedFrame>,
) {
    if depth > MAX_FRAME_DEPTH {
        return;
    }
    if let Some(frame) = node.get("frame") {
        let text = |key: &str| frame.get(key).and_then(Value::as_str).map(str::to_owned);
        out.push(HostedFrame {
            info: FrameInfo {
                frame_id: text("id").unwrap_or_default(),
                url: text("url").unwrap_or_default(),
                name: text("name"),
                parent_frame_id: text("parentId"),
                is_main: frame.get("parentId").is_none(),
            },
            // A tree's root is embedded by the document its host's parent
            // renders; every frame below it, by a document of the same host.
            owner_host: if depth == 0 {
                root_owner_host.clone()
            } else {
                host.clone()
            },
            held: false,
        });
    }
    for child in node
        .get("childFrames")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collect_hosted(child, host, root_owner_host, depth + 1, out);
    }
}

/// Order `frames` depth-first from the main frame, each after its parent. A
/// frame whose parent the forest does not hold — it went away between reads —
/// is listed after the rest rather than dropped.
fn in_tree_order(frames: Vec<HostedFrame>) -> Vec<HostedFrame> {
    let mut children: HashMap<Option<String>, Vec<HostedFrame>> = HashMap::new();
    for frame in frames {
        children
            .entry(frame.info.parent_frame_id.clone())
            .or_default()
            .push(frame);
    }
    let mut ordered = Vec::new();
    let mut stack: Vec<HostedFrame> = children
        .remove(&None)
        .unwrap_or_default()
        .into_iter()
        .rev()
        .collect();
    while let Some(frame) = stack.pop() {
        if let Some(kids) = children.remove(&Some(frame.info.frame_id.clone())) {
            stack.extend(kids.into_iter().rev());
        }
        ordered.push(frame);
    }
    ordered.extend(children.into_values().flatten());
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cdp::CdpClient;
    use crate::test_support::{Reply, attach_session, mock_cdp, ok};

    fn frame(id: &str, parent: Option<&str>) -> HostedFrame {
        HostedFrame {
            info: FrameInfo {
                frame_id: id.into(),
                url: String::new(),
                name: None,
                parent_frame_id: parent.map(str::to_owned),
                is_main: parent.is_none(),
            },
            owner_host: Host::Page,
            held: false,
        }
    }

    #[tokio::test]
    async fn only_a_renderer_silent_for_the_whole_wait_is_held() {
        let answer = |req: &Value| Reply::Send(ok(req, json!({ "sessionId": "MOCK" })));
        let conn = CdpClient::connect(&mock_cdp(answer).await).await.unwrap();
        let frame = RemoteFrame::new(attach_session(&Arc::new(conn)).await, Host::Page);
        let cut_short = frame.exchange(std::future::pending::<()>());
        let wait = std::time::Duration::from_millis(1);
        assert!(tokio::time::timeout(wait, cut_short).await.is_err());
        assert!(!frame.is_held());
        assert_eq!(frame.exchange(std::future::pending::<()>()).await, None);
        assert!(frame.is_held());
    }

    #[test]
    fn a_remote_subtree_is_listed_under_its_parent() {
        // The page's tree first, then a remote frame's: the order a forest is
        // read in.
        let read = vec![
            frame("main", None),
            frame("a", Some("main")),
            frame("b", Some("main")),
            frame("remote", Some("a")),
            frame("inner", Some("remote")),
        ];
        let ids: Vec<String> = in_tree_order(read)
            .into_iter()
            .map(|f| f.info.frame_id)
            .collect();
        assert_eq!(ids, ["main", "a", "remote", "inner", "b"]);
    }

    #[test]
    fn a_frame_whose_parent_went_away_is_kept() {
        let ids: Vec<String> = in_tree_order(vec![frame("main", None), frame("x", Some("gone"))])
            .into_iter()
            .map(|f| f.info.frame_id)
            .collect();
        assert_eq!(ids, ["main", "x"]);
    }
}
