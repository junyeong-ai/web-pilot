//! Reading the page for an agent: the frame commands act in and the iframes it
//! shows, as one page under one snapshot.
//!
//! Every frame is read by its own bridge, which alone sees its document. The bridge
//! around it says where the `<iframe>` stands, which part of it shows, and which of
//! the window's frames it holds; the numbers go on from one frame to the next. The
//! bridge the reading started from keeps which frame holds which numbers, so an
//! action finds its frame for as long as that document lives.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use webpilot::snapshot::{
    Bounds, DomSnapshot, Iframe, InteractiveElement, LinePart, OutsideView, PageLine, PageText,
    ScrollInfo,
};

use webpilot::wait::WaitCondition;

use super::{LocalTransport, PROBE};

/// What to read, as the bridge's `readPage` takes it.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct PageRead {
    pub(super) full_page: bool,
    pub(super) bounds: bool,
    pub(super) occlusion: bool,
    pub(super) rows: bool,
}

/// One frame's answer to `readPage` or `readText`.
#[derive(Deserialize)]
struct FrameReading {
    lines: Vec<FrameLine>,
    /// The number after the frame's last control.
    #[serde(default)]
    next_index: u32,
    #[serde(flatten)]
    page: FramePage,
}

/// What a frame's reading says beside its lines.
#[derive(Deserialize)]
struct FramePage {
    page_url: String,
    page_title: String,
    truncated: bool,
    snapshot_id: Option<String>,
    scroll: Option<ScrollInfo>,
    #[serde(default)]
    elements: Vec<InteractiveElement>,
    outside_view: Option<OutsideView>,
    #[serde(default)]
    dialog: bool,
    #[serde(default)]
    shadow_truncated: bool,
    /// Whether the text differs from what it was at the last command.
    #[serde(default)]
    changed: bool,
    last_command_at: Option<f64>,
}

/// A page read across its frames: its lines, and what each frame says beside them,
/// the one the reading started from first.
struct Reading {
    lines: Vec<PageLine>,
    frames: Vec<(Origin, FramePage)>,
    /// Which frame inside the first holds which control numbers.
    held: Vec<Value>,
}

/// A line of one frame, where an iframe is still to be read.
#[derive(Deserialize)]
struct FrameLine {
    parts: Vec<LinePart>,
    heading: Option<u8>,
    iframe: Option<FrameView>,
}

/// An `<iframe>`, as the document that holds it sees it.
#[derive(Deserialize)]
struct FrameView {
    url: String,
    title: String,
    /// Among its window's frames, or -1 for one in a shadow tree, which a window
    /// does not list.
    position: i64,
    loads: Option<Loads>,
    x: f64,
    y: f64,
    scale_x: f64,
    scale_y: f64,
    /// The part of it in view, in its own viewport; null when everything is read.
    #[serde(default)]
    area: Value,
}

/// When a document comes in place of the empty one every iframe starts with.
#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Loads {
    Now,
    /// Chrome puts it off until the iframe is near the view.
    Later,
}

/// Why an iframe with no reading has none, as far as the page around it can tell.
const UNANSWERED: &str = "it did not load or does not answer";

/// Where a frame's viewport starts on the page, and its scale there.
#[derive(Clone, Copy)]
struct Origin {
    x: f64,
    y: f64,
    scale_x: f64,
    scale_y: f64,
}

impl Origin {
    const PAGE: Self = Self {
        x: 0.0,
        y: 0.0,
        scale_x: 1.0,
        scale_y: 1.0,
    };

    fn of(self, view: &FrameView) -> Self {
        Self {
            x: self.x + view.x * self.scale_x,
            y: self.y + view.y * self.scale_y,
            scale_x: self.scale_x * view.scale_x,
            scale_y: self.scale_y * view.scale_y,
        }
    }

    fn on_page(self, b: &Bounds) -> Bounds {
        Bounds {
            x: (self.x + f64::from(b.x) * self.scale_x).round() as i32,
            y: (self.y + f64::from(b.y) * self.scale_y).round() as i32,
            w: (f64::from(b.w) * self.scale_x).round() as u32,
            h: (f64::from(b.h) * self.scale_y).round() as u32,
        }
    }
}

