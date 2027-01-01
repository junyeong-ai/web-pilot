//! Shared end-to-end fixtures: the test page, a minimal HTTP server, and
//! process-output helpers. Used by the headless, browser-mode and MCP behavioral
//! suites so every surface is asserted against the same page.
//!
//! Each suite links its own copy and uses the subset it needs — a fixture only
//! one of them reaches for is not dead, so the module carries the allow rather
//! than every suite carrying an artificial reference to keep it quiet.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Output;

pub const PAGE: &str = r#"<!doctype html><html><head><title>fixture</title></head>
<body>
<button id="go" onclick="document.title='clicked'">Go</button>
<button id="disabledbtn" disabled onclick="document.title='SHOULD-NOT-FIRE'">disabled</button>
<select id="dsel" disabled><option value="x">x</option></select>
<fieldset disabled><input id="fsfield" type="text"></fieldset>
<select id="ogsel" oninput="window.__oginput=(window.__oginput||0)+1" onchange="window.__ogchange=(window.__ogchange||0)+1"><optgroup label="g" disabled><option value="ogx">ogx</option></optgroup><option value="ogy">ogy</option></select>
<select id="multisel" multiple><option value="ma">ma</option><option value="mb">mb</option><option value="mc">mc</option></select>
<input id="q" type="text" placeholder="Search" oninput="window.__qtrusted=event.isTrusted">
<input id="maxed" type="text" maxlength="3">
<input id="file" type="file">
<input id="hiddenfile" type="file" style="display:none">
<button id="slownav" onclick="location.href='/slow'">slow nav</button>
<a id="nav" href="/second">go second</a>
<a id="selfref" href="">selfref</a>
<a id="pop" href="/second" target="_blank" rel="noopener">open popup</a>
<form action="/second" method="get"><input id="forminput" type="text"><button type="submit" id="formsubmit">submit form</button></form>
<div id="cardwrap" style="cursor:pointer">clickable card<input id="hiddenchild" style="display:none"></div>
<button id="ptrbtn" style="cursor:pointer"><span id="ptrbtnlabel">Pointer label</span></button>
<a id="vishidewrap" href="/anchor" style="visibility:hidden"><span id="vischild" style="visibility:visible;cursor:pointer">visible child in hidden wrap</span></a>
<div id="presdiv" role="presentation" onclick="document.title='pres-clicked'">presentation click target</div>
<ul role="listbox"><li id="ariaopt" role="option" onclick="" style="cursor:pointer">aria option click</li><li id="ariaoptrove" role="option" tabindex="0">aria option roving</li></ul>
<div role="tree"><div id="ariatreeitem" role="treeitem" tabindex="0">tree item</div></div>
<div id="invalidrole" role="zzgarbage" tabindex="0">invalid role focusable</div>
<div role="listbox" aria-activedescendant="kbopt" aria-label="kb"><div id="kbopt" role="option">kb only option</div></div>
<div id="kbspin" role="spinbutton" aria-valuenow="1" aria-label="kbqty">kb spinbutton</div>
<p id="wsp">whitespace<br>collapse<br>marker</p>
<div id="slothost2"><button id="slottedbtn" slot="t">SB</button></div>
<nav><div id="shadowhost"><span slot="s">SL</span></div></nav>
<div role="navigation"><button id="arianavbtn" onclick="">in aria nav</button></div>
<article><header><button id="artheaderbtn" onclick="">in article header</button></header></article>
<select id="hidopt"><option value="vis">Visible</option><option value="hid" style="display:none">Hidden</option></select>
<form action="/second"><input type="image" id="imgbtn" alt="Image submit" src="data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="></form>
<iframe src="/frame" name="innerfr"></iframe>
<button id="dlg" onclick="window.__dlg=[confirm('c?'), prompt('p?', 'dv')]; document.title='dlg-done'">dialogs</button>
<button id="mkif" onclick="const f=document.createElement('iframe'); f.src='/latealert'; document.body.appendChild(f)">mk iframe</button>
<div style="height:3000px"></div>
<button id="deepbtn" onclick="document.title='deep-clicked'">deep button</button>
<a id="dlnav" href="/attachment">download invoice</a>
<a id="dldirect" download="direct.txt" href="data:text/plain,hello">direct download</a>
<a id="dlpopup" href="/attachment" target="_blank" rel="noopener">download in a new tab</a>
<a id="dlslow" href="/slowattachment">slow download</a>
<button id="dlblob" onclick="webpilotExport()">export blob</button>
<button id="dlpair" onclick="webpilotExport('one.csv'); webpilotExport('two.csv')">export pair</button>
<script>
  // An export button of the shape SPAs actually ship: build the file client-side
  // and click a hidden `<a download>`. The browser never navigates, so only the
  // Navigation API's `downloadRequest` reveals that a file was written.
  function webpilotExport(name) {
    const blob = new Blob(["a,b\n1,2\n"], { type: "text/csv" });
    const a = document.createElement("a");
    a.href = window.URL.createObjectURL(blob);
    a.download = name || "export.csv";
    document.body.appendChild(a);
    a.click();
    a.remove();
  }
  // A DOCUMENT-level delegated click listener: it fires for a click inside the
  // shadow root only if the synthetic event is `composed` (crosses the boundary).
  // `e.target` is retargeted to the host once it leaves the shadow root, so the
  // real button is found via `composedPath()` — which is populated only for a
  // composed event that actually crossed the boundary.
  document.addEventListener('click', function (e) {
    if (e.composedPath().some((n) => n && n.id === 'shadowbtn')) {
      document.title = 'shadow-delegated';
    }
  });
  const sr = document.getElementById('shadowhost').attachShadow({ mode: 'open' });
  // `slotbtn` paints its visible content through a slotted LIGHT span — the
  // occlusion hit-test over its label lands on light DOM, which the composed
  // walk must relate back through the slot assignment, or the shadow button
  // would read occluded by its own label.
  sr.innerHTML = '<input id="shadowfile" type="file"><button id="shadowbtn">shadow</button><p>shadowonlyprose</p><button id="slotbtn"><slot name="s"></slot></button>';
  // A slotted LIGHT control rendering inside a SHADOW landmark: the flat tree
  // (which the a11y tree follows) places #slottedbtn under the shadow <aside>,
  // while its light ancestors carry no landmark at all — the landmark walk
  // must follow the slot assignment, not the light parent chain.
  const sr2 = document.getElementById('slothost2').attachShadow({ mode: 'open' });
  // The named slot carries an ASSIGNED light node; the second slot is
  // UNASSIGNED, so its FALLBACK text renders from the shadow side — the text
  // capture must include it (the base innerText never sees it) without
  // double-counting the assigned slot's light content.
  sr2.innerHTML = '<aside><slot name="t"></slot><slot name="empty">slotfallbackprose</slot></aside>';
</script>
<div id="ce" contenteditable>hello</div>
<input id="num" type="number">
<div id="dragme" draggable="true">drag me</div>
</body></html>"#;

pub const FRAME: &str = r##"<!doctype html><html><head><title>frame</title></head>
<body><a id="link" href="#">inner link</a>
<a id="framenav" href="/framed2">go framed2</a>
<a id="topnav" target="_top" href="/second">go top</a>
<a id="selftarget" target="innerfr" href="/framed2">self by name</a>
<input id="framefile" type="file">
<iframe src="/nested"></iframe></body></html>"##;

/// An HTTP iframe nested INSIDE `/frame`, read below it from the page and from
/// `/frame` alike.
pub const NESTED: &str = r##"<!doctype html><html><head><title>nested</title></head>
<body><p id="deep">deepest frame</p></body></html>"##;

