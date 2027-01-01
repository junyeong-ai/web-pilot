//! The device a browser context emulates.
//!
//! It is one record per context, and every page a command binds in that context
//! shows it. Chrome ends an emulation with the CDP session that set it, so a
//! command that set it itself would hand the page back its real viewport and user
//! agent on exit: the page would lay out again between every two commands, and
//! send its own requests in between under its real identity. What holds it is a
//! page inside Chrome instead (`device_keeper.js`), which lives as long as the
//! pages it holds the device for.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use webpilot::types::PolicyKey;
use webpilot::{WebPilotError, dirs};

use super::{LocalTransport, PROBE, evaluate};
use crate::cdp::{CdpClient, CdpSession, ShotArea};
use crate::session;

const KEEPER_JS: &str = include_str!("device_keeper.js");

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Device {
    pub width: u32,
    pub height: u32,
    pub mobile: bool,
    pub scale: f64,
    pub user_agent: Option<String>,
}

impl Device {
    /// The CDP overrides that make a page this device. Every one is set whatever
    /// the device leaves out, so a device never keeps part of the one before it:
    /// an empty user agent is Chrome's own.
    fn overrides(&self) -> Value {
        let metrics = json!(["Emulation.setDeviceMetricsOverride", {
            "width": self.width,
            "height": self.height,
            "deviceScaleFactor": self.scale,
            "mobile": self.mobile,
        }]);
        // `mobile` above leaves `navigator.maxTouchPoints` at 0, which a page's
        // touch detection reads as a desktop.
        let touch = json!(["Emulation.setTouchEmulationEnabled", {
            "enabled": self.mobile,
            "maxTouchPoints": 5,
        }]);
        let user_agent = json!(["Emulation.setUserAgentOverride", {
            "userAgent": self.user_agent.as_deref().unwrap_or(""),
        }]);
        json!({
            "page": [metrics, touch, user_agent],
            "frame": [touch, user_agent],
        })
    }
}

impl LocalTransport {
    /// Make `device` this context's device and show it on the bound page.
    pub(crate) async fn set_device(&self, device: &Device) -> Result<()> {
        if self.page_held {
            return Err(WebPilotError::TabUnresponsive {
                tab_id: self.target_id.clone(),
            }
            .into());
        }
        self.emulate(device).await?;
        write_device(self.persisted_context_key(), device)?;
        Ok(())
    }

    /// Return this context to no device.
    pub(crate) async fn reset_device(&self) -> Result<()> {
        // The record first: a page still emulated is put right by running this
        // again, while a record left behind would bring the device back.
        clear_device(self.persisted_context_key()).context("cannot remove the device record")?;
        if let Some(keeper) = Keeper::find(&self.browser).await {
            keeper.release(self.context_key()).await?;
            self.next_frame().await;
        }
        Ok(())
    }

    /// Show this context's device on the bound page. It runs per command, since
    /// another process can have set the device, and the page can be one no command
    /// was bound to before.
    ///
    /// Failing must not be silent, since the page then sees the real user agent and
    /// viewport, and must not fail the command, which would block the `device
    /// reset` that recovers.
    ///
    /// A `device` deny stops a page from taking the device, not the emulation
    /// already on one: refusing to establish an identity is the gate's job, while
    /// clearing one would be an effect of its own.
    pub(super) async fn ensure_device(&self) {
        if crate::policy::denies(PolicyKey::Device) {
            return;
        }
        let Some(device) = read_device(self.persisted_context_key()) else {
            return;
        };
        if let Err(e) = self.emulate(&device).await {
            tracing::warn!(
                "device emulation could not be applied: {e} — the page sees the REAL \
                 user agent/viewport; run `webpilot device set …` again or `webpilot \
                 device reset` to clear it"
            );
        }
    }

    async fn emulate(&self, device: &Device) -> Result<()> {
        let keeper = Keeper::find_or_open(&self.browser).await?;
        if keeper
            .emulate(self.context_key(), &self.target_id, device)
            .await?
        {
            self.next_frame().await;
        }
        Ok(())
    }

    /// Wait for the bound page to run its `resize` handlers, which a page does when
    /// it draws its next frame.
    async fn next_frame(&self) {
        if !self.page_held {
            let drawn = "new Promise((drawn) => requestAnimationFrame(drawn))";
            let _ = evaluate(&self.page, drawn, None, true, PROBE).await;
        }
    }

    /// A PNG of the bound page, in base64, as its device shows it.
    pub(crate) async fn screenshot(&self, area: &ShotArea) -> Result<String> {
        if let Some(keeper) = Keeper::find(&self.browser).await
            && let Some(png) = keeper.screenshot(&self.target_id, area).await?
        {
            return Ok(png);
        }
        self.page.screenshot(area).await
    }