/// The frames of one document by their position in its window, `None` for one that is
/// empty while its document is still to come.
type Positions = HashMap<i64, Option<String>>;

/// When each iframe in `lines` loads, by its position among the frames of its window.
fn iframes_in(lines: &[FrameLine]) -> HashMap<i64, Option<Loads>> {
    lines
        .iter()
        .filter_map(|line| line.iframe.as_ref())
        .filter(|view| view.position >= 0)
        .map(|view| (view.position, view.loads))
        .collect()
}

/// A line still to be put on the page, and the frame it is in.
struct Pending {
    line: FrameLine,
    frame: String,
    depth: u32,
    origin: Origin,
}

impl LocalTransport {
    /// Number the controls of the page and read the text around them, in view or
    /// everywhere.
    pub(super) async fn read_page(&self, read: PageRead) -> Result<DomSnapshot> {
        let Reading {
            lines,
            frames,
            held,
        } = self
            .read_frames(&json!({
                "type": "readPage",
                "full_page": read.full_page,
                "bounds": read.bounds,
                "occlusion": read.occlusion,
                "rows": read.rows,
            }))
            .await?;
        if !held.is_empty() {
            self.invoke_bridge(&json!({ "type": "placeFrames", "frames": held }))
                .await?;
        }
        let mut page = DomSnapshot {
            lines,
            tab_id: Some(self.target_id.clone()),
            ..DomSnapshot::default()
        };
        for (i, (origin, frame)) in frames.into_iter().enumerate() {
            if i == 0 {
                page.page_url = frame.page_url;
                page.page_title = frame.page_title;
                page.snapshot_id = frame.snapshot_id;
                page.scroll = frame.scroll;
                page.outside_view = frame.outside_view;
                page.dialog = frame.dialog;
            } else if let (Some(all), Some(own)) = (&mut page.outside_view, frame.outside_view) {
                all.controls += own.controls;
                all.added += own.added;
            }
            page.truncated |= frame.truncated;
            page.shadow_truncated |= frame.shadow_truncated;
            page.elements
                .extend(frame.elements.into_iter().map(|mut el| {
                    el.spatial.bounds = el.spatial.bounds.as_ref().map(|b| origin.on_page(b));
                    el
                }));
        }
        Ok(page)
    }

    /// Read all the text of the page.
    pub(super) async fn read_text(&self) -> Result<PageText> {
        let Reading { lines, frames, .. } =
            self.read_frames(&json!({ "type": "readText" })).await?;
        Ok(PageText {
            lines,
            truncated: frames.iter().any(|(_, frame)| frame.truncated),
        })
    }

    /// Whether `condition`, on the text of the page, holds now.
    pub(super) async fn text_holds(&self, condition: &WaitCondition) -> Result<bool> {
        let Reading { lines, frames, .. } = self
            .read_frames(&json!({ "type": "readText", "peek": true }))
            .await?;
        Ok(match condition {
            WaitCondition::Text { value, gone } => {
                let text = PageText {
                    lines,
                    truncated: false,
                };
                text.contains(value) != *gone
            }
            _ => frames.iter().any(|(_, frame)| frame.changed),
        })
    }

    /// Wait until the controls of the page answer (`ready` in the bridge). Returns
    /// whether it was still loading after the longest wait.
    pub(super) async fn await_ready(&self) -> bool {
        let timeouts = webpilot::settings::timeouts();
        let limit_ms = timeouts.settle.as_millis() as u64;
        let request = json!({ "type": "ready", "limit_ms": limit_ms });
        // A page that goes away meanwhile leaves the action to find that out.
        self.invoke_bridge_with_timeout(&request, timeouts.settle + timeouts.cdp_send)
            .await
            .is_ok_and(|answer| answer["loading"] == true)
    }

