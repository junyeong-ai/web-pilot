//! The emulated device in the page's cross-site iframes.
//!
//! What a script reads the device from, Chrome overrides only in the documents of
//! the session that asked, and a cross-site iframe has a session of its own. A
//! page picks its layout in its first script, so the overrides have to precede it:
//! while a device is set, the page's session auto-attaches its cross-site iframes,
//! nested ones through the frame that holds them, and Chrome keeps each from
//! starting until it has them. They last as long as these sessions, which serve no
//! command: those go through the sessions `frames` attaches.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};
use tokio::sync::broadcast::{
    Receiver,
    error::{RecvError, TryRecvError},
};
use tokio::task::{JoinHandle, JoinSet};

use super::{DeviceState, PROBE};
use crate::cdp::{CdpClient, CdpSession};

/// One device's emulation in the page's cross-site iframes, until dropped.
pub(super) struct DeviceFrames {
    task: JoinHandle<()>,
}

impl Drop for DeviceFrames {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl DeviceFrames {
    /// Emulate `device` in the cross-site iframes `page` has, waiting for each up
    /// to `PROBE`, and in every one it gets from here on.
    pub(super) async fn attach(
        browser: &Arc<CdpClient>,
        page: &CdpSession,
        device: &DeviceState,
    ) -> Result<Self> {
        let mut emulator = Emulator {
            browser: browser.clone(),
            events: browser.subscribe_events(),
            page: page.id().to_owned(),
            hosts: HashSet::new(),
            device: device.clone(),
            setups: JoinSet::new(),
        };
        emulator.restart().await?;
        // An iframe held by its own script takes them once it is free.
        let settled = tokio::time::timeout(PROBE, emulator.settle()).await;
        Ok(Self {
            task: tokio::spawn(emulator.run(settled.unwrap_or(Ok(())))),
        })
    }

    /// End the emulation, in the iframes `page` has too.
    pub(super) async fn detach(self, page: &CdpSession) -> Result<()> {
        page.send("Target.setAutoAttach", Some(auto_attach(false)))
            .await?;
        Ok(())
    }
}

/// `Target.setAutoAttach` parameters. Chrome takes a filter only to attach.
fn auto_attach(on: bool) -> Value {
    let filter = if on {
        json!([{ "type": "iframe" }])
    } else {
        json!([])
    };
    json!({
        "autoAttach": on,
        "waitForDebuggerOnStart": on,
        "flatten": true,
        "filter": filter,
    })
}

/// An announcement dropped from the event buffer: its iframe waits to start until
/// the emulator attaches from scratch.
struct Missed;

struct Emulator {
    browser: Arc<CdpClient>,
    /// Every session's events: each host announces the iframes below it.
    events: Receiver<Value>,
    /// The page's session id.
    page: String,
    /// The sessions whose iframes are auto-attached: the page's and the iframes'.
    hosts: HashSet<String>,
    device: DeviceState,
    setups: JoinSet<()>,
}

impl Emulator {
    /// Attach from scratch. Ending the old sessions also starts every iframe still
    /// waiting on one, and attaching announces the page's iframes anew, to a
    /// receiver that holds no backlog for them to overflow.
    async fn restart(&mut self) -> Result<()> {
        self.events = self.browser.subscribe_events();
        self.hosts = HashSet::from([self.page.clone()]);
        for on in [false, true] {
            self.browser
                .send_to(&self.page, "Target.setAutoAttach", Some(auto_attach(on)))
                .await?;
        }
        Ok(())
    }

    /// Return once every iframe announced so far, and any found below it, is done,
    /// or at an announcement that was missed.
    async fn settle(&mut self) -> Result<(), Missed> {
        loop {
            match self.events.try_recv() {
                Ok(event) => self.set_up(&event),
                Err(TryRecvError::Lagged(_)) => return Err(Missed),
                Err(TryRecvError::Empty | TryRecvError::Closed) => {
                    if self.setups.join_next().await.is_none() {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn run(mut self, mut settled: Result<(), Missed>) {
        loop {
            if std::mem::replace(&mut settled, Ok(())).is_err()
                && let Err(e) = self.restart().await
            {
                tracing::warn!("device emulation in cross-site iframes ended: {e}");
                return;
            }
            tokio::select! {
                event = self.events.recv() => match event {
                    Ok(event) => self.set_up(&event),
                    Err(RecvError::Lagged(_)) => settled = Err(Missed),
                    Err(RecvError::Closed) => return,
                },
                Some(_) = self.setups.join_next() => {}
            }
        }
    }

    /// Give the iframe `event` announces the device, then let it start.
    fn set_up(&mut self, event: &Value) {
        let text = |path: &str| event.pointer(path).and_then(Value::as_str);
        if text("/method") != Some("Target.attachedToTarget")
            || !text("/sessionId").is_some_and(|host| self.hosts.contains(host))
        {
            return;
        }
        let Some(session) = text("/params/sessionId").map(str::to_owned) else {
            return;
        };
        self.hosts.insert(session.clone());
        let browser = self.browser.clone();
        let calls = self.device.identity().into_iter().chain([
            ("Target.setAutoAttach", auto_attach(true)),
            ("Runtime.runIfWaitingForDebugger", json!({})),
        ]);
        let calls: Vec<_> = calls.collect();
        self.setups.spawn(async move {
            for (method, params) in calls {
                if let Err(e) = browser.send_to(&session, method, Some(params)).await {
                    tracing::debug!("device emulation in a cross-site iframe: {method}: {e}");
                }
            }
        });
    }
}