    fn context_key(&self) -> &str {
        self.persisted_context_key().unwrap_or("default")
    }
}

/// A session on the page that holds the devices.
struct Keeper(CdpSession);

/// Where the page that holds the devices is. The version keeps a Chrome that
/// outlived an update from running the script of the version before it.
#[derive(Serialize, Deserialize)]
struct KeeperRecord {
    version: String,
    target_id: String,
    browser_context_id: String,
}

impl Keeper {
    /// The page this Chrome already has for it, if any.
    async fn find(browser: &Arc<CdpClient>) -> Option<Self> {
        let record = KeeperRecord::read()?;
        if record.version != env!("CARGO_PKG_VERSION") {
            return None;
        }
        let keeper = Self(browser.attach(&record.target_id).await.ok()?);
        // Chrome can have discarded the document to save memory.
        let ready = keeper.call("typeof deviceKeeper".into()).await.ok()?;
        (ready == "object").then_some(keeper)
    }

    async fn find_or_open(browser: &Arc<CdpClient>) -> Result<Self> {
        if let Some(keeper) = Self::find(browser).await {
            return Ok(keeper);
        }
        // Two pages would put a device each on the same page.
        let _lock = session::launch_lock_guard()?;
        if let Some(keeper) = Self::find(browser).await {
            return Ok(keeper);
        }
        if let Some(unusable) = KeeperRecord::read() {
            let _ = browser
                .dispose_browser_context(&unusable.browser_context_id)
                .await;
        }
        // A context of its own keeps it out of every agent's tabs.
        let browser_context_id = browser.create_browser_context().await?;
        let opened = Self::open(browser, &browser_context_id).await;
        if opened.is_err() {
            let _ = browser.dispose_browser_context(&browser_context_id).await;
        }
        opened
    }

    async fn open(browser: &Arc<CdpClient>, browser_context_id: &str) -> Result<Self> {
        let target_id = browser
            .create_target("about:blank", Some(browser_context_id))
            .await?;
        browser
            .send(
                "Target.exposeDevToolsProtocol",
                Some(json!({ "targetId": target_id, "bindingName": "cdp" })),
            )
            .await?;
        let keeper = Self(browser.attach(&target_id).await?);
        keeper.call(format!("{KEEPER_JS}\nnull")).await?;
        KeeperRecord {
            version: env!("CARGO_PKG_VERSION").into(),
            target_id,
            browser_context_id: browser_context_id.into(),
        }
        .write()?;
        Ok(keeper)
    }

    async fn emulate(&self, context: &str, target_id: &str, device: &Device) -> Result<bool> {
        let args = json!([context, target_id, device.overrides()]);
        let changed = self
            .call(format!("deviceKeeper.emulate(...{args})"))
            .await?;
        Ok(changed == true)
    }

    async fn release(&self, context: &str) -> Result<()> {
        self.call(format!("deviceKeeper.release({})", json!(context)))
            .await?;
        Ok(())
    }

    async fn screenshot(&self, target_id: &str, area: &ShotArea) -> Result<Option<String>> {
        let args = json!([target_id, area.capture_params()]);
        let png = self
            .call(format!("deviceKeeper.screenshot(...{args})"))
            .await?;
        Ok(png.as_str().map(str::to_owned))
    }

    async fn call(&self, expression: String) -> Result<Value> {
        let limit = webpilot::settings::timeouts().cdp_send;
        let returned = evaluate(&self.0, &expression, None, true, limit).await?;
        Ok(returned.get("value").cloned().unwrap_or(Value::Null))
    }
}

impl KeeperRecord {
    fn file() -> PathBuf {
        dirs::runtime_dir().join("device_keeper.json")
    }

    fn read() -> Option<Self> {
        let raw = std::fs::read_to_string(Self::file()).ok()?;
        serde_json::from_str(&raw).ok()
    }

    fn write(&self) -> std::io::Result<()> {
        let record = serde_json::to_string(self).expect("keeper record serializes");
        dirs::atomic_write(&Self::file(), record.as_bytes())
    }
}

fn device_file(browser_context_id: Option<&str>) -> PathBuf {
    let key = browser_context_id.unwrap_or("default");
    dirs::runtime_dir().join(format!("device_{key}.json"))
}

fn read_device(browser_context_id: Option<&str>) -> Option<Device> {
    let raw = std::fs::read_to_string(device_file(browser_context_id)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_device(browser_context_id: Option<&str>, device: &Device) -> std::io::Result<()> {
    let record = serde_json::to_string(device).expect("device serializes");
    dirs::atomic_write(&device_file(browser_context_id), record.as_bytes())
}

/// An absent record is success; any other failure would bring the device back.
pub(super) fn clear_device(browser_context_id: Option<&str>) -> std::io::Result<()> {
    match std::fs::remove_file(device_file(browser_context_id)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}
