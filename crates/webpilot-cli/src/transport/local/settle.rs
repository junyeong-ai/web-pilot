//! When a page that was loaded or acted on has shown what it was going to.
//!
//! A page that renders in the browser is still empty when it has loaded: of 29 sites
//! measured, 10 showed less than half of their text then, and most of these none. So a
//! command that reads the page after changing it follows what the page asks the
//! network for, and reads once its text has stayed the same for long enough beside what
//! is still under way.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use super::{LocalTransport, PROBE};
use crate::cdp::{CdpSession, SessionEvents};

/// How long the text has to stay the same when the page waits for nothing.
const STILL: Duration = Duration::from_millis(300);
/// The same while only another site has yet to answer, such as one that counts visits.
const STILL_BESIDE_OTHERS: Duration = Duration::from_millis(500);
/// The same while content is under way: a request held open, as for live updates, never
/// ends. Also how long a page that shows nothing may take to begin.
const STILL_BESIDE_CONTENT: Duration = Duration::from_secs(2);

const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// What the page has asked for since it is followed, and has not got.
#[derive(Default)]
struct UnderWay {
    /// What the page is made of: scripts, and data from its own site.
    content: HashSet<String>,
    /// Data from other sites.
    others: HashSet<String>,
    /// The page was loading before it was followed, as in a tab that a click opened, so
    /// it may wait for content that is not in `content`.
    late: bool,
    content_ended: Option<Instant>,
}

impl UnderWay {
    /// Take in one event of the `Network` domain. An image, a stream or a socket brings
    /// no text, or never ends.
    fn follow(&mut self, event: &Value) {
        let Some(id) = event.pointer("/params/requestId").and_then(Value::as_str) else {
            return;
        };
        match event["method"].as_str() {
            Some("Network.requestWillBeSent") => {
                let request = &event["params"]["request"];
                let side = match event["params"]["type"].as_str() {
                    Some("Script") => &mut self.content,
                    Some("XHR" | "Fetch") if request["isSameSite"] == true => &mut self.content,
                    Some("XHR" | "Fetch") => &mut self.others,
                    _ => return,
                };
                let url = request["url"].as_str();
                if url.is_some_and(|url| url.starts_with("http")) {
                    side.insert(id.to_owned());
                }
            }
            Some("Network.loadingFinished" | "Network.loadingFailed") => {
                self.others.remove(id);
                if self.content.remove(id) {
                    self.content_ended = Some(Instant::now());
                }
            }
            _ => {}
        }
    }

    /// Whether a page whose text has been `still` for so long has settled. `blank` says
    /// that it shows nothing at all.
    fn settled(&self, still: Duration, blank: bool) -> bool {
        let needed = match (self.content.is_empty(), self.others.is_empty()) {
            (true, true) if blank => STILL_BESIDE_CONTENT,
            _ if blank => return false,
            (false, _) => STILL_BESIDE_CONTENT,
            _ if self.late => STILL_BESIDE_CONTENT,
            (true, false) => STILL_BESIDE_OTHERS,
            (true, true) => STILL,
        };
        // What came is shown a moment after it.
        let shown = self
            .content_ended
            .is_none_or(|ended| ended.elapsed() >= STILL);
        still >= needed && shown
    }
}

/// The page's requests, followed in the background until this is dropped.
pub(super) struct Requests {
    under_way: Arc<Mutex<UnderWay>>,
    follower: tokio::task::JoinHandle<()>,
}

impl Drop for Requests {
    fn drop(&mut self) {
        self.follower.abort();
    }
}

impl Requests {
    async fn follow(page: &CdpSession, late: bool) -> Result<Self> {
        let under_way = Arc::new(Mutex::new(UnderWay {
            late,
            ..UnderWay::default()
        }));
        let follower = tokio::spawn(follow(page.subscribe_reports(), under_way.clone()));
        let requests = Self {
            under_way,
            follower,
        };
        // Chrome need not keep the answers, which nobody asks it for.
        let keep_nothing = json!({ "maxTotalBufferSize": 0, "maxResourceBufferSize": 0 });
        page.send("Network.enable", Some(keep_nothing)).await?;
        Ok(requests)
    }
}

async fn follow(mut events: SessionEvents, under_way: Arc<Mutex<UnderWay>>) {
    loop {
        let event = events.recv().await;
        let mut under_way = under_way.lock().unwrap_or_else(PoisonError::into_inner);
        match event {
            Ok(event) => under_way.follow(&event),
            // An end that was missed would hold the page for as long as it may take.
            Err(RecvError::Lagged(_)) => {
                *under_way = UnderWay {
                    late: true,
                    ..UnderWay::default()
                }
            }
            Err(RecvError::Closed) => return,
        }
    }
}

impl LocalTransport {
    /// Follow the requests of the bound page from here on, until the end of the command;
    /// `late` when the page was loading before.
    pub(super) async fn follow_requests(&mut self, late: bool) {
        self.requests = Requests::follow(&self.page, late).await.ok();
    }

    /// Wait until the page has settled, for as long as the `settle` setting allows.
    /// Returns whether it was still loading then.
    pub(super) async fn settle(&self) -> bool {
        let limit = webpilot::settings::timeouts().settle;
        let Some(requests) = &self.requests else {
            return false;
        };
        let began = Instant::now();
        loop {
            let asked = Instant::now();
            // No answer comes while a document gives way to the next one.
            if let Ok(text) = self
                .invoke_bridge_with_timeout(&json!({ "type": "textStill" }), PROBE)
                .await
            {
                let still = Duration::from_millis(text["for_ms"].as_u64().unwrap_or(0));
                let blank = text["blank"] == true;
                let under_way = requests
                    .under_way
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if under_way.settled(still, blank) {
                    return false;
                }
            }
            if began.elapsed() >= limit {
                return true;
            }
            // A look that takes long is taken less often.
            let pause = (asked.elapsed() * 4).clamp(LOOK_AGAIN, LOOK_AGAIN * 5);
            tokio::time::sleep(pause.min(limit.saturating_sub(began.elapsed()))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_settles_by_what_is_under_way() {
        let sent = |id: &str, same_site: bool, kind: &str| {
            json!({ "method": "Network.requestWillBeSent", "params": {
                "requestId": id, "type": kind,
                "request": { "url": "https://shop.test/", "isSameSite": same_site },
            }})
        };
        let ms = Duration::from_millis;
        let mut page = UnderWay::default();
        assert!(page.settled(ms(300), false) && !page.settled(ms(200), false));
        assert!(!page.settled(ms(1900), true) && page.settled(ms(2000), true));

        page.late = true;
        assert!(!page.settled(ms(1900), false) && page.settled(ms(2000), false));
        page.late = false;

        page.follow(&sent("image", true, "Image"));
        page.follow(&sent("visits", false, "Fetch"));
        assert!(!page.settled(ms(400), false) && page.settled(ms(500), false));
        assert!(!page.settled(ms(9000), true));

        for (id, same_site, kind) in [("data", true, "XHR"), ("app", false, "Script")] {
            page.follow(&sent(id, same_site, kind));
            assert!(!page.settled(ms(1900), false) && page.settled(ms(2000), false));
            let end = json!({ "method": "Network.loadingFinished", "params": { "requestId": id } });
            page.follow(&end);
            assert!(!page.settled(ms(9000), false), "what came is not shown yet");
            page.content_ended = None;
        }
    }
}
