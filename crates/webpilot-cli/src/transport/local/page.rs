//! Reading the page for an agent: the frame commands act in and the iframes it
//! shows, as one page under one snapshot.
//!
//! Every frame is read by its own bridge, which alone sees its document. The bridge
//! around it says where the `<iframe>` stands, which part of it shows, and which of
//! the window's frames it holds; the numbers go on from one frame to the next. The
//! bridge the reading started from keeps which frame holds which numbers, so an
//! action finds its frame for as long as that document lives.

use std::collections::{HashMap, VecDeque};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use webpilot::snapshot::{
    Bounds, DomSnapshot, Iframe, InteractiveElement, LinePart, OutsideView, PageLine, PageText,
    ScrollInfo,
};

use webpilot::wait::WaitCondition;

use super::frames::HostedFrame;
use super::{LocalTransport, PROBE};

/// What to read, as the bridge's `readPage` takes it.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct PageRead {
    pub(super) full_page: bool,
    pub(super) bounds: bool,
    pub(super) occlusion: bool,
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
    x: f64,
    y: f64,
    scale_x: f64,
    scale_y: f64,
    /// The part of it in view, in its own viewport; null when everything is read.
    #[serde(default)]
    area: Value,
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

/// The frames of one document by their position in its window.
type Positions = HashMap<i64, String>;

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
        let mut positions = HashMap::new();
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
                .read_inside(&frame, &view, &inner_request, &mut positions)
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

    /// Read the frame `view` shows, one of `frame`'s, or say why it cannot be.
    async fn read_inside(
        &self,
        frame: &str,
        view: &FrameView,
        request: &Value,
        positions: &mut HashMap<String, Positions>,
    ) -> Result<(String, FrameReading), String> {
        if view.position < 0 {
            return Err("it is inside a web component; enter it with frame".into());
        }
        if !positions.contains_key(frame) {
            positions.insert(frame.to_owned(), self.frame_positions(frame, view).await);
        }
        let child = match positions[frame].get(&view.position) {
            Some(child) => child.clone(),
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

    /// Ask each frame that `holder` embeds which of its window's frames it is.
    ///
    /// An iframe starts on an empty document and commits its own a moment later, so a
    /// page read as soon as it has loaded can run ahead of it: while one that `view`'s
    /// document names a URL for has not loaded, it is waited for, up to `PROBE`.
    async fn frame_positions(&self, holder: &str, view: &FrameView) -> Positions {
        let deadline = tokio::time::Instant::now() + PROBE;
        loop {
            let forest = self.frame_forest().await.unwrap_or_default();
            let children: Vec<&HostedFrame> = forest
                .iter()
                .filter(|f| f.info.parent_frame_id.as_deref() == Some(holder))
                .collect();
            // One that gives no answer is held by a script, or has no bridge: an error
            // page has none.
            let asked = children
                .iter()
                .filter(|child| !child.held)
                .map(|child| async {
                    let id = &child.info.frame_id;
                    let question = json!({ "type": "framePosition" });
                    let answer = self.invoke_bridge_in(id, &question, PROBE).await.ok()?;
                    let empty = matches!(child.info.url.as_str(), "" | "about:blank");
                    let loading = answer["loading"] == true || (empty && !view.url.is_empty());
                    Some((answer["position"].as_i64()?, id.clone(), loading))
                });
            let answers = futures_util::future::join_all(asked).await;
            let answers: Vec<_> = answers.into_iter().flatten().collect();
            let loading = answers.iter().any(|(_, _, loading)| *loading);
            if !loading || tokio::time::Instant::now() >= deadline {
                return answers.into_iter().map(|(at, id, _)| (at, id)).collect();
            }
            tokio::time::sleep(webpilot::settings::timeouts().poll_interval).await;
        }
    }
}