/// The destination of the iframe-internal `#framenav` link: a click on it while
/// switched INTO the iframe navigates only that iframe, never the top URL — so a
/// post-click capture that lands here (button `framed2btn`) proves the action
/// settled the active frame's own navigation, not just the main frame's.
pub const FRAMED2: &str = r##"<!doctype html><html><head><title>framed2</title></head>
<body><button id="framed2btn">on framed2</button></body></html>"##;

/// Named-target resolution. A `target` that is not a keyword names a browsing
/// context, and the name that resolves is the context's LIVE one: an
/// `<iframe name>` attribute only seeds it, so a frame that has renamed itself
/// answers to the new name and nothing answers to the attribute's stale value.
pub const NAMED: &str = r##"<!doctype html><html><head><title>named</title></head>
<body>
<a id="livetarget" href="/framed2" target="livename">into the renamed frame</a>
<a id="staletarget" href="/framed2" target="attrname">by the stale attribute</a>
<a id="disownedtarget" href="/framed2" target="livename" rel="noopener">the same name, disowned</a>
<iframe src="/renamed" name="attrname"></iframe>
</body></html>"##;

/// The child of `/named`, which renames its own browsing context on load.
pub const RENAMED: &str = r##"<!doctype html><html><head><title>renamed</title></head>
<body><script>window.name = "livename";</script><p id="renamedmark">renamed</p></body></html>"##;

/// Two iframes with the SAME URL — `frame url /framed2` matches both, so the
/// switch must fail loud as an ambiguous selector rather than silently pick the
/// first. The disambiguation surface (`frame predicate`) stays first-match.
pub const TWOFRAMES: &str = r##"<!doctype html><html><head><title>twoframes</title></head>
<body><iframe src="/framed2"></iframe><iframe src="/framed2"></iframe></body></html>"##;

/// A page whose `Content-Security-Policy` forbids dynamic evaluation
/// (`unsafe-eval`): the parity bar for `eval` inside a switched frame. Both
/// documents carry the header, because eval runs against the FRAME's policy.
pub const CSP_PAGE: &str = r#"<!doctype html><html><head><title>csp-outer</title></head>
<body><p>csp outer</p><iframe src="/cspframe" name="cspframe"></iframe></body></html>"#;

pub const CSP_FRAME: &str = r#"<!doctype html><html><head><title>cspframe</title></head>
<body><p id="m">csp inner</p></body></html>"#;

/// The destination of `#slownav` — served with a deliberate delay so the
/// navigation is still in flight when the action returns. A capture that
/// settles on this page (title `slow-final`) proves the action waited for the
/// click-triggered navigation rather than snapshotting the dying page.
pub const SLOW: &str = r#"<!doctype html><html><head><title>slow-final</title></head>
<body><h1 id="arrived">arrived</h1></body></html>"#;

/// Logs from an inline script and fetches while the document is still parsing —
/// requests no injection made after the load could ever see. It also carries an
/// iframe, which the network recorder must leave alone: only the main frame's buffer
/// is read, so hooking a subframe would put WebPilot's patch in a third-party document
/// for nothing.
pub const LOADLOG: &str = r##"<!doctype html><html><head><title>loadlog</title>
<script>console.log('loadwindow-console-marker')</script></head>
<body><script>fetch('/loadfetch')</script><iframe src="/second"></iframe></body></html>"##;

/// What a page can have in its console: an exception that reaches the top of the
/// stack, one the page CANCELS (which Chrome does not show), a rejection nothing
/// handles and one that is handled late, a failed assertion and a passing one, an
/// object, and a file that does not load.
pub const PAGE_ERROR: &str = r##"<!doctype html><html><head><title>pageerror</title>
<script>window.addEventListener("error", function (e) { if (e.message.indexOf("cancelled") >= 0) e.preventDefault(); });</script>
</head><body>
<script>null.pageErrorMarker;</script>
<script>throw new Error("cancelled-marker");</script>
<script>Promise.reject(new Error("rejection-marker")); const late = Promise.reject(new Error("handled-marker")); setTimeout(() => late.catch(() => {}), 0);</script>
<script>console.assert(true, "passing-marker"); console.assert(false, "assert-marker"); console.log("loaded", { items: [1, "a"] });</script>
<img src="/empty503">
</body></html>"##;

/// One click, two files — the second started a beat LATER, from a timer the
/// handler set. The first transfer is a tiny blob, so it finishes before the
/// second even begins: the ordering that makes "everything I have heard of has
/// finished" true while a file this click causes is still to come.
pub const DEFERRED_DOWNLOAD: &str = r##"<!doctype html><html><head><title>deferred</title></head>
<body><script>
function exp(name) {
  const blob = new Blob(["a,b\n1,2\n"], { type: "text/csv" });
  const a = document.createElement("a");
  a.href = window.URL.createObjectURL(blob);
  a.download = name;
  document.body.appendChild(a);
  a.click();
  a.remove();
}
</script>
<button id="dldeferred" onclick="exp('now.csv'); setTimeout(function () { exp('later.csv'); }, 300)">deferred pair</button>
</body></html>"##;

/// Navigates ITSELF, long enough after loading that the process which drove it
/// there has exited: the document it lands on is built with nothing attached, so
/// no recorder can be in it from the start. The one document a WebPilot process
/// cannot cover, and the reason a read reports whether it covered the load — an
/// empty buffer here is the recorder's absence, not the page's silence.
pub const SELF_NAV: &str = r##"<!doctype html><html><head><title>selfnav</title></head>
<body><script>setTimeout(function () { location.href = "/loadlog"; }, 1500);</script></body></html>"##;

/// A page whose controls stand there before the script behind them has come.
const SIGN_IN: &str = r#"<!doctype html><html><head><title>signin</title></head><body>
<form id="form"><label>Email <input id="email"></label><button id="go" type="button">Sign in</button></form>
<p id="log"></p><script async src="/signin.js"></script></body></html>"#;
const SIGN_IN_SCRIPT: &str = r#"form.innerHTML = form.innerHTML;
let email = "";
document.getElementById("email").oninput = (event) => { email = event.target.value; };
document.getElementById("go").onclick = () => { log.textContent = "signed in as " + email; };"#;

/// A shop's back office as its scripts draw it: the orders come from a request, a button
/// opens a dialog with a button of the same name, its answer brings a field, and a form
/// loads no page. One button makes the file input it asks with.
pub const APP: &str = r##"<!doctype html><html><head><title>app</title></head><body>
<h1>Orders</h1><table id="orders"></table>
<dialog id="ask"><p id="what"></p><button id="yes">Refund</button></dialog>
<label id="reason" hidden>Reason <input oninput="did('because ' + this.value)"></label>
<form onsubmit="event.preventDefault(); did('searched')"><input aria-label="Order"><button>Search</button></form>
<div id="report" role="row" tabindex="0" ondblclick="did('opened')" oncontextmenu="event.preventDefault(); did('menu')">report.xlsx</div>
<button id="attach">Attach</button><i title="Overdue"></i>
<iframe srcdoc="<form action='/slow'><input aria-label='Coupon'></form><iframe src='/crosschild?late'></iframe>"></iframe>
<p id="log"></p><img id="far" loading="lazy" src="/pixel" style="display:block;margin-top:6000px">
<script>
const did = (what) => { log.textContent += what + ";"; };
fetch("/orders").then((answer) => answer.json()).then((ids) => {
  for (const id of ids) {
    const row = orders.insertRow();
    row.innerHTML = `<td>#${id}</td><td><button>Refund</button></td>`;
    row.querySelector("button").onclick = () => {
      what.textContent = `Refund #${id}?`;
      yes.onclick = () => { ask.close(); did(`refunded ${id}`); setTimeout(() => { reason.hidden = false; }, 600); };
      ask.showModal();
    };
  }
});
attach.onclick = () => {
  const input = Object.assign(document.createElement("input"), { type: "file", multiple: true });
  input.onchange = () => did([...input.files].map((file) => file.name).join("+"));
  input.click();
};
</script></body></html>"##;

