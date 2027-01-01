// The page WebPilot keeps in headless Chrome to hold the device each browser
// context emulates. Chrome ties an emulation override to the CDP session that set
// it, and a command's session ends with the command; this page's sessions last as
// long as Chrome does. `device.rs` opens it with CDP exposed as `cdp` and calls
// `deviceKeeper`.
globalThis.deviceKeeper = (() => {
  // An iframe whose own script holds it takes the overrides once it is free.
  const FRAMES_MS = 2000;

  let lastId = 0;
  const replies = new Map();
  cdp.onmessage = (text) => {
    const message = JSON.parse(text);
    if (message.id === undefined) return onEvent(message);
    const { method, resolve, reject } = replies.get(message.id);
    replies.delete(message.id);
    if (message.error) reject(new Error(`${method}: ${message.error.message}`));
    else resolve(message.result);
  };

  function call(sessionId, method, params) {
    return new Promise((resolve, reject) => {
      const id = ++lastId;
      replies.set(id, { method, resolve, reject });
      cdp.send(JSON.stringify({ id, sessionId, method, params }));
    });
  }

  // target id → { context, device, session, frames, applied }. `frames` maps the
  // session of each of its cross-site iframes to that iframe's setup.
  const pages = new Map();

  function pageHolding(sessionId) {
    for (const page of pages.values()) {
      if (page.session === sessionId || page.frames.has(sessionId)) return page;
    }
    return null;
  }

  function onEvent({ method, sessionId, params }) {
    if (method === "Target.attachedToTarget") {
      const page = sessionId && pageHolding(sessionId);
      if (page) page.frames.set(params.sessionId, setUpFrame(page, params.sessionId));
    } else if (method === "Target.detachedFromTarget") {
      for (const [target, page] of pages) {
        if (page.session === params.sessionId) pages.delete(target);
        else page.frames.delete(params.sessionId);
      }
    }
  }

  // What a script reads the device from, Chrome overrides only in the documents of
  // the session that asked, and a cross-site iframe has a session of its own. A page
  // picks its layout in its first script, so Chrome keeps each iframe from starting
  // until it has the overrides, nested ones through the frame that holds them.
  const AUTO_ATTACH = {
    autoAttach: true,
    waitForDebuggerOnStart: true,
    flatten: true,
    filter: [{ type: "iframe" }],
  };

  async function setUpFrame(page, session) {
    try {
      await send(session, page.device.frame);
      await call(session, "Target.setAutoAttach", AUTO_ATTACH);
    } catch {
      // The iframe is gone.
    } finally {
      call(session, "Runtime.runIfWaitingForDebugger").catch(() => {});
    }
  }

  async function send(session, overrides) {
    for (const [method, params] of overrides) await call(session, method, params);
  }

  async function apply(target, page) {
    try {
      if (!page.session) {
        const attached = await call(undefined, "Target.attachToTarget", { targetId: target, flatten: true });
        page.session = attached.sessionId;
        await send(page.session, page.device.page);
        await call(page.session, "Target.setAutoAttach", AUTO_ATTACH);
      } else {
        await send(page.session, page.device.page);
        for (const session of page.frames.keys()) page.frames.set(session, setUpFrame(page, session));
      }
    } catch (error) {
      // The overrides are no transaction: the detach takes back those that landed.
      detach(target, page);
      throw error;
    }
    await Promise.race([
      Promise.all(page.frames.values()),
      new Promise((resolve) => setTimeout(resolve, FRAMES_MS)),
    ]);
  }

  function detach(target, page) {
    pages.delete(target);
    return page.session && call(undefined, "Target.detachFromTarget", { sessionId: page.session }).catch(() => {});
  }

  return {
    // Emulate `device` in `target` and in every page already held for `context`.
    // Whether `target` was without it.
    async emulate(context, target, device) {
      const wanted = JSON.stringify(device);
      if (!pages.has(target)) pages.set(target, { context, frames: new Map(), applied: Promise.resolve() });
      const changed = [];
      for (const [id, page] of pages) {
        if (page.context !== context || JSON.stringify(page.device) === wanted) continue;
        page.device = device;
        page.applied = page.applied.catch(() => {}).then(() => apply(id, page));
        page.applied.catch(() => {});
        changed.push(id);
      }
      await pages.get(target).applied;
      return changed.includes(target);
    },

    // End the emulation in every page held for `context`.
    async release(context) {
      const held = [...pages].filter(([, page]) => page.context === context);
      await Promise.all(held.map(([target, page]) => detach(target, page)));
    },

    // The PNG of `target` in base64, or null when no device is held there. Chrome
    // composes a screenshot from the overrides of the session that asks, and drops
    // every other session's once it is taken.
    async screenshot(target, params) {
      const page = pages.get(target);
      if (!page) return null;
      await page.applied;
      return (await call(page.session, "Page.captureScreenshot", params)).data;
    },
  };
})();
