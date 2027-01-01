/**
 * WebPilot content bridge.
 *
 * Sole entry point: `__webpilot_handle(msg)`. Returns either a value or a
 * Promise. Used by the headless-mode CDP injection and the extension content
 * script alike.
 *
 * Error shape: `{ success: false, error: { code, message, ...data } }` where
 * `code` matches the Rust `WebPilotError` discriminator and `...data` are the
 * fields needed to reconstruct the typed Rust variant.
 */

(() => {
  // ── Per-document state ────────────────────────────────────────────────────
  if (!window.__webpilot_state) {
    window.__webpilot_state = {
      snapshot: null,
      snapshotId: null,
      snapshotSemantics: null,
      waits: new Map(),
      scrolled: [],
    };
  }
  const state = window.__webpilot_state;

  // Codepoint-safe truncation: slice on Unicode scalar values, never on a
  // UTF-16 surrogate half. A raw `String.slice` can cut an emoji/astral
  // character in two and emit a lone surrogate, which then fails JSON
  // serialization over CDP / native messaging and sinks the whole capture.
  const clip = (s, n) => {
    if (s == null) return s;
    const cps = Array.from(s);
    return cps.length > n ? cps.slice(0, n).join("") : s;
  };

  // ── Error helpers ─────────────────────────────────────────────────────────
  const err = (code, message, data) => ({
    success: false,
    error: { code, message, ...data },
  });

  const elementNotFound = (requested, available) =>
    err(
      "ElementNotFound",
      available > 0
        ? `Index ${requested} out of range (1-${available})`
        : `Index ${requested} out of range — the page has no interactive elements`,
      { requested, available },
    );

  const selectorNotFound = (selector) =>
    err("SelectorNotFound", `Selector not found: ${selector}`, { selector });

  const staleSnapshot = (index) =>
    err(
      "StaleSnapshot",
      `Element [${index}] belongs to an outdated snapshot: a newer capture, a navigation, or a change to the element invalidated it. Capture the page again and act with the new snapshot ID.`,
      { index },
    );

  // ── Selector for interactive elements ─────────────────────────────────────
  // `[role~="button"]` (the whitespace-token operator), not `[role="button"]`:
  // ARIA `role` is a space-separated token list and the user agent uses the
  // first valid token, so `role="custom button"` IS a button. An exact match
  // dropped those fallback-pattern roles from the semantic pass; `~=` collects
  // any element whose role list CONTAINS the token, the same set `find --role`
  // matches.
  //
  // The role set is the COMPLETE list of standalone, individually-actionable
  // ARIA widget roles — not an arbitrary subset. A declared widget role IS the
  // author's statement "this is an interactive control", so it is collected on
  // the role ALONE (visibility the only gate), exactly like the native tags
  // above; it must NOT also require an onclick/tabindex/cursor:pointer, or a
  // keyboard-driven widget — an `aria-activedescendant` listbox, a menu whose
  // activation is a delegated CONTAINER listener — surfaces its container but
  // none of its items, leaving the agent unable to pick one. Composite container
  // roles (listbox/menu/menubar/tree/grid/tablist/radiogroup/toolbar) are
  // deliberately ABSENT: they group the items, they are not themselves the click
  // target — the marker/cursor passes still catch a container that wires its own
  // affordance. `separator`/`scrollbar` are interactive only when focusable, so
  // they ride the tabindex pass rather than unconditional collection.
  const INTERACTIVE_SELECTOR =
    'a[href], button, input, select, textarea, ' +
    '[role~="button"], [role~="link"], [role~="tab"], [role~="menuitem"], ' +
    '[role~="menuitemcheckbox"], [role~="menuitemradio"], [role~="option"], ' +
    '[role~="treeitem"], [role~="gridcell"], [role~="spinbutton"], ' +
    '[role~="checkbox"], [role~="radio"], [role~="switch"], [role~="combobox"], ' +
    '[role~="searchbox"], [role~="textbox"], [role~="slider"], ' +
    // Any editable host, not just `contenteditable="true"`: a bare
    // `contenteditable` (empty value) and `contenteditable="plaintext-only"` are
    // both editable, so the literal-"true" match dropped real comment boxes and
    // rich-text editors. Exclude only an explicit `false` (case-insensitive).
    '[contenteditable]:not([contenteditable="false" i]), details > summary';

  const STANDARD_TAGS = new Set([
    "a", "button", "input", "select", "textarea", "summary",
  ]);

  // Shadow-DOM traversal is bounded by the number of shadow hosts visited, not
  // an arbitrary nesting depth. A depth cap silently drops controls in
  // component libraries that legitimately nest a dozen-plus shadow roots; a
  // host budget bounds only a pathological tree and records when it clipped.
  const SHADOW_HOST_BUDGET = 5000;

  // Run several selectors over the document AND every open shadow root in a
  // SINGLE host walk, returning one match array per selector (parallel to the
  // input). One traversal and one shared budget for all selectors — running
  // each selector through its own `queryAllDeepMulti` would walk the shadow-host
  // tree once per selector and split the budget unevenly.
  function queryAllDeepMulti(selectors, root, budget) {
    const results = selectors.map(() => []);
    const visit = (r) => {
      selectors.forEach((sel, i) => {
        for (const el of r.querySelectorAll(sel)) results[i].push(el);
      });
      // The same `*` scan that finds shadow hosts also counts this root's
      // elements, so `budget.nodes` ends up the DEEP node total — light DOM plus
      // every open shadow root visited — matching the shadow-piercing element
      // index, with no extra traversal.
      const here = r.querySelectorAll("*");
      budget.nodes = (budget.nodes || 0) + here.length;
      for (const host of here) {
        if (!host.shadowRoot) continue;
        if (budget.hosts <= 0) {
          budget.truncated = true;
          return;
        }
        budget.hosts -= 1;
        visit(host.shadowRoot);
      }
    };
    visit(root);
    return results;
  }

  function collectInteractiveElements() {
    const budget = { hosts: SHADOW_HOST_BUDGET, truncated: false, nodes: 0 };

    // Explicit interaction markers. `tabindex` qualifies only when >= 0: a
    // tabindex of -1 is script-only focus (route announcers, modal roots,
    // headings) and is not a click affordance, so it must not mint a phantom
    // target. The marker and tabindex passes pierce open shadow roots like the
    // semantic pass — a design-system custom element whose clickable part
    // lives in its shadow root and carries `onclick`/`jsaction` rather than a
    // semantic tag would otherwise be invisible to the agent.
    // `[draggable="true"]` is an explicit interaction affordance too — the
    // `drag` action addresses elements by index, so a declared drag source
    // must be capturable. (The attribute selector matches only the explicit
    // attribute, never the implicit `draggable` default of images/links.)
    const markerSel = '[onclick],[data-action],[ng-click],' +
      '[v-on\\:click],[\\@click],[data-click],[jsaction],[draggable="true"]';

    // One shadow-DOM walk gathers all three candidate sets under one budget.
    const [all, markerEls, tabindexEls] = queryAllDeepMulti(
      [INTERACTIVE_SELECTOR, markerSel, "[tabindex]"],
      document,
      budget,
    );
    const seen = new Set(all);
    const add = (el) => {
      all.push(el);
      seen.add(el);
    };

    // Degenerate-size floor for the HEURISTIC passes only (markers and
    // cursor:pointer): 1px telemetry/spacer nodes — jsaction tracking pixels
    // especially — must not mint phantom targets, while real small controls
    // (8px icon buttons) still qualify. The semantic allowlist above has no
    // size gate: a real <button> is interactive regardless of size.
    const isDegenerate = (rect) => rect.width < 5 || rect.height < 5;

    // The heuristic passes do NOT veto an element for carrying an explicit
    // `role`. `seen` already holds everything the semantic pass collected (the
    // interactive ARIA roles in INTERACTIVE_SELECTOR), so the `seen.has(el)`
    // guard in each pass dedupes those. A role the semantic pass did NOT collect
    // does not negate a real affordance the element ALSO carries (`onclick` /
    // `jsaction`, `tabindex >= 0`, or an innermost `cursor:pointer`): a
    // non-allowlisted widget role (`option` / `treeitem` / `gridcell` /
    // `menuitemcheckbox` / `menuitemradio` / `spinbutton` / `row` / `cell`), a
    // structural role on a clickable card, an invalid/misspelled role, and
    // `role="none"` / `"presentation"` are all real targets when they carry an
    // affordance. A role-based veto here dropped exactly those — a custom
    // listbox / combobox / menu / tree / grid surfaced its container but none of
    // its `role="option"` / `role="treeitem"` items, the element with the
    // STRONGER interactive signal (a role + a marker) vanishing while a bare
    // `<div onclick>` was kept. The affordance is the signal; the role attribute
    // never overrides it. Dedup against the semantic pass is `seen.has(el)`
    // alone, and the cursor:pointer pass keeps its own containment-redundancy
    // guard so a role-bearing wrapper still can't phantom over its real control.

    const markers = new Set(markerEls);
    for (const el of tabindexEls) {
      const ti = parseInt(el.getAttribute("tabindex"), 10);
      if (Number.isFinite(ti) && ti >= 0) markers.add(el);
    }
    for (const el of markers) {
      if (seen.has(el)) continue;
      if (STANDARD_TAGS.has(el.tagName.toLowerCase())) continue;
      if (isDegenerate(el.getBoundingClientRect())) continue;
      if (!isActionable(el)) continue;
      add(el);
    }

    // cursor:pointer discovery stays light-DOM only: `el.contains()` does not
    // cross shadow boundaries, so the innermost/wrapping logic below cannot be
    // computed correctly across a shadow root — and a cursor:pointer element
    // carrying no marker, role, or semantic tag inside a shadow root is exotic.
    // Semantic and marker controls in shadow DOM are already covered above.
    //
    // cursor:pointer signals a target only on the INNERMOST such element.
    // Cards, rows and banners set pointer on a wrapper that merely contains the
    // real control; surfacing the wrapper hands the agent a giant phantom
    // overlapping the actual button. Iterate in REVERSE document order so every
    // descendant is visited before its ancestor — a pointer child is collected
    // first, and the ancestor is then skipped for wrapping it. The scan is
    // viewport-bounded before any style read: computing style for every node in
    // a long document is a real cost, and off-screen pointer-only elements
    // reappear in the next capture after the agent scrolls.
    const everything = document.querySelectorAll("*");
    for (let i = everything.length - 1; i >= 0; i--) {
      const el = everything[i];
      if (seen.has(el)) continue;
      if (STANDARD_TAGS.has(el.tagName.toLowerCase())) continue;
      const rect = el.getBoundingClientRect();
      if (rect.bottom < 0 || rect.top > innerHeight) continue;
      if (isDegenerate(rect)) continue;
      let cursor;
      try {
        cursor = getComputedStyle(el).cursor;
      } catch {
        continue;
      }
      if (cursor !== "pointer") continue;
      if (!isVisible(el)) continue;
      let redundant = false;
      for (const c of seen) {
        // Skip a pointer candidate that is REDUNDANT with an already-collected
        // interactive node `c`, in EITHER containment direction — but ONLY when
        // `c` will actually appear in the snapshot (`isVisible(c)`):
        //   - the candidate WRAPS `c` (a card/row whose real control is inside
        //     it) — surfacing the wrapper hands the agent a giant phantom
        //     overlapping the actual button.
        //   - the candidate is CONTAINED BY `c` (a presentational `<span>`/icon
        //     inside a `<button>`/`<a>` that inherits the ancestor's
        //     `cursor:pointer`) — clicking it just clicks `c`, so emitting it
        //     mints a phantom duplicate of a control the agent already has (the
        //     near-universal `button{cursor:pointer}` over inner label/icon
        //     spans, default-styled links).
        // The `isVisible(c)` guard is load-bearing in BOTH directions: `seen` is
        // built by the semantic pass with NO visibility gate (visibility is
        // applied only at the final output), so a collected-but-INVISIBLE `c`
        // (e.g. a `visibility:hidden` `<a>` wrapping a `visibility:visible`
        // child, or a `display:none` input) is dropped from the snapshot. It
        // must never mark a genuinely-visible candidate redundant — that would
        // drop a real, clickable element along with the invisible `c`, leaving
        // it unaddressable. A transparent `c` does not count either: a card
        // keeps its own click beside the buttons it shows on hover.
        // A `<label>` is the third case: a press on it is a press on its
        // control, and the control says more (role, checked state).
        if (((el.contains(c) || c.contains(el)) && isVisible(c)) ||
            (c.labels?.length && [...c.labels].some((l) => l.contains(el)) && isActionable(c))) {
          redundant = true;
          break;
        }
      }
      if (redundant) continue;
      add(el);
    }
    // Indices must follow document (reading) order, not the order the three
    // passes ran — semantic, then markers, then cursor:pointer. Otherwise a
    // `<div onclick>` sitting ABOVE a `<button>` would be indexed AFTER it, so
    // the agent's `[N]` no longer tracks top-to-bottom layout.
    // `compareDocumentPosition` orders light-DOM nodes exactly and cross-tree
    // (shadow) nodes consistently.
    all.sort((a, b) => {
      const pos = a.compareDocumentPosition(b);
      if (pos & Node.DOCUMENT_POSITION_FOLLOWING) return -1;
      if (pos & Node.DOCUMENT_POSITION_PRECEDING) return 1;
      return 0;
    });
    return { all, shadowTruncated: budget.truncated, totalNodes: budget.nodes };
  }

  // The element directly above `node` in the FLAT tree: a slotted node's
  // parent is its <slot> (it RENDERS there — the a11y tree, landmarks, and
  // inherited rendering state like opacity all follow that projection); else
  // its element parent; at the top of an open shadow root, the host that
  // projects it into the outer tree. Returns null at the document root. So
  // ancestor walks (visibility, landmark) see the rendered context a bare
  // `parentElement` would miss at either side of a shadow boundary.
  function flatTreeParent(node) {
    if (node.assignedSlot) return node.assignedSlot;
    const root = node.getRootNode();
    return node.parentElement || (root instanceof ShadowRoot ? root.host : null);
  }

  // `--include text` source. `document.body.innerText` is rendering-aware
  // (visibility, block newlines, slotted content) and fast, but it stops at open
  // shadow boundaries — so a web component's own labels/prose are silently
  // dropped, while the DOM snapshot (which pierces shadow) shows them. Keep
  // `innerText` as the well-formatted base for the light tree and append the
  // text OWNED by each open shadow root. A `<slot>`'s projected content already
  // lives in the light tree (counted in the base), so the shadow walk skips
  // slots — no double counting, and the light-only common case is unchanged.
  function bodyTextWithShadow() {
    const base = document.body?.innerText || "";
    if (!document.body) return base;
    const extra = [];
    for (const el of document.body.querySelectorAll("*")) {
      if (el.shadowRoot?.mode === "open" && el.checkVisibility?.()) {
        const t = shadowOwnText(el.shadowRoot);
        if (t) extra.push(t);
      }
    }
    return extra.length ? `${base}\n${extra.join("\n")}` : base;
  }

  // Visible text owned by a shadow root: its own nodes' text, descending nested
  // open shadow roots, but SKIPPING an ASSIGNED `<slot>` — it renders
  // light-tree content the base `innerText` already carries. An UNASSIGNED
  // slot renders its own FALLBACK children (shadow-side text the base never
  // sees), so those are descended like any shadow node. A shadow host's own
  // light children are unrendered unless slotted (and slotted ones surface via
  // the base), so a host is descended through its shadow root, never its light
  // kids.
  function shadowOwnText(root) {
    let out = "";
    for (const child of root.childNodes) {
      if (child.nodeType === Node.TEXT_NODE) {
        out += `${child.textContent} `;
      } else if (child.nodeType === Node.ELEMENT_NODE) {
        if (child.localName === "slot") {
          // Assigned → light content the base innerText already carries.
          if (child.assignedNodes().length > 0) continue;
          // Unassigned → its FALLBACK children render shadow-side. The slot
          // itself is display:contents (no box — checkVisibility() is false
          // by nature, not by hiding), so gate only on an author's explicit
          // display:none and descend; each fallback child still runs its own
          // visibility check below.
          try {
            if (getComputedStyle(child).display === "none") continue;
          } catch {}
          out += `${shadowOwnText(child)} `;
          continue;
        }
        if (child.checkVisibility && !child.checkVisibility()) continue;
        out +=
          child.shadowRoot?.mode === "open"
            ? `${shadowOwnText(child.shadowRoot)} `
            : `${shadowOwnText(child)} `;
      }
    }
    return out.replace(/\s+/g, " ").trim();
  }

  // Whether `el` has a box that is not hidden. `checkVisibility()` is called
  // WITHOUT options: the option keys are newer than some installed Chromes and
  // unknown dictionary keys are silently dropped, which would disable the very
  // checks they name. The bare call covers display:none / display:contents
  // ancestors and content-visibility:hidden. `visibility` is inherited, so the
  // element's own computed value accounts for an ancestor's `hidden`/`collapse`.
  function isRendered(el) {
    const rect = el.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return false;
    if (!el.checkVisibility()) return false;
    return !["hidden", "collapse"].includes(getComputedStyle(el).visibility);
  }

  // `opacity` is NOT inherited: an `opacity:0` ANCESTOR paints the whole subtree
  // transparent without lowering the child's own opacity, so walk up, across open
  // shadow boundaries to the host, since extraction pierces shadow roots.
  function isTransparent(el) {
    for (let node = el; node && node.nodeType === 1; node = flatTreeParent(node)) {
      if (parseFloat(getComputedStyle(node).opacity) <= 0) return true;
    }
    return false;
  }

  function isVisible(el) {
    return isRendered(el) && !isTransparent(el);
  }

  // Whether a press at the centre of `el` reaches it. Only the viewport can be
  // hit-tested, so off screen `pointer-events` alone decides.
  function takesPointer(el) {
    if (!isRendered(el) || getComputedStyle(el).pointerEvents === "none") return false;
    const rect = el.getBoundingClientRect();
    const x = rect.left + rect.width / 2;
    const y = rect.top + rect.height / 2;
    if (x < 0 || y < 0 || x >= innerWidth || y >= innerHeight) return true;
    const hit = deepElementFromPoint(x, y);
    return !!hit && composedContains(el, hit);
  }

  // The painted `<label>` of a checkbox or radio. A page that draws its own toggle
  // hides the control and leaves the label to take the press for it.
  function paintedLabel(el) {
    if (el.type !== "checkbox" && el.type !== "radio") return undefined;
    return [...(el.labels ?? [])].find(isVisible);
  }

  // What a pointer presses to reach `el`.
  function pressTarget(el) {
    return takesPointer(el) ? el : (paintedLabel(el) ?? el);
  }

  // Whether the agent can act on `el`: the one predicate extraction and
  // action-time revalidation share, so the two can never drift apart. Painted is
  // enough but not required: a page that shows a row's buttons on hover keeps them
  // at opacity 0, where they take a press all the same. A menu or dialog closed at
  // opacity 0 lets the press through, and so stays out.
  function isActionable(el) {
    return isVisible(el) || takesPointer(el) || !!paintedLabel(el);
  }

  function resolveIndex(index, { requireActionable = true } = {}) {
    if (index == null) {
      return { error: err("InvalidArgument", "Missing index") };
    }
    const snap = state.snapshot;
    if (!snap) return { error: staleSnapshot(index) };
    if (index < 1 || index > snap.length) {
      return { error: elementNotFound(index, snap.length) };
    }
    const el = snap[index - 1];
    // `requireActionable` is relaxed ONLY for the upload sink: a file input is
    // uploadable over CDP while unpainted (the common upload UX hides it — see
    // `extractDom`), so it resolves on identity + liveness alone. Every other
    // action keeps the gate: a click/type/drag on a now-hidden element is a
    // `StaleSnapshot`, never a blind act.
    if (!el.isConnected || (requireActionable && !isActionable(el))) {
      return { error: staleSnapshot(index) };
    }
    const observed = state.snapshotSemantics?.[index - 1];
    if (observed && (observed.role !== semanticRole(el) ||
        observed.name !== accessibleName(el) || observed.href !== linkDestination(el) ||
        observed.inputType !== (el.tagName === "INPUT" ? el.type : null))) {
      return { error: staleSnapshot(index) };
    }
    return { el };
  }

  // Roles that hold other controls. Listed for an affordance of its own, such an
  // element goes by its accessible name alone: what its contents say names them,
  // and as its text would make it the match for any of them.
  const CONTAINER_ROLES = new Set([
    "alertdialog", "application", "banner", "complementary", "contentinfo", "dialog", "document",
    "feed", "form", "grid", "group", "list", "listbox", "main", "menu", "menubar", "navigation",
    "radiogroup", "region", "search", "table", "tablist", "tabpanel", "toolbar", "tree", "treegrid",
  ]);

  function linkDestination(el) {
    return typeof el.href === "string" ? el.href : el.getAttribute("href");
  }

  function accessibleName(el) {
    return clip(WebPilotSemantics.computeAccessibleName(el, { computedStyleSupportsPseudoElements: true }), 300);
  }

  function semanticRole(el) {
    const tokens = (el.getAttribute("role") || "").split(/[ \t\n\r\f]+/);
    const explicit = tokens.find((role) => WebPilotSemantics.concreteRoles.has(role));
    if (explicit && explicit !== "none" && explicit !== "presentation") return explicit;
    if (!explicit && el.hasAttribute("role")) {
      const native = el.cloneNode(false);
      native.removeAttribute("role");
      return WebPilotSemantics.getRole(native);
    }
    return WebPilotSemantics.getRole(el);
  }

  function resolveLabel(el) {
    const labelledBy = el.getAttribute("aria-labelledby");
    if (labelledBy) {
      // An `aria-labelledby` IDREF is scoped to the element's own tree, so for a
      // control inside a shadow root the label element lives in that SAME shadow
      // root — `document.getElementById` returns null, the name comes back empty,
      // and `find --label` can't match the component. Resolve through the
      // element's root (the ShadowRoot or the document); both expose
      // getElementById, and an IDREF never crosses the shadow boundary anyway.
      const root = el.getRootNode();
      const scope = typeof root.getElementById === "function" ? root : document;
      const parts = labelledBy
        .split(/\s+/)
        .map((id) => scope.getElementById(id)?.textContent?.trim())
        .filter(Boolean);
      if (parts.length > 0) return clip(parts.join(" "), 80);
    }
    // aria-label is an explicit label for the field, ranked by ARIA right after
    // aria-labelledby and above a native <label>. Without it, `find --label`
    // can't match inputs labelled only with aria-label.
    const ariaLabel = el.getAttribute("aria-label")?.trim();
    if (ariaLabel) return clip(ariaLabel, 80);
    if (el.labels && el.labels.length > 0) {
      return clip(el.labels[0].textContent.trim(), 80) || null;
    }
    if (el.id) {
      // A `label[for]` IDREF is tree-scoped, so a control inside a shadow root
      // pairs with a label in that SAME root — query the element's root, not
      // `document` (which would miss it), mirroring aria-labelledby/describedby.
      // `el.labels` already covers standard labelable controls; this reaches a
      // custom labelable element a shadow root can hold.
      const label = el.getRootNode().querySelector(`label[for="${CSS.escape(el.id)}"]`);
      if (label) return clip(label.textContent.trim(), 80) || null;
    }
    const parent = el.closest("label");
    if (parent) {
      const text = clip(parent.textContent.trim().replace(/\s+/g, " "), 80);
      if (text && text !== el.value) return text;
    }
    return null;
  }

  // Report the canonical ARIA LANDMARK ROLE, mapping both the semantic tag and
  // an explicit `role=` to the same name — so `<nav>` and `<div role="navigation">`
  // both surface `@navigation`. A `role=` on a plain element is the common
  // design-system pattern, and a tag reporting the HTML name (`@nav`) while a
  // `role=` reported the ARIA name was two vocabularies for one concept. Now the
  // hint is one consistent set matching the accessibility tree's own landmark
  // names. Only the SEVEN ARIA landmark roles are reported (`dialog` is a window
  // role, NOT a landmark, so it is excluded); `region` needs an accessible-name
  // check to qualify, so it is intentionally omitted (best-effort).
  const LANDMARK_TAG_ROLE = {
    nav: "navigation", main: "main", header: "banner", footer: "contentinfo",
    aside: "complementary", form: "form", search: "search",
  };
  const LANDMARK_ROLES = new Set([
    "navigation", "main", "banner", "contentinfo", "complementary", "form", "search",
  ]);
  // `<header>`/`<footer>` are the page banner/contentinfo landmarks ONLY when
  // scoped to the body — nested in a sectioning element (`<article>`/`<section>`/
  // `<aside>`/`<nav>`/`<main>`) they are generic heading/footing areas, not THE
  // page landmark. Reporting `@banner` for an article's header would be a false
  // page-level claim the agent acts on.
  const SECTIONING = new Set(["article", "section", "aside", "nav", "main"]);
  function findLandmark(el) {
    // Collect the FLAT-tree ancestor chain ONCE (crossing open shadow boundaries
    // to the host, like the shadow-aware `isVisible`/`resolveLabel` — a bare
    // `parentElement` walk would strip the landmark from every shadow-inner
    // element at the shadow boundary), then judge against that array. A
    // `<header>`/`<footer>` is a landmark only when no sectioning element sits
    // ABOVE it in the SAME chain, so the check is a slice of the already-walked
    // ancestors — never a fresh per-header re-walk (which made it O(depth²) on a
    // deeply nested page).
    const ancestors = [];
    for (let p = flatTreeParent(el); p && p !== document.body; p = flatTreeParent(p)) {
      ancestors.push(p);
    }
    for (let i = 0; i < ancestors.length; i++) {
      const a = ancestors[i];
      const role = a.getAttribute("role");
      if (role && LANDMARK_ROLES.has(role.toLowerCase())) return role.toLowerCase();
      const tag = a.tagName.toLowerCase();
      const mapped = LANDMARK_TAG_ROLE[tag];
      if (mapped) {
        if (
          (tag === "header" || tag === "footer") &&
          ancestors.slice(i + 1).some((x) => SECTIONING.has(x.tagName.toLowerCase()))
        ) {
          continue;
        }
        return mapped;
      }
    }
    return null;
  }

  // A NATIVE `<select>` summary only. Its `<option>`s are not separate elements,
  // so the agent needs them surfaced here to drive `action select`. A
  // custom ARIA listbox/menu/combobox exposes its `role="option"` /
  // `role="menuitem"` / `role="treeitem"` items as FIRST-CLASS interactive
  // elements (the semantic pass collects them), addressed by `action click
  // <index>` — so they need no parallel summary, and building one here would just
  // duplicate them. The list is capped so a giant `<select>` (countries,
  // timezones) costs bounded tokens, with `truncated` flagging the cut so the
  // agent never reads the shown slice as the whole list (the same honesty as
  // `shadow_truncated` and the console/network caps).
  const OPTION_CAP = 50;
  function extractOptions(el, tag) {
    if (tag !== "select") return undefined;
    const all = [...el.options];
    // `value` is NOT clipped — `action select` matches the exact live value, so a
    // clipped value would fail to select; the label is clipped (80) like
    // the element-label cap so a runaway option string can't balloon the payload.
    return {
      list: all
        .slice(0, OPTION_CAP)
        .map((o) => ({ value: o.value, text: clip(o.label, 80), selected: o.selected })),
      truncated: all.length > OPTION_CAP,
    };
  }

  // Occlusion by multi-point hit-test. A single centre probe both over-reports
  // (a sticky header or tooltip covering only the middle marks a clickable
  // control occluded) and under-reports (a transparent gap at the exact centre
  // pixel hides a real overlay). Sample the centre plus four inset corners and
  // judge by majority of the points that actually fall inside the viewport.
  // Hit-test that descends into open shadow roots: `document.elementFromPoint`
  // retargets a shadow-interior hit to its HOST, and tree-scoped `contains`
  // cannot relate the host to the element inside its shadow — so without the
  // descent every shadow-root control would read occluded by its own host.
  // Each root's own `elementFromPoint` resolves the real innermost hit.
  function deepElementFromPoint(x, y) {
    let el = document.elementFromPoint(x, y);
    while (el?.shadowRoot) {
      const inner = el.shadowRoot.elementFromPoint(x, y);
      if (!inner || inner === el) break;
      el = inner;
    }
    return el;
  }

  // The next composed-tree boundary above `n`: a slotted ancestor continues at
  // its assigned <slot> (inside the shadow tree that RENDERS it — slotted
  // content paints there, so the hit-test relation must follow it), otherwise
  // the tree's host. Slot forwarding and nested hosts terminate: each hop
  // either follows the finite slot-assignment chain or exits one shadow level.
  function flatTreeHop(n) {
    for (let p = n; p; p = p.parentElement) {
      if (p.assignedSlot) return p.assignedSlot;
    }
    return n.getRootNode().host || null;
  }

  // Whether `node` is `ancestor` or lies inside it in the composed tree, with
  // shadow boundaries hopped host-by-host and through slot assignment (a shadow
  // button whose visible content is a slotted light <span> contains that span).
  // `contains` alone is tree-scoped and would call every cross-boundary pair
  // unrelated.
  function composedContains(ancestor, node) {
    for (let n = node; n; n = flatTreeHop(n)) {
      if (ancestor.contains(n)) return true;
    }
    return false;
  }

  // Composed-tree relatedness: one of the two contains the other, so a sampled
  // hit on an element's own label or on a container showing through it is no
  // blocker.
  function composedRelated(a, b) {
    return composedContains(a, b) || composedContains(b, a);
  }

  function isOccluded(el, rect) {
    const inset = 0.15;
    const xs = [0.5, inset, 1 - inset, inset, 1 - inset];
    const ys = [0.5, inset, inset, 1 - inset, 1 - inset];
    let tested = 0;
    let blocked = 0;
    for (let i = 0; i < xs.length; i++) {
      const px = rect.left + rect.width * xs[i];
      const py = rect.top + rect.height * ys[i];
      if (px < 0 || py < 0 || px >= innerWidth || py >= innerHeight) continue;
      tested++;
      const top = deepElementFromPoint(px, py);
      if (top && top !== el && !composedRelated(el, top)) blocked++;
    }
    return tested > 0 && blocked * 2 > tested;
  }


  function extractDom(options) {
    try {
      const start = performance.now();
      // New-element baseline by node identity: the previous snapshot holds the
      // exact elements the agent last saw, so "new" means absent from it.
      // Identity is collision-free (no two elements share it) and survives
      // re-renders that keep the node. With no baseline — the first capture in
      // this document — nothing is flagged (`prevNodes = null`): a full
      // navigation gets a fresh isolated-world state (`snapshot: null`), so a new
      // page is never "all new". A same-document change (`pushState`, a hash)
      // keeps the baseline, so the elements it actually adds are correctly `*`-ed.
      const prevNodes = state.snapshot ? new Set(state.snapshot) : null;
      const { all, shadowTruncated, totalNodes } = collectInteractiveElements();
      if (shadowTruncated) {
        console.warn("[WebPilot] shadow-DOM traversal hit its host budget; some controls may be omitted");
      }
      const elements = [];
      const picked = [];
      let idx = 1;
      const includeBounds = options.bounds || false;
      // Resolved once for the whole snapshot: `document.activeElement` names only
      // the outermost shadow HOST, so a focused control inside an open shadow
      // root would otherwise report `focused: false`. `deepActiveElement` pierces
      // shadow roots, matching the focus handling the key-press path already uses.
      const active = deepActiveElement();

      for (const el of all) {
        // A file input is the one control actionable while UNPAINTED: the common
        // upload UX hides the `<input type=file>` (display:none / opacity:0)
        // behind a styled trigger, and `action upload` sets its file over CDP
        // regardless of paint — clicking the visible trigger only opens an OS
        // file dialog no automation can drive. So a file input is always captured
        // (and `resolveIndex` resolves it for the upload sink without the gate).
        const isFileInput = el.tagName === "INPUT" && el.type === "file";
        if (!isFileInput && !isActionable(el)) continue;
        const pressed = pressTarget(el);
        const rect = pressed.getBoundingClientRect();

        const tag = el.tagName.toLowerCase();
        const innerText = (el.innerText || el.textContent || "")
          .trim()
          .replace(/\s+/g, " ");
        // An input's VISIBLE LABEL lives in a different field per type: a
        // button-type carries it in `value` (`<input type=submit value="Search">`
        // reads "Search"), an image button in `alt`, while a text field's `text`
        // is its placeholder hint. Emitting the right one as `text` makes the
        // control findable by its label (`find --text "Search"`) and shows it in
        // the snapshot, instead of an empty `text` next to a `value`/`alt`
        // `find --text` never searches.
        const inputText = (e) => {
          if (["submit", "button", "reset"].includes(e.type)) return clip(String(e.value || ""), 300);
          if (e.type === "image") return clip(e.getAttribute("alt") || "", 300);
          return clip(e.placeholder || e.getAttribute("aria-label") || "", 300);
        };
        const role = semanticRole(el);
        const text =
          tag === "input"
            ? inputText(el)
            : tag === "textarea"
              ? clip(el.placeholder || el.getAttribute("aria-label") || "", 300)
              : tag === "select" || CONTAINER_ROLES.has(role)
                ? ""
                : clip(innerText, 300);

        // Display-only identifier — the actionable handle is the snapshot
        // index, never this. Emit any non-empty id (codepoint-clipped); modern
        // frameworks mint ids like ":r1:" (React useId) that a character
        // allowlist would wrongly drop, and it is never used to build a
        // selector here.
        const elemId = el.id ? clip(el.id, 50) : undefined;

        const optionData = extractOptions(el, tag);
        const entry = {
          index: idx++,
          tag,
          id: elemId,
          role: role || undefined,
          text,
          name: accessibleName(el) || undefined,
          value: (el.type !== "password" && el.value != null && el.value !== "")
            ? clip(String(el.value), 100)
            : undefined,
          placeholder: el.placeholder ? clip(el.placeholder, 80) : undefined,
          // `hasAttribute`, not `?? undefined`: `href=""` is a real link to the
          // current page (focusable, ARIA role `link`) — collapsing the empty
          // string would strip its implicit role and `find --role link` would
          // miss it. Clipped (256) like every other display field, so a page of
          // giant `data:` URLs can't balloon the snapshot past the transport cap
          // into a failed capture; the agent acts by index, never the href
          // string, and the text render caps it tighter (50) anyway.
          href: el.hasAttribute("href") ? clip(el.getAttribute("href"), 256) : undefined,
          input_type: tag === "input" ? (el.type || undefined) : undefined,
          disabled: isDisabled(el),
          focused: active === el,
          checked: (el.type === "checkbox" || el.type === "radio") ? el.checked : undefined,
          expanded:
            el.getAttribute("aria-expanded") === "true" ? true :
            el.getAttribute("aria-expanded") === "false" ? false : undefined,
          // The same tri-state as checked/expanded: `aria-selected="false"`
          // (a selectable-but-unselected tab) is distinct from "not a
          // selectable widget" and survives the wire as `false`.
          selected:
            el.getAttribute("aria-selected") === "true" ? true :
            el.getAttribute("aria-selected") === "false" ? false :
            el.selected === true ? true : undefined,
          required: el.required || undefined,
          readonly: el.readOnly || undefined,
          label: resolveLabel(el),
          options: optionData?.list,
          options_truncated: optionData?.truncated || undefined,
          landmark: findLandmark(el),
          in_viewport:
            rect.top < innerHeight &&
            rect.bottom > 0 &&
            rect.left < innerWidth &&
            rect.right > 0,
          autocomplete: clip(el.getAttribute("autocomplete") || "", 32) || undefined,
        };

        const form = el.closest("form");
        entry.form_id = form?.id ? clip(form.id, 50) : undefined;

        const describedBy = el.getAttribute("aria-describedby");
        if (describedBy) {
          // An `aria-describedby` IDREF is scoped to the element's own tree, so a
          // control inside a shadow root references a description element in that
          // SAME shadow root — `document.getElementById` would miss it and the
          // agent would lose the field's help/constraint/error text. Resolve
          // through the element's root, exactly as `aria-labelledby` does.
          const root = el.getRootNode();
          const scope = typeof root.getElementById === "function" ? root : document;
          const parts = describedBy
            .split(/\s+/)
            .map((id) => scope.getElementById(id)?.textContent?.trim())
            .filter(Boolean);
          entry.description = clip(parts.join(" "), 120) || undefined;
        }

        if (options.occlusion) {
          entry.occluded = isOccluded(pressed, rect);
        }

        if (includeBounds) {
          entry.bounds = {
            x: Math.round(rect.x),
            y: Math.round(rect.y),
            w: Math.round(rect.width),
            h: Math.round(rect.height),
          };
        }

        entry.transparent = isTransparent(el) && !paintedLabel(el);
        entry.is_new = prevNodes ? !prevNodes.has(el) : false;

        // Strip absent (undefined) fields, and `false` only where it is the
        // mere absence of a property. `checked` and `expanded` are genuine
        // tri-states — `false` means "unchecked checkbox" / "collapsed
        // disclosure", distinct from "not a checkbox" / "not expandable" — so
        // they survive alongside `disabled`/`focused`. `in_viewport` is the
        // same: `false` is the signal ("[offscreen]" in the rendered DOM, and
        // the annotation overlay skips it), not an absence — stripping it
        // would erase the offscreen marker entirely.
        for (const k of Object.keys(entry)) {
          if (entry[k] === undefined ||
              (entry[k] === false &&
                k !== "disabled" && k !== "focused" &&
                k !== "checked" && k !== "expanded" &&
                k !== "selected" && k !== "in_viewport")) {
            delete entry[k];
          }
        }
        elements.push(entry);
        picked.push(el);
      }

      tellTwinsApart(elements, picked);

      state.snapshot = picked;
      state.snapshotId = Array.from(crypto.getRandomValues(new Uint8Array(16)), (byte) => byte.toString(16).padStart(2, "0")).join("");
      state.snapshotSemantics = picked.map((el, i) => ({
        role: elements[i].role ?? null,
        name: elements[i].name ?? "",
        href: linkDestination(el),
        inputType: el.tagName === "INPUT" ? el.type : null,
      }));

      const sh = document.documentElement.scrollHeight;
      const vh = innerHeight;
      const sy = scrollY;

      return {
        elements,
        snapshot_id: state.snapshotId,
        total_nodes: totalNodes,
        // Clip the two snapshot-level page strings at the SOURCE, like every
        // per-element field: `location.href` can be a multi-MB `data:`/`blob:`
        // URL and `document.title` is page-settable to any length, and otherwise
        // the full value crosses CDP / native messaging raw — the exact balloon
        // the per-element `href` clip guards against, but for the whole snapshot.
        // 2048 keeps real URLs intact while bounding a pathological one; 200
        // matches the render cap, so nothing visible changes.
        page_url: clip(location.href, 2048),
        page_title: clip(document.title, 200),
        scroll: {
          scroll_x: scrollX,
          scroll_y: sy,
          scroll_width: document.documentElement.scrollWidth,
          scroll_height: sh,
          viewport_width: innerWidth,
          viewport_height: vh,
        },
        scroll_percent: sh > vh ? Math.round((sy / (sh - vh)) * 100) : 0,
        extraction_ms: Math.round(performance.now() - start),
        // Surface the shadow-host budget clip to the agent — a page-console
        // warn alone is invisible to it, and a silently short index leads to
        // index actions that can't resolve a control that was never emitted.
        shadow_truncated: shadowTruncated,
      };
    } catch (e) {
      // A genuine extraction failure must surface as a typed error, not a
      // fabricated empty snapshot — an agent that reads "0 interactive
      // elements" on a populated page makes catastrophically wrong decisions.
      return err("Other", `DOM extraction failed: ${e.message}`);
    }
  }

  // Give each of several elements that read the same, such as the "Refund" button
  // of every order, the text of the row it sits in.
  function tellTwinsApart(elements, nodes) {
    const twins = new Map();
    elements.forEach((e, i) => {
      const key = JSON.stringify([e.role, e.text, e.name, e.label, e.href]);
      twins.set(key, [...(twins.get(key) ?? []), i]);
    });
    for (const same of twins.values()) {
      if (same.length < 2) continue;
      for (const i of same) {
        const row = nodes[i].closest('tr, li, article, [role~="row"], [role~="listitem"], [role~="article"]');
        if (row && row !== nodes[i]) elements[i].row = clip(row.innerText.trim().replace(/\s+/g, " "), 80) || undefined;
      }
    }
  }

  // ── Action execution ─────────────────────────────────────────────────────

  function resolveTarget(action) {
    const r = resolveIndex(action.index);
    return r.error ? { error: r.error } : { target: r.el };
  }

  // A non-keyword target NAME navigates an existing frame when it matches one
  // (HTML's browsing-context name lookup). A frame is the authority on its OWN
  // name, and same-origin ancestors answer for theirs; every other frame is
  // answered for by the browser side, which alone can enumerate the tree. Name
  // matching is case-SENSITIVE per spec — only the keywords are case-insensitive.
  function resolveNamedTarget(name) {
    if (window.name === name) return "_self";
    try {
      if (window.parent !== window && window.parent.name === name) return "_parent";
    } catch {
      /* cross-origin parent — unreadable, not this frame's concern */
    }
    try {
      if (window.top !== window && window.top.name === name) return "_top";
    } catch {
      /* cross-origin top — unreadable */
    }
    return null; // not nameable from here — the browser side resolves it
  }

  // A click that loads a document in a context this page cannot name — a
  // `_blank`/unresolvable target. It settles nothing here, but it is the one
  // shape where a download leaves no trace in this window: the browser opens a
  // tab, the response turns out to be an attachment, and the tab is discarded
  // before anything can be adopted from it.
  const NEW_CONTEXT = "_newcontext";

  const NO_NAV = { target: null, name: null };

  // Where a (non-cancelled) click loads a document: "_self" (this frame),
  // "_top", "_parent", or `NEW_CONTEXT` when the destination is not a frame this
  // one can name. `name` carries the raw target name behind a `NEW_CONTEXT`
  // verdict, so the browser side can settle whether it names an existing frame
  // after all. Keywords are matched case-insensitively and never against frame
  // names, so a page that names a frame `_blank` cannot steer the lookup.
  function navTargetFor(raw) {
    const keyword = raw.trim().toLowerCase();
    if (keyword === "_blank" || keyword === "_unfencedtop") {
      return { target: NEW_CONTEXT, name: null };
    }
    if (!keyword || keyword === "_self" || keyword === "_top" || keyword === "_parent") {
      return { target: keyword || "_self", name: null };
    }
    const name = raw.trim();
    const resolved = resolveNamedTarget(name);
    return resolved
      ? { target: resolved, name: null }
      : { target: NEW_CONTEXT, name: clip(name, 200) };
  }

  // The one derivation both nav hints read, so they can never disagree about
  // WHETHER — and WHERE — a click navigates. A link counts only as a
  // non-prevented `a[href]` to a different http(s)/file URL (not a fragment); a
  // form's submit control counts with no href of its own. The settle layer needs
  // it derived at click time because the navigation is QUEUED (HTML spec): its
  // frameStartedLoading can arrive AFTER the click response and miss a one-shot
  // event drain. `notCanceled` is the click event's dispatch result, so a
  // preventDefault'd SPA link/button reports no navigation. The frame may be the
  // top frame or a switched iframe — the settle uses this to catch an
  // iframe-internal navigation the top-frame `navigates` signal can't see.
  function navTarget(el, notCanceled) {
    if (!notCanceled) return NO_NAV;
    const a = el.closest("a[href]");
    if (a) {
      let dest, cur;
      try {
        dest = new URL(a.href, location.href);
        cur = new URL(location.href);
      } catch {
        return NO_NAV;
      }
      if (dest.protocol !== "http:" && dest.protocol !== "https:" && dest.protocol !== "file:") {
        return NO_NAV; // javascript:/mailto:/tel:/… never load a document
      }
      // A change confined to the fragment is a same-document nav (no load event):
      // hinting it would burn the settle's whole PROBE waiting for a commit that
      // never comes.
      if (dest.origin === cur.origin && dest.pathname === cur.pathname && dest.search === cur.search) {
        return NO_NAV;
      }
      return navTargetFor(a.target || "");
    }
    // A submit control submits its associated form on click → a new document
    // loads, but it carries no `href` so the link path above misses it. (A form
    // submit always navigates — even to the same URL — so the link's fragment-only
    // exclusion does not apply.) `type=button`/`reset` don't submit; a `<button>`
    // with no type defaults to submit.
    const btn = el.closest('button, input[type="submit"], input[type="image"]');
    if (btn && btn.form && (btn.tagName !== "BUTTON" || btn.type === "submit")) {
      return navTargetFor(btn.getAttribute("formtarget") || btn.form.getAttribute("target") || "");
    }
    return NO_NAV;
  }

  // Does the navigation land in the ACTIVE frame (where the bridge runs)? Drives
  // the active-frame settle. `_self` always lands here; `_top`/`_parent` resolve
  // to an ancestor and land here only when THIS frame is the top (then they are
  // itself). A nav into an ancestor is not a current-frame load.
  function frameNavigates(target) {
    if (target === null || target === NEW_CONTEXT) return false;
    if (target === "_self") return true;
    return window.top === window; // _top / _parent of the top frame IS the top
  }

  // Does the navigation load a new TOP document? — the `url_changed` signal
  // driving the main-frame settle. `_top` always loads the top; `_self` only from
  // the top frame; `_parent` only from a direct child of the top. A `_top` link
  // clicked inside a switched iframe IS a top navigation — the active frame does
  // not move — so this hint must fire for it, not `frameNavigates`.
  function clickNavigates(target) {
    if (target === null || target === NEW_CONTEXT) return false;
    if (target === "_top") return true;
    if (target === "_parent") return window.parent === window.top;
    return window.top === window; // _self
  }

  // Name an element that may be missing from the listing, such as an overlay, in
  // the listing's own notation. An overlay often has no id, role or name, and
  // then its classes are all that tells it apart.
  function describeElement(el) {
    const id = el.getAttribute("id");
    const role = semanticRole(el);
    const name = accessibleName(el);
    const tag = el.tagName.toLowerCase();
    let text = tag;
    if (id) text += `#${clip(id, 50)}`;
    else if (el.classList.length > 0) text += `.${clip([...el.classList].join("."), 80)}`;
    if (role && role !== tag && role !== "generic") text += ` role=${role}`;
    if (name) text += ` ${JSON.stringify(clip(name, 80))}`;
    return text;
  }

  // Why no press reaches `el`: what the point lands on instead, and the overlay
  // that belongs to, up to where its ancestors start to hold `el` as well.
  function unreachableClick(el, blocker) {
    const unreachable = "Click target does not receive pointer events at its action point";
    if (!blocker) return unreachable;
    if (composedContains(blocker, el)) return `${unreachable}: they go to ${describeElement(blocker)} around it`;
    let overlay = blocker;
    for (let p = flatTreeParent(overlay); p && !composedContains(p, el); p = flatTreeParent(p)) overlay = p;
    const within = overlay === blocker ? "" : ` inside ${describeElement(overlay)}`;
    return `Click target is covered by ${describeElement(blocker)}${within}. Close or move what covers it, then capture the page again`;
  }

  // What a point of this frame is measured against, for the transport to place it on
  // the page.
  function viewportSize() {
    return { width: innerWidth, height: innerHeight };
  }

  function prepareClick(msg) {
    const r = resolveIndex(msg.index);
    if (r.error) return r.error;
    const el = r.el;
    if (isDisabled(el)) return err("InvalidArgument", "Cannot click a disabled element");
    pressTarget(el).scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
    const target = pressTarget(el);
    // A label passes a press on to its control, but not one that lands on a link or
    // button inside it, which its centre may be.
    const along = target === el ? [0.5] : [0.5, 0.05, 0.95];
    const reaches = (hit) => composedContains(target, hit) &&
      (target === el || !target.contains(hit.closest(INTERACTIVE_SELECTOR)));
    let point = null;
    let inViewport = false;
    let blocker = null;
    // One rect per layout fragment, never the bounding box: the box around a link
    // wrapped over two lines can have its centre in the gap, off the link.
    for (const rect of target.getClientRects()) {
      const left = Math.max(0, rect.left);
      const right = Math.min(innerWidth, rect.right);
      const top = Math.max(0, rect.top);
      const bottom = Math.min(innerHeight, rect.bottom);
      if (right <= left || bottom <= top) continue;
      inViewport = true;
      const y = (top + bottom) / 2;
      for (const fraction of along) {
        const x = left + (right - left) * fraction;
        // A press on the target or inside it, such as its label <span>, reaches
        // it; one on an ancestor, as under `pointer-events: none`, does not.
        const hit = deepElementFromPoint(x, y);
        if (hit && reaches(hit)) {
          point = { x, y };
          break;
        }
        blocker ??= hit;
      }
      if (point) break;
    }
    if (!point) return err("InvalidArgument", inViewport ? unreachableClick(target, blocker) : "Click target is outside the viewport");
    if (msg.watch) {
      finishClick();
      const effects = { event: null, navigates: false, frame_navigates: false, downloads: false };
      effects.onClick = (event) => {
        if (event.composedPath().includes(el)) effects.event = event;
      };
      effects.onNavigate = (event) => {
        if (typeof event.downloadRequest === "string") effects.downloads = true;
        else if (event.destination && !event.destination.sameDocument && ["http:", "https:", "file:"].includes(new URL(event.destination.url).protocol)) {
          if (window === window.top) effects.navigates = true;
          else effects.frame_navigates = true;
        }
      };
      window.addEventListener("click", effects.onClick, true);
      window.navigation?.addEventListener("navigate", effects.onNavigate);
      state.pointerEffects = effects;
    }
    const dest = navTarget(el, true);
    return {
      success: true,
      point,
      viewport: viewportSize(),
      navigates: clickNavigates(dest.target),
      frame_navigates: frameNavigates(dest.target),
      opens_context: dest.target === NEW_CONTEXT,
      target_name: dest.name,
    };
  }

  function finishClick() {
    const effects = state.pointerEffects;
    if (!effects) return {};
    if (effects.result) return effects.result;
    window.removeEventListener("click", effects.onClick, true);
    window.navigation?.removeEventListener("navigate", effects.onNavigate);
    effects.result = {
      click_cancelled: effects.event?.defaultPrevented === true,
      navigates: effects.navigates,
      frame_navigates: effects.frame_navigates,
      downloads: effects.downloads,
    };
    return effects.result;
  }

  // `type`'s first half: resolve and vet the target, then ready it for the text
  // (`readyForText`). The transport sends the returned `insert` as native input.
  function prepareType(action) {
    const r = resolveTarget(action);
    if (r.error) return r.error;
    if (!isTextEditable(r.target)) {
      return err(
        "InvalidArgument",
        `Cannot type into <${r.target.tagName.toLowerCase()}${
          r.target.tagName === "INPUT" ? ` type=${r.target.type}` : ""
        }>: not a text field — use action click for buttons/links, action select for dropdowns`,
      );
    }
    // Script can edit a disabled or read-only field though a user can't — and
    // the page then never submits a disabled value, and resets or ignores a
    // read-only one. Reject loudly rather than report a success the page won't
    // honor.
    if (isDisabled(r.target)) {
      return err(
        "InvalidArgument",
        "Cannot type into a disabled field — its value is never submitted",
      );
    }
    if (r.target.readOnly) {
      return err(
        "InvalidArgument",
        "Cannot type into a read-only field — the page rejects edits to it",
      );
    }
    const ready = readyForText(r.target, action.text, action.clear);
    if (ready.success === false) return ready;
    return { success: true, ...ready };
  }

  // Ready `el` for `text` the way a user would type it. A typed control
  // (number, date, …) parses rather than takes keystrokes, so its value is set
  // here and this returns `{}`. A free-text field or an editable region is
  // focused with the caret at its end — or, for `clear`, a selection over its
  // content — and `{ insert }` comes back: the transport sends that text as
  // native input (`Input.insertText`), which fires the trusted `beforeinput` /
  // `input` a keyboard does and leaves `change` to the browser's own commit
  // (blur, Enter). An error object comes back when the field refuses.
  function readyForText(el, text, clear) {
    el.scrollIntoView({ block: "center", behavior: "instant" });
    el.focus();

    if (el.isContentEditable) {
      // The selection, not `innerHTML`: a rich editor keeps its own model of the
      // DOM and follows edits only through the editing pipeline, so the insert
      // replaces this range there.
      const range = document.createRange();
      range.selectNodeContents(el);
      if (!clear) range.collapse(false);
      const selection = window.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
      if (text === "") {
        if (clear) document.execCommand("delete", false, null);
        return {};
      }
      return { insert: text };
    }

    const newVal = clear ? text : (el.value || "") + text;
    const freeText =
      el instanceof HTMLTextAreaElement ||
      (el instanceof HTMLInputElement && FREE_TEXT_INPUT_TYPES.has(el.type));

    // `maxlength` bounds what a USER can type — a real keyboard stops at the
    // cap — and native input would silently cut the text there. Reject typed
    // instead, BEFORE any mutation. Enforced only where the browser itself
    // enforces maxlength (the free-text fields); e.g. `type=number` ignores the
    // attribute, so rejecting there would invent a constraint the page doesn't
    // have.
    if (freeText && el.maxLength >= 0 && newVal.length > el.maxLength) {
      return err(
        "InvalidArgument",
        `The field caps input at ${el.maxLength} characters (maxlength) but the result would be ${newVal.length} — a real keyboard would stop at the cap; send a shorter value`,
        { requested: text },
      );
    }

    if (freeText) {
      if (deepActiveElement() !== el) {
        return err(
          "InvalidArgument",
          "The field did not keep focus — the page moved it elsewhere; click the field, then type again",
          { requested: text },
        );
      }
      // A field without a caret API (`type=email`) takes the whole new value
      // over a full selection.
      const caretless = el.selectionStart === null;
      if (clear || caretless) {
        el.select();
      } else {
        el.setSelectionRange(el.value.length, el.value.length);
      }
      const insert = clear || caretless ? newVal : text;
      if (insert === "") {
        if (el.value !== "") document.execCommand("delete", false, null);
        return {};
      }
      return { insert };
    }

    // The native value setter (frameworks like React/Vue track it), with
    // `el.value` as the fallback. Wrapped so the SAME path can restore the prior
    // value if the write is rejected below — a rejected type must leave the field
    // exactly as it was.
    const valueSetter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    const setNativeValue = (v) => {
      try {
        if (valueSetter) valueSetter.call(el, v);
        else el.value = v;
      } catch {
        el.value = v;
      }
    };
    const priorValue = el.value;
    setNativeValue(newVal);

    // A typed control silently sanitizes a value it can't parse to the empty
    // string — "abc" into `<input type=number>` leaves the field blank. Firing
    // input/change and reporting success would claim a value that never
    // landed. A non-empty target that the control blanked is a rejection, not a
    // no-op: fail typed so the agent retries with a valid format instead of
    // trusting an empty field. (A control that merely normalises a valid value —
    // "3.0" → "3" — keeps a non-empty value and is left alone.)
    if (newVal !== "" && el.value === "") {
      // The setter just blanked the field. In APPEND mode (the default) that
      // would DESTROY a valid existing value (`5` + "abc" → ""), so restore the
      // original before failing typed — a rejected type is a clean no-op, like
      // the maxlength check above that runs before any mutation.
      setNativeValue(priorValue);
      return err(
        "InvalidArgument",
        `The field rejected "${text}" — its input type does not accept that value`,
        { requested: text },
      );
    }

    el.dispatchEvent(new InputEvent("input", {
      bubbles: true, inputType: "insertText", data: text,
    }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
    return {};
  }

  // `<input>` types that hold user-typed text. Excludes the toggles/pickers
  // (checkbox/radio/color/range), buttons (button/submit/reset/image), and
  // file/hidden — typing into those just stamps a meaningless expando `.value`.
  const TEXT_INPUT_TYPES = new Set([
    "text", "search", "email", "url", "tel", "password", "number",
    "date", "time", "datetime-local", "month", "week",
  ]);
  // The input types that take arbitrary text through the editing pipeline. The
  // rest of TEXT_INPUT_TYPES parse what they get and blank what they can't.
  const FREE_TEXT_INPUT_TYPES = new Set(["text", "search", "email", "url", "tel", "password"]);

  // Whether `action type` can meaningfully enter text here: a contenteditable, a
  // textarea, or a text-admitting input. Anything else (a link, button, div,
  // checkbox, select) would silently no-op while reporting success, so the caller
  // rejects it instead.
  function isTextEditable(el) {
    if (el.isContentEditable) return true;
    if (el.tagName === "TEXTAREA") return true;
    if (el.tagName === "INPUT") return TEXT_INPUT_TYPES.has((el.type || "text").toLowerCase());
    return false;
  }

  // Whether the control can't be activated by a real user. A synthetic
  // `dispatchEvent` (click) or `.value` setter (type) would still fire on a
  // disabled control, so both actions reject one — the agent must learn the
  // control is inert, not get a phantom success with a handler firing in a state
  // the page never allows. `:disabled` also catches a control disabled by an
  // ancestor `<fieldset disabled>` (which the bare `.disabled` property misses);
  // `aria-disabled` covers custom/ARIA controls.
  function isDisabled(el) {
    return el.matches(":disabled") || el.getAttribute("aria-disabled") === "true";
  }

  // The genuinely-focused element, descending through open shadow roots:
  // `document.activeElement` only ever names the outermost shadow HOST, so a
  // focused element INSIDE a shadow root is invisible to it. Walk the chain so a
  // focus check can recognise a shadow-hosted control as focused.
  function deepActiveElement() {
    let el = document.activeElement;
    while (el?.shadowRoot?.activeElement) el = el.shadowRoot.activeElement;
    return el;
  }

  function executeAction(action) {
    try {
      switch (action.kind) {
        case "click":
        case "type":
          return err("InvalidArgument", `${action.kind} requires native browser input`);

        case "scroll": {
          // `amount` is optional (absent → 600). An explicit 0 is a no-op the
          // tool schema forbids (minimum 1), so reject it rather than report a
          // scroll that moved nothing.
          if (action.amount === 0) {
            return err("InvalidArgument", "scroll amount must be at least 1 pixel");
          }
          const amt = action.amount ?? 600;
          const dy = action.direction === "up" ? -amt : amt;
          // `behavior: "instant"` (not the bare positional form, which inherits the
          // page's `scroll-behavior: smooth`): a CSS-animated scroll returns before
          // it finishes, so the auto-capture would report a mid-animation scroll_y
          // that doesn't match where the page lands. `scroll_to` already forces it.
          window.scrollBy({ top: dy, left: 0, behavior: "instant" });
          return { success: true };
        }

        case "scroll_to": {
          const r = resolveTarget(action);
          if (r.error) return r.error;
          r.target.scrollIntoView({ block: "center", behavior: "instant" });
          return { success: true };
        }

        case "select": {
          const r = resolveTarget(action);
          if (r.error) return r.error;
          // Only a native `<select>` has a meaningful `.value`/`change` for this
          // path. Other elements expose `.options` too (a `<datalist>`), and
          // choosing one of theirs does nothing — so without this guard
          // `action select` would report success while selecting nothing, the
          // same silent-wrong-success class as `action type`/`focus` on a wrong
          // element. A custom dropdown is driven with `action click`.
          if (!(r.target instanceof HTMLSelectElement)) {
            return err(
              "InvalidArgument",
              `<${r.target.tagName.toLowerCase()}> is not a <select> — use action click to open a custom dropdown, then click the option`,
            );
          }
          // A disabled <select> can't be changed by a real user; the assignment
          // below would change it anyway and fire `change` — reject, like
          // click/type, rather than report a selection the page disallows.
          if (isDisabled(r.target)) {
            return err(
              "InvalidArgument",
              "Cannot select in a disabled <select> — a real user can't change it",
            );
          }
          const opts = [...r.target.options];
          const shown = (o) => o.label.trim().replace(/\s+/g, " ");
          const quote = (texts) =>
            texts.slice(0, 12).map((t) => JSON.stringify(t)).join(", ") +
            (texts.length > 12 ? `, … (${texts.length} total)` : "");
          const byValue = opts.find((o) => o.value === action.option);
          const byLabel = opts.filter((o) => shown(o) === action.option.trim().replace(/\s+/g, " "));
          const match = byValue ?? byLabel[0];
          if (!match) {
            return err(
              "InvalidArgument",
              `No <option> in this <select> reads "${action.option}" or has it as its value. Options: ${quote(opts.map(shown))}`,
            );
          }
          if (!byValue && byLabel.length > 1) {
            return err(
              "InvalidArgument",
              `${byLabel.length} options read "${action.option}"; pass the value of one: ${quote(byLabel.map((o) => o.value))}`,
            );
          }
          // The option exists but a real user can't pick a disabled or hidden one;
          // setting `selected` would choose it anyway — reject instead of
          // reporting a choice the page forbids. "Hidden" covers BOTH the HTML
          // `hidden` property AND CSS (`display:none` / `visibility:hidden`, the
          // common way a page filters a `<select>`'s options dynamically) — the
          // bare `.hidden` check missed the CSS case, letting a hidden option be
          // selected silently.
          const cs = getComputedStyle(match);
          const cssHidden = cs.display === "none" || cs.visibility === "hidden" || cs.visibility === "collapse";
          if (isDisabled(match) || match.hidden || cssHidden) {
            return err(
              "InvalidArgument",
              `<option> "${action.option}" is ${isDisabled(match) ? "disabled" : "hidden"} — a real user can't select it`,
            );
          }
          // A `<select multiple>` keeps its other chosen options, so a selection of
          // several is built one call at a time; a single-select drops its last.
          match.selected = true;
          // A real selection fires `input` THEN `change` (both bubble). The
          // bridge fired only `change`, so a <select> wired to `oninput` — or a
          // framework that observes `input` — silently ignored the choice while
          // the command still reported success. Fire both, like a typed control.
          r.target.dispatchEvent(new Event("input", { bubbles: true }));
          r.target.dispatchEvent(new Event("change", { bubbles: true }));
          return { success: true };
        }

        case "focus": {
          const r = resolveTarget(action);
          if (r.error) return r.error;
          r.target.focus();
          // `focus()` on a non-focusable element (a static div/span with no
          // tabindex) is a silent no-op. Verify focus actually landed before
          // reporting success, accepting both shapes: the target IS the focused
          // element (`document.activeElement`, which for a delegatesFocus host is
          // the host itself), OR the target is a control inside a shadow root that
          // took focus (where `document.activeElement` only names the host, so we
          // descend the shadow-active chain to find it).
          if (r.target !== document.activeElement && r.target !== deepActiveElement()) {
            // A disabled form control legitimately refuses focus — name THAT
            // cause, not the generic "not focusable", mirroring how click/type/
            // select report a disabled target. A real user can't focus it either.
            if (isDisabled(r.target)) {
              return err(
                "InvalidArgument",
                `Cannot focus a disabled <${r.target.tagName.toLowerCase()}> — a real user can't focus it`,
              );
            }
            return err(
              "InvalidArgument",
              `<${r.target.tagName.toLowerCase()}> took no focus — it is not a form control and has no tabindex`,
            );
          }
          return { success: true };
        }

        // back / forward / reload / navigate / upload / drag / hover / key_press
        // are dispatched via CDP (headless: Rust; browser: the service worker) —
        // history and navigation for SETTLE fidelity (the driver waits for the
        // new document to commit and parse), the rest for native INPUT fidelity —
        // never through the bridge. If one arrives here it is a routing mismatch:
        // fail loudly rather than half-perform it. A bridge `history.back()` /
        // `location.reload()` would return success the instant it fired, skipping
        // the driver's navigation settle — a silent unsettled action, the very
        // thing the uniform "routing mismatch is an error" guard prevents.
        case "back":
        case "forward":
        case "reload":
        case "navigate":
        case "upload":
        case "drag":
        case "hover":
        case "key_press":
          return err("InvalidArgument", `Action '${action.kind}' is dispatched via CDP, not bridge`);

        default:
          return err("Other", `Unknown action kind: ${action.kind}`);
      }
    } catch (e) {
      return err("Other", e.message);
    }
  }

  // ── Wait ─────────────────────────────────────────────────────────────────

  function handleWait(msg, resolve) {
    const timeout = msg.timeout_ms ?? 10000;
    const cond = msg.condition || { until: "idle" };
    let resolved = false;
    let observer = null;
    let idleTimer = null;
    let pollTimer = null;

    const finish = (result) => {
      if (resolved) return;
      resolved = true;
      if (observer) observer.disconnect();
      if (idleTimer) clearTimeout(idleTimer);
      if (pollTimer) clearInterval(pollTimer);
      clearTimeout(timer);
      if (msg.request_id != null) state.waits.delete(msg.request_id);
      resolve(result);
    };

    // Name the CONDITION in the timeout, not a bare "wait": the error must be
    // self-contained in an agent transcript — "wait timed out" with no hint of
    // what was waited for forces a re-read of the issuing call. JSON.stringify
    // quotes and escapes the agent-supplied value, keeping the message one line.
    const condDesc = cond.value != null
      ? `wait ${cond.until} ${JSON.stringify(String(cond.value))}`
      : `wait ${cond.until}`;
    const timer = setTimeout(() => {
      finish(err("Timeout", `${condDesc} timed out`, { kind: condDesc, elapsed_ms: timeout }));
    }, timeout);

    if (msg.request_id != null) state.waits.set(msg.request_id, () => finish(err("Other", "Wait cancelled")));
    const root = document.body || document.documentElement;

    switch (cond.until) {
      case "selector": {
        // Validate the selector once: an invalid one throws a SyntaxError, which
        // must be a typed InvalidArgument, not a wait that runs to its full
        // timeout. Past this guard the selector is known-valid, so the observer's
        // re-query cannot throw.
        let initial;
        try {
          initial = document.querySelector(cond.value);
        } catch {
          // `finish` resolves the wait with this value as-is — the Rust side
          // reads it like the `Timeout` branch does (`finish(err(...))`), a bare
          // error object, NOT wrapped in `{ error }`. Wrapping it made the
          // unrecognized shape parse as success, so an invalid selector reported
          // the wait satisfied instead of a typed InvalidArgument.
          return finish(err("InvalidArgument", `Invalid CSS selector: ${JSON.stringify(cond.value)}`));
        }
        // Shadow-PIERCING, like the `--include text` capture, `find`, and `wait
        // text`: a selector for an element inside an open shadow root must
        // satisfy the wait, not time out on an element the agent's capture
        // already indexed. The light-DOM query runs first (the common case, and
        // the selector is known-valid past the guard above); the shadow walk
        // runs only on a miss, so a shadow-free page pays nothing extra.
        const matchesDeep = () =>
          !!document.querySelector(cond.value) ||
          queryAllDeepMulti([cond.value], document, { hosts: SHADOW_HOST_BUDGET }).some(
            (m) => m.length,
          );
        if (initial || matchesDeep()) return finish({ success: true });
        observer = new MutationObserver(() => {
          if (matchesDeep()) finish({ success: true });
        });
        // `attributes: true` as well as `childList`: a selector can start
        // matching not only when a node is inserted but when an existing node
        // gains a class/attribute (`.active`, `[aria-expanded=true]`, …) — an
        // attribute mutation the childList-only observer would never see, timing
        // the wait out even though the element now matches.
        observer.observe(root, { childList: true, subtree: true, attributes: true });
        // A MutationObserver cannot see a property/state change — `el.checked =
        // true`, `el.disabled = false`, a `.value` edit — because those fire no
        // mutation, so a state pseudo-class (`:checked`, `:disabled`, `:valid`,
        // `:focus`) would run to the full timeout though it already matches; and
        // the observer watches only the light tree, so a match appearing inside
        // an open shadow root is invisible to it as well. Poll alongside to
        // catch both within one interval (`matchesDeep` pierces shadow); the
        // observer still gives instant response to light-DOM structural and
        // attribute changes.
        pollTimer = setInterval(() => {
          if (matchesDeep()) finish({ success: true });
        }, 100);
        break;
      }
      case "text": {
        // Match like `find --text` and the `--include text` capture:
        // case-INSENSITIVE and shadow-PIERCING, so `wait text submit` matches a
        // "Submit" button and text that lives only inside an open shadow root
        // unblocks the wait. Raw `innerText` alone is case-sensitive and stops at
        // the shadow boundary, diverging from how the agent's other text matching
        // behaves. The fast light-DOM check runs first (the common case); the
        // shadow-aware walk runs only when it misses, so a page without
        // shadow-only text pays nothing extra.
        // Collapse whitespace too, like the DOM snapshot's element text that
        // `find --text` matches (`(el.innerText||…).replace(/\s+/g," ")`): a
        // `<button>Pay<br>now</button>` whose innerText is "Pay\nnow" must match
        // `wait text "pay now"`, exactly as `find --text "pay now"` already does.
        const needle = cond.value.toLowerCase();
        const collapse = (s) => s.replace(/\s+/g, " ").trim().toLowerCase();
        const hasText = () =>
          collapse(document.body?.innerText || "").includes(needle) ||
          collapse(bodyTextWithShadow()).includes(needle);
        if (hasText()) {
          return finish({ success: true });
        }
        observer = new MutationObserver(() => {
          if (hasText()) finish({ success: true });
        });
        // `attributes` too: `innerText` gains the text when an element stops being
        // `display:none` via a style/class change — an attribute mutation, not a
        // childList/characterData one. The poll alongside catches visibility driven
        // by a stylesheet rule, which fires no mutation at all — the same
        // belt-and-suspenders the selector wait uses for state it can't observe.
        observer.observe(root, {
          childList: true,
          subtree: true,
          characterData: true,
          attributes: true,
        });
        pollTimer = setInterval(() => {
          if (hasText()) finish({ success: true });
        }, 100);
        break;
      }
      // No `navigation` case: both modes settle a navigation wait OUTSIDE the
      // bridge (headless `do_wait`, the SW's `handleWait`) and never send it
      // here, so the bridge serves only selector / text / idle.
      case "idle":
      default:
        observer = new MutationObserver(() => {
          if (idleTimer) clearTimeout(idleTimer);
          idleTimer = setTimeout(() => finish({ success: true }), 500);
        });
        // Watch attributes and character data as well as node insertion: a page
        // still mutating only class/attribute (a spinner toggling `aria-busy`) or
        // text (a live counter) is NOT idle, and a childList-only observer would
        // declare it settled after the first 500ms quiet window.
        observer.observe(root, {
          childList: true,
          subtree: true,
          attributes: true,
          characterData: true,
        });
        idleTimer = setTimeout(() => finish({ success: true }), 500);
    }
  }

  // ── DOM property helpers ─────────────────────────────────────────────────

  // One deep, budgeted lookup behind every `dom get-*`/`set-*` selector: the
  // element index and `wait selector` pierce open shadow roots, so the DOM
  // selector surface does too — a web component's field is readable and
  // writable without falling back to eval. Per-root matching (light DOM
  // first, then each open shadow root in document order), the same
  // budget-bounded traversal the capture uses.
  function queryDeepOrErr(selector) {
    const budget = { hosts: SHADOW_HOST_BUDGET, truncated: false };
    try {
      return {
        all: queryAllDeepMulti([selector], document, budget)[0],
        truncated: budget.truncated,
      };
    } catch {
      // An invalid CSS selector throws a SyntaxError. Surface it as a typed
      // InvalidArgument instead of letting it propagate — in browser mode an
      // uncaught throw degrades to a page-response timeout, hiding the real cause.
      return {
        error: err("InvalidArgument", `Invalid CSS selector: ${JSON.stringify(selector)}`),
      };
    }
  }

  function querySelectorOrErr(selector) {
    const r = queryDeepOrErr(selector);
    if (r.error) return r;
    return r.all.length > 0 ? { el: r.all[0] } : { error: selectorNotFound(selector) };
  }

  // The strict-selector contract for WRITES (`frame url`, `tab find`,
  // `find --click`): a `dom set-*` whose selector matches several elements
  // would silently mutate whichever matched first — one row of a hundred,
  // with a bare success and no signal the others existed. Require a unique
  // match ACROSS shadow boundaries (a light-DOM element and a shadow twin
  // sharing the selector are two candidates, not a unique hit) and name the
  // count; reads keep standard first-match semantics (recoverable, and the
  // value identifies what was read).
  function uniqueSelectorOrErr(selector) {
    const r = queryDeepOrErr(selector);
    if (r.error) return r;
    // A budget-clipped traversal proves nothing about uniqueness — an unseen
    // shadow twin may exist past the cap, and "unique so far" would write the
    // wrong element. Writes fail honest (the same truncation the capture
    // surfaces as `shadow_truncated`); reads keep their deterministic
    // light-first first match.
    if (r.truncated) {
      return {
        error: err(
          "InvalidArgument",
          "the shadow-DOM traversal budget was exhausted before the selector's uniqueness could be established — dom set needs a unique match; target the element another way (eval)",
        ),
      };
    }
    if (r.all.length === 0) return { error: selectorNotFound(selector) };
    if (r.all.length > 1) {
      return {
        error: err(
          "InvalidArgument",
          `${r.all.length} elements match ${JSON.stringify(selector)} — dom set writes one element; refine the selector (#id, :nth-of-type(n))`,
        ),
      };
    }
    return { el: r.all[0] };
  }

  // ── Annotations ──────────────────────────────────────────────────────────

  function addAnnotations(msg) {
    document.getElementById("__webpilot_annotations")?.remove();
    const container = document.createElement("div");
    container.id = "__webpilot_annotations";
    container.style.cssText =
      "position:fixed;top:0;left:0;width:100%;height:100%;z-index:2147483647;pointer-events:none";
    for (const el of (msg.elements || [])) {
      const box = document.createElement("div");
      box.style.cssText =
        `position:fixed;left:${el.x}px;top:${el.y}px;width:${el.w}px;height:${el.h}px;border:2px solid rgba(255,0,0,0.8)`;
      const label = document.createElement("div");
      const text = String(el.index);
      label.textContent = text;
      // Keep the index on-screen at the viewport edges. The default sits just
      // above and slightly left of the box, which renders off-screen — losing
      // the number while the box still shows — for an element flush against the
      // top, left, or right edge. Clamp each axis: flip the label down into the
      // box at the top edge, in from the left, and back left when it would
      // overflow the right (the index width is estimated from the monospace
      // glyph advance plus the horizontal padding).
      const labelW = text.length * 7 + 6;
      const top = Math.max(-16, -el.y);
      let left = Math.max(-2, -el.x);
      const overflow = el.x + left + labelW - window.innerWidth;
      if (overflow > 0) left = Math.max(-el.x, left - overflow);
      label.style.cssText =
        `position:absolute;top:${top}px;left:${left}px;background:rgba(255,0,0,0.9);color:#fff;font:bold 11px/14px monospace;padding:0 3px;border-radius:2px`;
      box.appendChild(label);
      container.appendChild(box);
    }
    document.documentElement.appendChild(container);
    return { success: true, count: (msg.elements || []).length };
  }

  // ── Element screenshot ───────────────────────────────────────────────────

  // Scroll the element into view, through every container that scrolls, and
  // return its box in the document coordinates a screenshot is clipped in.
  // `restoreScroll` puts the page back afterwards.
  function revealElement(msg) {
    const r = querySelectorOrErr(msg.selector);
    if (r.error) return r.error;
    state.scrolled = [];
    for (let p = flatTreeParent(r.el); p; p = flatTreeParent(p)) {
      state.scrolled.push({ el: p, left: p.scrollLeft, top: p.scrollTop });
    }
    r.el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
    const rect = r.el.getBoundingClientRect();
    if (rect.width === 0 || rect.height === 0) {
      restoreScroll();
      return err("InvalidArgument", `${JSON.stringify(msg.selector)} matches an element that takes up no space on the page, so there is nothing to capture`);
    }
    const x = Math.floor(rect.left + scrollX);
    const y = Math.floor(rect.top + scrollY);
    return {
      x,
      y,
      width: Math.ceil(rect.right + scrollX) - x,
      height: Math.ceil(rect.bottom + scrollY) - y,
      exceeds_viewport: rect.left < 0 || rect.top < 0 || rect.right > innerWidth || rect.bottom > innerHeight,
    };
  }

  function restoreScroll() {
    for (const { el, left, top } of state.scrolled) el.scrollTo({ left, top, behavior: "instant" });
    state.scrolled = [];
    return { success: true };
  }

  // ── Storage ──────────────────────────────────────────────────────────────

  function exportStorage() {
    // Accessing `localStorage`/`sessionStorage` THROWS a SecurityError where
    // storage is disabled — a `data:` URL, a sandboxed frame, or a page with
    // storage blocked by settings. Catch it and return a clean typed error so the
    // export fails loud with an actionable reason, never the raw V8 exception
    // (which would leak this script's internal stack to the agent).
    try {
      // `Object.create(null)`, not `{}`: a page can store a key literally named
      // `__proto__` (`localStorage.setItem("__proto__", …)`), and on a plain
      // object `localObj["__proto__"] = v` hits the prototype SETTER — it sets no
      // own property, so the key vanishes from the export (a silent round-trip
      // loss). A null-prototype object has no such accessor, so every key,
      // `__proto__` included, lands as plain data and survives serialization.
      const localObj = Object.create(null);
      for (let i = 0; i < localStorage.length; i++) {
        const k = localStorage.key(i);
        if (k != null) localObj[k] = localStorage.getItem(k);
      }
      const sessionObj = Object.create(null);
      for (let i = 0; i < sessionStorage.length; i++) {
        const k = sessionStorage.key(i);
        if (k != null) sessionObj[k] = sessionStorage.getItem(k);
      }
      // Storage is origin-scoped state, so the export records WHOSE it is — the
      // import refuses to write it into a page on a different origin.
      return { origin: location.origin, localStorage: localObj, sessionStorage: sessionObj };
    } catch {
      return err(
        "Other",
        "Storage is not accessible on this page (a data: URL, a sandboxed frame, or storage disabled) — cannot export a session here",
      );
    }
  }

  function importStorage(msg) {
    // Storage is origin-scoped: writing an export taken on origin A into a
    // page on origin B would corrupt B's app state under a success status —
    // the agent believes the session is restored while the right origin got
    // nothing. An export always records its origin; enforce it when present
    // (a hand-written file may omit it, the same explicit opt-out the
    // `version` field has). Cookies are unaffected — each carries its own
    // domain and is applied through the cookie API, not the current page.
    if (msg.origin != null) {
      // An OPAQUE origin (file://, a sandboxed frame) serializes as "null" —
      // every such page shares that string while being same-origin with
      // nothing, even itself. Equality between two "null"s would write storage
      // across genuinely unrelated pages, so opaque origins are refused on
      // either side rather than matched by their serialization.
      if (msg.origin === "null" || location.origin === "null") {
        return err(
          "InvalidArgument",
          "session storage cannot be ported to or from an opaque origin (a file:// or sandboxed page)",
        );
      }
      if (msg.origin !== location.origin) {
        return err(
          "InvalidArgument",
          `session storage was exported from ${msg.origin} but the page is on ${location.origin} — navigate there before importing`,
        );
      }
    }
    // setItem throws on a full quota; count the rejects and report them typed
    // rather than letting one throw abort the rest and surface as a generic
    // exception — the agent learns it imported less than the file held.
    let total = 0;
    let failed = 0;
    // A storage map must be a plain object of string→string. A string (e.g.
    // `"abc"`) would otherwise iterate as character index keys (`0`→`"a"`),
    // silently importing garbage; a non-object is rejected outright.
    const isPlainObject = (o) => o != null && typeof o === "object" && !Array.isArray(o);
    for (const store of ["localStorage", "sessionStorage"]) {
      const o = msg[store];
      if (o != null && !isPlainObject(o)) {
        return err("InvalidArgument", `${store} must be an object of string keys and values`);
      }
    }
    // Storage values are always strings (that's all the Web Storage API holds);
    // a non-string in the file would coerce to garbage like "[object Object]",
    // so reject it rather than import a silent lie.
    for (const store of ["localStorage", "sessionStorage"]) {
      for (const v of Object.values(msg[store] || {})) {
        if (typeof v !== "string") {
          return err("InvalidArgument", `${store} values must be strings`);
        }
      }
    }
    const restore = (store, obj) => {
      for (const [k, v] of Object.entries(obj || {})) {
        total++;
        try {
          store.setItem(k, v);
        } catch {
          failed++;
        }
      }
    };
    restore(localStorage, msg.localStorage);
    restore(sessionStorage, msg.sessionStorage);
    if (failed > 0) {
      return err("Other", `${failed} of ${total} storage entries failed to set (quota?)`);
    }
    return { success: true };
  }

  // ── Element coords (drag) ────────────────────────────────────────────────

  function getElementCoords(msg) {
    const src = resolveIndex(msg.source);
    if (src.error) return src.error;
    const tgt = resolveIndex(msg.target);
    if (tgt.error) return tgt.error;
    // Bring BOTH endpoints into view — scrolling only the source would leave a
    // far-down or differently-scrolled target off-screen, and the CDP release
    // would then land in empty space while the command still "succeeded".
    // Scroll the target last (it's where the drop must register), then read
    // both rects in the final scroll position.
    src.el.scrollIntoView({ block: "center", behavior: "instant" });
    tgt.el.scrollIntoView({ block: "center", behavior: "instant" });
    const sr = src.el.getBoundingClientRect();
    const tr = tgt.el.getBoundingClientRect();
    const sx = sr.left + sr.width / 2;
    const sy = sr.top + sr.height / 2;
    const tx = tr.left + tr.width / 2;
    const ty = tr.top + tr.height / 2;
    // If the two centres can't share the viewport (different scroll containers,
    // or too far apart for one gesture), a coordinate drag would miss. Fail
    // loud instead of reporting a success that did nothing.
    // Half-open bounds: the viewport spans pixels [0, innerWidth) × [0,
    // innerHeight), so a centre exactly on `innerWidth`/`innerHeight` (an element
    // straddling the right/bottom edge) is OUTSIDE the hit-test region — CDP would
    // dispatch the drag onto nothing. Reject it here rather than miss silently.
    const inView = (x, y) => x >= 0 && y >= 0 && x < innerWidth && y < innerHeight;
    if (!inView(sx, sy) || !inView(tx, ty)) {
      return err(
        "InvalidArgument",
        "drag source and target can't share the viewport — they are in different scroll containers or too far apart to drag in one gesture",
      );
    }
    return { source: { x: sx, y: sy }, target: { x: tx, y: ty }, viewport: viewportSize() };
  }

  // ── Dispatcher ───────────────────────────────────────────────────────────

  function handle(msg) {
    if (msg.snapshot_id != null && msg.snapshot_id !== state.snapshotId) {
      return staleSnapshot(msg.action?.index ?? msg.index ?? msg.source ?? 0);
    }
    switch (msg.type) {
      case "extractDom":
        return extractDom(msg.options || {});
      case "extractText": {
        // Capped here, in the one place both modes share, so a giant page
        // costs the same bounded tokens everywhere (codepoint-safe). `truncated`
        // tells the agent the page has more text than shown — without it a clip
        // is silent and the visible prefix reads as the whole page.
        const full = bodyTextWithShadow();
        const text = clip(full, 50000);
        return {
          text,
          truncated: text !== full,
          url: location.href,
          title: document.title,
        };
      }
      case "prepareClick":
        return prepareClick(msg);
      case "finishClick":
        return finishClick();
      case "clearPointer":
        finishClick();
        state.pointerEffects = null;
        return { success: true };
      case "executeAction":
        return executeAction(msg.action);
      case "prepareType":
        return prepareType(msg.action);
      case "cancelWait":
        state.waits.get(msg.request_id)?.();
        return { success: true };
      case "wait":
        return new Promise((resolve) => handleWait(msg, resolve));
      case "prepareUpload": {
        // Stash the EXACT snapshot element (resolveIndex → object identity, so a
        // stale index is a typed StaleSnapshot here) for a CDP objectId handoff.
        // No DOM-visible marker and no document-order re-query, so a page can
        // neither observe nor redirect the target between resolve and the
        // file-set sink; the direct reference also reaches a file input inside
        // an open shadow root, which a document-root selector cannot.
        // `requireActionable: false` — the standard upload UX hides the input, and
        // it sets over CDP regardless of paint; the `type === "file"` guard below
        // still rejects anything that isn't an actual file input.
        const r = resolveIndex(msg.index, { requireActionable: false });
        if (r.error) return r.error;
        const el = r.el;
        if (!(el instanceof HTMLInputElement) || el.type !== "file") {
          return err(
            "InvalidArgument",
            `[${msg.index}] is not a file input — upload targets <input type=file>`,
            { index: msg.index },
          );
        }
        state.uploadTarget = el;
        return { success: true };
      }
      case "clearUpload": {
        state.uploadTarget = null;
        return { success: true };
      }
      case "setHtml": {
        const r = uniqueSelectorOrErr(msg.selector);
        if (r.error) return r.error;
        // A page enforcing Trusted Types (`require-trusted-types-for 'script'`,
        // deployed by GitHub/Google and others) makes `innerHTML = <string>` throw
        // a TypeError. Surface it as a typed InvalidArgument (exit 7) — the same
        // guard `setAttr` has below — instead of letting it propagate as an
        // untyped `Other` with a raw V8 stack (headless), or an uncaught throw
        // that closes the message port and stalls the command for the full send
        // timeout (browser).
        try {
          r.el.innerHTML = msg.value;
        } catch (e) {
          return err(
            "InvalidArgument",
            `set-html rejected by the page (Trusted Types or CSP): ${clip(String((e && e.message) || e), 200)}`,
          );
        }
        return { success: true };
      }
      case "setText": {
        const r = uniqueSelectorOrErr(msg.selector);
        if (r.error) return r.error;
        r.el.textContent = msg.value;
        return { success: true };
      }
      case "setAttr": {
        const r = uniqueSelectorOrErr(msg.selector);
        if (r.error) return r.error;
        // An invalid attribute name (a space, a leading digit, other illegal
        // characters) makes `setAttribute` throw an `InvalidCharacterError`
        // DOMException. Surface it as a typed `InvalidArgument` (exit 7) — the
        // way the selector path already types its failures — instead of letting
        // it propagate as an untyped `Other` (exit 1, headless) / unhandled
        // rejection (browser).
        try {
          r.el.setAttribute(msg.attr, msg.value);
        } catch {
          return err("InvalidArgument", `Invalid attribute name: ${msg.attr}`);
        }
        return { success: true };
      }
      case "getHtml": {
        const r = querySelectorOrErr(msg.selector);
        if (r.error) return r.error;
        return { success: true, value: r.el.innerHTML };
      }
      case "getText": {
        const r = querySelectorOrErr(msg.selector);
        if (r.error) return r.error;
        return { success: true, value: r.el.textContent };
      }
      case "getAttr": {
        const r = querySelectorOrErr(msg.selector);
        if (r.error) return r.error;
        return { success: true, value: r.el.getAttribute(msg.attr) };
      }
      case "exportStorage":
        return exportStorage();
      case "importStorage":
        return importStorage(msg);
      case "addAnnotations":
        return addAnnotations(msg);
      case "removeAnnotations":
        document.getElementById("__webpilot_annotations")?.remove();
        return { success: true };
      case "revealElement":
        return revealElement(msg);
      case "restoreScroll":
        return restoreScroll();
      case "getElementCoords":
        return getElementCoords(msg);
      case "ping":
        return { ok: true, url: location.href, title: document.title };
      default:
        return err("Other", `Unknown message type: ${msg.type}`);
    }
  }

  // ── Public binding ───────────────────────────────────────────────────────

  window.__webpilot_handle = handle;

  // Extension content-script mode: bridge `chrome.runtime.sendMessage` to
  // `__webpilot_handle`. The listener is replaced on every injection so that
  // SPA-induced bfcache/restore cycles cannot leave a stale listener attached.
  if (typeof chrome !== "undefined" && chrome.runtime?.onMessage) {
    if (window.__webpilot_listener) {
      try {
        chrome.runtime.onMessage.removeListener(window.__webpilot_listener);
      } catch {}
    }
    window.__webpilot_listener = (msg, _sender, sendResponse) => {
      const result = handle(msg);
      if (result && typeof result.then === "function") {
        result.then(sendResponse);
        return true;
      }
      sendResponse(result);
      return false;
    };
    chrome.runtime.onMessage.addListener(window.__webpilot_listener);
  }
})();