    /// Tell the page that an action begins, and act in the frame that holds element
    /// `index` of the snapshot until [`Self::load_frame_scope`] returns to the one the
    /// agent chose.
    pub(super) async fn begin_action(
        &self,
        index: Option<u32>,
        snapshot_id: Option<&str>,
    ) -> Result<()> {
        match index {
            Some(index) => {
                let frame = self.frame_holding(index, snapshot_id).await?;
                if frame != self.scoped_frame().await {
                    *self.active_frame_id.lock().await = Some(frame);
                }
            }
            // A key goes to whatever has the focus, also where no bridge runs.
            None => drop(self.invoke_bridge(&json!({ "type": "beginAction" })).await),
        }
        Ok(())
    }

    /// The frame that holds element `index` of the snapshot taken in the frame
    /// commands act in.
    pub(super) async fn frame_holding(
        &self,
        index: u32,
        snapshot_id: Option<&str>,
    ) -> Result<String> {
        let request = json!({ "type": "beginAction", "index": index, "snapshot_id": snapshot_id });
        let answer = Self::parse_bridge_response(self.invoke_bridge(&request).await?)?;
        Ok(match answer["frame"].as_str() {
            Some(frame) => frame.to_owned(),
            None => self.scoped_frame().await,
        })
    }

    /// The frame that a key goes into, or a press at `point` of the page: each document
    /// knows which of its iframes has the focus, or lies there.
    pub(super) async fn pressed_frame(&self, point: Option<(f64, f64)>) -> String {
        let mut point = point.map_or(Value::Null, |(x, y)| json!({ "x": x, "y": y }));
        let mut frame = self.main_frame_id.clone();
        loop {
            let request = json!({ "type": "pressedFrame", "point": point });
            let Ok(mut inner) = self.invoke_bridge_in(&frame, &request, PROBE).await else {
                return frame;
            };
            let Some(position) = inner["position"].as_i64().filter(|at| *at >= 0) else {
                return frame;
            };
            let loads = HashMap::from([(position, None)]);
            let mut children = self.frame_positions(&frame, &loads, Duration::ZERO).await;
            let Some(child) = children.remove(&position).flatten() else {
                return frame;
            };
            frame = child;
            point = inner["point"].take();
        }
    }

    /// Put `request` to the frame commands act in and, where an iframe stands in its
    /// lines, to that one in turn.
    async fn read_frames(&self, request: &Value) -> Result<Reading> {
        let root = self.scoped_frame().await;
        let first = self.read_frame(&root, request).await?;
        let snapshot_id = first.page.snapshot_id.clone();
        let mut next_index = first.next_index;
        let mut reading = Reading {
            lines: Vec::with_capacity(first.lines.len()),
            frames: vec![(Origin::PAGE, first.page)],
            held: Vec::new(),
        };
        // `wait` looks again by itself.
        let limit = if request["peek"] == true {
            Duration::ZERO
        } else {
            PROBE
        };
        let of_root = self
            .frame_positions(&root, &iframes_in(&first.lines), limit)
            .await;
        let mut positions = HashMap::from([(root.clone(), of_root)]);
        let mut queue: VecDeque<Pending> = first
            .lines
            .into_iter()
            .map(|line| Pending {
                line,
                frame: root.clone(),
                depth: 0,
                origin: Origin::PAGE,
            })
            .collect();
        while let Some(Pending {
            line,
            frame,
            depth,
            origin,
        }) = queue.pop_front()
        {
            let mut shown = PageLine {
                parts: line.parts,
                heading: line.heading,
                iframe: None,
                depth,
            };
            let Some(view) = line.iframe else {
                reading.lines.push(shown);
                continue;
            };
            let mut inner_request = request.clone();
            inner_request["area"] = view.area.clone();
            inner_request["since"] = json!(reading.frames[0].1.last_command_at);
            inner_request["snapshot"] = json!({ "id": snapshot_id, "first_index": next_index });
            let inner = self
                .read_inside(&positions[&frame], &view, &inner_request)
                .await;
            let (url, unread) = match &inner {
                Ok((_, inner)) => (inner.page.page_url.clone(), None),
                Err(reason) => (view.url.clone(), Some(reason.clone())),
            };
            shown.iframe = Some(Iframe {
                url,
                title: view.title.clone(),
                unread,
            });
            reading.lines.push(shown);
            let Ok((child, inner)) = inner else {
                continue;
            };
            let origin = origin.of(&view);
            reading
                .held
                .push(json!({ "frame": child, "first": next_index, "next": inner.next_index }));
            next_index = inner.next_index;
            reading.frames.push((origin, inner.page));
            let of_child = self
                .frame_positions(&child, &iframes_in(&inner.lines), limit)
                .await;
            positions.insert(child.clone(), of_child);
            for line in inner.lines.into_iter().rev() {
                let frame = child.clone();
                queue.push_front(Pending {
                    line,
                    frame,
                    depth: depth + 1,
                    origin,
                });
            }
        }
        Ok(reading)
    }