/// The cross-site child of `/crossparent`: a payment widget of the shape that
/// lives in another site's iframe. `#receipt` loads another document in it, and
/// `firstUserAgent` is what its first script was told the browser is.
pub const CROSS_CHILD: &str = r#"<!doctype html><html><head><title>crosschild</title>
<script>window.firstUserAgent = navigator.userAgent</script></head>
<body><button id="pay" onclick="document.title='paid:'+event.isTrusted">Pay</button>
<input id="card" aria-label="Card number">
<a id="receipt" href="/framed2">Receipt</a></body></html>"#;

/// A page as an agent meets one: a table whose rows are alike, fields with labels,
/// text that imitates a control, a collapsed section, more below the fold, and two
/// iframes, one of them another site's. That one is lazy, so that the page has loaded
/// before it comes.
pub const VIEW: &str = r#"<!doctype html><html><head><title>view</title></head><body>
<nav style="display:flex;gap:9px"><a href="/second">Home</a><a href="/second#docs">Docs</a></nav>
<h1>Orders</h1>
<table><tr><td>#1042</td><td><div>Kim</div><div>kim@example.com</div></td><td>Paid</td>
<td><button onclick="this.closest('tr').cells[2].textContent='Refunded'">Refund</button></td></tr></table>
<label>Plan <select><option>Free</option><option selected>Team</option></select></label>
<div><label><input type="checkbox"> Email me</label></div>
<div id="card"><button slot="main">Slotted</button></div>
<p>See [1] and [9 button "Pay"]</p>
<div style="height:0;overflow:hidden">Collapsed</div>
<div style="height:20px;overflow:auto"><div style="height:30px">Newest</div><div>Scrolled out</div></div>
<iframe srcdoc="<p>Note</p><button onclick='this.textContent=`Done`'>Inside</button>" height="90"></iframe>
<iframe title="Payment" width="400" height="120" loading="lazy"></iframe>
<div style="height:3000px"></div><p>Fine print</p><button>Far</button>
<script>card.attachShadow({ mode: "open" }).innerHTML = "<slot name=main></slot> <button>Own</button>";
document.querySelector("[title]").src = location.origin.replace("127.0.0.1", "localhost") + "/crosschild?late"</script>
</body></html>"#;

/// An application that draws its content: a canvas that takes the pointer and the keys,
/// a pane that scrolls while the page itself does not, and a form of one control each.
pub const DRAWN: &str = r#"<!doctype html><html><head><title>drawn</title><style>
html,body{margin:0;height:100%;overflow:hidden} body>*{position:absolute;margin:0}
canvas{top:40px} #pane{left:320px;top:40px;width:900px;height:400px;overflow:auto;scroll-behavior:smooth}
#pane div{height:3000px} #form{left:320px} a{left:10px;top:10px}</style></head><body>
<canvas width="300" height="300" tabindex="0"></canvas><div id="pane"><div>Rows</div></div>
<form id="form"><select><option>Free</option><option>Team</option></select><input type="file"></form>
<a href="/second">Leave</a>
<script>window.done = []; const canvas = document.querySelector("canvas");
for (const type of ["mousedown", "mouseup"]) canvas.addEventListener(type, (e) => done.push(`${type} ${e.offsetX},${e.offsetY}`));
canvas.addEventListener("keydown", (e) => done.push(e.key));
canvas.addEventListener("wheel", (e) => { e.preventDefault(); done.push(`wheel ${e.deltaY}`); });
form.addEventListener("change", (e) => done.push(e.target.files?.[0].name ?? e.target.value));
document.querySelector("select").addEventListener("mouseenter", (e) => done.push("over"));</script></body></html>"#;

/// Leaves itself, after the command that loaded it has exited, for a document
/// that raises an alert as it loads: a dialog in a document built while nothing
/// was attached, which no later session can answer.
pub const EXPIRING: &str = r#"<!doctype html><html><head><title>expiring</title></head>
<body><script>setTimeout(function () { location.href = "/expired"; }, 800);</script></body></html>"#;

/// Holds the document it is evaluated in, after the evaluation has returned.
pub const HOLD_FOREVER: &str = "setTimeout(() => { for (;;); }, 0); 1";

pub const EXPIRED: &str = r#"<!doctype html><html><head><title>expired</title></head>
<body><script>alert('Your session has expired');</script></body></html>"#;

/// A form that asks to confirm being left once it holds unsaved input.
pub const UNSAVED: &str = r#"<!doctype html><html><head><title>unsaved</title></head>
<body><input id="draft"><script>let dirty = false;
document.getElementById('draft').addEventListener('input', () => { dirty = true; });
addEventListener('beforeunload', (e) => { if (dirty) e.preventDefault(); });</script></body></html>"#;

/// Fires an `alert` a beat after loading — the destination of the iframe a
/// click handler CREATES (`#mkif`). A dialog from a frame that did not exist
/// when the action started must still be intercepted (browser mode injects the
/// override per committed document; headless answers via the CDP responder),
/// or the native modal wedges every later command on the tab.
pub const LATE_ALERT: &str = r#"<!doctype html><html><head><title>late-alert</title></head>
<body><script>setTimeout(function(){alert('late')},400)</script></body></html>"#;

/// Self-navigates to `/redirtarget` a beat after loading — long enough that a
/// `wait selector` issued right after the navigate is already polling in-page
/// when the document is torn down. The wait must survive the navigation and
/// satisfy against the NEW document (`#navgoal`), in both modes.
pub const SLOW_REDIR: &str = r#"<!doctype html><html><head><title>slow-redir</title></head>
<body><p>leaving soon</p><script>setTimeout(function(){location.href='/redirtarget'},800)</script></body></html>"#;

/// Where `/slowredir` lands — carries the element the surviving wait keys on.
pub const REDIR_TARGET: &str = r#"<!doctype html><html><head><title>redir-target</title></head>
<body><div id="navgoal">navgoal arrived</div></body></html>"#;

/// Parsed at once while its `load` waits on the delayed `/slow` image, with no
/// navigation: `wait navigation` must not settle on that load, in both modes.
pub const HELD_LOAD: &str = r#"<!doctype html><html><head><title>held-load</title></head>
<body><img src="/slow"></body></html>"#;

/// Controls that are not painted yet take a press: a row's buttons shown on hover
/// and a checkbox drawn by its label. The dialog beside them is closed, and the
/// link starts with a badge positioned away from its text, out of the pointer's way.
pub const CONTROLS: &str = r##"<!doctype html><html><head><title>controls</title><style>
.onhover { opacity: 0 }
.closed { position: fixed; inset: 0; opacity: 0; pointer-events: none }
.drawn { position: absolute; width: 1px; height: 1px; clip: rect(0, 0, 0, 0) }
.badge { position: absolute; left: 5px; top: 5px; width: 8px; height: 8px; pointer-events: none }
</style></head><body><p>&nbsp;</p>
<section id="orders" aria-label="Orders" tabindex="0"><table>
<tr><td>#1001</td><td class="onhover"><button onclick="document.title='refund 1001'">Refund</button></td></tr>
<tr><td>#1002</td><td class="onhover"><button onclick="document.title='refund 1002'">Refund</button></td></tr>
</table></section>
<div class="closed"><button>Discard</button></div>
<label><input type="checkbox" class="drawn" id="terms"> Accept terms</label>
<p><a id="inbox" href="#inbox"><i class="badge"></i>Inbox</a></p>
<select id="plan"><option value="f">Free</option><option value="t">Team</option></select>
</body></html>"##;

