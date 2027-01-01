//! Per-user CDP browser context entries — file-backed state for
//! multi-agent isolation. Used by `LocalTransport::open` (to resolve a
//! context to a page target) and by the `context list/close` CLI command.

use crate::cdp::CdpClient;
use anyhow::{Context, Result};
use webpilot::dirs;

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ContextEntry {
    pub name: String,
    pub cwd: String,
    pub browser_context_id: String,
    pub target_id: String,
    pub chrome_pid: i32,
    pub created_at: u64,
    pub last_used: u64,
}

pub(crate) const MAX_CONTEXTS: usize = 16;

pub(crate) fn context_hash(name: &str) -> String {
    use std::hash::{Hash, Hasher};
    let user = std::env::var("USER").unwrap_or_else(|_| "default".into());
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    format!("{user}:{name}").hash(&mut hasher);
    format!("{:012x}", hasher.finish())
}

const CONTEXT_FILE_PREFIX: &str = "ctx-";
const CONTEXT_FILE_SUFFIX: &str = ".json";

pub(crate) fn context_file_path(name: &str) -> std::path::PathBuf {
    dirs::contexts_dir().join(format!(
        "{CONTEXT_FILE_PREFIX}{}{CONTEXT_FILE_SUFFIX}",
        context_hash(name)
    ))
}

/// Whether a filename in the contexts dir is a context record. The one predicate
/// every sweep over that directory shares, so the read side can never drift from
/// the `context_file_path` write side.
pub(crate) fn is_context_file(name: &str) -> bool {
    name.starts_with(CONTEXT_FILE_PREFIX) && name.ends_with(CONTEXT_FILE_SUFFIX)
}

/// Serialize every change to the store across processes: resolving a name, which
/// creates its context, and disposing one. Two agents racing on one name would
/// otherwise each create a CDP browser context and record only the last, and two
/// creating different names would both pass the `MAX_CONTEXTS` check.
pub(crate) fn lock_store() -> Result<std::fs::File> {
    let guard = crate::lockfile::flock_exclusive(&dirs::contexts_dir().join("store.lock"), false)
        .context("lock context store")?;
    Ok(guard.expect("a blocking flock returns Some"))
}

/// The liveness-lock file of the context recorded at `record`.
fn live_path(record: &std::path::Path) -> std::path::PathBuf {
    record.with_extension("live")
}

/// Shared liveness lock on a context, held by a live transport for its entire
/// lifetime. Shared, so any number of transports can hold it at once without
/// blocking one another (it is *not* a mutex on the context); it exists purely
/// so that [`try_lock_live`] fails while any transport is alive. Taken under the
/// store lock, as the file is deleted under it: a lock on a deleted file would
/// protect nothing.
fn lock_context_live(record: &std::path::Path) -> Result<std::fs::File> {
    let guard = crate::lockfile::flock_shared(&live_path(record), false)
        .with_context(|| format!("liveness-lock {}", record.display()))?;
    Ok(guard.expect("a blocking flock returns Some"))
}

/// Non-blocking exclusive probe of the liveness lock. `Some` = no live transport
/// holds the context, so it is idle and can be disposed. `None` = at least one
/// transport is alive.
pub(crate) fn try_lock_live(record: &std::path::Path) -> Option<std::fs::File> {
    // `Err` (a real open/lock failure) and `Ok(None)` (held) both mean "don't
    // touch it" for a best-effort probe, so flatten them together.
    crate::lockfile::flock_exclusive(&live_path(record), true)
        .ok()
        .flatten()
}

/// Delete what the store holds of a context that is gone from Chrome. The caller
/// holds the store lock.
pub(crate) fn forget_context(record: &std::path::Path, browser_context_id: &str) {
    super::local::clear_context_state(browser_context_id);
    let _ = std::fs::remove_file(record);
    let _ = std::fs::remove_file(live_path(record));
}