    async fn read_frame(&self, frame: &str, request: &Value) -> Result<FrameReading> {
        let limit = webpilot::settings::timeouts().cdp_send;
        let answer = self.invoke_bridge_in(frame, request, limit).await?;
        serde_json::from_value(Self::parse_bridge_response(answer)?)
            .context("The bridge's reading of the page does not parse")
    }

    /// Read the frame `view` shows, one of those at `positions`, or say why it cannot be.
    async fn read_inside(
        &self,
        positions: &Positions,
        view: &FrameView,
        request: &Value,
    ) -> Result<(String, FrameReading), String> {
        if view.position < 0 {
            return Err("it is inside a web component; enter it with frame".into());
        }
        let child = match positions.get(&view.position) {
            Some(Some(child)) => child.clone(),
            Some(None) if view.loads == Some(Loads::Later) => {
                return Err("it loads once it is scrolled into view".into());
            }
            Some(None) => return Err("it has not loaded yet".into()),
            None => return Err(UNANSWERED.into()),
        };
        match self.read_frame(&child, request).await {
            Ok(reading) if reading.page.page_url.starts_with("chrome-error:") => {
                Err(UNANSWERED.into())
            }
            Ok(reading) => Ok((child, reading)),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Ask each frame that `holder` embeds which of its window's frames it is, for the
    /// positions in `loads`.
    ///
    /// An iframe starts on an empty document and commits its own a moment later, so a
    /// page read as soon as it has loaded can run ahead of it: one that loads now is
    /// waited for, up to `limit`.
    async fn frame_positions(
        &self,
        holder: &str,
        loads: &HashMap<i64, Option<Loads>>,
        limit: Duration,
    ) -> Positions {
        if loads.is_empty() {
            return Positions::new();
        }
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let forest = self.frame_forest().await.unwrap_or_default();
            let asked = forest
                .iter()
                .filter(|f| f.info.parent_frame_id.as_deref() == Some(holder) && !f.held)
                .map(|child| async move {
                    let question = json!({ "type": "framePosition" });
                    let answer = self.invoke_bridge_in(&child.info.frame_id, &question, PROBE);
                    (child, answer.await.ok())
                });
            let mut positions = Positions::new();
            let mut loading = false;
            let answers = futures_util::future::join_all(asked).await;
            for (child, answer) in answers {
                let url = child.info.url.as_str();
                let Some(answer) = answer else {
                    // The document is being replaced, unless it is one that takes no
                    // script, such as an error page.
                    loading |= url.is_empty()
                        || ["http:", "https:", "about:"]
                            .iter()
                            .any(|scheme| url.starts_with(scheme));
                    continue;
                };
                let Some(position) = answer["position"].as_i64() else {
                    continue;
                };
                let Some(when) = loads.get(&position) else {
                    continue;
                };
                let empty = when.is_some() && matches!(url, "" | "about:blank");
                loading |= answer["loading"] == true || (empty && *when == Some(Loads::Now));
                let frame = (!empty).then(|| child.info.frame_id.clone());
                positions.insert(position, frame);
            }
            if !loading || tokio::time::Instant::now() >= deadline {
                return positions;
            }
            tokio::time::sleep(webpilot::settings::timeouts().poll_interval).await;
        }
    }
}