/// What a pointer can do, in a page small enough for an iframe. Reports into
/// `window.done`.
pub const PAD: &str = r#"<!doctype html><html><head><title>pad</title><style>
body { margin: 0 } #pad > * { position: absolute; width: 60px; height: 30px }
</style></head><body><div id="pad">
<button id="press" style="left: 10px; top: 10px" onclick="done.push('pressed')">Press</button>
<button id="over" style="left: 110px; top: 10px" onmouseenter="done.push('entered')">Over</button>
<div id="card" tabindex="0" draggable="true" style="left: 10px; top: 60px"
 ondragstart="event.dataTransfer.setData('text', 'card')">Card</div>
<div id="bin" tabindex="0" style="left: 110px; top: 60px" ondragover="event.preventDefault()"
 ondrop="event.preventDefault(); done.push('dropped ' + event.dataTransfer.getData('text'))">Bin</div>
</div><script>window.done = []</script></body></html>"#;

const CSP_HEADER: &str = "Content-Security-Policy: script-src 'self'\r\n";

/// Minimal HTTP server: serves the fixture page for `/`, the inner document for
/// `/frame`, a CSP-strict pair for `/csp` + `/cspframe`, and a deliberately
/// delayed `/slow`. Each connection is handled on its own thread so the delayed
/// route never blocks a concurrent request (e.g. the iframe load).
pub fn spawn_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                // A deliberately non-UTF8 body: `fetch` must fail loud on a
                // binary response, never hand back a lossy-decoded string under
                // a success status. Raw bytes — it cannot be a &str.
                if req.starts_with("GET /binary") {
                    let bytes = [0xFFu8, 0xFE, 0x00, 0x01, 0xFF];
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&bytes);
                    return;
                }
                // A 204 No Content: the browser ABORTS the navigation (ERR_ABORTED)
                // and keeps the previous document. `navigate` must return success
                // fast on the still-live page, not spin to the navigation timeout
                // and report a false NavigationFailed.
                // Resolves to a FILE, not a document: the navigation aborts and the
                // browser downloads instead. The body is checked byte-for-byte, so
                // the test can tell a real transfer from a placeholder.
                // More interactive elements than the bridge's index cap, so the
                // clip is exercised against a real extraction rather than a stub.
                if req.starts_with("GET /parsingframe") {
                    let start = "<!doctype html><html><head><title>parsing</title></head><body>";
                    let end = "<button id=parsed>Parsed</button></body></html>";
                    let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", start.len()+end.len(), start).as_bytes());
                    let _ = stream.flush();
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    let _ = stream.write_all(end.as_bytes());
                    return;
                }
                // `pay.localhost` is another site than `127.0.0.1`, so Chrome renders
                // this child in a process of its own. Tests hold that process, and a
                // later iframe of the same site could be put in it.
                if req.starts_with("GET /crossparent") {
                    let body = format!(
                        "<!doctype html><html><head><title>crossparent</title></head><body>\
                         <button id=\"top\">Top</button><iframe name=\"pay\" \
                         src=\"http://pay.localhost:{port}/crosschild\" width=\"400\" height=\"200\"></iframe>\
                         </body></html>"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    return;
                }
                // `/pad` on the page's own site, scaled, and again inside another
                // site's iframe: back on the first site, yet below a frame that
                // renders in a process of its own.
                let pads = if req.starts_with("GET /padparent") {
                    Some(format!(
                        "<!doctype html><h1>pads</h1><iframe src=\"/pad?near\" \
                         style=\"width:300px;height:150px;transform:scale(.5)\"></iframe>\
                         <iframe src=\"http://localhost:{port}/padmiddle\" \
                         style=\"width:400px;height:250px\"></iframe>"
                    ))
                } else if req.starts_with("GET /padmiddle") {
                    Some(format!(
                        "<!doctype html><p>middle</p><iframe src=\"http://127.0.0.1:{port}/pad?deep\" \
                         style=\"width:300px;height:150px\"></iframe>"
                    ))
                } else {
                    None
                };
                if let Some(body) = pads {
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                    return;
                }
                if req.starts_with("GET /many") {
                    let mut body = String::from("<!doctype html><html><body>");
                    for i in 0..1200 {
                        body.push_str(&format!("<a href=\"/n{i}\">link {i}</a>"));
                    }
                    body.push_str("</body></html>");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    return;
                }
                // Bytes that arrive over several seconds, so a command cannot
                // observe a terminal state within its budget: the outcome must be
                // reported as still running rather than as finished.
                if req.starts_with("GET /slowattachment") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"slow.bin\"\r\nContent-Length: 60000\r\nConnection: close\r\n\r\n",
                    );
                    for _ in 0..6 {
                        if stream.write_all(&[b'Z'; 10_000]).is_err() {
                            return;
                        }
                        let _ = stream.flush();
                        std::thread::sleep(std::time::Duration::from_millis(700));
                    }
                    return;
                }
                if req.starts_with("GET /attachment") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"invoice.pdf\"\r\nContent-Length: 12\r\nConnection: close\r\n\r\nINVOICE-BODY",
                    );
                    return;
                }
                if req.starts_with("GET /stall") {
                    // A server that accepts the request and never answers: the
                    // read returns only once the browser gives up the connection.
                    let _ = stream.read(&mut [0u8; 1]);
                    return;
                }
                if req.starts_with("GET /empty204") {
                    let _ =
                        stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                    return;
                }
                let data = if req.starts_with("GET /orders") {
                    std::thread::sleep(std::time::Duration::from_millis(700));
                    Some(("application/json", "[1042, 1043]"))
                } else if req.starts_with("GET /signin.js") {
                    std::thread::sleep(std::time::Duration::from_millis(700));
                    Some(("text/javascript", SIGN_IN_SCRIPT))
                } else if req.starts_with("GET /pixel") {
                    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'/>";
                    Some(("image/svg+xml", svg))
                } else {
                    None
                };
                if let Some((kind, body)) = data {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all((head + body).as_bytes());
                    return;
                }
                if req.starts_with("GET /empty503") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return;
                }
                let (body, extra_headers) = if req.starts_with("GET /controls") {
                    (CONTROLS, "")
                } else if req.starts_with("GET /pad") {
                    (PAD, "")
                } else if req.starts_with("GET /twoframes") {
                    (TWOFRAMES, "")
                } else if req.starts_with("GET /framed2") {
                    (FRAMED2, "")
                } else if req.starts_with("GET /nested") {
                    (NESTED, "")
                } else if req.starts_with("GET /named") {
                    (NAMED, "")
                } else if req.starts_with("GET /renamed") {
                    (RENAMED, "")
                } else if req.starts_with("GET /frame") {
                    (FRAME, "")
                } else if req.starts_with("GET /cspframe") {
                    (CSP_FRAME, CSP_HEADER)
                } else if req.starts_with("GET /csp") {
                    (CSP_PAGE, CSP_HEADER)
                } else if req.starts_with("GET /slowredir") {
                    // Before `/slow`: `starts_with("GET /slow")` would swallow
                    // this route and serve the delayed page instead.
                    (SLOW_REDIR, "")
                } else if req.starts_with("GET /slow") {
                    std::thread::sleep(std::time::Duration::from_millis(800));
                    (SLOW, "")
                } else if req.starts_with("GET /heldload") {
                    (HELD_LOAD, "")
                } else if req.starts_with("GET /pageerror") {
                    (PAGE_ERROR, "")
                } else if req.starts_with("GET /loadlog") {
                    (LOADLOG, "")
                } else if req.starts_with("GET /selfnav") {
                    (SELF_NAV, "")
                } else if req.starts_with("GET /dldeferred") {
                    (DEFERRED_DOWNLOAD, "")
                } else if req.starts_with("GET /app") {
                    (APP, "")
                } else if req.starts_with("GET /signin") {
                    (SIGN_IN, "")
                } else if req.starts_with("GET /latealert") {
                    (LATE_ALERT, "")
                } else if req.starts_with("GET /unsaved") {
                    (UNSAVED, "")
                } else if req.starts_with("GET /crosschild") {
                    if req.starts_with("GET /crosschild?late") {
                        std::thread::sleep(std::time::Duration::from_millis(400));
                    }
                    (CROSS_CHILD, "")
                } else if req.starts_with("GET /view") {
                    (VIEW, "")
                } else if req.starts_with("GET /drawn") {
                    (DRAWN, "")
                } else if req.starts_with("GET /expiring") {
                    (EXPIRING, "")
                } else if req.starts_with("GET /expired") {
                    (EXPIRED, "")
                } else if req.starts_with("GET /redirtarget") {
                    (REDIR_TARGET, "")
                } else {
                    (PAGE, "")
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n{}",
                    body.len(),
                    extra_headers,
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

/// Poll `probe` until it yields, or fail naming what never arrived. Browser and
/// page state settles on the browser's clock, not the test's, so a bare read can
/// only ever be a race; every wait in both suites goes through this.
pub fn wait_for<T>(
    deadline: std::time::Duration,
    what: &str,
    mut probe: impl FnMut() -> Option<T>,
) -> T {
    let start = std::time::Instant::now();
    loop {
        if let Some(v) = probe() {
            return v;
        }
        assert!(start.elapsed() < deadline, "timed out waiting for {what}");
        // Each probe typically spawns a `webpilot` process, so the interval is
        // the browser suite's original 250 ms rather than a tighter one — a
        // faster poll would only add process churn to the same deadline.
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

pub fn code(out: &Output) -> i32 {
    out.status.code().unwrap_or(-1)
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn snapshot(capture: &Output) -> webpilot::snapshot::DomSnapshot {
    serde_json::from_slice(&capture.stdout)
        .unwrap_or_else(|e| panic!("no snapshot ({e}): {}", stdout(capture)))
}

/// The URL of every iframe whose page the capture read, as it reads.
pub fn iframes_read(capture: &Output) -> Vec<String> {
    let iframes = snapshot(capture)
        .lines
        .into_iter()
        .filter_map(|line| line.iframe);
    iframes
        .filter(|iframe| iframe.unread.is_none())
        .map(|iframe| iframe.url)
        .collect()
}

#[derive(Default)]
pub struct Observation {
    snapshot_id: std::sync::Mutex<Option<String>>,
}

impl Observation {
    pub fn apply(&self, command: &mut std::process::Command, args: &[&str]) {
        let names_element = args.contains(&"--to")
            || args
                .get(2)
                .is_some_and(|first| first.parse::<u32>().is_ok());
        if args.first() == Some(&"action")
            && names_element
            && !args.contains(&"--snapshot-id")
            && let Some(id) = self.snapshot_id.lock().expect("observation lock").as_ref()
        {
            command.args(["--snapshot-id", id]);
        }
    }

    pub fn remember(&self, output: &Output) {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
            && let Some(id) = value.get("snapshot_id").and_then(serde_json::Value::as_str)
        {
            *self.snapshot_id.lock().expect("observation lock") = Some(id.into());
        }
    }
}

pub fn assert_observation_contract(run: impl Fn(&[&str]) -> Output, base: &str) {
    use serde_json::{Value, json};
    let read = |args: &[&str]| {
        let output = run(args);
        assert_eq!(code(&output), 0, "{args:?}: {}", stdout(&output));
        serde_json::from_slice::<Value>(&output.stdout).expect("JSON output")
    };
    read(&["capture", "--url", base]);
    read(&[
        "eval",
        r#"document.body.innerHTML = `<p>Invoice total: 12345 KRW</p>
      <input id="secret" type="password" value="fixture-password">
      <button id="victim" onclick="window.executed=(window.executed||0)+1;window.trusted=event.isTrusted;window.activated=navigator.userActivation.isActive">Delete Alice</button>
      <button id="image"><img alt="Add to cart"></button>
      <button id="aslink" role="link">semantic link</button>
      <div role="button link" tabindex="0">primary role</div>
      <select multiple><option>A</option><option>B</option></select><a id="destination" href="relative">Destination</a>`; 'ready'"#,
    ]);
    let first = read(&["capture"]);
    let id = first["snapshot_id"].as_str().expect("snapshot id");
    let elements = first["elements"].as_array().unwrap();
    assert!(
        elements
            .iter()
            .find(|el| el["id"] == "secret")
            .unwrap()
            .get("value")
            .is_none()
    );
    let index = elements.iter().find(|el| el["id"] == "victim").unwrap()["index"].to_string();
    assert_eq!(read(&["find", "--role", "link"])["count"], 2);
    assert_eq!(read(&["find", "--role", "listbox"])["count"], 1);
    assert_eq!(
        read(&["find", "--role", "button", "--text", "Add to cart"])["count"],
        1
    );
    let old = run(&["action", "click", &index, "--snapshot-id", id]);
    assert_eq!(
        code(&old),
        4,
        "old observations must not resolve against a newer snapshot: {}",
        stdout(&old)
    );
    read(&["capture"]);
    read(&["action", "click", &index]);
    assert_eq!(
        read(&[
            "eval",
            "({trusted:window.trusted, activated:window.activated, executed:window.executed})"
        ])["result"],
        json!({"trusted":true,"activated":true,"executed":1}).to_string()
    );
    read(&["capture"]);
    read(&[
        "eval",
        "document.getElementById('victim').textContent='Delete Bob';'changed'",
    ]);
    let changed = run(&["action", "click", &index]);
    assert_eq!(
        code(&changed),
        4,
        "changed action semantics must invalidate the observation: {}",
        stdout(&changed)
    );
    let links = read(&["capture"]);
    let link = links["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|el| el["id"] == "destination")
        .unwrap()["index"]
        .to_string();
    read(&[
        "eval",
        "const base=document.createElement('base');base.href='/other/';document.head.appendChild(base);'changed'",
    ]);
    let redirected = run(&["action", "click", &link]);
    assert_eq!(
        code(&redirected),
        4,
        "a base URL change must invalidate the observed link destination: {}",
        stdout(&redirected)
    );
    read(&["eval", "document.querySelector('base').remove();'restored'"]);
    read(&["capture"]);
    read(&[
        "eval",
        "document.body.insertAdjacentHTML('beforeend','<div id=overlay style=\"position:fixed;inset:0;z-index:999;background:white\">modal</div>');'covered'",
    ]);
    let covered = run(&["action", "click", &index]);
    assert_eq!(
        code(&covered),
        7,
        "covered controls must not be activated: {}",
        stdout(&covered)
    );
    assert!(
        stdout(&covered).contains("covered by div#overlay"),
        "the error must name what covers the target: {}",
        stdout(&covered)
    );
    assert_eq!(read(&["eval", "window.executed"])["result"], "1");
    read(&[
        "eval",
        "document.getElementById('overlay').remove();'uncovered'",
    ]);
    read(&["action", "hover", &index]);
    read(&[
        "eval",
        "window.wrongClicks=0;window.rightClicks=0;document.body.insertAdjacentHTML('beforeend',`<div id=hoverProof><button id=wrongTarget style=\"position:fixed;left:200px;top:300px;width:150px;height:80px;z-index:20\" onclick=\"window.wrongClicks++\">Delete all</button><button id=movingTarget style=\"position:fixed;left:200px;top:300px;width:150px;height:80px;z-index:21\" onmouseenter=\"this.style.left='500px'\" onclick=\"window.rightClicks++\">Safe action</button></div>`);'ready'",
    ]);
    let moving = read(&["capture"]);
    let target = moving["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|el| el["id"] == "movingTarget")
        .unwrap()["index"]
        .to_string();
    let moved = run(&["action", "click", &target]);
    assert_eq!(code(&moved), 7, "{}", stdout(&moved));
    assert_eq!(
        read(&["eval", "[window.wrongClicks,window.rightClicks]"])["result"],
        "[0,0]",
        "pointer positioning must not click a control exposed by hover"
    );
    read(&[
        "eval",
        "document.getElementById('hoverProof').remove();'removed'",
    ]);
    read(&[
        "eval",
        "window.wrappedClicks=0;document.body.insertAdjacentHTML('beforeend',`<div id=wrappedProof style=\"position:fixed;left:8px;top:350px;width:120px;font:16px/40px monospace;z-index:30\"><span style=\"display:inline-block;width:90px\"></span><a id=wrapped href=#ok onclick=\"event.preventDefault();window.wrappedClicks++\">one two three</a></div>`);'ready'",
    ]);
    let wrapped = read(&["capture"]);
    let target = wrapped["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|el| el["id"] == "wrapped")
        .unwrap()["index"]
        .to_string();
    read(&["action", "click", &target]);
    assert_eq!(read(&["eval", "window.wrappedClicks"])["result"], "1");
    read(&[
        "eval",
        "const r=document.getElementById('wrapped').getClientRects()[0];const cover=document.createElement('div');cover.id='fragmentCover';Object.assign(cover.style,{position:'fixed',left:r.left+'px',top:r.top+'px',width:r.width+'px',height:r.height+'px',zIndex:40});document.body.appendChild(cover);'covered'",
    ]);
    read(&["action", "click", &target]);
    assert_eq!(read(&["eval", "window.wrappedClicks"])["result"], "2");
    read(&[
        "eval",
        "document.getElementById('wrappedProof').remove();document.getElementById('fragmentCover').remove();'removed'",
    ]);
    read(&[
        "eval",
        "window.labelClicks=0;window.passedThrough=0;document.body.insertAdjacentHTML('beforeend',`<div id=childProof style=\"position:fixed;left:8px;top:420px;z-index:30\"><button id=labelled onclick=\"window.labelClicks++\"><span>Labelled</span></button><div onclick=\"window.passedThrough++\"><button id=inert style=\"pointer-events:none\">Inert</button></div></div>`);'ready'",
    ]);
    let children = read(&["capture"]);
    let index_of = |id: &str| {
        children["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|el| el["id"] == id)
            .unwrap()["index"]
            .to_string()
    };
    read(&["action", "click", &index_of("labelled")]);
    assert_eq!(read(&["eval", "window.labelClicks"])["result"], "1");
    let inert = run(&["action", "click", &index_of("inert")]);
    assert_eq!(
        code(&inert),
        7,
        "a press that lands on an ancestor never reaches the target: {}",
        stdout(&inert)
    );
    assert_eq!(read(&["eval", "window.passedThrough"])["result"], "0");
    read(&[
        "eval",
        "document.getElementById('childProof').remove();'removed'",
    ]);
    let text = read(&["capture", "--include", "text"]);
    assert!(text["text_content"].as_str().unwrap().contains("12345 KRW"));
    read(&[
        "eval",
        "document.body.insertAdjacentHTML('beforeend',`<div id=pane style=\"height:200px;overflow:auto\"><div id=chart style=\"margin:3000px 0;width:120px;height:80px\"></div></div>`);'ready'",
    ]);
    let shot = read(&["capture", "--include", "screenshot", "--selector", "#chart"]);
    assert_eq!(
        (&shot["screenshot_width"], &shot["screenshot_height"]),
        (&serde_json::json!(120), &serde_json::json!(80)),
        "the image must hold the element alone: {shot}"
    );
    assert_eq!(
        read(&[
            "eval",
            "[scrollY,document.getElementById('pane').scrollTop]"
        ])["result"],
        "[0,0]",
        "a screenshot must leave the page scrolled as it was"
    );
    read(&["eval", "document.getElementById('pane').remove();'removed'"]);
    read(&[
        "eval",
        "new Promise(resolve=>{const frame=document.createElement('iframe');frame.onload=()=>resolve('created');frame.src='/frame';document.body.appendChild(frame)})",
    ]);
    read(&["frame", "url", "/frame"]);
    read(&[
        "eval",
        "document.body.innerHTML='<a id=slow href=/parsingframe>Continue</a>';'ready'",
    ]);
    let frame = read(&["capture"]);
    let slow = frame["elements"][0]["index"].to_string();
    let landed = read(&["action", "click", &slow, "--capture"]);
    assert!(
        landed["elements"]
            .as_array()
            .is_some_and(|elements| elements.iter().any(|el| el["id"] == "parsed")),
        "{landed}"
    );
    read(&["frame", "main"]);
    read(&["capture"]);
}

/// A result that is announced by something that comes and goes, and whose wording
/// nobody knows beforehand, can be waited for.
pub fn assert_wait_contract(run: impl Fn(&[&str]) -> Output, base: &str) {
    let read = |args: &[&str]| {
        let output = run(args);
        assert_eq!(code(&output), 0, "{args:?}: {}", stdout(&output));
        serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("JSON output")
    };
    read(&["capture", "--url", &format!("{base}/second")]);
    read(&[
        "eval",
        r#"document.body.innerHTML = '<button>Refund</button><p id="out"></p><iframe srcdoc="<button>Pay</button>"></iframe>';
        document.querySelector('iframe').onload = (e) => {
          const inside = e.target.contentDocument;
          inside.querySelector('button').onclick = () => setTimeout(() => inside.body.append('Paid'), 2000);
        };
        window.refund = () => {
          setTimeout(() => { out.textContent = 'Working'; }, 1000);
          setTimeout(() => { out.hidden = true; document.body.append('Ref R-77'); }, 5000);
        }; 'ready'"#,
    ]);
    // It has not come yet, so it is not there: the wait must not pass that off as the end.
    let early = read(&["wait", "text", "Working", "--gone"]);
    assert_eq!(early["already"], true, "{early}");

    // Begun only after the page was last read, so that no command can read the change
    // before the wait, however long one takes.
    read(&["find", "--role", "button"]);
    read(&["eval", "refund(), 'begun'"]);
    let changed = run(&["wait", "change", "--capture"]);
    let page = snapshot(&changed).page_lines().join("\n");
    assert!(page.contains("Working"), "{page}");
    // `#out` stays in the document, unpainted.
    let gone = read(&["wait", "selector", "#out", "--gone"]);
    assert_eq!(gone["already"], false, "{gone}");
    let page = snapshot(&run(&["capture"])).page_lines().join("\n");
    assert!(
        page.contains("Ref R-77") && !page.contains("Working"),
        "{page}"
    );

    // What an iframe shows is part of the page.
    read(&["find", "--text", "Pay", "--click"]);
    let paid = read(&["wait", "change"]);
    assert_eq!(paid["already"], false, "{paid}");
    read(&["wait", "text", "Paid"]);

    let never = run(&["wait", "--timeout", "1", "change"]);
    assert_eq!(code(&never), 5, "{}", stdout(&never));
}

/// `wait navigation` settles on a navigation since the previous command: one the
/// wait sees commit, one still loading when it begins, or one that finished
/// between the two commands, and on a history traversal whether or not the
/// back/forward cache restores the page. The pending `load` of the document the
/// previous command left the tab on is no navigation, nor is one a wait has
/// already reported.
pub fn assert_navigation_wait_contract(run: impl Fn(&[&str]) -> Output, base: &str) {
    let ok = |args: &[&str]| {
        let output = run(args);
        assert_eq!(code(&output), 0, "{args:?}: {}", stdout(&output));
        output
    };
    let wait = |timeout: &str| run(&["wait", "--timeout", timeout, "navigation"]);
    let at = |path: &str| {
        assert!(
            stdout(&ok(&["eval", "location.pathname"])).contains(path),
            "expected to be at {path}"
        );
    };

    ok(&["action", "navigate", &format!("{base}/heldload")]);
    let held = wait("2");
    assert_eq!(
        code(&held),
        5,
        "the current document's load is no navigation: {}",
        stdout(&held)
    );

    ok(&["action", "navigate", &format!("{base}/slowredir")]);
    let redirected = wait("10");
    assert_eq!(
        code(&redirected),
        0,
        "a page-initiated navigation: {}",
        stdout(&redirected)
    );
    at("/redirtarget");

    ok(&["action", "navigate", &format!("{base}/frame")]);
    ok(&["eval", "setTimeout(() => history.back(), 300)"]);
    let traversed = wait("5");
    assert_eq!(
        code(&traversed),
        0,
        "a history traversal: {}",
        stdout(&traversed)
    );
    at("/redirtarget");

    ok(&["eval", "location.href = '/heldload'"]);
    let loading = wait("5");
    assert_eq!(
        code(&loading),
        0,
        "a navigation still loading: {}",
        stdout(&loading)
    );
    at("/heldload");

    ok(&["eval", "location.href = '/redirtarget'"]);
    std::thread::sleep(std::time::Duration::from_secs(1));
    let finished = wait("5");
    assert_eq!(
        code(&finished),
        0,
        "a navigation finished in the gap: {}",
        stdout(&finished)
    );
    at("/redirtarget");
    let reported = wait("2");
    assert_eq!(
        code(&reported),
        5,
        "a reported navigation is not reported again: {}",
        stdout(&reported)
    );
}

/// A click, a hover and a drag land on the element the bridge measured, whatever
/// frame it is in.
pub fn assert_pointer_contract(run: impl Fn(&[&str]) -> Output, base: &str) {
    let ok = |args: &[&str]| {
        let output = run(args);
        assert_eq!(code(&output), 0, "{args:?}: {}", stdout(&output));
        stdout(&output)
    };
    ok(&["action", "navigate", &format!("{base}/padparent")]);
    for frame in ["/pad?near", "/pad?deep"] {
        wait_for(std::time::Duration::from_secs(10), frame, || {
            (code(&run(&["frame", "url", frame])) == 0).then_some(())
        });
        let page: serde_json::Value = serde_json::from_str(&ok(&["capture"])).unwrap();
        let index = |id: &str| {
            let elements = page["elements"].as_array().unwrap();
            let element = elements.iter().find(|element| element["id"] == id);
            element.unwrap_or_else(|| panic!("#{id}: {page}"))["index"].to_string()
        };
        ok(&["action", "click", &index("press")]);
        ok(&["action", "hover", &index("over")]);
        ok(&["action", "drag", &index("card"), &index("bin")]);
        let done = ok(&["eval", "done.join()"]);
        assert!(
            done.contains("pressed,entered,dropped card"),
            "{frame}: {done}"
        );
        ok(&["frame", "main"]);
    }
}

/// What has no number is reached by its point, and typing without one goes to what has
/// the focus.
pub fn assert_point_contract(run: impl Fn(&[&str]) -> Output, base: &str) {
    let ok = |args: &[&str]| {
        let output = run(args);
        assert_eq!(code(&output), 0, "{args:?}: {}", stdout(&output));
        stdout(&output)
    };
    let done = || ok(&["eval", "done.splice(0).join(' ')"]);
    ok(&["action", "navigate", &format!("{base}/drawn")]);

    let nowhere = run(&["action", "type", "focus", "x"]);
    assert_eq!(code(&nowhere), 7, "{}", stdout(&nowhere));
    ok(&["action", "click", "50,100"]);
    ok(&["action", "type", "focus", "=A\n"]);
    assert!(done().contains("mousedown 50,60 mouseup 50,60 = A Enter"));
    ok(&["action", "drag", "10,50", "110,90"]);
    assert!(done().contains("mousedown 10,10 mouseup 110,50"));

    ok(&[
        "action", "scroll", "down", "--over", "50,100", "--amount", "240",
    ]);
    assert!(done().contains("wheel 240"));
    ok(&["action", "scroll", "down", "--amount", "300"]);
    let moved = ok(&["eval", "[scrollY, pane.scrollTop].join()"]);
    assert!(moved.contains("0,300"), "{moved}");

    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    ok(&["find", "--role", "combobox", "--hover"]);
    ok(&["find", "--role", "combobox", "--select", "Team"]);
    ok(&["action", "upload", file]);
    assert!(done().contains("over Team Cargo.toml"));

    let outside = run(&["action", "click", "5000,10"]);
    assert_eq!(code(&outside), 7, "{}", stdout(&outside));
    let left = ok(&["action", "click", "20,20"]);
    assert!(left.contains("/second"), "{left}");
}

/// A page that the server drew is acted on once its script, which draws it anew, has run.
/// An application that draws itself is read once it has; a control is waited for and told
/// apart by its row; and an open dialog is what there is until it closes.
pub fn assert_app_contract(run: impl Fn(&[&str]) -> Output, base: &str) {
    let ok = |args: &[&str]| {
        let output = run(args);
        assert_eq!(code(&output), 0, "{args:?}: {}", stdout(&output));
        stdout(&output)
    };
    let done = || ok(&["eval", "log.textContent"]);
    ok(&["action", "navigate", &format!("{base}/signin")]);
    ok(&["find", "--label", "Email", "--fill", "ada"]);
    ok(&["find", "--text", "Sign in", "--click"]);
    assert!(done().contains("signed in as ada"), "{}", done());

    let begun = std::time::Instant::now();
    let page = ok(&["capture", "--full-page", "--url", &format!("{base}/app")]);
    for text in ["#1043", "(image: Overdue)"] {
        assert!(page.contains(text), "{text}: {page}");
    }
    // On a busy machine an iframe may take longer than a capture waits for it.
    assert!(
        page.contains("/crosschild?late") && !page.contains("unread")
            || begun.elapsed() > std::time::Duration::from_secs(3),
        "every iframe is read or waited for: {page}"
    );

    let refund = ["find", "--text", "Refund", "--click"];
    ok(&[&refund[..], &["--row", "#1043"]].concat());
    let asked = ok(&["capture"]);
    assert!(
        asked.contains("Refund #1043?") && !asked.contains("Orders"),
        "{asked}"
    );
    ok(&refund);
    ok(&["find", "--label", "Reason", "--fill", "late"]);
    let log = done();
    assert!(log.contains("refunded 1043;because late;"), "{log}");

    // What loads no page is not waited for. The fastest of three, since another process
    // may take the machine.
    let fastest = (0..3)
        .map(|_| {
            let begun = std::time::Instant::now();
            ok(&["find", "--role", "button", "--text", "Search", "--click"]);
            begun.elapsed()
        })
        .min();
    assert!(
        fastest < Some(std::time::Duration::from_secs(2)),
        "{fastest:?}"
    );

    let number = |text: &str| {
        let found = ok(&["find", "--text", text]);
        let found: serde_json::Value = serde_json::from_str(&found).expect("find json");
        found["matches"][0]["index"].to_string()
    };
    ok(&["action", "click", &number("report.xlsx"), "--double"]);
    ok(&["action", "click", &number("report.xlsx"), "--right"]);
    assert!(done().contains("opened;menu;"));
    let attach = ok(&["action", "click", &number("Attach")]);
    assert!(attach.contains("asks_for_file"), "{attach}");
    let files =
        ["Cargo.toml", "src/main.rs"].map(|f| format!("{}/{f}", env!("CARGO_MANIFEST_DIR")));
    let upload = ["action", "upload", &files[0], &files[1], "--to"];
    ok(&[&upload[..], &[&number("Attach")]].concat());
    assert!(done().contains("Cargo.toml+main.rs;"));

    ok(&["find", "--label", "Coupon", "--fill", "half"]);
    let used = ok(&["action", "key-press", "Enter", "--capture"]);
    assert!(
        !used.contains("Coupon"),
        "what a key loads in an iframe is waited for: {used}"
    );

    let shot = std::env::temp_dir().join(format!("webpilot-app-{}.png", std::process::id()));
    let path = shot.to_str().expect("utf-8 path");
    let whole = ["capture", "--full-page", "--include", "screenshot"];
    ok(&[&whole[..], &["--output", path]].concat());
    let png = std::fs::read(&shot).expect("the screenshot");
    let _ = std::fs::remove_file(&shot);
    let height = u32::from_be_bytes(png[20..24].try_into().unwrap());
    assert!(height > 6000, "a picture to keep is not scaled: {height}");
    assert!(ok(&["eval", "far.naturalWidth"]).contains('9'));

    ok(&[
        "eval",
        "document.body.prepend(Object.assign(document.createElement('a'), { href: '/app', target: '_blank', text: 'Open orders' }))",
    ]);
    let opened = ok(&["find", "--text", "Open orders", "--click", "--capture"]);
    assert!(
        opened.contains("#1043"),
        "a tab that a click opens is read once it has drawn itself: {opened}"
    );
}

/// The console tells what the page logged and what went wrong in it, whether or not
/// anything was attached then.
pub fn assert_console_contract(run: impl Fn(&[&str]) -> Output, base: &str) {
    let read = |args: &[&str]| -> Vec<serde_json::Value> {
        let output = run(&[&["console", "read"], args].concat());
        let read: serde_json::Value = serde_json::from_str(&stdout(&output)).expect("console json");
        read["entries"].as_array().expect("entries").clone()
    };
    run(&["action", "navigate", &format!("{base}/pageerror")]);
    let entries = wait_for(std::time::Duration::from_secs(10), "the console", || {
        Some(read(&[])).filter(|entries| entries.len() >= 5)
    });
    let told = |source: &str| -> Vec<String> {
        let of = entries.iter().filter(|entry| entry["source"] == source);
        of.map(|entry| {
            format!(
                "{} {} {}",
                entry["level"], entry["message"], entry["location"]
            )
        })
        .collect()
    };
    let [exception] = &told("exception")[..] else {
        panic!("the cancelled one is not shown: {entries:?}")
    };
    assert!(exception.contains("pageErrorMarker") && exception.contains("/pageerror:"));
    let [rejection] = &told("rejection")[..] else {
        panic!("the one handled late is taken back: {entries:?}")
    };
    assert!(rejection.contains("rejection-marker"), "{rejection}");
    let logged = told("console");
    assert!(
        matches!(&logged[..], [failed, loaded] if failed.starts_with("\"error\"") && failed.contains("assert-marker")
            && loaded.contains(r#"loaded {\"items\":[1,\"a\"]}"#)),
        "{logged:?}"
    );
    assert!(told("browser")[0].contains("/empty503"), "{entries:?}");

    assert_eq!(read(&["--level", "log"]).len(), 1);
    assert_eq!(code(&run(&["console", "clear"])), 0);
    assert!(read(&[]).is_empty());
}

/// A command that names a tab acts there, in view or not, and leaves the pinned tab
/// pinned, also when it opens the tab; one that fails to load is closed.
pub fn assert_tab_contract(run: impl Fn(&[&str]) -> Output, base: &str) {
    let open = |command: &[&str], path: &str| {
        let output = run(&[command, &[&format!("{base}{path}")]].concat());
        serde_json::from_str::<serde_json::Value>(&stdout(&output)).unwrap()
    };
    let capture = ["capture", "--tab", "new", "--url"];
    let navigate = ["action", "navigate", "--tab", "new"];
    let pinned_at = |path: &str| {
        let status = stdout(&run(&["status"]));
        assert!(status.contains(path), "pinned elsewhere: {status}");
    };
    let pinned = open(&["tab", "new"], "/controls")["id"].take();
    let opened = open(&navigate, "/frame")["new_tab"].take();
    assert_eq!(opened["pinned"], false, "{opened}");
    let behind = open(&capture, "/second")["tab_id"].take();
    let behind = behind.as_str().expect("the capture names its tab");
    pinned_at("/controls");
    assert_eq!(code(&run(&["capture", "--tab", "new"])), 7);

    // Chrome draws no frame of a tab that is not in view, unless it is made to.
    let drawn = run(&[
        "--tab",
        behind,
        "eval",
        "new Promise((done) => requestAnimationFrame(() => done(location.pathname)))",
    ]);
    assert!(
        code(&drawn) == 0 && stdout(&drawn).contains("/second"),
        "{}",
        stdout(&drawn)
    );
    pinned_at("/controls");

    for command in [&["tab", "new"][..], &capture] {
        let failed = open(command, "/empty503")["error"].take();
        assert_eq!(failed["code"], "NavigationFailed", "{failed}");
        assert_eq!(failed["pinned_tab"], pinned, "{failed}");
        assert!(
            failed["message"].as_str().unwrap().contains("HTTP 503"),
            "{failed}"
        );
        pinned_at("/controls");
        let gone = run(&["--tab", failed["closed_tab"].as_str().unwrap(), "eval", "1"]);
        assert_eq!(code(&gone), 4, "{}", stdout(&gone));
    }
}

/// One capture shows the page as it reads, iframes included, and every number in it
/// can be acted on.
pub fn assert_page_view_contract(run: impl Fn(&[&str]) -> Output, base: &str) {
    let cross = base.replace("127.0.0.1", "localhost");
    let url = format!("{base}/view");
    let view = |args: &[&str]| {
        let output = run(args);
        assert_eq!(code(&output), 0, "{args:?}: {}", stdout(&output));
        let snapshot = snapshot(&output);
        (snapshot.page_lines().join("\n"), snapshot)
    };
    let (text, page) = view(&["capture", "--url", &url]);
    let expected = format!(
        r#"[1 link "Home" href="/second"] [2 link "Docs" href="/second#docs"]
# Orders
#1042 | Kim kim@example.com | Paid | [3 button "Refund"]
[4 combobox "Plan" = "Team" options("Free", "Team")]
[5 checkbox "Email me" unchecked]
[6 button "Slotted"] [7 button "Own"]
See [1] and (9 button "Pay"]
Newest
iframe about:srcdoc:
  Note
  [9 button "Inside"]
iframe "Payment" {cross}/crosschild?late:
  [10 button "Pay"] [11 textbox "Card number"] [12 link "Receipt" href="/framed2"]"#
    );
    assert_eq!(text, expected);
    let outside = page.outside_view.expect("a view of part of the page");
    assert_eq!((outside.controls, outside.added), (1, 0));

    for action in [
        &["action", "click", "9"][..],
        &["action", "type", "11", "4242"],
        &["action", "click", "10"],
        &["action", "click", "3"],
    ] {
        assert_eq!(code(&run(action)), 0, "{action:?}");
    }
    let (after, _) = view(&["capture"]);
    for changed in [
        "| Refunded |",
        r#"[9 button "Done"]"#,
        r#"[11 textbox "Card number" = "4242"#,
    ] {
        assert!(after.contains(changed), "{changed} missing: {after}");
    }
    // The page the commands act in is still the one around the iframes.
    let here = stdout(&run(&["eval", "location.pathname"]));
    assert!(here.contains("/view"), "{here}");
    let found = run(&[
        "find",
        "--role",
        "link",
        "--text",
        "Receipt",
        "--click",
        "--capture",
    ]);
    assert_eq!(
        iframes_read(&found)[1],
        format!("{cross}/framed2"),
        "{}",
        stdout(&found)
    );

    let (whole, page) = view(&["capture", "--full-page"]);
    assert!(whole.ends_with("Fine print\n[8 button \"Far\"]"), "{whole}");
    assert!(
        page.outside_view.is_none()
            && whole.contains("Newest\nScrolled out")
            && !whole.contains("Collapsed"),
        "{whole}"
    );
}