/// Delete the files of contexts that have no record: a resolve that failed before
/// it wrote one leaves its liveness lock. The caller holds the store lock.
fn sweep_unrecorded() {
    let Ok(entries) = std::fs::read_dir(dirs::contexts_dir()) else {
        return;
    };
    for path in entries.filter_map(|e| e.ok()).map(|e| e.path()) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let record = path.with_extension("json");
        if !name.starts_with(CONTEXT_FILE_PREFIX) || record.exists() {
            continue;
        }
        if let Ok(Some(_held)) = crate::lockfile::flock_exclusive(&path, true) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Delete every context file, Chrome and all its contexts being gone.
pub(crate) fn clear_store() -> Result<()> {
    let _store = lock_store()?;
    for entry in std::fs::read_dir(dirs::contexts_dir())?.filter_map(|e| e.ok()) {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(CONTEXT_FILE_PREFIX)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Resolve a named context to a page target id. Creates the context + page
/// if missing; revives the page if it was closed; surfaces a structured
/// error if the cap is reached.
pub(crate) async fn resolve_context_target(
    browser: &CdpClient,
    name: &str,
) -> Result<(String, String, std::fs::File)> {
    // Held for this resolution only. The caller keeps the liveness lock instead,
    // for as long as its transport lives.
    let _store = lock_store()?;
    let file_path = context_file_path(name);
    let live_lock = lock_context_live(&file_path)?;

    let now = now_secs();
    let chrome_pid = crate::session::read_pid();

    if let Ok(data) = std::fs::read_to_string(&file_path)
        && let Ok(mut entry) = serde_json::from_str::<ContextEntry>(&data)
    {
        if entry.chrome_pid != chrome_pid {
            // The record alone: the liveness lock just taken is the new context's.
            super::local::clear_context_state(&entry.browser_context_id);
            let _ = std::fs::remove_file(&file_path);
        } else {
            let live = browser.get_browser_contexts().await?;
            if live.contains(&entry.browser_context_id) {
                let targets = browser.get_targets().await?;
                let has_target = targets.iter().any(|t| {
                    t.get("targetId").and_then(|v| v.as_str()) == Some(&entry.target_id)
                        && t.get("type").and_then(|v| v.as_str()) == Some("page")
                });
                let (tid, created) = if has_target {
                    (entry.target_id.clone(), false)
                } else {
                    let tid = browser
                        .create_target("about:blank", Some(&entry.browser_context_id))
                        .await?;
                    (tid, true)
                };
                entry.target_id = tid.clone();
                entry.last_used = now;
                // The entry is the cross-process reuse record: a failed write would
                // leave the next process reading a stale target id and creating yet
                // another target — an accumulating orphan. Surface the failure, and
                // if this resolve just created the target, close it so the command
                // fails atomically with nothing leaked.
                if let Err(e) =
                    dirs::atomic_write(&file_path, serde_json::to_string(&entry)?.as_bytes())
                {
                    if created {
                        let _ = browser
                            .close_target(&tid, webpilot::settings::timeouts().cdp_send)
                            .await;
                    }
                    return Err(e.into());
                }
                return Ok((tid, entry.browser_context_id, live_lock));
            } else {
                super::local::clear_context_state(&entry.browser_context_id);
                let _ = std::fs::remove_file(&file_path);
            }
        }
    }

    gc_expired_contexts(browser, chrome_pid).await;

    let count = std::fs::read_dir(dirs::contexts_dir())
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| is_context_file(&e.file_name().to_string_lossy()))
                .count()
        })
        .unwrap_or(0);
    if count >= MAX_CONTEXTS {
        return Err(webpilot::WebPilotError::Session {
            detail: format!(
                "maximum {MAX_CONTEXTS} contexts active. Close unused: webpilot context close NAME"
            ),
        }
        .into());
    }

    let ctx_id = browser.create_browser_context().await?;
    // Once the CDP browser context exists, ANY later failure (creating its
    // page, or persisting the metadata that records it) must dispose it —
    // otherwise it leaks in Chrome with no record left to reach or close it
    // through. Build the rest under a guard that tears the context down on the
    // error path, and forgets it on success.
    let built: Result<String> = async {
        let tid = browser.create_target("about:blank", Some(&ctx_id)).await?;
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let entry = ContextEntry {
            name: name.to_string(),
            cwd,
            browser_context_id: ctx_id.clone(),
            target_id: tid.clone(),
            chrome_pid,
            created_at: now,
            last_used: now,
        };
        // Atomic: a crash mid-write must not leave a torn entry that the next
        // resolve can't parse — that would orphan the live context just created.
        dirs::atomic_write(&file_path, serde_json::to_string(&entry)?.as_bytes())?;
        Ok(tid)
    }
    .await;

    if built.is_err() {
        let _ = browser.dispose_browser_context(&ctx_id).await;
    }
    let tid = built?;
    Ok((tid, ctx_id, live_lock))
}

/// Dispose the contexts nobody has used for the configured time. The caller holds
/// the store lock.
async fn gc_expired_contexts(browser: &CdpClient, current_pid: i32) {
    let ttl = webpilot::settings::get().context.ttl.as_secs();
    let now = now_secs();
    let Ok(entries) = std::fs::read_dir(dirs::contexts_dir()) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let fname = entry.file_name().to_string_lossy().to_string();
        if !is_context_file(&fname) {
            continue;
        }
        let Ok(data) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(ctx) = serde_json::from_str::<ContextEntry>(&data) else {
            let _ = std::fs::remove_file(entry.path());
            continue;
        };
        if ctx.chrome_pid != current_pid {
            forget_context(&entry.path(), &ctx.browser_context_id);
            continue;
        }
        if now.saturating_sub(ctx.last_used) > ttl {
            // Never dispose a context that is actively in use. `last_used` only
            // bounds *idle* time and is refreshed only at the resolve, so a
            // long-lived transport (an MCP server reusing one transport past the
            // TTL) would otherwise look abandoned. Every live transport holds the
            // context's *shared* liveness lock for its whole lifetime, so this
            // non-blocking *exclusive* probe succeeds only when none is alive: if
            // it fails, the context is live — skip it.
            let Some(_held) = try_lock_live(&entry.path()) else {
                continue;
            };
            // Deleting the metadata is only safe once the CDP context is
            // actually gone — otherwise a live context would be orphaned in
            // Chrome with no record left to close it through.
            let disposed = browser
                .dispose_browser_context(&ctx.browser_context_id)
                .await;
            // Delete the record only when disposal is CONFIRMED: the call
            // succeeded, or a re-list positively shows the context absent. A
            // failed `get_browser_contexts` (the CDP socket wedged or dropped
            // mid-sweep — e.g. a Chrome crash-restart between the two calls) is
            // NOT proof it's gone; treating that error as "gone" would delete the
            // only record that can close it, orphaning a possibly-live context
            // that then leaks until Chrome quits. On an unknown result, keep the
            // record and let the next sweep retry.
            let gone = disposed.is_ok()
                || matches!(
                    browser.get_browser_contexts().await,
                    Ok(live) if !live.contains(&ctx.browser_context_id)
                );
            if gone {
                forget_context(&entry.path(), &ctx.browser_context_id);
            }
        }
    }
    sweep_unrecorded();
}
