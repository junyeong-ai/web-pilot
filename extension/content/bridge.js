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
      // The controls of the newest snapshot by number, from `firstIndex` on, what the
      // agent was told about each it saw, and the numbers the frames read with this one
      // hold.
      snapshot: null,
      snapshotId: null,
      firstIndex: 1,
      observed: new Map(),
      frames: [],
      // The text of the page at the agent's last command, for `wait change`, and when
      // that was.
      lastText: null,
      lastTextAt: null,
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

  // `clip` for text an agent reads, where a cut must show.
  const shorten = (s, n) => {
    const kept = clip(s, n);
    return kept === s ? s : `${kept}…`;
  };

  const oneLine = (s) => s.trim().replace(/\s+/g, " ");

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
      for (const host of r.querySelectorAll("*")) {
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
    const budget = { hosts: SHADOW_HOST_BUDGET, truncated: false };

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
    // Numbers follow the order the page reads in, not the order the three passes ran.
    const places = new Map(all.map((el) => [el, placeOf(el)]));
    all.sort((a, b) => inReadingOrder(places.get(a), places.get(b)));
    return { all, shadowTruncated: budget.truncated };
  }

  // Where `el` stands in the flat tree, the outermost first: for each shadow tree and
  // slot around it, the node that holds it in the tree outside, and then `el` itself.
  // Nodes of two trees have no order to ask for: `compareDocumentPosition` answers with
  // one that changes from call to call.
  function placeOf(el) {
    const place = [el];
    for (let node = el, parent; (parent = flatTreeParent(node)); node = parent) {
      if (parent.getRootNode() !== node.getRootNode()) place.unshift(parent);
    }
    return place;
  }

  function inReadingOrder(a, b) {
    const apart = a.findIndex((node, i) => node !== b[i]);
    if (apart < 0) return -1;
    if (apart === b.length) return 1;
    return a[apart].compareDocumentPosition(b[apart]) & Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1;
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
    const el = snap[index - state.firstIndex];
    if (!el) return { error: elementNotFound(index, state.firstIndex + snap.length - 1) };
    // `requireActionable` is relaxed ONLY for the upload sink: a file input is
    // uploadable over CDP while unpainted, and pages hide it (`readPage`), so it
    // resolves on identity + liveness alone. Every other action keeps the gate: a
    // click/type/drag on a now-hidden element is a `StaleSnapshot`, never a blind act.
    if (!el.isConnected || (requireActionable && !isActionable(el))) {
      return { error: staleSnapshot(index) };
    }
    const observed = state.observed.get(el);
    if (observed && JSON.stringify(observed) !== JSON.stringify(identityOf(el))) {
      return { error: staleSnapshot(index) };
    }
    return { el };
  }

  // What makes `el` the control the agent was shown, beyond being the same node: a
  // page can turn one button into another in place.
  function identityOf(el) {
    return { role: semanticRole(el), name: accessibleName(el), href: linkDestination(el), type: el.type };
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

  // Where a link leads, for an agent to read: from the root of the site when it stays
  // there. An empty one leads to the page itself and stays empty.
  function shortDestination(el) {
    const written = el.getAttribute("href");
    if (!written || written.startsWith("#")) return written;
    const url = URL.parse(el.href, location.href);
    if (!url) return written;
    return url.origin === location.origin ? url.href.slice(url.origin.length) : url.href;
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

  // The text of the elements an ARIA attribute names. An IDREF is scoped to the
  // element's own tree, so a control in a shadow root is described in that root.
  function referencedText(el, attribute) {
    const ids = el.getAttribute(attribute)?.trim();
    if (!ids) return "";
    const scope = el.getRootNode();
    if (typeof scope.getElementById !== "function") return "";
    return oneLine(ids.split(/\s+/).map((id) => scope.getElementById(id)?.textContent ?? "").join(" "));
  }

  // What a `<label>` says, without what the fields inside it hold: a `<select>` would
  // add every option.
  function labelText(label) {
    const read = (node) => {
      if (node.nodeType === Node.TEXT_NODE) return node.data;
      if (["SELECT", "TEXTAREA", "BUTTON", "STYLE", "SCRIPT"].includes(node.tagName)) return " ";
      return [...node.childNodes].map(read).join("");
    };
    return oneLine(read(label));
  }

  // The label of `el`, in the order ARIA ranks its sources.
  function resolveLabel(el) {
    const label = referencedText(el, "aria-labelledby") || el.getAttribute("aria-label")?.trim();
    if (label) return shorten(label, 80);
    // `labels` covers the elements HTML lets a label name; a custom one is found by
    // the label's `for`, in its own tree, or by the label around it.
    const element = el.labels?.[0] ?? (el.id && el.getRootNode().querySelector(`label[for="${CSS.escape(el.id)}"]`)) ?? null;
    const text = labelText(element || el.closest("label") || document.createElement("label"));
    return text ? shorten(text, 80) : null;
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
  // `shadow_truncated` and the network monitor's cap).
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

  // The open dialog in front, when nothing else in view takes a press: what has to be
  // dealt with first. A press decides, not the markup, which pages put on panels that
  // block nothing and leave off dialogs that do.
  function blockingDialog(controls) {
    const inView = (el) => {
      const r = el.getBoundingClientRect();
      const box = { left: Math.max(r.left, 0), top: Math.max(r.top, 0), right: Math.min(r.right, innerWidth), bottom: Math.min(r.bottom, innerHeight) };
      return box.right > box.left && box.bottom > box.top ? box : null;
    };
    const inFront = (el) => {
      const box = isRendered(el) && inView(el);
      const hit = box && deepElementFromPoint((box.left + box.right) / 2, (box.top + box.bottom) / 2);
      return !!hit && composedContains(el, hit);
    };
    const [open] = queryAllDeepMulti(['dialog[open], [role~="dialog"], [role~="alertdialog"], [aria-modal="true"]'], document, { hosts: SHADOW_HOST_BUDGET });
    const dialog = open.findLast(inFront);
    if (!dialog) return null;
    const around = controls.filter((el) => !composedContains(dialog, el)).map(pressTarget).filter(inView);
    return around.length > 0 && around.every((el) => isOccluded(el, el.getBoundingClientRect())) ? dialog : null;
  }

  // ── Reading the page ─────────────────────────────────────────────────────

  // Elements with nothing to read inside. A form control is read as the control it
  // is, and a picture as what its author says it shows.
  const UNREAD_TAGS = new Set([
    "SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE", "SELECT", "TEXTAREA", "INPUT", "DATALIST",
    "OBJECT", "EMBED", "AUDIO", "PROGRESS", "METER",
  ]);

  // How many lines a table cell may have for its row to read as one.
  const CELL_LINES = 3;

  // How much of a control's own text goes into its description. One that says more is
  // read as the text it is.
  const TEXT_LIMIT = 300;

  function flatTreeChildren(node) {
    if (node.shadowRoot) return node.shadowRoot.childNodes;
    if (node.localName === "slot") {
      const assigned = node.assignedNodes();
      if (assigned.length > 0) return assigned;
    }
    return node.childNodes;
  }

  // What stands in the text for an element that shows something other than text.
  function pictureText(el) {
    const tag = el.tagName;
    if (tag === "CANVAS" || tag === "VIDEO") {
      const { width, height } = el.getBoundingClientRect();
      return `(${tag.toLowerCase()} ${Math.round(width)}x${Math.round(height)})`;
    }
    const label = (el.getAttribute("aria-label") ?? (tag === "IMG" ? el.alt : el.querySelector("title")?.textContent)) || el.title;
    return label?.trim() ? `(image: ${clip(label.trim().replace(/\s+/g, " "), 120)})` : "";
  }

  // The page as it reads, top to bottom, in lines of `{ parts, heading, iframe }`. A
  // part is text, or the number `numbers` gives a control, at the place it stands.
  // `root` is the element to read, the body when there is none.
  // What sits side by side shares a line, which is what makes a table row, a toolbar
  // or a label and its field read as one. With `area`, a rectangle of the viewport,
  // only what shows in it is read: what an element scrolls out of its box does not.
  function readLines({ root, area, numbers = new Map(), columnGap }) {
    const range = document.createRange();
    const within = (r, region) =>
      !region || (r.top < region.bottom && r.bottom > region.top && r.left < region.right && r.right > region.left);
    const reading = { lines: [], listed: [] };

    // Controls that hold what follows them, such as a clickable card with buttons
    // of its own, and the element each unpainted one (a hidden file input, a
    // checkbox only its label draws) is listed in.
    const holders = new Set();
    const unpainted = new Map();
    for (const el of numbers.keys()) {
      for (let p = flatTreeParent(el); p && !holders.has(p); p = flatTreeParent(p)) holders.add(p);
      if (el.getClientRects().length > 0) continue;
      let host = paintedLabel(el) ?? flatTreeParent(el);
      while (host && host.getClientRects().length === 0) host = flatTreeParent(host);
      if (host) unpainted.set(host, [...(unpainted.get(host) ?? []), el]);
    }

    const row = (parts, rects, extra) => ({ parts, first: rects[0], last: rects.at(-1), wrapped: rects.length > 2, ...extra });

    // Put `next` on the end of `line`, `gap` apart, or else by a space where the
    // page leaves room between them.
    const join = (line, next, gap) => {
      const apart = line.last && next.first && next.first.left - line.last.right > 2;
      const control = typeof line.parts.at(-1) === "number" || typeof next.parts[0] === "number";
      line.parts.push(gap ?? (apart || control ? " " : ""), ...next.parts);
      line.first ??= next.first;
      line.last = next.last ?? line.last;
      line.wrapped ||= next.wrapped;
      line.heading ??= next.heading;
      line.preserved ||= next.preserved;
    };

    const beside = (a, b) => {
      if (!a.last || !b.first || a.wrapped || b.wrapped || a.iframe || b.iframe) return false;
      const overlap = Math.min(a.last.bottom, b.first.bottom) - Math.max(a.last.top, b.first.top);
      return overlap * 2 > Math.min(a.last.height, b.first.height) &&
        (b.first.left >= a.last.right - 2 || b.first.right <= a.last.left + 2);
    };

    // Lay the lines of several neighbours out after one another. `run` is the line
    // inline content goes on to, `alone` the one a neighbour may still sit beside.
    const layOut = () => {
      const lines = [];
      let run = null;
      let alone = null;
      return {
        lines,
        add(next, inline) {
          if (next.length === 0) return;
          if (inline && run) {
            join(run, next[0]);
            lines.push(...next.slice(1));
            run = lines.at(-1);
            if (next.length > 1) alone = null;
            return;
          }
          if (next.length === 1 && alone && beside(alone, next[0])) {
            const text = typeof alone.parts.at(-1) === "string" && typeof next[0].parts[0] === "string";
            join(alone, next[0], text ? columnGap : " ");
          } else {
            lines.push(...next);
            alone = next.length === 1 ? next[0] : null;
          }
          run = inline ? lines.at(-1) : null;
        },
        space() {
          run?.parts.push(" ");
        },
      };
    };

    // The lines of preformatted text from the first to the last one in the region.
    const preservedRows = (node, region) => {
      const starts = [0];
      for (let at = node.data.indexOf("\n"); at >= 0; at = node.data.indexOf("\n", at + 1)) starts.push(at + 1);
      const rectOf = (i) => {
        range.setStart(node, starts[i]);
        range.setEnd(node, Math.max(starts[i], (starts[i + 1] ?? node.length + 1) - 1));
        return range.getBoundingClientRect();
      };
      const firstWhere = (holds) => {
        let low = 0;
        let high = starts.length;
        while (low < high) {
          const middle = (low + high) >> 1;
          if (holds(rectOf(middle))) high = middle;
          else low = middle + 1;
        }
        return low;
      };
      const from = region ? firstWhere((r) => r.bottom > region.top) : 0;
      const to = region ? firstWhere((r) => r.top >= region.bottom) : starts.length;
      const rows = [];
      for (let i = from; i < to; i++) {
        const text = node.data.slice(starts[i], (starts[i + 1] ?? node.length + 1) - 1).trimEnd();
        rows.push({ parts: [text], preserved: true });
      }
      return rows;
    };

    const textRows = (node, { style, region }) => {
      range.selectNodeContents(node);
      const rects = [...range.getClientRects()];
      if (!rects.some((r) => within(r, region))) return [];
      if (node.data.includes("\n") && !/^(normal|nowrap)$/.test(style.whiteSpace)) return preservedRows(node, region);
      return [row([node.data.replace(/\s+/g, " ")], rects)];
    };

    const controlRow = (el, holds = false) => {
      reading.listed.push({ el, holds });
      return row([numbers.get(el)], [pressTarget(el).getBoundingClientRect()]);
    };

    const pageClips = getComputedStyle(document.documentElement).overflow !== "visible";

    // The part of `region` that shows in `el`, whose box may scroll or cut off what it
    // holds. The body leaves that to the viewport while the root does not clip.
    const shownIn = (el, style, box, region) => {
      if (!region || style.display === "inline" || style.display === "contents" || (el === document.body && !pageClips)) return region;
      const [x, y] = [style.overflowX !== "visible", style.overflowY !== "visible"];
      return {
        left: x ? Math.max(region.left, box.left) : region.left,
        right: x ? Math.min(region.right, box.right) : region.right,
        top: y ? Math.max(region.top, box.top) : region.top,
        bottom: y ? Math.min(region.bottom, box.bottom) : region.bottom,
      };
    };

    // `seen` says whether text shows here, and `region` the part of the area that does.
    // `clipped` is set inside a box that clips its content away, such as a collapsed
    // section, which only a box positioned against something outside it escapes:
    // "static" until one it contains could be. `anchored` is the region of such a box.
    const readElement = (el, style, { seen, clipped, region, anchored }) => {
      if (style.display === "none" || (UNREAD_TAGS.has(el.tagName) && !numbers.has(el))) return [];
      if (style.display !== "contents" && !el.checkVisibility()) return [];
      if (el.tagName === "BR") return [{ parts: [] }, { parts: [] }];
      if (parseFloat(style.opacity) <= 0) seen = false;
      const positioned = style.position !== "static";
      if (style.position === "fixed" || (style.position === "absolute" && clipped === "static")) clipped = null;
      else if (clipped && positioned) clipped = "positioned";
      if (style.position === "fixed") region = area;
      else if (style.position === "absolute") region = anchored;
      const inArea = (r) => within(r, region);
      const box = el.getBoundingClientRect();
      if (!clipped && style.display !== "inline" && style.overflow !== "visible" && (box.width <= 1 || box.height <= 1)) {
        clipped = positioned ? "positioned" : "static";
      }
      const shows = seen && !clipped && style.visibility === "visible";

      if (el.tagName === "IFRAME" || el.tagName === "FRAME") {
        return shows && box.width >= 5 && box.height >= 5 && inArea(box) ? [{ parts: [], iframe: iframeView(el, box, region) }] : [];
      }
      if (numbers.has(el)) {
        const holds = holders.has(el) || CONTAINER_ROLES.has(semanticRole(el)) || paintedText(el).length > TEXT_LIMIT;
        if (!holds) return inArea(pressTarget(el).getBoundingClientRect()) ? [controlRow(el)] : [];
      } else if (["IMG", "CANVAS", "VIDEO", "svg"].includes(el.tagName) || el.getAttribute("role") === "img") {
        const text = shows && inArea(box) ? pictureText(el) : "";
        return text ? [row([text], [box])] : [];
      }

      const own = layOut();
      if (numbers.has(el) && inArea(box)) own.add([controlRow(el, true)], false);
      // A label a field already goes by is not read again beside it.
      const named = el.tagName === "LABEL" && numbers.has(el.control) && inArea(pressTarget(el.control).getBoundingClientRect()) &&
        accessibleName(el.control).includes(labelText(el));
      const inner = shownIn(el, style, box, region);
      const context = { seen: seen && !named, clipped, style, region: inner, anchored: positioned ? inner : anchored };
      if (style.display === "table-row") own.add(tableRow(el, context), false);
      else readChildren(el, context, own);
      for (const control of unpainted.get(el) ?? []) {
        if (inArea(box)) own.add([controlRow(control)], true);
      }
      const level = /^H[1-6]$/.test(el.tagName) ? Number(el.tagName[1])
        : el.getAttribute("role") === "heading" ? Number(el.getAttribute("aria-level")) || 2 : 0;
      if (level) for (const line of own.lines) line.heading ??= Math.min(level, 6);
      // A mark without text, such as a status icon, tells its meaning in its tooltip.
      if (own.lines.length === 0 && el.title && shows && inArea(box) && !el.textContent.trim()) return [row([pictureText(el)], [box])];
      return own.lines;
    };

    const readChildren = (el, context, into) => {
      const { seen, clipped, style } = context;
      for (const child of flatTreeChildren(el)) {
        if (child.nodeType === Node.TEXT_NODE) {
          if (!seen || clipped || style.visibility !== "visible") continue;
          if (!child.data.trim() && !(child.data.includes("\n") && style.whiteSpace.startsWith("pre"))) into.space();
          else into.add(textRows(child, context), true);
        } else if (child.nodeType === Node.ELEMENT_NODE) {
          const childStyle = getComputedStyle(child);
          const { display } = childStyle;
          const lines = readElement(child, childStyle, context);
          const inline = display === "contents" || display === "inline" || (display.startsWith("inline") && lines.length === 1);
          into.add(lines, inline && !lines.some((line) => line.iframe));
        }
      }
    };

    // A table row is one line, as long as its cells are short: a page laid out with
    // a table has whole sections in them.
    const tableRow = (el, context) => {
      const cells = [...flatTreeChildren(el)].filter((c) => c.nodeType === Node.ELEMENT_NODE).map((c) => readElement(c, getComputedStyle(c), context));
      if (cells.some((c) => c.length > CELL_LINES || c.some((line) => line.iframe || line.preserved))) return cells.flat();
      while (cells.length > 0 && cells.at(-1).length === 0) cells.pop();
      if (cells.length === 0) return [];
      const line = { parts: [] };
      cells.forEach((cell, i) => {
        if (i > 0) line.parts.push(columnGap);
        cell.forEach((part, j) => join(line, part, j > 0 ? " " : ""));
      });
      return [line];
    };

    const top = root ?? document.body;
    const all = top ? readElement(top, getComputedStyle(top), { seen: true, clipped: null, region: area, anchored: area }) : [];
    for (const { parts, heading, iframe, preserved } of all) {
      const merged = [];
      for (const part of parts) {
        if (typeof part === "string" && typeof merged.at(-1) === "string") merged[merged.length - 1] += part;
        else merged.push(part);
      }
      const tidy = preserved ? merged : merged.map((part, i) => {
        if (typeof part !== "string") return part;
        let text = part.replace(/[^\S\t]+/g, " ").replace(/ ?\t ?/g, "\t");
        if (i === 0) text = text.trimStart();
        if (i === merged.length - 1) text = text.trimEnd();
        return text;
      });
      const kept = tidy.filter((part) => part !== "");
      if (kept.length > 0 || iframe) reading.lines.push({ parts: kept, heading, iframe });
    }
    return reading;
  }

  // The frame inside an `<iframe>`, for the transport to read on with: its position
  // among the frames of this window, which the frame finds itself at too, where its
  // viewport starts in this one, and the part of it that `area` shows.
  function iframeView(el, box, area) {
    const style = getComputedStyle(el);
    const scaleX = box.width / el.offsetWidth;
    const scaleY = box.height / el.offsetHeight;
    const x = box.left + (el.clientLeft + parseFloat(style.paddingLeft)) * scaleX;
    const y = box.top + (el.clientTop + parseFloat(style.paddingTop)) * scaleY;
    return {
      url: clip(el.src || "", 2048),
      title: clip(accessibleName(el), 120),
      position: framePosition(window, el.contentWindow),
      loads: iframeLoads(el, box),
      x,
      y,
      scale_x: scaleX,
      scale_y: scaleY,
      area: area && {
        left: (area.left - x) / scaleX,
        top: (area.top - y) / scaleY,
        right: (area.right - x) / scaleX,
        bottom: (area.bottom - y) / scaleY,
      },
    };
  }

  // When a document comes in place of the empty one every iframe starts with: "now",
  // "later" where Chrome puts it off until the iframe is near the view, or never, null.
  function iframeLoads(el, box) {
    const names = el.hasAttribute("srcdoc") || (el.getAttribute("src")?.trim() && !/^(about:blank|javascript:)/.test(el.src));
    if (!names) return null;
    const inView = box.top < innerHeight && box.bottom > 0 && box.left < innerWidth && box.right > 0;
    return el.loading === "lazy" && !inView ? "later" : "now";
  }

  // Where `frame` is among the frames of `holder`, or -1: a window does not list the
  // frames in its shadow trees.
  function framePosition(holder, frame) {
    for (let i = 0; i < holder.length; i++) if (holder[i] === frame) return i;
    return -1;
  }

  // Which of this window's frames a key goes into, or a press at `point`, and where in
  // it: -1 when none does.
  function pressedFrame(point) {
    const el = point ? deepElementFromPoint(point.x, point.y) : deepActiveElement();
    if (!el?.contentWindow) return { position: -1 };
    const { position, x, y, scale_x, scale_y } = iframeView(el, el.getBoundingClientRect());
    return { position, point: point && { x: (point.x - x) / scale_x, y: (point.y - y) / scale_y } };
  }

  // What a field holds. A password stays out of what an agent reads.
  function fieldValue(el) {
    if (el.isContentEditable) return el.innerText.trim().replace(/\s+/g, " ");
    if (el.type === "file") return [...el.files].map((file) => file.name).join(", ");
    if (!["INPUT", "TEXTAREA", "SELECT"].includes(el.tagName)) return "";
    return ["password", "checkbox", "radio", "submit", "button", "reset", "image"].includes(el.type) ? "" : el.value;
  }

  // What `el` paints to be read as, its value aside.
  function paintedText(el, role = semanticRole(el)) {
    if (el.tagName === "INPUT") {
      if (["submit", "button", "reset"].includes(el.type)) return el.value;
      return el.type === "image" ? el.alt : "";
    }
    if (el.isContentEditable || ["TEXTAREA", "SELECT"].includes(el.tagName) || CONTAINER_ROLES.has(role)) return "";
    return el.innerText || el.textContent || "";
  }

  // Everything the agent is told about control `el`, which it knows by `index`. Absent
  // facts are left out; of the two-sided ones, such as `checked`, `false` is a fact.
  function describeControl(el, index, { bounds, occlusion, holds, focused, added, behind }) {
    const tag = el.tagName.toLowerCase();
    const role = semanticRole(el);
    const pressed = pressTarget(el);
    const rect = pressed.getBoundingClientRect();
    const options = extractOptions(el, tag);
    const twoSided = (name) => ({ true: true, false: false })[el.getAttribute(name)];
    const present = (text) => text || undefined;
    return Object.fromEntries(Object.entries({
      index,
      tag,
      // Shown, never used to find the element again, so any id will do.
      id: present(clip(el.id, 50)),
      role: present(role),
      text: shorten(oneLine(paintedText(el, role)), TEXT_LIMIT),
      name: present(accessibleName(el)),
      container: holds || undefined,
      value: present(shorten(fieldValue(el), TEXT_LIMIT)),
      placeholder: present(shorten(el.placeholder, 80)),
      href: el.hasAttribute("href") ? clip(shortDestination(el), 256) : undefined,
      input_type: tag === "input" ? el.type : undefined,
      disabled: isDisabled(el),
      focused,
      checked: el.type === "checkbox" || el.type === "radio" ? el.checked : twoSided("aria-checked"),
      expanded: twoSided("aria-expanded"),
      selected: twoSided("aria-selected"),
      required: el.required || undefined,
      readonly: el.readOnly || undefined,
      label: present(resolveLabel(el)),
      options: options?.list,
      options_truncated: options?.truncated || undefined,
      landmark: present(findLandmark(el)),
      in_viewport: rect.top < innerHeight && rect.bottom > 0 && rect.left < innerWidth && rect.right > 0,
      autocomplete: present(clip(el.getAttribute("autocomplete"), 32)),
      form_id: present(clip(el.closest("form")?.id, 50)),
      description: present(shorten(referencedText(el, "aria-describedby"), 120)),
      occluded: (occlusion && isOccluded(pressed, rect)) || undefined,
      bounds: bounds
        ? { x: Math.round(rect.x), y: Math.round(rect.y), w: Math.round(rect.width), h: Math.round(rect.height) }
        : undefined,
      transparent: (isTransparent(el) && !paintedLabel(el)) || undefined,
      behind_dialog: behind || undefined,
      is_new: added || undefined,
    }).filter(([, value]) => value !== undefined));
  }

  // How much text of a page is read, in characters.
  const PAGE_TEXT_LIMIT = 50000;
  function withinTextLimit(lines) {
    let left = PAGE_TEXT_LIMIT;
    const kept = [];
    for (const line of lines) {
      if (left <= 0) return { lines: kept, cut: true };
      const parts = [];
      for (const part of line.parts) {
        if (left <= 0) break;
        parts.push(typeof part === "string" ? clip(part, left) : part);
        left -= part.length ?? 0;
      }
      kept.push({ ...line, parts });
    }
    return { lines: kept, cut: left < 0 };
  }

  const describePage = () => ({ page_url: clip(location.href, 2048), page_title: clip(document.title, 200) });

  // All the text of the page, whether in view or not.
  const readAllText = () => readLines({ columnGap: "\t" }).lines;
  const textOf = (lines) => lines.map((line) => (line.iframe ? "iframe" : line.parts.join(""))).join("\n");

  function rememberText(text = textOf(readAllText())) {
    state.lastText = text;
    state.lastTextAt = Date.now();
  }

  // A document that came since `since`, the agent's last command on the page around it.
  const cameSince = (since) => since != null && performance.timeOrigin > since;

  // `changed` says whether the text differs from what it was at the last command. Only a
  // `wait` asks with `peek`, and looks again and again without being that command. An
  // iframe gets `since`, when the last command on the page around it was.
  function readText({ peek, since }) {
    const all = readAllText();
    const text = textOf(all);
    const { lastText, lastTextAt } = state;
    // A frame the agent has not read yet has its text on record from the first look.
    const changed = lastText !== null ? text !== lastText : since === undefined || cameSince(since);
    if (!peek || (lastText === null && !changed)) rememberText(text);
    const { lines, cut } = withinTextLimit(all);
    return { ...describePage(), lines, truncated: cut, changed, last_command_at: lastTextAt };
  }

  // The work the page has queued so far is done.
  async function queuedWork() {
    const { port1, port2 } = new MessageChannel();
    await new Promise((done) => {
      port1.onmessage = done;
      port2.postMessage(null);
    });
    port1.close();
  }

  // For how long the text has been as it is, as far as it was asked before, and whether
  // the page shows nothing yet.
  async function textStill() {
    await queuedWork();
    const text = textOf(readAllText());
    const now = performance.now();
    if (state.still?.text !== text) state.still = { text, since: now };
    const blank = !text.trim() && ![...document.querySelectorAll("input,textarea,select,button,canvas")].some(isRendered);
    return { for_ms: Math.round(now - state.still.since), blank };
  }

  // A page shows its controls before the scripts behind them have run, and what is done
  // to one until then is lost. On a dozen sites measured, they had run within 50 ms of
  // the document's load. Something else may hold that up for good, such as an
  // advertisement, so an action waits no longer than `limit_ms` after the document was
  // parsed.
  const RUN_MS = 100;
  async function ready({ limit_ms }) {
    const left = () => {
      const [page] = performance.getEntriesByType("navigation");
      // A document that a script wrote loads without the event.
      if (!page || (document.readyState === "complete" && !page.loadEventStart)) return 0;
      const now = performance.now();
      const run = page.loadEventStart ? page.loadEventStart + RUN_MS : Infinity;
      return Math.min(run, (page.domInteractive || now) + limit_ms) - now;
    };
    for (let ms = left(); ms > 0; ms = left()) {
      await new Promise((done) => {
        addEventListener("load", done, { once: true });
        setTimeout(done, ms);
      });
    }
  }

  // `crypto.randomUUID` is there in a secure context only.
  const newId = () => Array.from(crypto.getRandomValues(new Uint8Array(16)), (byte) => byte.toString(16).padStart(2, "0")).join("");

  // Number what can be pressed or filled, and read it with the text around it: in the
  // viewport or, with `full_page`, everywhere. A frame that is read as part of the
  // page around it gets the `area` of it that shows there, and goes on with that
  // page's `snapshot`: its ID, and the number after its last one.
  function readPage({ full_page, bounds, occlusion, rows, area, snapshot, since }) {
    const { lastTextAt } = state;
    rememberText();
    const view = area ?? { left: 0, top: 0, right: innerWidth, bottom: innerHeight };
    const { all, shadowTruncated } = collectInteractiveElements();
    // A file input is set without a press, and pages hide it behind a button of their
    // own, which opens a dialog nothing can drive: so it is listed unpainted.
    const found = all.filter((el) => (el.tagName === "INPUT" && el.type === "file") || isActionable(el));
    const first = snapshot?.first_index ?? 1;
    const numbers = new Map(found.map((el, i) => [el, first + i]));
    // An iframe is read for what it shows in the page around it, dialog or not.
    const dialog = snapshot ? null : blockingDialog(found);
    const behind = (el) => !!dialog && !composedContains(dialog, el);
    const reading = readLines({ root: full_page ? null : dialog, area: full_page ? null : view, numbers, columnGap: " | " });
    // By identity: no two elements share it, and a re-render that keeps the node keeps
    // it. The first look at a document has nothing to compare with, unless the page
    // around it has had one without it.
    const before = state.snapshot && new Set(state.snapshot);
    const added = (el) => (before ? !before.has(el) : cameSince(since));
    const active = deepActiveElement();
    const shown = reading.listed.map(({ el }) => el);
    const listed = new Set(shown);
    const elements = reading.listed.map(({ el, holds }) =>
      describeControl(el, numbers.get(el), { bounds, occlusion, holds, focused: active === el, added: added(el), behind: behind(el) }));
    nameRows(elements, shown, rows);
    const outside = found.filter((el) => !listed.has(el) && !behind(el));
    state.snapshot = found;
    state.snapshotId = snapshot?.id ?? newId();
    state.firstIndex = first;
    state.observed = new Map(shown.map((el) => [el, identityOf(el)]));
    state.frames = [];
    const { lines, cut } = withinTextLimit(reading.lines);
    return {
      ...describePage(),
      snapshot_id: state.snapshotId,
      last_command_at: lastTextAt,
      next_index: first + found.length,
      lines,
      elements,
      dialog: (!full_page && !!dialog) || undefined,
      outside_view: full_page ? undefined : { controls: outside.length, added: outside.filter(added).length },
      truncated: cut,
      shadow_truncated: shadowTruncated,
      scroll: {
        scroll_x: scrollX,
        scroll_y: scrollY,
        scroll_width: document.documentElement.scrollWidth,
        scroll_height: document.documentElement.scrollHeight,
        viewport_width: innerWidth,
        viewport_height: innerHeight,
      },
    };
  }

  // Give controls the text of the row they stand in, such as an order in a table or a
  // product in a grid: each of several that read the same, or with `all` every one.
  // Markup names a row where it does. Otherwise it is the widest element around a
  // control that holds none of its twins, so one without a twin has no such row.
  function nameRows(elements, nodes, all) {
    const ROW = 'tr, li, article, [role~="row"], [role~="listitem"], [role~="article"]';
    const twins = new Map();
    elements.forEach((e, i) => {
      const key = JSON.stringify([e.role, e.text || e.name, e.label]);
      twins.set(key, [...(twins.get(key) ?? []), i]);
    });
    const texts = new Map();
    const textOf = (row) => {
      if (!texts.has(row)) texts.set(row, oneLine(row.innerText ?? ""));
      return texts.get(row);
    };
    for (const same of twins.values()) {
      if (same.length < 2 && !all) continue;
      const holds = new Map();
      for (const i of same) for (let p = flatTreeParent(nodes[i]); p; p = flatTreeParent(p)) holds.set(p, (holds.get(p) ?? 0) + 1);
      for (const i of same) {
        let row = nodes[i].parentElement?.closest(ROW);
        if (same.length > 1 && (!row || holds.get(row) === same.length)) {
          row = null;
          for (let p = flatTreeParent(nodes[i]); p && holds.get(p) === 1; p = flatTreeParent(p)) row = p;
        }
        if (row) elements[i].row = shorten(textOf(row), all ? 2000 : 80) || undefined;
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

  // A document loads in a context this page cannot name, a `_blank` or unresolvable
  // target. It settles nothing here, but it is the one shape where a download leaves no
  // trace in this window: the browser opens a tab, the response turns out to be an
  // attachment, and the tab is discarded before anything can be adopted from it.
  const NEW_CONTEXT = "_newcontext";

  const NOWHERE = { target: null, name: null };

  // Where a document loads for the target name `raw`: "_self" (this frame), "_top",
  // "_parent", or `NEW_CONTEXT` when that is not a frame this one can name. `name`
  // carries the raw name behind a `NEW_CONTEXT` verdict, so the browser side can settle
  // whether it names an existing frame after all. Keywords are matched
  // case-insensitively and never against frame names, so a page that names a frame
  // `_blank` cannot steer the lookup.
  function contextNamed(raw) {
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

  const LOADS_DOCUMENT = new Set(["http:", "https:", "file:"]);

  // Where `event`, a click or a submit, loads a document unless the page cancels it.
  function destinationOf(event) {
    if (event.type === "submit") {
      const { target: form, submitter } = event;
      const of = (attribute) => submitter?.getAttribute(`form${attribute}`) ?? form.getAttribute(attribute) ?? "";
      const loads = of("method").toLowerCase() !== "dialog" && URL.canParse(of("action"), document.baseURI) &&
        LOADS_DOCUMENT.has(new URL(of("action"), document.baseURI).protocol);
      return loads ? contextNamed(of("target")) : NOWHERE;
    }
    const link = event.composedPath().find((node) => node instanceof Element && node.matches("a[href], area[href]"));
    if (!link || !URL.canParse(link.href)) return NOWHERE;
    const dest = new URL(link.href);
    // A change of the fragment alone loads nothing.
    const samePage = dest.origin === location.origin && dest.pathname === location.pathname && dest.search === location.search;
    return samePage || !LOADS_DOCUMENT.has(dest.protocol) ? NOWHERE : contextNamed(link.target);
  }

  // Whether a document that loads in `target` is this frame's.
  function loadsHere(target) {
    return target === "_self" || ((target === "_top" || target === "_parent") && window.top === window);
  }

  // Whether it is the page's.
  function loadsTop(target) {
    if (target === "_parent") return window.parent === window.top;
    return target === "_top" || (target === "_self" && window.top === window);
  }

  // Record what the next press of a button or a key makes of this document, for
  // `finishPress`. A document it loads shows outside the page only some time later: the
  // transport waits for it when this says that one comes.
  function watchPress() {
    const listeners = new AbortController();
    const press = { listeners, asked: [], navigates: false, frame_navigates: false, downloads: false };
    const onAsk = (event) => press.asked.push({ event, destination: destinationOf(event) });
    const onNavigate = ({ downloadRequest, destination }) => {
      if (typeof downloadRequest === "string") press.downloads = true;
      else if (destination && !destination.sameDocument && LOADS_DOCUMENT.has(new URL(destination.url).protocol)) {
        if (window === window.top) press.navigates = true;
        else press.frame_navigates = true;
      }
    };
    const { signal } = listeners;
    window.addEventListener("click", onAsk, { capture: true, signal });
    window.addEventListener("submit", onAsk, { capture: true, signal });
    // The page's own context menu is what a right click is for. Chrome's would open on
    // the user's screen, so it stays closed once the page has had its say.
    window.addEventListener("contextmenu", (event) => event.preventDefault(), { signal });
    window.navigation?.addEventListener("navigate", onNavigate, { signal });
    state.press?.listeners.abort();
    state.press = press;
    return { success: true };
  }

  async function finishPress() {
    const { press } = state;
    // The document the press was in is gone: this one has taken its place in the frame.
    if (!press) return { navigates: window === window.top, frame_navigates: true };
    // A form that a script submits begins to load from a task of its own.
    await queuedWork();
    press.listeners.abort();
    const { asked, navigates, frame_navigates, downloads } = press;
    const granted = downloads ? [] : asked.filter(({ event }) => !event.defaultPrevented).map(({ destination }) => destination);
    return {
      navigates: navigates || granted.some(({ target }) => loadsTop(target)),
      frame_navigates: frame_navigates || granted.some(({ target }) => loadsHere(target)),
      opens_context: granted.some(({ target }) => target === NEW_CONTEXT),
      target_name: granted.find(({ name }) => name)?.name ?? null,
      downloads,
    };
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

  function prepareClick({ index }) {
    const { el, error } = resolveIndex(index);
    if (error) return error;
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
    return { success: true, point, viewport: viewportSize() };
  }

  // Whether typing without naming an element has somewhere to go. With nothing focused,
  // each letter would be a shortcut of the page.
  function focusTakesText() {
    const active = document.activeElement;
    return active && active !== document.body && active !== document.documentElement
      ? { success: true }
      : err("InvalidArgument", "Nothing on the page has the focus: click where the text goes first, or name an element");
  }

  // `type`'s first half: resolve and vet the target, then ready it for the text
  // (`readyForText`). The transport sends the returned `insert` as native input.
  function prepareType({ index, text, clear }) {
    const { el, error } = resolveIndex(index);
    if (error) return error;
    if (!isTextEditable(el)) {
      return err(
        "InvalidArgument",
        `Cannot type into <${el.tagName.toLowerCase()}${
          el.tagName === "INPUT" ? ` type=${el.type}` : ""
        }>: not a text field — use action click for buttons/links, action select for dropdowns`,
      );
    }
    // Script can edit a disabled or read-only field though a user can't — and
    // the page then never submits a disabled value, and resets or ignores a
    // read-only one. Reject loudly rather than report a success the page won't
    // honor.
    if (isDisabled(el)) {
      return err(
        "InvalidArgument",
        "Cannot type into a disabled field — its value is never submitted",
      );
    }
    if (el.readOnly) {
      return err(
        "InvalidArgument",
        "Cannot type into a read-only field — the page rejects edits to it",
      );
    }
    const ready = readyForText(el, text, clear);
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

  // Scroll the nearest thing around `el` that has room that way, or the page. Without
  // `el` the page comes first, and then what lies in the middle of it: an application
  // keeps the page itself still and scrolls a pane.
  function scrollFrom(el, direction, amount) {
    const [left, top] = { up: [0, -amount], down: [0, amount], left: [-amount, 0], right: [amount, 0] }[direction];
    const overflow = (box) => getComputedStyle(box)[top ? "overflowY" : "overflowX"];
    const moves = (box) => {
      const { scrollLeft, scrollTop } = box;
      // Instant, or a page with smooth scrolling would be captured on the way.
      box.scrollBy({ left, top, behavior: "instant" });
      return box.scrollLeft !== scrollLeft || box.scrollTop !== scrollTop;
    };
    const root = document.documentElement;
    const page = document.scrollingElement ?? root;
    // The viewport takes the overflow of the root, or of the body while the root has none
    // of its own. A page that hides it does not scroll for its user either.
    const own = overflow(root);
    const locked = /hidden|clip/.test(own === "visible" && document.body ? overflow(document.body) : own);
    const pageMoves = () => !locked && moves(page);
    if (!el && pageMoves()) return;
    for (let box = el ?? deepElementFromPoint(innerWidth / 2, innerHeight / 2); box && box !== page; box = flatTreeParent(box)) {
      if (/auto|scroll/.test(overflow(box)) && moves(box)) return;
    }
    if (el) pageMoves();
  }

  // Resolve once what a wheel event set in motion has stopped.
  function scrollSettled() {
    return new Promise((resolve) => {
      const done = () => {
        clearTimeout(quiet);
        clearTimeout(limit);
        window.removeEventListener("scroll", onScroll, true);
        resolve({ success: true });
      };
      const onScroll = () => {
        clearTimeout(quiet);
        quiet = setTimeout(done, 120);
      };
      let quiet = setTimeout(done, 120);
      const limit = setTimeout(done, 1500);
      window.addEventListener("scroll", onScroll, true);
    });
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
          const r = action.over == null ? {} : resolveIndex(action.over);
          if (r.error) return r.error;
          scrollFrom(r.el ?? null, action.direction, action.amount ?? 600);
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

  // How long the page must stay unchanged to be idle.
  const IDLE_MS = 500;

  // Resolve once `msg.condition` holds. The condition is looked at again and again
  // rather than on each mutation: a stylesheet can show or hide text, and a script
  // can set `checked`, without one. A look that takes long is taken less often.
  function handleWait(msg, resolve) {
    const { condition, timeout_ms: timeout } = msg;
    const began = performance.now();
    let holds;
    let observer = null;
    let timer = null;

    const finish = (result) => {
      clearTimeout(timer);
      observer?.disconnect();
      state.waits.delete(msg.request_id);
      resolve(result);
    };
    if (msg.request_id != null) state.waits.set(msg.request_id, () => finish(err("Other", "Wait cancelled")));

    switch (condition.until) {
      case "selector": {
        try {
          document.createElement("p").matches(condition.value);
        } catch {
          return finish(err("InvalidArgument", `Invalid CSS selector: ${JSON.stringify(condition.value)}`));
        }
        const matches = () => queryAllDeepMulti([condition.value], document, { hosts: SHADOW_HOST_BUDGET })[0];
        // What is gone may stay in the document unpainted.
        holds = condition.gone
          ? () => !matches().some(isRendered)
          : () => !!document.querySelector(condition.value) || matches().length > 0;
        break;
      }
      // A page that still changes a class or a counter is not idle, so attributes and
      // text count as well as nodes. The other conditions never reach the bridge: they
      // are about more than this document.
      default: {
        let changed = performance.now();
        observer = new MutationObserver(() => { changed = performance.now(); });
        observer.observe(document, { childList: true, subtree: true, attributes: true, characterData: true });
        holds = () => performance.now() - changed >= IDLE_MS;
      }
    }

    const look = (from = performance.now()) => {
      if (holds()) {
        rememberText();
        return finish({ success: true, already: from === began });
      }
      const now = performance.now();
      if (now - began >= timeout) {
        return finish(err("Timeout", "wait timed out", { kind: "wait", elapsed_ms: timeout }));
      }
      timer = setTimeout(() => look(), Math.min(Math.max(100, 4 * (now - from)), timeout - (now - began)));
    };
    look(began);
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

  // Wait, for up to `limit_ms`, until the pictures in view have loaded, or with `root`
  // all those inside it. Chrome puts a lazy one off until it is near the view.
  async function loadPictures({ root, limit_ms }) {
    const inView = (el) => {
      const r = el.getBoundingClientRect();
      return r.bottom > 0 && r.right > 0 && r.top < innerHeight && r.left < innerWidth;
    };
    const [pictures] = queryAllDeepMulti(["img"], root ?? document, { hosts: SHADOW_HOST_BUDGET });
    const missing = pictures.filter((el) => !el.complete && (root || inView(el)));
    for (const el of missing) el.loading = "eager";
    const loaded = missing.map((el) => new Promise((done) => {
      el.addEventListener("load", done, { once: true });
      el.addEventListener("error", done, { once: true });
    }));
    await Promise.race([Promise.all(loaded), new Promise((done) => setTimeout(done, limit_ms))]);
    return { success: true };
  }

  // Scroll the element into view, through every container that scrolls, and
  // return its box in the document coordinates a screenshot is clipped in.
  // `restoreScroll` puts the page back afterwards.
  async function revealElement(msg) {
    const r = querySelectorOrErr(msg.selector);
    if (r.error) return r.error;
    state.scrolled = [];
    for (let p = flatTreeParent(r.el); p; p = flatTreeParent(p)) {
      state.scrolled.push({ el: p, left: p.scrollLeft, top: p.scrollTop });
    }
    await loadPictures({ root: r.el, limit_ms: msg.limit_ms });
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

  // The file input an upload without a number means.
  function onlyFileInput() {
    const inputs = collectInteractiveElements().all.filter((el) => el.tagName === "INPUT" && el.type === "file");
    return inputs.length === 1
      ? { el: inputs[0] }
      : { error: err("InvalidArgument", `There are ${inputs.length} file inputs here, not one: name the one you mean, or the control that asks for a file, by its number`) };
  }

  // ── Where a pointer goes ─────────────────────────────────────────────────

  // The centre of element `index`, which has to be in this frame's viewport: an event
  // sent outside it lands on nothing and reports no failure.
  function elementPoint({ index, reveal }) {
    const { el, error } = resolveIndex(index);
    if (error) return error;
    if (reveal) el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
    const rect = el.getBoundingClientRect();
    const point = { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 };
    const { width, height } = viewportSize();
    if (point.x < 0 || point.y < 0 || point.x >= width || point.y >= height) {
      return err("InvalidArgument", `Element [${index}] is not in view`);
    }
    return { success: true, point, viewport: viewportSize() };
  }

  // ── Dispatcher ───────────────────────────────────────────────────────────

  function handle(msg) {
    if (msg.snapshot_id != null && msg.snapshot_id !== state.snapshotId) {
      return staleSnapshot(msg.index ?? msg.action?.index ?? msg.action?.over ?? 0);
    }
    switch (msg.type) {
      case "readPage":
        return readPage(msg);
      case "readText":
        return readText(msg);
      case "textStill":
        return textStill();
      case "ready":
        return ready(msg).then(() => ({ success: true, loading: document.readyState !== "complete" }));
      case "framePosition":
        return { position: framePosition(window.parent, window), loading: document.readyState === "loading" };
      case "pressedFrame":
        return pressedFrame(msg.point);
      case "placeFrames":
        state.frames = msg.frames;
        return { success: true };
      // What an action tells the page before it acts: which frame holds its control,
      // if one inside this document does.
      case "beginAction":
        rememberText();
        return { frame: state.frames.find(({ first, next }) => msg.index >= first && msg.index < next)?.frame ?? null };
      case "prepareClick":
        return prepareClick(msg);
      case "watchPress":
        return watchPress();
      case "finishPress":
        return finishPress();
      case "executeAction":
        return executeAction(msg.action);
      case "prepareType":
        return prepareType(msg);
      case "focusTakesText":
        return focusTakesText();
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
        // it sets over CDP regardless of paint. Any other control is clicked for the
        // file dialog it opens.
        const { el, error } = msg.index == null ? onlyFileInput() : resolveIndex(msg.index, { requireActionable: false });
        if (error) return error;
        if (!(el instanceof HTMLInputElement) || el.type !== "file") return { success: true, input: false };
        if (msg.files > 1 && !el.multiple) return err("InvalidArgument", "The file input takes one file");
        state.uploadTarget = el;
        return { success: true, input: true };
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
      case "loadPictures":
        return loadPictures({ root: msg.full_page ? document : null, limit_ms: msg.limit_ms });
      case "revealElement":
        return revealElement(msg);
      case "restoreScroll":
        return restoreScroll();
      case "elementPoint":
        return elementPoint(msg);
      case "viewport":
        return { ...viewportSize(), scale: devicePixelRatio };
      case "scrollSettled":
        return scrollSettled();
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
