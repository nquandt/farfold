"use strict";
const $ = (id) => document.getElementById(id);
let key = sessionStorage.getItem("key") || localStorage.getItem("stay"), state = null, turn = 0;
/// The folder on the screen. `cursor` is the row that the arrow keys move.
let now = null, found = null, order = { by: "name", down: false }, picked = new Set(), last = -1, most = 500, cursor = 0;

// ---- small helpers ----

/// Text only ever goes in as text, so a file name can never become a part of the page.
function h(tag, more, ...inside) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(more || {})) {
    if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else if (v === true) e.setAttribute(k, "");
    else if (v !== false && v != null) e.setAttribute(k, v);
  }
  e.append(...inside.flat(3).filter((x) => x != null && x !== false && x !== ""));
  return e;
}
const SHAPES = {
  folder: "M3 7a2 2 0 0 1 2-2h4l2 2.5h8a2 2 0 0 1 2 2V17a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z", drive: "M4 14l2.6-8h10.8L20 14v5H4zM4 14h16M16.5 16.6h.01", lock: "M6 11h12v9H6zM8.5 11V8a3.5 3.5 0 0 1 7 0v3",
  file: "M6 3h8l4 4v14H6zM14 3v4h4", text: "M6 3h8l4 4v14H6zM14 3v4h4M9 12h6M9 16h6", image: "M4 5h16v14H4zM4 16l4.5-4.5 4 4 2.5-2.5 5 5M15.5 9h.01", video: "M4 6h11v12H4zM15 10.5l5-3v9l-5-3", audio: "M9 18V6l10-2v12M9 18a2.5 2.5 0 1 1-5 0 2.5 2.5 0 0 1 5 0zM19 16a2.5 2.5 0 1 1-5 0 2.5 2.5 0 0 1 5 0z", pack: "M4 8l8-4 8 4v9l-8 4-8-4zM4 8l8 4 8-4M12 12v9",
  search: "M11 5a6 6 0 1 0 0 12 6 6 0 0 0 0-12zM15.5 15.5L20 20", up: "M12 16V5M7.5 9.5L12 5l4.5 4.5M5 19h14", down: "M12 5v11M7.5 11.5L12 16l4.5-4.5M5 19h14", plus: "M12 6v12M6 12h12", list: "M9 7h11M9 12h11M9 17h11M4.5 7h.01M4.5 12h.01M4.5 17h.01", grid: "M5 5h5.5v5.5H5zM13.5 5H19v5.5h-5.5zM5 13.5h5.5V19H5zM13.5 13.5H19V19h-5.5z",
  more: "M12 6h.01M12 12h.01M12 18h.01", trash: "M5 7h14M10 7V4.5h4V7M7 7l1 13h8l1-13", gear: "M4 7h9M17 7h3M4 17h3M11 17h9M15 5v4M9 15v4", cloud: "M7.5 18.5a4 4 0 0 1-.6-7.9 5.5 5.5 0 0 1 10.6 1.1 3.5 3.5 0 0 1-.6 6.8z", check: "M5 12.5l4.5 4.5L19 7.5", pin: "M9 4h6l-1 6 3 3H7l3-3zM12 13v7", part: "M12 4a8 8 0 1 0 0 16zM12 4a8 8 0 0 1 0 16", clock: "M12 4a8 8 0 1 0 0 16 8 8 0 0 0 0-16zM12 8v4.5l3 1.5", pen: "M5 19l1-4L16 5l3 3L9 18z", close: "M6 6l12 12M18 6L6 18", left: "M14.5 6l-6 6 6 6", right: "M9.5 6l6 6-6 6",
  grow: "M14 4h6v6M20 4l-7 7M10 20H4v-6M4 20l7-7", shrink: "M20 10h-6V4M14 10l6-6M4 14h6v6M10 14l-6 6",
  fold: "M6 9.5l6 6 6-6", unfold: "M6 14.5l6-6 6 6", warn: "M12 4.5l8.5 14.5h-17zM12 10v4M12 16.6h.01", off: "M7.5 18.5a4 4 0 0 1-.6-7.9 5.5 5.5 0 0 1 10.6 1.1 3.5 3.5 0 0 1-.6 6.8zM5 4.5l14 16", sync: "M5 12a7 7 0 0 1 12-4.9L19 9M19 5v4h-4M19 12a7 7 0 0 1-12 4.9L5 15M5 19v-4h4", slow: "M4 16a8 8 0 1 1 16 0M12 16l-4-3.5", people: "M9 11.5a3.2 3.2 0 1 0 0-6.4 3.2 3.2 0 0 0 0 6.4zM3.5 19a5.5 5.5 0 0 1 11 0M16 11.5a2.7 2.7 0 1 0-1-5.2M17 14.2a4.8 4.8 0 0 1 3.5 4.8", computer: "M4 5h16v10.5H4zM9 19h6M12 15.5V19", home: "M4 11l8-6.5 8 6.5M6 9.5V19h12V9.5", menu: "M4 7h16M4 12h16M4 17h16", copy: "M9 9h10v11H9zM15 9V5H5v11h4", move: "M3 7a2 2 0 0 1 2-2h4l2 2.5h8a2 2 0 0 1 2 2V17a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2zM9 13.5h6M12.5 11l2.5 2.5-2.5 2.5", help: "M12 4a8 8 0 1 0 0 16 8 8 0 0 0 0-16zM9.8 9.8a2.2 2.2 0 1 1 3.2 2c-.7.4-1 .8-1 1.6M12 16.2h.01",
};
function icon(name, label) {
  const s = document.createElementNS("http://www.w3.org/2000/svg", "svg"), p = document.createElementNS("http://www.w3.org/2000/svg", "path");
  s.setAttribute("viewBox", "0 0 24 24"); p.setAttribute("d", SHAPES[name]);
  if (label) { s.setAttribute("role", "img"); s.setAttribute("aria-label", label); } else s.setAttribute("aria-hidden", "true");
  s.append(p); return s;
}
/// `icon` in `kind`: only the picture shows. `short`: only the picture on a narrow page.
function button(text, click, kind, sign) {
  const only = kind && kind.includes("icon"), short = kind && kind.includes("short");
  return h("button", { type: "button", class: kind, title: (only || short) && text, "aria-label": (only || short) && text, onclick: async (e) => {
    const b = e.currentTarget; e.stopPropagation(); b.disabled = true;
    try { await click(b); } catch (x) { toast(x.message, "bad"); } finally { b.disabled = false; }
  } }, sign && icon(sign), !only && h("span", {}, text));
}
const go = (text, href, kind, sign) => h("a", { class: "button " + (kind || ""), href }, sign && icon(sign), h("span", {}, text));
/// New content, and the keyboard stays on the same thing.
function swap(e, ...inside) {
  const a = document.activeElement, name = (x) => x.tagName + (x.getAttribute("data-k") || x.getAttribute("href") || x.getAttribute("aria-label") || x.textContent), had = a !== e && e.contains(a) && name(a);
  e.replaceChildren(...inside.flat(3).filter((x) => x != null && x !== false && x !== ""));
  if (had) { const n = [...e.querySelectorAll("a, button, input, select")].find((x) => name(x) === had); if (n) n.focus({ preventScroll: true }); }
}
function say(text) { if ($("problem").textContent !== (text || "")) $("problem").textContent = text || ""; $("problem").hidden = !text; }
function toast(text, kind, act) {
  const t = h("div", { class: "toast " + (kind || "") }, kind === "bad" && icon("warn"), h("div", {}, text), act, button("Close", () => t.remove(), "icon", "close"));
  $("toasts").append(t);
  setTimeout(() => t.remove(), act || kind ? 12000 : 5000);
  return t;
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const leave = () => { key = null; sessionStorage.removeItem("key"); localStorage.removeItem("stay"); };
async function call(what, q) {
  let r;
  try { r = await fetch("/api/" + what, { method: "POST", headers: { "X-Farfold-Key": key || "" }, body: JSON.stringify(q || {}) }); } catch { throw new Error("farfold does not run on this computer now. This page goes on when it is back."); }
  if (r.status === 403) { leave(); throw new Error("This page is not open for you any more."); }
  return r;
}
async function ask(what, q) {
  const a = await (await call(what, q)).json();
  if (a.error) throw new Error(a.error);
  return a;
}

const size = (n) => { let i = 0; while (n >= 1024 && i < 5) { n /= 1024; i++; } return (i && n < 100 ? n.toFixed(1) : Math.round(n)) + " " + ["B", "KB", "MB", "GB", "TB", "PB"][i]; };
function time(ms) {
  const d = new Date(ms), far = Date.now() - ms, day = new Date().toDateString() === d.toDateString();
  if (day) return "Today, " + d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  return d.toLocaleDateString([], far < 3e10 ? { month: "short", day: "numeric" } : { year: "numeric", month: "short", day: "numeric" });
}
const exact = (ms) => new Date(ms).toLocaleString([], { dateStyle: "medium", timeStyle: "short" });
const many = (n, one, more) => n.toLocaleString() + " " + (n === 1 ? one : more || one + "s");
const join = (a, b) => (a ? a + "/" + b : b);
const up = (p) => p.split("/").slice(0, -1).join("/");
const base = (p) => p.split("/").pop();
const end = (n) => (n.includes(".") ? n.split(".").pop().toLowerCase() : "");
const KINDS = {
  image: "jpg jpeg png gif webp avif bmp ico svg", photo: "heic heif tif tiff raw cr2 nef arw dng psd", video: "mp4 m4v mov webm ogv", film: "mkv avi wmv mpg mpeg flv ts", audio: "mp3 m4a aac ogg oga opus wav flac", pdf: "pdf", pack: "zip 7z rar tar gz tgz xz zst bz2 iso dmg exe msi deb",
  text: "txt md log csv tsv json jsonl xml yaml yml toml ini conf cfg env sh bash zsh fish ps1 bat cmd rs py js mjs ts tsx jsx css scss html htm c h cpp hpp cc cs java kt go rb php pl lua sql r swift gcode nc srt vtt tex rst diff patch service gitignore lock",
};
const kindOf = (n) => { const e = end(n); return Object.keys(KINDS).find((k) => KINDS[k].split(" ").includes(e)) || (/^(readme|license|makefile|dockerfile)/i.test(n) ? "text" : "other"); };
const signOf = (e) => (e.dir ? "folder" : { image: "image", photo: "image", video: "video", film: "video", audio: "audio", pdf: "text", text: "text", pack: "pack" }[kindOf(e.name)] || "file");

const link = (drive, path) => "#/d/" + [drive, ...(path ? path.split("/") : [])].map(encodeURIComponent).join("/");
function where() {
  const p = location.hash.slice(2).split("/").map((x) => { try { return decodeURIComponent(x); } catch { return x; } });
  return p[0] === "d" && p[1] ? { view: "files", drive: p[1], path: p.slice(2).filter(Boolean).join("/") } : p[0] === "deleted" ? { view: "deleted", drive: p[1] } : { view: ["settings", "sharing"].includes(p[0]) ? p[0] : "home" };
}
const drive = (n) => state.drives.find((d) => d.name === n);
const shut = (d) => d.locked && (!d.status || d.status.locked !== false);

// ---- windows on top ----

function win(title, ...inside) {
  const d = $("dialog");
  d.setAttribute("aria-label", title);
  d.replaceChildren(h("h2", {}, title), ...inside.filter(Boolean));
  if (!d.open) d.showModal();
}
const shutWin = () => $("dialog").close();
const rowOf = (...l) => h("div", { class: "buttons end" }, l);
/// Asks for one line of text. `done` can fail, and then the window stays.
function question(title, label, value, yes, done, secret) {
  const i = h("input", { type: secret ? "password" : "text", value, required: true, autocomplete: "off", spellcheck: "false" });
  const bad = h("p", { class: "bad", role: "alert" }), ok = h("button", { class: "first" }, yes);
  win(title, h("form", { onsubmit: async (e) => {
    e.preventDefault(); ok.disabled = true; bad.textContent = "";
    try { await done(i.value); shutWin(); } catch (x) { bad.textContent = x.message; i.focus(); i.select(); }
    ok.disabled = false;
  } }, h("label", { class: "field" }, h("span", { class: "quiet" }, label), i), bad, rowOf(button("Cancel", shutWin), ok)));
  i.focus();
  const dot = value ? value.lastIndexOf(".") : -1;
  if (!secret) i.setSelectionRange(0, dot > 0 ? dot : (value || "").length);
}
function sure(title, text, yes, done, danger) {
  const no = button("Cancel", shutWin);
  win(title, h("p", {}, text), rowOf(no, button(yes, async () => { await done(); shutWin(); }, danger ? "first danger" : "first")));
  no.focus();
}
function menu(x, y, items) {
  const m = $("menu"), from = document.activeElement;
  menu.from = from;
  m.replaceChildren(...items.filter(Boolean).map((i) => (i === "-" ? h("hr") : h("button", { type: "button", role: "menuitem", class: i.danger && "danger", onclick: async () => { m.hidden = true; if (from && from.isConnected) from.focus({ preventScroll: true }); try { await i.click(); } catch (e) { toast(e.message, "bad"); } } }, icon(i.sign), h("span", {}, i.text), i.key && h("kbd", {}, i.key)))));
  m.hidden = false;
  m.style.left = Math.max(8, Math.min(x, innerWidth - m.offsetWidth - 8)) + "px";
  m.style.top = Math.max(8, Math.min(y, innerHeight - m.offsetHeight - 8)) + "px";
  m.querySelector("button").focus({ preventScroll: true });
}
const dots = (label, items) => button(label, (b) => { b.disabled = false; b.focus({ preventScroll: true }); const r = b.getBoundingClientRect(); menu(r.right - 220, r.bottom + 4, items()); }, "icon", "more");
async function copy(text, b) {
  try { await navigator.clipboard.writeText(text); b.querySelector("span").textContent = "Copied"; } catch { toast("The browser does not allow it. Select the text and copy it", "bad"); }
}

// ---- how the drives are ----

const unlock = (d) => question("Unlock " + d.name, "Password", "", "Unlock", async (p) => {
  await ask("unlock", { drive: d.name, password: p });
  // The drive needs a moment to open.
  for (let i = 0; i < 8; i++) { await sleep(400); await load(); if (!shut(drive(d.name)) && drive(d.name).status) break; }
  await show();
}, true);
const lockIt = async (d) => { await ask("lock", { drive: d.name }); toast(d.name + " is locked"); await sleep(600); await load(); await show(); };
function closeDrive(d) {
  const n = d.status ? d.status.waiting : 0;
  sure("Remove " + d.name + " from this computer?", "The files stay on the server, and you can add the drive again." + (n ? " " + many(n, "change") + " did not get to the server yet. They stay on this computer, and go to the server when you add the drive again." : ""), "Remove", async () => { await ask("forget", { drive: d.name, force: n > 0 }); location.hash = "#/"; await load(); await show(); });
}
/// The text about changes that wait is there another way.
const notes = (d) => ((d.status && d.status.notes) || []).filter((n) => !n.includes("wait for the server"));
/// One drive in simple words. `kind`: ok, busy, wait (it works, but), no (someone must do something), off.
function how(d) {
  const s = d.status, n = s ? s.waiting : 0, w = many(n, "change");
  if (shut(d)) return { kind: "off", sign: "lock", word: "Locked", text: n ? w + " will be saved after you unlock it" : "It opens with its password" };
  if (!s) return { kind: "busy", sign: "sync", word: "Opening", text: "One moment" };
  if (s.problem) return { kind: "no", sign: "warn", word: "Not open", text: s.problem };
  if (s.now === "Refused") return { kind: "no", sign: "warn", word: "No access", text: "The owner of the server took the access of this computer away" };
  if ((s.held || []).some((x) => x.stopped)) return { kind: "no", sign: "warn", word: "A program is stopped", text: "The drive itself works" + (n ? ". " + w + " on the way to the server" : "") };
  if (!s.now.Connected) return { kind: "wait", sign: "off", word: "Offline", text: n ? w + " will be saved when the server is back" : "Files that are on this computer still open" };
  if (notes(d).length) return { kind: "no", sign: "warn", word: "Look at this", text: "The drive itself works" + (n ? ". " + w + " on the way to the server" : "") };
  if (s.now.Connected.relay) return { kind: "wait", sign: "slow", word: "Slow", text: "There is no direct way to the server now, so files take a detour" + (n ? ". " + w + " on the way" : "") };
  if (n) return { kind: "busy", sign: "sync", word: "Saving", text: w + " on the way to the server" };
  if (s.keeping && !s.keeping.done && !s.keeping.problem) return { kind: "busy", sign: "sync", word: "Copying", text: "Folders that stay here: " + size(s.keeping.here) + " of " + size(s.keeping.bytes) };
  return { kind: "ok", sign: "check", word: "Fine", text: state.only_shares ? "Shared from this computer" : "Connected, and all changes are saved" };
}
/// All of them together.
function health() {
  const l = state.drives.map((d) => [d, how(d)]), is = (k) => l.filter(([, w]) => w.kind === k), n = state.drives.reduce((n, d) => n + ((d.status && d.status.waiting) || 0), 0);
  const names = (l) => (l.length === 1 ? l[0][0].name : many(l.length, "drive")), locked = is("off").length, no = is("no"), off = l.filter(([, w]) => w.word === "Offline"), slow = l.filter(([, w]) => w.word === "Slow");
  const saved = n ? many(n, "change") + (n === 1 ? " is" : " are") + " only on this computer until then" : "All changes up to now are saved";
  if (state.only_shares && state.sharing && state.sharing.error) return { kind: "no", sign: "warn", title: "The settings have a problem", text: state.sharing.error };
  if ((state.problems || []).length) return { kind: "no", sign: "warn", title: "The server needs your attention", text: state.problems.join(". ") };
  if (state.only_shares && !no.length) return { kind: "ok", sign: "check", title: "Everything is fine", text: "This computer shares " + many(l.length, "folder") + (locked ? ". " + locked + (locked === 1 ? " needs its" : " need their") + " password to open here" : "") };
  if (!l.length) return { kind: "off", sign: "drive", title: "No drives yet", text: "Add a drive to see its files here" };
  if (no.length) return { kind: "no", sign: "warn", title: names(no) + (no.length === 1 ? " needs" : " need") + " your attention", text: no.length === 1 ? no[0][1].word : "See below" };
  if (off.length) return { kind: "wait", sign: "off", title: off.length + locked >= l.length ? "Offline" : names(off) + (off.length === 1 ? " is" : " are") + " offline", text: "farfold connects again by itself. " + saved };
  if (slow.length) return { kind: "wait", sign: "slow", title: names(slow) + (slow.length === 1 ? " is" : " are") + " slow now", text: "farfold looks for a direct way to the server" };
  if (is("busy").length) return { kind: "busy", sign: "sync", title: n ? "Saving your changes" : "Working", text: n ? many(n, "change") + " on the way to the server" : names(is("busy")) + ": " + is("busy")[0][1].word.toLowerCase() };
  return { kind: "ok", sign: "check", title: "Everything is fine", text: "All changes are saved on the server" + (locked ? ". " + many(locked, "drive") + (locked === 1 ? " is" : " are") + " locked" : "") };
}
const sharingHow = () => { const s = state.sharing; return s.error ? { kind: "no", sign: "warn", word: "Problem" } : s.other ? { kind: "off", sign: "people", word: "" } : !s.runs ? { kind: "no", sign: "warn", word: "Stopped" } : s.shares.some((f) => f.disk && f.disk.problem) ? { kind: "no", sign: "warn", word: "Look at this" } : { kind: "ok", sign: "check", word: "On" }; };
const mark = (w, label) => h("span", { class: "mark " + w.kind, title: label && w.word }, icon(w.sign, label && w.word));

let sideWas = "";
function side() {
  const at = where(), w = health(), s = state.sharing;
  const text = JSON.stringify([at.view, at.drive, state.drives.map((d) => [d.name, how(d)]), w, s && sharingHow(), size(state.copies[0]), state.copies[1], state.computer]);
  if (text === sideWas) return;
  sideWas = text;
  const a = (href, on, ...inside) => h("a", { href, "aria-current": on && "page" }, inside), t = (x) => h("span", { class: "t" }, x);
  const only = state.only_shares;
  swap($("side"),
    h("div", { class: "brand" }, "farfold", h("span", { class: "quiet" }, state.computer)),
    a("#/", at.view === "home", icon("home"), t("Overview")),
    state.drives.length > 0 && h("div", { class: "label" }, only ? "Folders" : "Drives"),
    state.drives.map((d) => a(link(d.name, ""), at.drive === d.name && at.view === "files", icon(only ? "folder" : "drive"), t(d.name), mark(how(d), true))),
    h("div", { class: "label" }, "More"),
    s && a("#/sharing", at.view === "sharing", icon("people"), t(only ? "Sharing" : "Shared folders"), !s.other && mark(sharingHow(), true)),
    state.drives.length > 0 && a("#/deleted/" + encodeURIComponent(at.drive || (state.drives[0] || {}).name || ""), at.view === "deleted", icon("trash"), t("Trash")),
    a("#/settings", at.view === "settings", icon("gear"), t("Settings")),
    localStorage.getItem("stay") && h("button", { type: "button", class: "out", onclick: async () => { await ask("signout").catch(() => {}); leave(); location.reload(); } }, icon("lock"), t("Sign out")),
    h("div", { class: "end" }, h("div", { class: "sum " + w.kind }, icon(w.sign), h("span", {}, w.title)), !only && h("div", { class: "quiet" }, size(state.copies[0]) + " of " + size(state.copies[1]) + " used here"), !only && h("progress", { max: state.copies[1] || 1, value: state.copies[0], "aria-label": "Space for local copies" })));
  swap($("top"), h("button", { type: "button", class: "icon", "aria-label": "Menu", "aria-controls": "side", onclick: () => drawer(true) }, icon("menu")), h("b", {}, { home: "Overview", settings: "Settings", deleted: "Trash", sharing: "Shared folders" }[at.view] || "farfold"), h("a", { href: "#/", class: "sum " + w.kind, "aria-label": w.title }, icon(w.sign)));
}
/// The list at the side, on a narrow page.
function drawer(open) {
  $("side").classList.toggle("open", open); $("shade").hidden = !open;
  if (open) { const a = $("side").querySelector("[aria-current], a"); if (a) a.focus(); }
}

// ---- the first page ----

const again = async () => { await load(); await show(); };
function joinCard() {
  const i = h("input", { type: "text", autocomplete: "off", spellcheck: "false", placeholder: "farfold2_…", "aria-label": "Invite" });
  return h("form", { class: "card", onsubmit: (e) => { e.preventDefault(); e.target.querySelector("button").click(); } }, icon("computer"), h("div", { class: "grow" }, h("b", {}, "Add a computer with an invite"), h("div", { class: "quiet" }, "On the computer with the files, make an invite with farfold invite or on its page. Paste it here."), i),
    button("Add", async () => { if (!i.value.trim()) return i.focus(); await ask("join", { invite: i.value }); toast("The computer is added"); location.hash = "#/"; await again(); }, "first"));
}
const allow = (p) => button("Always allow it", async () => { await ask("allow", { program: p, on: true }); await again(); });
function driveCard(d) {
  const w = how(d), s = d.status || {}, k = s.keeping, by = state.servers.find((x) => x.id === d.server);
  const alert = (text, act) => h("div", { class: "alert" }, icon("warn"), h("div", {}, text), act);
  return h("article", { class: "card drive" },
    h("span", { class: "badge " + w.kind }, icon(w.sign)),
    h("div", { class: "grow" }, h("h3", {}, shut(d) ? d.name : h("a", { href: link(d.name, "") }, d.name)), h("div", {}, h("span", { class: "word " + w.kind }, w.word), h("span", { class: "quiet" }, w.text)), h("div", { class: "quiet path", title: d.at }, (by && by.name ? "From " + by.name + ". " : "") + "Folder " + d.at)),
    h("div", { class: "buttons" }, shut(d) ? button("Unlock", () => unlock(d), "first", "lock") : go("Open", link(d.name, "")), dots("More for " + d.name, () => [
      d.locked && !shut(d) && { text: "Lock now", sign: "lock", click: () => lockIt(d) },
      !shut(d) && (d.keep.includes("") ? { text: "Do not keep all of it here", sign: "pin", click: async () => { await ask("unkeep", { drive: d.name, path: "" }); await again(); } } : { text: "Keep all of it on this computer", sign: "pin", click: () => sure("Keep all of " + d.name + " here?", "farfold then downloads all files of this drive, now and later. They open also without a connection.", "Keep it here", async () => { await ask("keep", { drive: d.name, path: "" }); await again(); }) }),
      !shut(d) && { text: "Trash", sign: "trash", click: () => { location.hash = "#/deleted/" + encodeURIComponent(d.name); } },
      "-", { text: "Remove from this computer", sign: "close", danger: true, click: () => closeDrive(d) }])),
    k && !k.done && !k.problem && h("div", { class: "full" }, h("progress", { max: k.bytes || 1, value: k.here, "aria-label": "Copied" })),
    k && k.problem && alert("Folders that stay here: " + k.problem),
    (s.held || []).map(({ program: p, stopped }) => alert(p + (stopped ? " loaded very many files of this drive, so farfold stopped it for now. Do you know this program, and does it need all files?" : " loads many files of this drive, so farfold makes it slower."), allow(p))),
    notes(d).map((n) => alert(n)));
}
function home() {
  const w = health(), out = [h("section", { class: "hero " + w.kind }, h("span", { class: "badge " + w.kind }, icon(w.sign)), h("div", { class: "grow" }, h("h1", {}, w.title), h("p", { class: "quiet" }, w.text)))];
  if (state.only_shares) {
    const s = state.sharing || { shares: [], computers: [] }, on = (s.computers || []).filter((c) => c.here), all = (s.computers || []).length;
    if (s.shares) out.push(h("h2", {}, "Folders"), s.shares.map(folderCard), h("h2", {}, "Computers"), h("div", { class: "card" }, h("span", { class: "badge " + (on.length ? "ok" : "off") }, icon("computer")), h("div", { class: "grow" }, h("h3", {}, all ? on.length + " of " + many(all, "computer") + " connected now" : "No computer has access yet"), h("div", { class: "quiet" }, on.map((c) => c.name).join(", "))), go("Show access", "#/sharing")));
    return h("div", { class: "page" }, out);
  }
  if (state.drives.length) out.push(h("h2", {}, "Your drives"), state.drives.map(driveCard));
  for (const s of state.servers) {
    const more = (s.drives || []).filter((o) => !state.drives.some((d) => d.server === s.id && d.share === o.name));
    if (s.drives && !more.length) continue;
    out.push(h("h2", {}, "More on " + (s.name || "the other computer")));
    if (!s.drives) out.push(h("p", { class: "quiet" }, "It does not answer now, so its drives do not show here."));
    for (const o of more) out.push(h("article", { class: "card" }, h("span", { class: "badge off" }, icon(o.locked ? "lock" : "cloud")), h("div", { class: "grow" }, h("h3", {}, o.name), h("div", { class: "quiet" }, ["Not on this computer", !o.write && "you can only look", o.locked && "needs a password"].filter(Boolean).join(", "))), button("Add to this computer", async () => { await ask("open", { drive: s.name + "/" + o.name }); await again(); }, "first")));
  }
  if (!state.servers.length) out.push(joinCard());
  if (state.drives.length) {
    const kept = state.drives.reduce((n, d) => n + d.keep.length, 0);
    out.push(h("h2", {}, "Space on this computer"), h("div", { class: "card" }, h("div", { class: "grow" }, h("div", {}, h("b", {}, size(state.copies[0])), " of at most " + size(state.copies[1]) + " in use"), h("progress", { max: state.copies[1] || 1, value: state.copies[0], "aria-label": "Space in use" }), h("div", { class: state.tight ? "bad" : "quiet" }, state.tight ? "The disk of this computer is nearly full, so farfold keeps only 1 GB." : "Files that you open stay here for the next time." + (kept ? " " + many(kept, "folder or file", "folders and files") + " always stay." : ""))), go("Change", "#/settings")));
  }
  return h("div", { class: "page" }, out);
}

// ---- files ----

const thumbs = new Map(), wants = [];
let busy = 0;
/// Four at one time. A picture that is not on the screen any more is not worth the work.
function pump() {
  while (busy < 4 && wants.length) {
    const w = wants.shift();
    if (!w.box.isConnected) continue;
    busy++;
    call("thumb", { drive: w.drive, path: w.path }).then(async (r) => { thumbs.set(w.id, r.status === 200 ? URL.createObjectURL(await r.blob()) : null); }).catch(() => {}).finally(() => {
      busy--;
      if (thumbs.size > 1500) { const [k, u] = thumbs.entries().next().value; if (u) URL.revokeObjectURL(u); thumbs.delete(k); }
      put(w.box, w.id); pump();
    });
  }
}
function put(box, id) { const u = thumbs.get(id); if (u) box.replaceChildren(h("img", { src: u, alt: "" })); }
const eye = new IntersectionObserver((all) => { for (const e of all) if (e.isIntersecting) { eye.unobserve(e.target); if (e.target.want) wants.push(e.target.want); else e.target.click(); } pump(); }, { root: $("main"), rootMargin: "300px" });
function thumb(e, path) {
  const b = h("span", { class: "thumb" + (e.dir ? " folder" : "") }, icon(signOf(e)));
  if (!e.dir && kindOf(e.name) === "image" && end(e.name) !== "svg") {
    const id = now.drive + "\n" + path + "\n" + e.time + "\n" + e.size;
    if (thumbs.has(id)) put(b, id); else { b.want = { box: b, id, drive: now.drive, path }; eye.observe(b); }
  }
  return b;
}
/// Where the bytes of a file are. A folder shows only if it always stays here.
function here(e, short) {

  if (e.only === 2) return h("span", { class: "quiet" }, "Only here");
  const always = now.above || e.kept;
  if (always) return h("span", { class: "here yes", title: "Always on this computer" }, icon("pin", "Always on this computer"), !short && "Always here");
  if (e.here == null) return e.inside && !short ? h("span", { class: "here" }, icon("pin"), "Partly kept") : null;
  const n = e.size ? e.here : 2, t = ["Only on the server. It loads when you open it", "Partly on this computer", "On this computer. It opens without the server"][n];
  return short && n === 2 ? null : h("span", { class: "here", title: t }, icon(["cloud", "part", "check"][n], t), !short && ["On the server", "Partly here", "Here"][n]);
}

const names = new Intl.Collator([], { numeric: true });
function shown() {
  const f = { name: (a, b) => names.compare(a.name, b.name), size: (a, b) => a.size - b.size, time: (a, b) => a.time - b.time, kind: (a, b) => names.compare(end(a.name), end(b.name)) }[order.by], l = (found ? found.entries : now.entries).slice();
  return l.sort((a, b) => b.dir - a.dir || (order.down ? -1 : 1) * f(a, b) || names.compare(a.name, b.name));
}
const pathOf = (e) => (found ? e.at : join(now.path, e.name));
const chosen = () => shown().filter((e) => picked.has(pathOf(e)));
const asGrid = () => localStorage.getItem("grid") === "1";
const noSlash = (n) => { if (n.includes("/")) throw new Error("A name cannot have a /"); };

const openIt = (e) => { if (e.dir) location.hash = link(now.drive, pathOf(e)); else view(e); };
async function save(e, path) {
  const a = h("a", { href: "/file/" + (await ask("ticket", { drive: now.drive, path: path || pathOf(e) })).code, download: "" });
  document.body.append(a); a.click(); a.remove();
}
const saveAll = async (l) => { for (const e of l) { await save(e); await sleep(400); } };
const keep = async (e, path) => { await ask(e.kept ? "unkeep" : "keep", { drive: now.drive, path }); toast(e.kept ? "farfold can now free the space of " + e.name : e.name + " will always be on this computer"); await load(); await refresh(true); };
const stay = (e, path, back) => sure(back ? "Put " + e.name + " on the server?" : "Keep " + e.name + " only on this computer?", back ? "Then all your computers have it, and new files in it go there too." : "farfold downloads all of it, and then takes it off the server. Your other computers do not have it any more. The copy of the server stays in the trash for some weeks.", back ? "Put it there" : "Only here", async () => {
  const q = { drive: now.drive, path, back };
  await ask("stay", q); shutWin(); toast(e.name + ": farfold copies the files");
  for (;;) { await sleep(500); const s = await ask("stay-state", q); if (s.error) throw new Error(s.error); if (s.done) break; }
  toast(e.name + (back ? " is on the server" : " is only on this computer")); await refresh(true);
});
const rename = (e, path) => question("Rename", "New name", e.name, "Rename", async (n) => {
  noSlash(n);
  if (n !== e.name) await ask("rename", { drive: now.drive, path, to: join(up(path), n) });
  await refresh(true);
});
const newFolder = () => question("New folder", "Name", "", "Create", async (n) => { noSlash(n); await ask("mkdir", { drive: now.drive, path: join(now.path, n) }); await refresh(true); });
async function remove(list) {
  const { drive } = now, paths = list.map((e) => [e, pathOf(e)]);
  const run = async () => {
    const t = toast("Deleting " + many(list.length, "item") + "…"), done = [];
    try { for (const [e, p] of paths) { await ask("remove", { drive, path: p }); done.push([e, p]); } } finally { t.remove(); picked.clear(); await refresh(true); }
    const files = done.filter(([e]) => !e.dir).map(([, p]) => p);
    const u = toast(done.length === 1 ? list[0].name + " is deleted" : many(done.length, "item") + " deleted", "", files.length === done.length && button("Undo", async () => {
      u.remove(); let n = 0;
      for (const p of files) { const o = (await ask("old", { drive, path: p })).old.find((o) => o.why === "deleted" && o.path === p); if (o) { await ask("restore", { drive, id: o.id }); n++; } }
      if (n < files.length) toast("New files that are deleted within a minute are not kept, so " + many(files.length - n, "file") + " did not come back.", "bad");
      await refresh(true);
    }));
  };
  // One file is easy to bring back. For more, ask first.
  const lost = list.filter((e) => e.only);
  if (lost.length) return sure("Delete " + (list.length === 1 ? list[0].name : many(list.length, "item")) + " for ever?", (lost.length === 1 ? lost[0].name + (lost[0].only === 2 ? " is only on this computer" : " has files that are only on this computer") : many(lost.length, "item") + " are only on this computer") + ". They do not go to the trash.", "Delete for ever", async () => { shutWin(); await run(); }, true);
  if (list.length === 1 && !list[0].dir) return run();
  sure("Delete " + (list.length === 1 ? list[0].name : many(list.length, "item")) + "?", "This deletes them on all computers. The files stay in the trash of this drive for some weeks, and you can bring them back from there.", "Delete", async () => { shutWin(); await run(); }, true);
}
async function versions(e, path) {
  const l = (await ask("old", { drive: now.drive, path })).old, d = now.drive;
  win("Old versions of " + e.name, l.length ? h("div", { class: "list" }, h("table", {}, l.map((o) => h("tr", {}, h("td", {}, exact(o.time * 1000), h("div", { class: "quiet" }, o.why + " by " + (o.by || "the server"))), h("td", { class: "n" }, size(o.size)), h("td", {}, button("Restore", async () => { const r = await ask("restore", { drive: d, id: o.id }); shutWin(); toast("Restored as " + base(r.path)); await refresh(true); })))))) : h("p", { class: "quiet" }, "There are no old versions of this file."),
    h("p", { class: "quiet" }, "Restore makes a copy next to the file. It does not replace the file."), rowOf(button("Close", shutWin)));
}
/// To another folder, also of another drive. `also`: the files stay here too.
async function moveTo(list, also) {
  const from = now.drive, paths = list.map((e) => [e, pathOf(e)]), no = new Set(paths.filter(([e]) => e.dir).map(([, p]) => p)), mine = drive(from);
  const others = state.drives.filter((d) => d.server === mine.server && !shut(d));
  const inside = also && list.length === 1 ? (await ask("places", { drive: from, path: paths[0][1] })).places : [];
  const what = list.length === 1 ? list[0].name : many(list.length, "item");
  const row = (text, click, sign) => h("button", { type: "button", class: "line", onclick: () => Promise.resolve(click()).catch((x) => toast(x.message, "bad")) }, icon(sign), h("span", {}, text));
  const frame = (title, rows, empty, ok) => {
    win((also ? "Also show " : "Move ") + what, inside.length > 0 && h("p", { class: "quiet" }, "It is also in " + inside.map((p) => (p.drive || p.share) + "/" + p.path).join(", ") + "."), h("p", {}, title), h("div", { class: "list" }, rows, empty && h("p", { class: "quiet pad" }, empty)),
      also && h("p", { class: "quiet" }, "The file is stored once. A change in one place shows in all, and deleting it in one place leaves the others."), rowOf(button("Cancel", shutWin), ok));
    const first = $("dialog").querySelector(".line"); if (first) first.focus();
  };
  const drives = () => frame("Select a drive", others.map((d) => row(d.name, () => look(d.name, ""), "drive")), "", null);
  const look = async (to, at) => {
    const r = await ask("list", { drive: to, path: at }), l = r.entries.filter((e) => e.dir && !(to === from && no.has(join(at, e.name)))).sort((a, b) => names.compare(a.name, b.name));
    const same = ([, p]) => to === from && up(p) === at;
    const ok = button(also ? "Show here too" : "Move here", async () => {
      let n = 0;
      try { for (const x of paths) if (!same(x)) { try { await ask("rename", { drive: from, path: x[1], to_drive: to, to: join(at, x[0].name), also: !!also }); n++; } catch (y) { throw new Error(x[0].name + ": " + y.message); } } } finally { shutWin(); picked.clear(); await refresh(true); }
      toast(many(n, "item") + (also ? " also in " : " moved to ") + (base(at) || to), "", button("Show", () => { location.hash = link(to, at); }));
    }, "first");
    ok.disabled = paths.every(same) || !r.write;
    frame(["To ", h("b", {}, [to, ...(at ? at.split("/") : [])].join(" / ")), !r.write && " (you can only look at this drive)"],
      [at ? row("Back to " + (base(up(at)) || to), () => look(to, up(at)), "left") : others.length > 1 && row("Other drives", drives, "left"), l.map((e) => row(e.name, () => look(to, join(at, e.name)), "folder"))], !l.length && "No folders in here", ok);
  };
  await (also && others.length > 1 ? drives() : look(from, found ? "" : now.path));
}
function acts(e, path) {
  const w = now.write;
  return [{ text: "Open", sign: signOf(e), key: "Enter", click: () => openIt(e) }, !e.dir && { text: "Download", sign: "down", click: () => save(e, path) }, found && { text: "Show in its folder", sign: "folder", click: () => { location.hash = link(now.drive, up(path)); } }, e.only === 2 && !now.above && { text: "Put on the server", sign: "cloud", click: () => stay(e, path, true) }, !e.only && w && e.dir && !state.only_shares && { text: "Only on this computer", sign: "computer", click: () => stay(e, path, false) }, !e.only && !state.only_shares && !now.above && { text: e.kept ? "Do not keep here" : "Always keep here", sign: "pin", click: () => keep(e, path) }, !e.dir && !e.only && { text: "Old versions", sign: "clock", click: () => versions(e, path) }, w && "-", w && { text: "Rename", sign: "pen", key: "F2", click: () => rename(e, path) }, w && !e.only && { text: "Move to…", sign: "move", click: () => moveTo([e]) }, w && !e.dir && !e.only && { text: "Also show in…", sign: "plus", click: () => moveTo([e], true) }, w && { text: "Delete", sign: "trash", key: "Del", danger: true, click: () => remove([e]) }];
}

// ---- select ----

function pick(i, on, shift) {
  const l = shown(), from = shift && last >= 0 ? Math.min(last, i) : i, to = shift && last >= 0 ? Math.max(last, i) : i;
  for (let n = from; n <= to && n < l.length; n++) on ? picked.add(pathOf(l[n])) : picked.delete(pathOf(l[n]));
  if (!shift) last = i;
  marks();
}
/// Only the marks change. The rest stays, and with it the place of the keyboard.
function marks() {
  for (const r of $("main").querySelectorAll("[data-i]")) { const on = picked.has(r.path); r.classList.toggle("on", on); r.querySelector("input").checked = on; }
  const g = $("main").querySelector(".grid"), a = $("every"), n = shown().length;
  if (g) g.classList.toggle("picking", picked.size > 0);
  if (a) { a.checked = picked.size > 0 && picked.size === n; a.indeterminate = picked.size > 0 && picked.size < n; }
  bar(); foot();
}
/// Tab stops one time in the list, at this row. The arrow keys go to the others.
function point(i, focus) {
  const rows = $("main").querySelectorAll("[data-i]");
  if (!rows.length) return;
  const was = rows[cursor];
  cursor = Math.max(0, Math.min(i, rows.length - 1));
  for (const [r, t] of [[was, -1], [rows[cursor], 0]]) if (r) for (const x of r.querySelectorAll("button, input")) x.tabIndex = t;
  if (focus) { rows[cursor].querySelector(".file").focus({ preventScroll: true }); rows[cursor].scrollIntoView({ block: "nearest" }); }
}

let typed = "", typedAt = 0;
function listKeys(e) {
  const t = e.target, row = t.closest("[data-i]"), free = t === document.body || t === $("main") || !!row, l = shown();
  if (!l.length) return false;
  const rows = $("main").querySelectorAll("[data-i]"), grid = asGrid(), wide = grid ? Math.max(1, [...rows].findIndex((r) => r.offsetTop !== rows[0].offsetTop)) || 1 : 1;
  const across = grid && rows.length && [...rows].every((r) => r.offsetTop === rows[0].offsetTop) ? rows.length : wide;
  const step = { ArrowDown: across, ArrowUp: -across, ArrowRight: grid ? 1 : 0, ArrowLeft: grid ? -1 : 0, PageDown: across * 8, PageUp: -across * 8, Home: -1e9, End: 1e9 }[e.key];
  if (step && (free || e.key === "ArrowDown")) {
    if (!row) { point(cursor, true); return true; }
    if (e.shiftKey && !picked.size) pick(cursor, true);
    const to = Math.max(0, Math.min(cursor + step, rows.length - 1));
    if (e.shiftKey) { picked.clear(); pick(to, true, true); }
    point(to, true); if (!e.shiftKey) follow(); return true;
  }
  if (!free) return false;
  const one = l[cursor], some = chosen();
  if (e.key === " " && row && t.type !== "checkbox" && !t.classList.contains("icon")) { pick(cursor, !picked.has(pathOf(one)), e.shiftKey); return true; }
  if (e.key === "F2" && now.write && (some.length === 1 || row)) { const x = some.length === 1 ? some[0] : one; rename(x, pathOf(x)); return true; }
  if (e.key === "Delete" && now.write && (some.length || row)) { remove(some.length ? some : [one]); return true; }
  // The first letters of a name.
  if (e.key.length === 1 && e.key !== " " && !e.shiftKey) {
    if (Date.now() - typedAt > 900) typed = "";
    typedAt = Date.now(); typed += e.key.toLowerCase();
    const from = typed.length === 1 ? cursor + 1 : cursor, n = [...rows.keys()].map((i) => (i + from) % rows.length).find((i) => l[i].name.toLowerCase().startsWith(typed));
    if (n != null) { point(n, true); return true; }
  }
  return false;
}

// ---- the list on the screen ----

function bar() {
  const at = where(), b = $("bar"), typing = document.activeElement && document.activeElement.id === "search" ? document.activeElement.selectionStart : null, l = now ? chosen() : [];
  b.hidden = false; b.classList.toggle("picked", l.length > 0);
  if (l.length) return swap(b, button("Clear the selection", () => { picked.clear(); marks(); point(cursor, true); }, "icon", "close"), h("b", { class: "way", role: "status" }, many(l.length, "item") + " selected"),
    l.every((e) => !e.dir) && button("Download", () => saveAll(l), "short", "down"),
    !state.only_shares && !now.above && button("Always keep here", async () => { for (const e of l) if (!e.kept) await ask("keep", { drive: now.drive, path: pathOf(e) }); toast(many(l.length, "item") + " will always be on this computer"); picked.clear(); await load(); await refresh(true); }, "short", "pin"),
    now.write && button("Move to…", () => moveTo(l), "short", "move"),
    now.write && l.every((e) => !e.dir) && button("Also show in…", () => moveTo(l, true), "short", "plus"),
    now.write && button("Delete", () => remove(l), "short danger", "trash"));
  const parts = at.path ? at.path.split("/") : [], s = h("input", { type: "search", placeholder: "Search in " + (parts.at(-1) || at.drive), "aria-label": "Search in this folder and below", "aria-keyshortcuts": "/", value: typing != null ? $("search").value : found ? found.text : "", id: "search", disabled: !now });
  let wait;
  s.addEventListener("input", () => { clearTimeout(wait); wait = setTimeout(() => search(s.value.trim()), 300); });
  s.addEventListener("keydown", (e) => { if (e.key === "Escape") { e.preventDefault(); clearTimeout(wait); s.value = ""; if (found) search(""); s.blur(); } });
  const pickFiles = h("input", { type: "file", multiple: true, hidden: true, onchange: (e) => upload([...e.target.files].map((f) => [f, f.name]), now.drive, now.path) });
  swap(b, h("nav", { class: "way", "aria-label": "Folder" }, h("a", { href: link(at.drive, ""), "aria-current": !parts.length && "page" }, at.drive), parts.map((p, i) => [h("i", { "aria-hidden": "true" }, "/"), h("a", { href: link(at.drive, parts.slice(0, i + 1).join("/")), "aria-current": i === parts.length - 1 && "page" }, p)])),
    h("div", { class: "tools" }, h("div", { class: "search" }, icon("search"), s),
      asGrid() && h("select", { "aria-label": "Order", onchange: (e) => { const [by, down] = e.target.value.split(" "); order = { by, down: !!down }; paint(); } }, [["name", "By name"], ["time down", "Newest first"], ["size down", "Largest first"], ["kind", "By kind"]].map(([v, t]) => h("option", { value: v, selected: v === order.by + (order.down ? " down" : "") }, t))),
      button(asGrid() ? "Show as a list" : "Show as pictures", () => { localStorage.setItem("grid", asGrid() ? "0" : "1"); paint(); }, "icon", asGrid() ? "list" : "grid"),
      button("Keys", help, "icon wide", "help"),
      now && now.write && button("New folder", newFolder, "short", "plus"),
      now && now.write && button("Upload", () => pickFiles.click(), "first short", "up"), pickFiles));
  if (typing != null) { const n = $("search"); if (n) { n.focus(); n.setSelectionRange(typing, typing); } }
}
function foot() {
  const l = found ? found.entries : now.entries, some = chosen(), of = some.length ? some : l, files = of.filter((e) => !e.dir), dirs = of.length - files.length;
  $("foot").textContent = (some.length ? "Selected: " : "") + [dirs && many(dirs, "folder"), files.length && many(files.length, "file") + ", " + size(files.reduce((n, e) => n + e.size, 0))].filter(Boolean).join(", ") + (now.write ? "" : " (you can only look at this drive)");
  $("foot").hidden = !l.length && now.write;
}
/// A page with one symbol, for all that is not a list.
const blank = (sign, title, text, ...more) => h("div", { class: "empty" }, h("span", { class: "badge off" }, icon(sign)), h("h2", {}, title), text && h("p", {}, text), more);

function paint() {
  const a = document.activeElement, inList = $("main").contains(a) && a.closest("[data-i]"), on = inList && inList.path, top = $("main").scrollTop;
  const all = shown(), l = all.slice(0, most), some = picked.size > 0;
  const box = (e, i) => h("input", { type: "checkbox", tabindex: "-1", checked: picked.has(pathOf(e)), "aria-label": "Select " + e.name, onclick: (x) => { x.stopPropagation(); pick(i, x.target.checked, x.shiftKey); } });
  const more = (e) => { const b = dots("More for " + e.name, () => acts(e, pathOf(e))); b.tabIndex = -1; return b; };
  // Ctrl and Shift select, as in other programs.
  const main = (e, i, ...inside) => h("button", { type: "button", class: "file", tabindex: "-1", title: e.name, onclick: (x) => { if (x.detail && (x.ctrlKey || x.metaKey || x.shiftKey)) pick(i, x.shiftKey || !picked.has(pathOf(e)), x.shiftKey); else openIt(e); } }, inside);
  const row = (tag, e, i, cls, ...inside) => { const r = h(tag, { "data-i": i, class: cls + (picked.has(pathOf(e)) ? " on" : ""), onfocusin: () => { if (cursor !== i) point(i); }, oncontextmenu: (x) => { x.preventDefault(); menu(x.clientX, x.clientY, acts(e, pathOf(e))); } }, inside); r.path = pathOf(e); r.entry = e; return r; };
  const from = (e) => found && h("small", {}, up(pathOf(e)) || now.drive);
  let body;
  if (!all.length) body = found ? blank("search", "Nothing found", "No name here has “" + found.text + "” in it.", button("Show the folder again", () => { $("search").value = ""; search(""); })) : blank("folder", "This folder is empty", now.write && "Drop files here, or use Upload.");
  else if (asGrid()) body = h("div", { class: "grid" + (some ? " picking" : "") }, l.map((e, i) => row("div", e, i, "tile", main(e, i, thumb(e, pathOf(e)), h("span", { class: "title" }, e.name), from(e) || h("small", {}, e.dir ? "Folder" : size(e.size) + ", " + time(e.time))), box(e, i), here(e, true), more(e))));
  else {
    const head = (by, text, cls) => h("th", { class: cls, "aria-sort": order.by === by && (order.down ? "descending" : "ascending") }, h("button", { type: "button", "data-k": "by " + by, onclick: () => { order = { by, down: order.by === by ? !order.down : by !== "name" }; paint(); } }, text, h("span", { "aria-hidden": "true" }, order.by === by ? (order.down ? " ↓" : " ↑") : "")));
    const every = h("input", { type: "checkbox", id: "every", "aria-label": "Select all", checked: some && picked.size === all.length, onclick: (x) => { picked = new Set(x.target.checked ? all.map(pathOf) : []); marks(); } });
    body = h("table", { class: "files" }, h("thead", {}, h("tr", {}, h("th", {}, every), head("name", "Name"), !found && !state.only_shares && h("th", { class: "wide" }, "On this computer"), head("time", "Changed", "n wide"), head("size", "Size", "n wide"), h("th", {}, h("span", { class: "hide" }, "More")))), h("tbody", {}, l.map((e, i) => row("tr", e, i, "", h("td", {}, box(e, i)), h("td", {}, main(e, i, thumb(e, pathOf(e)), h("span", {}, h("span", { class: "name" }, e.name), from(e), h("small", { class: "thin" }, e.dir ? time(e.time) : size(e.size) + ", " + time(e.time))))), !found && h("td", { class: "wide" }, here(e)), h("td", { class: "n wide", title: exact(e.time) }, time(e.time)), h("td", { class: "n wide" }, e.dir ? "" : size(e.size)), h("td", {}, more(e))))));
  }
  const rest = all.length > most && button("Show more of the " + many(all.length, "item"), () => { most += 500; paint(); });
  $("main").replaceChildren(body, ...(rest ? [h("div", { class: "pad" }, rest)] : []), ...(found && !found.all ? [h("p", { class: "pad quiet" }, "There can be more. Search in a smaller folder, or for a longer name.")] : []));
  $("main").scrollTop = top;
  if (rest) eye.observe(rest);
  const i = on ? l.findIndex((e) => pathOf(e) === on) : -1;
  point(i >= 0 ? i : cursor, !!inList);
  bar(); foot(); seen();
}

async function search(text) {
  const my = ++turn;
  if (!text) { found = null; cursor = 0; return paint(); }
  $("foot").hidden = false; $("foot").textContent = "Searching…";
  try { const r = await ask("search", { drive: now.drive, path: now.path, text }); if (my === turn) { found = { ...r, text }; picked.clear(); most = 500; cursor = 0; paint(); } } catch (e) { toast(e.message, "bad"); }
}

async function refresh(force) {
  const at = where();
  if (at.view !== "files" || !drive(at.drive) || shut(drive(at.drive))) return;
  const my = turn, gone = () => my !== turn || where().drive !== at.drive || where().path !== at.path;
  let a;
  try { a = await ask("list", { drive: at.drive, path: at.path }); } catch (e) {
    if (gone()) return;
    if (!key || (now && now.entries && now.drive === at.drive && now.path === at.path)) throw e;
    if ($("main").dataset.bad !== e.message) {
      $("main").dataset.bad = e.message; now = null; bar();
      $("main").replaceChildren(blank("off", "This folder does not open now", e.message[0].toUpperCase() + e.message.slice(1) + ". farfold tries again by itself.", rowOf(button("Try again", () => refresh(true)), at.path && go("Go up", link(at.drive, up(at.path))))));
    }
    return;
  }
  if (gone()) return;
  const kept = drive(at.drive).keep, text = JSON.stringify(a) + kept, again = !!$("main").dataset.bad;
  delete $("main").dataset.bad;
  if (!force && !again && now && now.text === text && now.drive === at.drive && now.path === at.path) return;
  now = { ...at, ...a, text, above: kept.some((k) => k === "" || k === at.path || at.path.startsWith(k + "/")) };
  if (found && force) return search(found.text);
  if (!found) paint();
}
/// Grey rows, if the folder does not come at once.
function waiting() {
  const my = turn;
  setTimeout(() => { if (my === turn && !now && !$("main").dataset.bad) $("main").replaceChildren(h("div", { class: "ghost", role: "status", "aria-label": "Loading" }, Array.from({ length: 8 }, () => h("div", {}, h("i"), h("i"))))); }, 200);
}

// ---- upload ----

const jobs = [];
let sending = false, small = false, speed = 0;
/// `files`: pairs of the file and its name, with folders. They wait in one line, also from many folders.
function upload(files, drive, path) {
  const same = { all: null, made: new Set() };
  if (!sending) jobs.length = 0;
  for (const [file, name] of files) jobs.push({ file, name, drive, path, same, state: "wait", sent: 0 });
  small = false;
  uploads(); if (!sending) send();
}
const SIGNS = { wait: "clock", now: "up", ok: "check", skip: "right", stop: "close", bad: "warn" };
/// The window in the corner. `quick`: only the numbers changed.
function uploads(quick) {
  const u = $("uploads"), is = (...s) => jobs.filter((j) => s.includes(j.state)), all = jobs.reduce((n, j) => n + j.file.size, 0), sent = jobs.reduce((n, j) => n + (["wait", "now"].includes(j.state) ? j.sent : j.file.size), 0);
  const bad = is("bad").length, ok = is("ok").length, left = speed > 0 ? (all - sent) / speed : 0, one = is("now")[0];
  const title = sending ? "Uploading " + Math.min(jobs.length, is("ok", "skip", "bad", "stop").length + 1) + " of " + jobs.length : bad ? many(bad, "file") + " did not upload" : many(ok, "file") + " uploaded";
  const line = sending ? size(sent) + " of " + size(all) + (speed ? ", " + size(speed) + "/s" : "") + (left > 90 ? ", " + Math.round(left / 60) + " min left" : left > 3 ? ", " + Math.round(left) + " s left" : "") : "Your computer sends them to the server now. Look at Saving in the list of drives.";
  if (quick && !u.hidden && u.firstChild) {
    u.querySelector("b").textContent = title; u.querySelector(".quiet").textContent = line; u.querySelector("progress").value = all ? sent / all : 1;
    const p = one && one.row && one.row.querySelector("small"); if (p) p.textContent = Math.floor((100 * one.sent) / (one.file.size || 1)) + "%";
    return;
  }
  u.hidden = !jobs.length;
  if (!jobs.length) return;
  // The ones that need a look first. A long list needs no thousand rows.
  const l = [...is("now"), ...is("bad"), ...is("wait"), ...is("ok", "skip", "stop")].slice(0, 60);
  swap(u, h("div", { class: "head" }, h("div", {}, h("b", { role: "status" }, title), h("div", { class: "quiet" }, line)), !sending && bad > 0 && button("Try again", () => { is("bad").forEach((j) => { j.state = "wait"; j.sent = 0; }); send(); }), sending && button("Stop", () => { is("wait").forEach((j) => { j.state = "stop"; }); if (one) { one.state = "stop"; if (one.x) one.x.abort(); } uploads(); }), button(small ? "Show the files" : "Hide the files", () => { small = !small; uploads(); }, "icon", small ? "unfold" : "fold"), !sending && button("Close", () => { jobs.length = 0; uploads(); }, "icon", "close")),
    h("progress", { max: 1, value: all ? sent / all : 1, "aria-label": "All uploads" }),
    !small && h("ul", {}, l.map((j) => (j.row = h("li", { class: j.state, title: j.name }, icon(SIGNS[j.state]), h("span", {}, base(j.name), j.error && h("span", { class: "bad" }, j.error)), h("small", {}, { now: Math.floor((100 * j.sent) / (j.file.size || 1)) + "%", wait: size(j.file.size), ok: "Done", skip: "Not replaced", stop: "Stopped", bad: "" }[j.state])))), jobs.length > l.length && h("li", {}, "and " + many(jobs.length - l.length, "more file"))));
}
function put1(j, to, replace) {
  return new Promise((ok, no) => {
    const x = (j.x = new XMLHttpRequest()), start = Date.now();
    x.open("PUT", "/api/upload?q=" + encodeURIComponent(JSON.stringify({ drive: j.drive, path: to, replace }))); x.setRequestHeader("X-Farfold-Key", key);
    x.upload.onprogress = (e) => { j.sent = Math.min(e.loaded, j.file.size); const s = (Date.now() - start) / 1000; if (s > 0.7) speed = j.sent / s; uploads(true); };
    x.onload = () => { let a = {}; try { a = JSON.parse(x.responseText); } catch { a.error = "farfold gave no answer"; } a.error ? no(new Error(a.error)) : ok(); };
    x.onerror = () => no(new Error("The connection to farfold broke, or the file changed")); x.onabort = () => no(new Error("Stopped"));
    x.send(j.file);
  });
}
const there = (e) => e.message.includes("exists already");
/// Asks what to do with a name that is there already.
async function clash(j) {
  if (j.same.all) return j.same.all;
  while ($("dialog").open) await sleep(300);
  return new Promise((ok) => {
    const rest = h("input", { type: "checkbox" }), b = (text, w, kind) => button(text, () => { if (rest.checked) j.same.all = w; ok(w); shutWin(); }, kind);
    win(base(j.name) + " is there already", h("p", {}, "Replace keeps the old one in its old versions."), jobs.filter((x) => x.same === j.same).length > 1 && h("label", { class: "buttons" }, rest, "The same for all of them"), rowOf(b("Skip", "skip"), b("Keep both", "both"), b("Replace", "replace", "first")));
    $("dialog").addEventListener("close", () => ok("skip"), { once: true });
  });
}
async function send1(j) {
  const dirs = j.name.split("/").slice(0, -1), to = join(j.path, j.name);
  for (let i = 1; i <= dirs.length; i++) { const d = join(j.path, dirs.slice(0, i).join("/")); if (!j.same.made.has(d)) { j.same.made.add(d); await ask("mkdir", { drive: j.drive, path: d }).catch(() => {}); } }
  try { return await put1(j, to, false), "ok"; } catch (e) { if (!there(e)) throw e; }
  const what = await clash(j);
  if (j.state === "stop" || what === "skip") return "skip";
  if (what === "replace") return await put1(j, to, true), "ok";
  const dot = to.lastIndexOf("."), cut = dot > to.lastIndexOf("/") + 1 ? dot : to.length;
  for (let n = 2; ; n++) try { return await put1(j, to.slice(0, cut) + " (" + n + ")" + to.slice(cut), false), "ok"; } catch (e) { if (!there(e) || n > 99) throw e; }
}
async function send() {
  sending = true;
  for (let j; (j = jobs.find((j) => j.state === "wait")); ) {
    j.state = "now"; j.error = ""; uploads();
    try { const r = await send1(j); if (j.state !== "stop") j.state = r; } catch (e) { if (j.state !== "stop") { j.state = "bad"; j.error = e.message; } }
    uploads();
  }
  sending = false; speed = 0;
  // Nobody has to close it if all is well.
  if (jobs.every((j) => j.state === "stop")) jobs.length = 0;
  uploads();
  if (jobs.length && jobs.every((j) => j.state === "ok")) { const was = jobs[0]; setTimeout(() => { if (!sending && jobs[0] === was) { jobs.length = 0; uploads(); } }, 6000); }
  await refresh(true).catch(() => {});
}
/// Files and whole folders that someone drops on the page.
async function dropped(items) {
  const out = [];
  const walk = async (e, at) => {
    if (e.isFile) out.push([await new Promise((ok, no) => e.file(ok, no)), at + e.name]);
    else { const r = e.createReader(); for (;;) { const l = await new Promise((ok, no) => r.readEntries(ok, no)); if (!l.length) break; for (const x of l) await walk(x, at + e.name + "/"); } }
  };
  for (const e of [...items].map((i) => i.webkitGetAsEntry && i.webkitGetAsEntry()).filter(Boolean)) await walk(e, "");
  return out;
}

// ---- preview ----

/// Nothing of the next file loads before the person goes there.
const viewing = () => !$("viewer").hidden, whole = () => $("viewer").classList.contains("full"), narrow = matchMedia("(max-width: 900px)");
/// The preview is next to the list. Over all of the page: for a closer look, and where there is no room for both.
function setWhole(on) {
  $("viewer").classList.toggle("full", on); $("side").inert = $("right").inert = on;
  const b = $("viewer").querySelector(".size");
  if (b) { const t = on ? "Back to the list" : "Use the whole window"; b.replaceChildren(icon(on ? "shrink" : "grow")); b.title = t; b.setAttribute("aria-label", t); b.hidden = narrow.matches; }
}
function shutView() {
  if (!viewing()) return;
  const v = $("viewer"), back = whole() || v.contains(document.activeElement);
  view.n++; clearTimeout(view.soon); setWhole(false); v.hidden = $("split").hidden = true; v.replaceChildren(); seen();
  if (back && now && now.entries) point(Math.max(0, view.at()), true);
}
/// The row of the file in the preview.
function seen() { for (const r of $("main").querySelectorAll("[data-i]")) { const on = viewing() && r.path === view.path; if (on) r.setAttribute("aria-current", "true"); else r.removeAttribute("aria-current"); } }
view.at = () => shown().findIndex((x) => pathOf(x) === view.path);
/// The preview goes with the arrow keys in the list, after a short rest.
function follow() {
  if (!viewing() || whole()) return;
  clearTimeout(view.soon);
  const e = shown()[cursor];
  if (e && !e.dir && pathOf(e) !== view.path) view.soon = setTimeout(() => { if (viewing() && now && pathOf(e).startsWith(now.path)) view(e, true); }, 220);
}
/// `calm`: the person only went by. Nothing plays, and no large file comes from the server.
async function view(e, calm) {
  const v = $("viewer"), path = pathOf(e), { drive } = now, my = (view.n = (view.n || 0) + 1), list = shown().filter((x) => !x.dir), i = list.findIndex((x) => pathOf(x) === path), k = kindOf(e.name), had = v.contains(document.activeElement);
  const step = (d) => { const x = list[i + d]; if (!x) return; if (!whole()) point(shown().indexOf(x)); view(x, !whole()); };
  clearTimeout(view.soon); view.step = step; view.path = path;
  const edge = (text, d, sign) => { const b = button(text, () => step(d), "icon edge " + sign, sign); b.disabled = !list[i + d]; return b; };
  const body = h("div", { class: "body", tabindex: "-1" }, h("p", { class: "quiet", role: "status" }, "Loading…"));
  const place = state.only_shares ? "" : now.above || e.kept || e.here === 2 ? "on this computer" : "from the server";
  v.replaceChildren(h("div", { class: "top" }, h("div", {}, h("b", { title: e.name }, e.name), h("small", {}, [size(e.size), exact(e.time), place].filter(Boolean).join(", "))),
    list.length > 1 && h("span", { class: "count quiet" }, (i + 1).toLocaleString() + " of " + list.length.toLocaleString()), button("Download", () => save(e, path), "icon", "down"), button("Old versions", () => versions(e, path), "icon", "clock"), now.write && button("Delete", async () => { const next = list[i + 1] || list[i - 1]; await remove([e]); if (next) view(next, true); else shutView(); }, "icon", "trash"), button("Use the whole window", () => setWhole(!whole()), "icon size", "grow"), button("Close", shutView, "icon", "close")),
    h("div", { class: "stage" }, body, list.length > 1 && [edge("Previous file", -1, "left"), edge("Next file", 1, "right")]));
  v.hidden = $("split").hidden = false; setWhole(whole() || narrow.matches); seen();
  if (whole() || had) body.focus();
  const none = (t) => h("div", { class: "empty" }, h("span", { class: "badge off" }, icon(signOf(e))), h("h2", {}, e.name), h("p", {}, t), button("Download, " + size(e.size), () => save(e, path), "first", "down"));
  let out;
  if (calm && e.size > 2e7 && !["video", "audio"].includes(k) && place !== "on this computer" && k !== "text") {
    const what = { image: 1, pdf: 1 }[k];
    return body.replaceChildren(h("div", { class: "empty" }, h("span", { class: "badge off" }, icon(signOf(e))), h("h2", {}, e.name), h("p", {}, place ? "This file is large and still on the server." : "This file is large, so it does not load by itself."), what ? button("Show it, " + size(e.size), () => view(e), "first") : button("Download, " + size(e.size), () => save(e, path), "first", "down")));
  }
  try {
    const src = async () => "/view/" + (await ask("ticket", { drive, path, show: true })).code;
    const fail = (t) => () => { if (my === view.n) { body.className = "body"; body.replaceChildren(none(t)); } };
    if (k === "image") {
      body.classList.add("picture");
      out = h("img", { src: await src(), alt: e.name, title: "Click for the real size", onclick: () => body.classList.toggle("real"), onload: () => { if (body.firstChild !== out) body.replaceChildren(out); }, onerror: fail("The browser cannot show this picture.") });
      // The text stays until the picture is there.
      if (my === view.n && viewing()) body.append(out);
      return;
    }
    if (k === "video") out = h("video", { src: await src(), controls: true, autoplay: !calm, preload: calm ? "metadata" : "auto", playsinline: true, onerror: fail("The browser cannot play this video. A video program on this computer often can: open it from the folder of the drive.") });
    else if (k === "audio") out = h("div", { class: "sound" }, h("span", { class: "badge off" }, icon("audio")), h("b", {}, e.name), h("audio", { src: await src(), controls: true, autoplay: !calm, preload: calm ? "metadata" : "auto", onerror: fail("The browser cannot play this file.") }));
    else if (k === "pdf") { body.classList.add("whole"); v.querySelector(".stage").classList.add("free"); out = h("iframe", { src: await src(), title: e.name }); }
    // Unknown files only if they are small: a look must not bring gigabytes from the server.
    else if (k === "text" || (k === "other" && e.size < 200000)) { const t = await ask("text", { drive, path }); out = t.text == null ? none("There is no preview for this kind of file.") : h("div", { class: "paper" }, t.text ? h("pre", { tabindex: "0" }, t.text) : h("p", { class: "quiet pad" }, "This file is empty."), !t.all && h("p", { class: "quiet pad" }, "This is only the start. Download the file to see all of it.")); }
    else out = none("There is no preview for this kind of file.");
  } catch (x) { body.className = "body"; out = none(x.message); }
  if (my === view.n && viewing()) { body.replaceChildren(out); const t = out.querySelector && out.querySelector("pre"); if (t && (whole() || v.contains(document.activeElement))) t.focus({ preventScroll: true }); }
}

// ---- trash, settings ----

async function deleted(name) {
  const can = state.drives.filter((d) => !shut(d)), d = can.find((d) => d.name === name) || can[0];
  if (!d) return blank("trash", "Trash", "No drive is open.");
  const all = await ask("trash", { drive: d.name }), again = () => show();
  let l = all.files;
  const s = h("select", { "aria-label": "Drive", onchange: (e) => { location.hash = "#/deleted/" + encodeURIComponent(e.target.value); } }, can.map((x) => h("option", { selected: x === d }, x.name)));
  const list = h("tbody"), f = h("input", { type: "search", placeholder: "Search", "aria-label": "Search the trash", oninput: () => fill() }), more = h("p", { class: "pad quiet" }), tools = h("div", { class: "tools" });
  const hits = () => { const t = f.value.trim().toLowerCase(); return l.filter((o) => o.path.toLowerCase().includes(t)); };
  const back = async (some) => {
    let n = 0, last = "";
    try { for (const o of some) { last = (await ask("restore", { drive: d.name, id: o.id })).path; n++; } }
    finally { if (n) toast(n === 1 ? "Back at " + last : many(n, "file") + " are back", "", button("Show", () => { location.hash = link(d.name, up(last)); })); await again(); }
  };
  const end = (some, every) => sure("Delete " + (every ? "everything in the trash of " + d.name : some.length === 1 ? base(some[0].path) : many(some.length, "file")) + " for ever?", "Nobody can bring " + (some.length === 1 && !every ? "it" : "them") + " back. A file that is also in another place stays there.", "Delete for ever", async () => { shutWin(); await ask("purge", every ? { drive: d.name, all: true } : { drive: d.name, ids: some.map((o) => o.id) }); await again(); }, true);
  const fill = () => {
    const some = hits();
    list.replaceChildren(...some.slice(0, 500).map((o) => { const n = base(o.path); return h("tr", {}, h("td", {}, h("div", { class: "file" }, h("span", { class: "thumb" }, icon(signOf({ name: n }))), h("span", {}, h("span", { class: "name" }, n), h("small", {}, up(o.path) || d.name), h("small", { class: "thin" }, size(o.size) + ", " + time(o.time * 1000))))), h("td", { class: "wide quiet" }, o.by || "the server"), h("td", { class: "n wide", title: exact(o.time * 1000) }, time(o.time * 1000)), h("td", { class: "n wide" }, size(o.size)), h("td", {}, h("div", { class: "buttons end" }, button("Put back", () => back([o])), button("Delete " + n + " for ever", () => end([o]), "icon", "trash")))); }));
    more.textContent = some.length > 500 ? "The newest 500 of " + many(some.length, "file") + ". Search to find the others." : some.length ? "" : "Nothing found.";
    const part = f.value.trim() && some.length > 0;
    tools.replaceChildren(h("div", { class: "search" }, icon("search"), f), s, ...(part ? [button("Put back " + many(some.length, "file"), () => back(some), "short", "clock"), button("Delete these", () => end(some), "short danger", "trash")] : l.length ? [button("Empty the trash", () => end([], true), "short danger", "trash")] : []));
  };
  fill();
  return [h("div", { class: "bar" }, h("h1", { class: "way" }, "Trash"), tools),
    l.length ? [h("p", { class: "pad quiet" }, many(all.count, "file") + ", " + size(all.size) + ". They go away by themselves after some weeks."), h("table", { class: "gone" }, h("thead", {}, h("tr", {}, h("th", {}, "Name"), h("th", { class: "wide" }, "Deleted by"), h("th", { class: "n wide" }, "Deleted"), h("th", { class: "n wide" }, "Size"), h("th", {}, h("span", { class: "hide" }, "Put back or delete")))), list), more] : blank("trash", "The trash of " + d.name + " is empty", "Files that you delete stay here for some weeks.")];
}

/// A switch that asks farfold, and goes back if that does not work.
const toggle = (label, on, set) => h("label", { class: "buttons" }, h("input", { type: "checkbox", checked: on, "aria-label": label, onchange: async (e) => { const b = e.target; try { await set(b.checked); await load(); } catch (x) { b.checked = !b.checked; toast(x.message, "bad"); } } }));
function settings() {
  if (state.only_shares) return h("div", { class: "page" }, h("h1", {}, "Settings"), h("h2", {}, "Folders"), ((state.sharing || {}).shares || []).map((f) => h("div", { class: "card" }, icon(f.password ? "lock" : "folder"), h("div", { class: "grow" }, h("b", {}, f.name), h("div", { class: "quiet" }, [f.private ? "Private" : "For all computers with access to all folders", f.password ? "with a password" : "no password", "deleted files stay " + many(f.days, "day")].join(", "))), h("div", { class: "buttons" }, button("Password", () => folderPassword(f)), button("Change", () => folderSettings(f))))), h("div", {}, button("Share a folder", addFolder, "", "plus")), pageCard());
  const gb = h("input", { type: "number", min: 0, max: 100000, value: state.gb == null ? "" : state.gb, placeholder: Math.round(state.copies[1] / 2 ** 30), "aria-label": "Most space in GB" });
  const kept = state.drives.flatMap((d) => d.keep.map((k) => [d, k]));
  return h("div", { class: "page" }, h("h1", {}, "Settings"),
    h("h2", {}, "Space on this computer"), h("div", { class: "card" }, h("div", { class: "grow" }, h("div", {}, h("b", {}, size(state.copies[0])), " of at most " + size(state.copies[1]) + " in use"), h("progress", { max: state.copies[1] || 1, value: state.copies[0], "aria-label": "Space in use" }), state.tight && h("div", { class: "bad" }, "The disk of this computer is nearly full, so farfold keeps only 1 GB."), h("div", { class: "quiet" }, "Files that you open stay here for the next time. The ones that nobody used for the longest time go first.")), h("div", { class: "buttons" }, h("label", { class: "buttons" }, "At most", gb, "GB"), button("Save", async () => { await ask("space", { gb: gb.value === "" ? null : Number(gb.value) }); toast("Saved"); await again(); }, "first"))),
    h("h2", {}, "Always on this computer"), kept.length ? kept.map(([d, k]) => h("div", { class: "card" }, icon("pin"), h("div", { class: "grow" }, d.name + (k ? "/" + k : ", all of it")), button("Do not keep", async () => { await ask("unkeep", { drive: d.name, path: k }); await again(); }))) : h("p", { class: "quiet" }, "Nothing yet. Use “Always keep here” in the menu of a folder or file. It then opens also without a connection."),
    h("h2", {}, "Computers with drives"), state.servers.map((s) => { const c = s.now.Connected; return h("div", { class: "card" }, h("span", { class: "badge " + (c ? (c.relay ? "wait" : "ok") : "wait") }, icon(c ? "computer" : "off")), h("div", { class: "grow" }, h("h3", {}, s.name || s.id.slice(0, 10)), h("div", { class: "quiet" }, c ? "Connected, " + c.path + (c.relay ? ". Slow: files take a detour through a relay" : "") : s.now === "Refused" ? "This computer has no access" : "Not connected")), h("label", { class: "buttons" }, h("input", { type: "checkbox", checked: s.all, onchange: async (e) => { const b = e.target; try { await ask("auto", { server: s.id, on: b.checked }); } catch (x) { b.checked = !b.checked; toast(x.message, "bad"); } } }), "Add its new drives by itself")); }), joinCard(),
    h("h2", {}, "Connection"), h("div", { class: "card" }, h("div", { class: "grow" }, h("b", {}, "Only direct connections"), h("div", { class: "quiet" }, "On some networks two computers cannot reach each other directly. Then files go through a relay, encrypted but slow. With this on, the drives are offline there.")), toggle("Only direct connections", state.direct, (on) => ask("direct", { on }))),
    h("h2", {}, "Programs without a limit"), h("p", { class: "quiet" }, "A program that opens very many files of a drive in a short time gets slower, and then farfold stops it for up to an hour. So a scan or a backup does not download the whole drive by accident."), (state.allowed || []).map((p) => h("div", { class: "card" }, h("div", { class: "grow" }, p), button("Use the limit again", async () => { await ask("allow", { program: p, on: false }); await again(); }))),
    h("h2", {}, "Folder with all drives"), h("div", { class: "card" }, icon("folder"), h("div", { class: "grow" }, state.parent || "Not set", h("div", { class: "quiet" }, "To change it, start: farfold folder <path>"))),
    pageCard());
}

// ---- the folders that this computer shares ----

const RIGHTS = { write: "Can change files", read: "Can only look", none: "No access" };
const rights = (value, label) => h("select", { "aria-label": label }, Object.entries(RIGHTS).map(([v, t]) => h("option", { value: v, selected: v === (value || "none") }, t)));
function until(s) { const m = Math.max(1, Math.round((s - Date.now() / 1000) / 60)); return m < 90 ? many(m, "minute") : m < 2880 ? many(Math.round(m / 60), "hour") : many(Math.round(m / 1440), "day"); }

function invite() {
  const { shares } = state.sharing, open = shares.filter((s) => !s.private);
  const all = h("input", { type: "radio", name: "what", checked: open.length > 0, disabled: !open.length, onchange: () => paintIt() }), some = h("input", { type: "radio", name: "what", checked: !open.length, onchange: () => paintIt() });
  const boxes = shares.map((s) => [s.name, h("input", { type: "checkbox", checked: shares.length === 1 }), s]), which = h("div", { class: "sub" }, boxes.map(([n, b, s]) => h("label", { class: "buttons" }, b, n, s.private && h("span", { class: "chip" }, "Private"))));
  const paintIt = () => { which.hidden = !some.checked; };
  const access = h("select", {}, ["write", "read"].map((v) => h("option", { value: v }, RIGHTS[v]))), hours = h("select", {}, [[1, "1 hour"], [24, "1 day"], [168, "1 week"]].map(([v, t]) => h("option", { value: v, selected: v === 24 }, t)));
  const make = button("Make the invite", async () => {
    const l = boxes.filter(([, b]) => b.checked).map(([n]) => n);
    if (some.checked && !l.length) throw new Error("Select one folder or more");
    const r = await ask("share/invite", { all: all.checked, shares: all.checked ? [] : l, access: access.value, hours: Number(hours.value) });
    const code = h("textarea", { readonly: true, rows: "3", spellcheck: "false", "aria-label": "Invite", onfocus: (e) => e.target.select() }); code.value = r.invite;
    win("Your invite", h("p", {}, "It works one time, for one computer, and ends in " + hours.selectedOptions[0].textContent + ". Anybody who has it can use it, so send it in a safe way."), code,
      h("p", { class: "quiet" }, "On the other computer: open the page of farfold, choose “Add a computer with an invite” and paste it. Or start farfold join with the invite."), rowOf(button("Done", async () => { shutWin(); await again(); }), button("Copy", (b) => copy(r.invite, b), "first", "copy")));
    $("dialog").querySelector(".first").focus();
    await load();
  }, "first");
  win("Invite a computer", h("fieldset", {}, h("legend", {}, "What can it open?"), h("label", { class: "buttons" }, all, "All folders, also those that you share later"), shares.length > open.length && h("p", { class: "quiet sub" }, "Without the private ones: " + shares.filter((s) => s.private).map((s) => s.name).join(", ")), h("label", { class: "buttons" }, some, "Only these"), which),
    h("div", { class: "two" }, h("label", { class: "field" }, h("span", { class: "quiet" }, "Access"), access), h("label", { class: "field" }, h("span", { class: "quiet" }, "The invite works for"), hours)), rowOf(button("Cancel", shutWin), make));
  paintIt(); make.focus();
}
function folderCard(f) {
  const d = f.disk || {}, who = state.sharing.computers.filter((c) => c.access[f.name]).length, big = d.total > 2 ** 50, me = state.only_shares && drive(f.name), closed = me && shut(me);
  return h("article", { class: "card" }, h("span", { class: "badge " + (d.problem ? "no" : "off") }, icon(d.problem ? "warn" : closed ? "lock" : "folder")),
    h("div", { class: "grow" }, h("h3", {}, me && !closed ? h("a", { href: link(f.name, "") }, f.name) : f.name, f.private && h("span", { class: "chip", title: "Only for computers that got it by name" }, icon("lock"), "Private"), f.password && h("span", { class: "chip", title: "Each computer needs the password to open it" }, icon("lock"), "Password")), h("div", { class: "quiet path", title: f.folder }, f.folder), h("div", { class: "quiet" }, (who ? many(who, "computer") + (who === 1 ? " has" : " have") : "No computer has") + " access. Deleted files stay " + many(f.days, "day")), d.problem && h("div", { class: "bad" }, d.problem)),
    d.total > 0 && h("div", { class: "disk" }, h("div", {}, h("b", {}, big ? "No fixed limit" : size(d.free)), !big && " free"), !big && h("progress", { class: d.free < d.total * 0.05 ? "full" : "", max: d.total, value: d.total - d.free, "aria-label": "Disk in use" }), h("div", { class: "quiet" }, big ? "Online storage" : "of " + size(d.total))),
    h("div", { class: "buttons" }, me && (closed ? button("Unlock", () => unlock(me), "first", "lock") : go("Open", link(f.name, ""))), dots("More for " + f.name, () => [
      { text: "Settings", sign: "gear", click: () => folderSettings(f) },
      { text: f.password ? "Change the password" : "Set a password", sign: "lock", click: () => folderPassword(f) },
      me && f.password && !closed && { text: "Lock now", sign: "lock", click: () => lockIt(me) },
      me && !closed && { text: "Trash", sign: "trash", click: () => { location.hash = "#/deleted/" + encodeURIComponent(f.name); } },
      "-", { text: "Stop sharing", sign: "close", danger: true, click: () => stopSharing(f) }])));
}
const field = (text, input) => h("label", { class: "field" }, h("span", { class: "quiet" }, text), input);
const secret = (kind) => h("input", { type: "password", autocomplete: kind || "new-password" });
/// A window with fields. A mistake shows in it, and it stays.
function form(title, inside, yes, done, danger) {
  const bad = h("p", { class: "bad", role: "alert" }), ok = h("button", { class: danger ? "first danger" : "first" }, yes);
  win(title, h("form", { onsubmit: async (e) => { e.preventDefault(); ok.disabled = true; bad.textContent = ""; try { await done(); shutWin(); await again(); } catch (x) { bad.textContent = x.message; } ok.disabled = false; } }, inside, bad, rowOf(button("Cancel", shutWin), ok)));
  const i = $("dialog").querySelector("input, select"); if (i) i.focus();
}
const twice = (a, b) => { if (a.value !== b.value) throw new Error("The two passwords are different"); };
function folderSettings(f) {
  const days = h("input", { type: "number", min: 1, max: 3650, required: true, value: f.days }), only = h("input", { type: "checkbox", checked: f.private });
  form("Settings of " + f.name, [field("Days that deleted files and old versions stay", days), h("label", { class: "buttons" }, only, "Private: only for computers that get it by name")], "Save", async () => { await ask("share/set", { share: f.name, days: Number(days.value), private: only.checked }); toast("Saved"); });
}
function folderPassword(f) {
  const old = secret("off"), a = secret(), b = secret(), hours = h("select", {}, [[1, "1 hour"], [12, "12 hours"], [24, "1 day"], [168, "1 week"], [720, "30 days"]].map(([v, t]) => h("option", { value: v, selected: v === 12 }, t)));
  form(f.password ? "Password of " + f.name : "Set a password for " + f.name, [f.password && field("The password now", old), field(f.password ? "New password. Leave it empty for no password" : "Password, 6 characters or more", a), field("The same again", b), field("A computer asks for it again after", hours), h("p", { class: "quiet" }, "This is a lock. The files on the server are not encrypted with it. All computers that have the folder open must give the new password.")], "Save", async () => {
    twice(a, b); if (!f.password && !a.value) throw new Error("Write a password");
    await ask("share/password", { share: f.name, old: old.value, new: a.value, hours: Number(hours.value) }); toast(a.value ? "The password is set" : f.name + " has no password any more");
  });
}
function stopSharing(f) {
  const p = secret("off");
  form("Stop sharing " + f.name + "?", [h("p", {}, "It goes away on all computers. The files stay here in " + f.folder + "."), f.password && field("Its password", p)], "Stop sharing", async () => { await ask("share/unshare", { share: f.name, password: p.value }); location.hash = state.only_shares ? "#/" : "#/sharing"; toast(f.name + " is not shared any more"); }, true);
}
async function addFolder() {
  const { places } = await ask("share/places");
  if (!places.length) return win("Share a folder", h("p", {}, "On this computer, start: ", h("code", {}, "farfold share <folder>")), rowOf(button("Close", shutWin, "first")));
  const place = h("select", {}, places.map((p) => h("option", { value: p.at }, p.at))), folder = h("input", { type: "text", required: true, list: "free", autocomplete: "off", spellcheck: "false" }), list = h("datalist", { id: "free" }), name = h("input", { type: "text", required: true, maxlength: 32, autocomplete: "off", spellcheck: "false" }), only = h("input", { type: "checkbox" });
  const fill = () => { list.replaceChildren(...places.find((p) => p.at === place.value).folders.map((n) => h("option", { value: n }))); };
  let own = false;
  place.onchange = fill; name.oninput = () => { own = true; };
  folder.oninput = () => { if (!own) name.value = folder.value.toLowerCase().normalize("NFD").replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 32); };
  fill();
  form("Share a folder", [field("In", place), field("Folder. A name that is not there makes a new one", folder), list, field("Its name on the other computers", name), h("label", { class: "buttons" }, only, "Private: only for computers that get it by name"), h("p", { class: "quiet" }, "Computers that can open all folders get it at once. Here you can share folders next to those that are shared already. For any other: farfold share <folder>")], "Share it", async () => { await ask("share/add", { place: place.value, folder: folder.value, name: name.value, private: only.checked }); toast(name.value + " is shared"); });
}
function pagePassword() {
  const old = secret("current-password"), a = secret(), b = secret();
  form(state.door ? "Change the page password" : "Set a page password", [state.door && field("The password now", old), field("New password, 8 characters or more", a), field("The same again", b), h("p", { class: "quiet" }, "All other browsers must sign in again.")], "Save", async () => {
    twice(a, b);
    const r = await ask("page", { old: old.value, new: a.value });
    // A browser that signed in with the old one needs its new key.
    if (localStorage.getItem("stay")) { key = r.key; localStorage.setItem("stay", key); }
    toast("The page password is set");
  });
}
const pageCard = () => [h("h2", {}, "This page"), h("div", { class: "card" }, icon("lock"), h("div", { class: "grow" }, h("b", {}, "Page password"), h("div", { class: "quiet" }, state.door ? "A browser signs in with it, and stays signed in for 30 days." : "Not set. A new browser can only open this page with the command farfold ui.")), button(state.door ? "Change" : "Set a password", pagePassword)), h("p", { class: "quiet" }, "farfold " + state.version + ", ", h("a", { href: "https://github.com/nquandt/farfold", target: "_blank", rel: "noreferrer" }, "open source"), state.winfsp && [". It uses WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos: ", h("a", { href: "https://github.com/winfsp/winfsp", target: "_blank", rel: "noreferrer" }, "github.com/winfsp/winfsp")])];
function access(c) {
  const one = (name, text, value) => { const s = rights(value, text); return { name, s, was: s.value, row: h("label", { class: "line" }, h("span", {}, text), s) }; };
  const l = state.sharing.shares.map((s) => one(s.name, s.name, c.access[s.name])), later = one("", "Folders that you share later", c.later);
  win("Access of " + c.name, h("div", { class: "list" }, l.map((x) => x.row), later.row), h("p", { class: "quiet" }, "A change works at once, also for files that are open there now. Copies that the computer has already stay on it."), rowOf(button("Cancel", shutWin), button("Save", async () => {
    // First the later ones: this keeps the others as they are.
    if (later.s.value !== later.was) await ask("share/allow", { computer: c.id, later: true, access: later.s.value });
    for (const x of l) if (x.s.value !== x.was) await ask("share/allow", { computer: c.id, share: x.name, access: x.s.value });
    shutWin(); toast("Saved"); await again();
  }, "first")));
}
function sharing() {
  const s = state.sharing, page = (...l) => h("div", { class: "page" }, l), cmd = (t) => h("code", {}, t);
  if (!s) return page(h("h1", {}, "Shared folders"), h("p", { class: "quiet" }, "This computer shares no folders. On Linux you can share one with ", cmd("farfold share <folder>")));
  if (s.error) return page(h("h1", {}, "Shared folders"), h("p", { class: "bad" }, s.error));
  if (s.other) return page(h("h1", {}, "Shared folders"), h("div", { class: "card" }, icon("lock"), h("div", { class: "grow" }, h("b", {}, "Another user of this computer runs the sharing"), h("div", { class: "quiet" }, "So this page cannot show it. To see the shared folders and who has access, start ", cmd("sudo farfold ui")))));
  const on = s.computers.filter((c) => c.here).length, w = sharingHow(), word = (c) => { const l = s.shares.filter((f) => c.access[f.name]), look = l.filter((f) => c.access[f.name] === "read"); return !l.length ? "No access to any folder" : (l.length === s.shares.length ? "All folders" : l.map((f) => f.name).join(", ")) + (look.length === l.length ? ", can only look" : look.length ? ", can only look at " + look.map((f) => f.name).join(", ") : ", can change files"); };
  return page(
    h("section", { class: "hero " + w.kind }, h("span", { class: "badge " + w.kind }, icon(w.kind === "ok" ? "people" : "warn")), h("div", { class: "grow" }, h("h1", {}, !s.runs ? "Sharing is stopped" : w.kind === "ok" ? "Sharing " + many(s.shares.length, "folder") : "A shared folder has a problem"), h("p", { class: "quiet" }, s.runs ? (s.computers.length ? on + " of " + many(s.computers.length, "computer") + " connected now" : "No computer has access yet") : "No computer can reach the folders now. Start it with sudo farfold service install, or farfold serve")), button("Invite a computer", invite, "first", "plus")),
    h("h2", {}, "Folders"), s.shares.map(folderCard), h("div", {}, button("Share a folder", addFolder, "", "plus")),
    h("h2", {}, "Computers with access"), s.computers.length ? s.computers.map((c) => h("article", { class: "card" }, h("span", { class: "badge " + (c.here ? "ok" : "off") }, icon("computer")), h("div", { class: "grow" }, h("h3", {}, c.name), h("div", {}, h("span", { class: "word " + (c.here ? "ok" : "off") }, c.here ? "Connected" : "Not connected"), h("span", { class: "quiet" }, word(c))), h("div", { class: "quiet" }, "Added: " + time(c.added * 1000))), h("div", { class: "buttons" }, button("Change access", () => access(c)), button("Remove", () => sure("Remove " + c.name + "?", "It cannot open your folders any more, from now on. Files that it copied stay there. To let it in again, make a new invite.", "Remove", async () => { await ask("share/remove", { computer: c.id }); toast(c.name + " has no access any more"); await again(); }, true), "danger")))) : h("p", { class: "quiet" }, "Make an invite, and use it on the other computer. It then shows here."),
    s.invites.length > 0 && [h("h2", {}, "Open invites"), s.invites.map((i) => h("div", { class: "card" }, icon("clock"), h("div", { class: "grow" }, (i.all ? "All folders" : Object.keys(i.shares).join(", ") || "Folders that are not shared any more") + ((i.all || Object.values(i.shares)[0]) === "read" ? ", can only look" : ", can change files"), h("div", { class: "quiet" }, "Nobody used it yet. It ends in " + until(i.ends))), button("Cancel the invite", async () => { await ask("share/cancel", { invite: i.id }); await again(); })))],
    null);
}

// ---- keys ----

function help() {
  const l = [["Arrow keys", "Go to another file"], ["Enter", "Open"], ["Space", "Select. With Shift: also those between"], ["Ctrl + A", "Select all"], ["Letters", "Go to a name"], ["/", "Search"], ["F2", "Rename"], ["Delete", "Delete"], ["Backspace", "The folder above"], ["Esc", "Clear the selection, or close the preview"], ["← →", "In a preview: the file before or after"], ["Z", "In a preview: a picture in its real size"]];
  win("Keys", h("table", { class: "keys" }, h("tbody", {}, l.map(([k, t]) => h("tr", {}, h("td", {}, h("kbd", {}, k)), h("td", {}, t))))), rowOf(button("Close", shutWin, "first")));
}
function keys(e) {
  if (!$("menu").hidden) {
    const l = [...$("menu").querySelectorAll("button")], i = l.indexOf(document.activeElement), to = { ArrowDown: (i + 1) % l.length, ArrowUp: (i - 1 + l.length) % l.length, Home: 0, End: l.length - 1 }[e.key];
    if (e.key === "Escape" || e.key === "Tab") { $("menu").hidden = true; if (menu.from && menu.from.isConnected) menu.from.focus({ preventScroll: true }); } else if (to != null) l[to].focus(); else return;
    return e.preventDefault();
  }
  const t = e.target, text = /^(SELECT|TEXTAREA|VIDEO|AUDIO)$/.test(t.tagName) || (t.tagName === "INPUT" && t.type !== "checkbox");
  if ($("side").classList.contains("open") && e.key === "Escape") return drawer(false);
  if (e.key === "Escape" && viewing() && !$("dialog").open && !e.altKey && (!text || $("viewer").contains(t)) && !(picked.size && !whole() && !$("viewer").contains(t))) { e.preventDefault(); return whole() && !narrow.matches ? setWhole(false) : shutView(); }
  if (text || $("dialog").open || e.altKey) return;
  if (viewing() && (whole() || $("viewer").contains(t))) {
    if (e.ctrlKey || e.metaKey) return;
    if (e.key === "ArrowLeft") view.step(-1); else if (e.key === "ArrowRight") view.step(1); else if (e.key === "z") { const b = $("viewer").querySelector(".picture"); if (b) b.classList.toggle("real"); } else return;
    return e.preventDefault();
  }
  if (now && now.entries && (e.ctrlKey || e.metaKey)) { if (e.key === "a") { e.preventDefault(); picked = new Set(shown().map(pathOf)); marks(); } return; }
  if (e.ctrlKey || e.metaKey) return;
  if (e.key === "?") { e.preventDefault(); return help(); }
  if (e.key === "/" && $("main").parentNode.querySelector("[type=search]")) { e.preventDefault(); return $("main").parentNode.querySelector("[type=search]").focus(); }
  if (where().view !== "files") return;
  if (e.key === "Backspace" && where().path) { e.preventDefault(); location.hash = link(where().drive, up(where().path)); return; }
  if (!now) return;
  if (e.key === "Escape" && picked.size) { picked.clear(); marks(); point(cursor, true); return e.preventDefault(); }
  if (listKeys(e)) e.preventDefault();
}

// ---- all of it ----

let drawn = "", before = "";
/// Draws the page for the address. `soft`: only if something changed.
async function show(soft) {
  const at = where(), m = $("main");
  document.title = ({ home: "farfold", settings: "Settings", sharing: "Shared folders", deleted: "Trash" }[at.view] || base(at.path) || at.drive) + (at.view === "home" ? "" : " - farfold");
  side();
  if (at.view === "files") {
    const d = drive(at.drive);
    if (!d || shut(d)) {
      if (soft && !now && drawn === at.drive + !!d) return;
      drawn = at.drive + !!d; now = null; $("bar").hidden = $("foot").hidden = true;
      m.replaceChildren(d ? blank("lock", d.name + " is locked", "It opens with its password.", button("Unlock", () => unlock(d), "first")) : blank("drive", "This drive is not on this computer", "", go("Overview", "#/", "first"))); return;
    }
    if (soft) { if (!found && !picked.size && $("menu").hidden && !$("dialog").open) await refresh(); return; }
    // From below: the folder that one comes from gets the keyboard.
    const from = before.startsWith(at.drive + "\n") ? before.slice(at.drive.length + 1) : null, down = from != null && up(from) === at.path && from !== at.path ? base(from) : "";
    turn++; now = null; found = null; picked.clear(); last = -1; most = 500; cursor = 0; drawn = ""; delete m.dataset.bad; m.scrollTop = 0; before = at.drive + "\n" + at.path;
    bar(); $("foot").hidden = true; waiting();
    await refresh(true);
    const i = down && now ? shown().findIndex((e) => e.name === down) : 0;
    if (now && (document.activeElement === document.body || m.contains(document.activeElement))) point(Math.max(0, i), true);
    return;
  }
  now = null; before = ""; $("bar").hidden = $("foot").hidden = true;
  // The way and the time of the connection change all the time, and the free space too.
  const text = at.view + at.drive + JSON.stringify(state, (k, v) => (k === "received" ? !!v : k === "Connected" ? v && { relay: v.relay } : k === "copies" ? v && size(v[0]) : k === "free" ? size(v) : v));
  if (soft && (text === drawn || at.view === "deleted" || [...m.querySelectorAll("input:not([type=checkbox])")].some((i) => i === document.activeElement || i.value !== i.defaultValue))) return;
  drawn = text;
  const my = ++turn;
  if (at.view === "deleted") m.replaceChildren(h("p", { class: "quiet pad", role: "status" }, "Loading…"));
  const out = at.view === "settings" ? settings() : at.view === "sharing" ? sharing() : at.view === "deleted" ? await deleted(at.drive).catch((e) => { if (!key) throw e; return blank("off", "The list does not come now", e.message, button("Try again", () => show())); }) : home();
  if (my === turn) { swap(m, out); if (!soft) m.scrollTop = 0; }
}
async function load() {
  state = await ask("status");
  // The page of a server shows its shared folders as the drives.
  if (state.only_shares) state = { ...state, servers: [], copies: [0, 0], drives: ((state.sharing || {}).shares || []).map((f) => ({ name: f.name, share: f.name, server: "", at: f.folder, keep: [], locked: f.password, status: { now: { Connected: {} }, waiting: 0, problem: f.disk && f.disk.problem, locked: f.password ? !f.open : null } })) };
  side();
}

function listen() {
  addEventListener("hashchange", () => { say(); $("menu").hidden = true; drawer(false); shutView(); show().catch((e) => { say(e.message); }); });
  addEventListener("click", (e) => { if (!$("menu").contains(e.target)) $("menu").hidden = true; }, true);
  $("shade").addEventListener("click", () => drawer(false));
  addEventListener("keydown", keys);
  addEventListener("beforeunload", (e) => { if (sending) e.preventDefault(); });
  const v = $("viewer");
  narrow.addEventListener("change", () => { if (viewing()) setWhole(narrow.matches); });
  // The line between the list and the preview.
  const line = $("split"), wide = (w) => { const most = innerWidth - $("side").offsetWidth - 330; w = Math.round(Math.max(300, Math.min(w, most))); v.style.setProperty("--w", w + "px"); localStorage.setItem("split", w); };
  if (Number(localStorage.getItem("split"))) v.style.setProperty("--w", Number(localStorage.getItem("split")) + "px");
  line.addEventListener("pointerdown", (e) => { line.setPointerCapture(e.pointerId); document.body.classList.add("drag"); e.preventDefault(); });
  line.addEventListener("pointermove", (e) => { if (line.hasPointerCapture(e.pointerId)) wide(innerWidth - e.clientX); });
  line.addEventListener("lostpointercapture", () => document.body.classList.remove("drag"));
  line.addEventListener("dblclick", () => { localStorage.removeItem("split"); v.style.removeProperty("--w"); });
  line.addEventListener("keydown", (e) => { const d = { ArrowLeft: 40, ArrowRight: -40 }[e.key]; if (d) { wide(v.offsetWidth + d); e.preventDefault(); e.stopPropagation(); } });
  // A finger goes over the picture to the next one.
  let x0 = null;
  v.addEventListener("touchstart", (e) => { x0 = e.touches.length === 1 && !v.querySelector(".real") ? e.touches[0].clientX : null; }, { passive: true });
  v.addEventListener("touchend", (e) => { const d = x0 == null ? 0 : e.changedTouches[0].clientX - x0; if (Math.abs(d) > 70 && v.querySelector(".picture")) view.step(d < 0 ? 1 : -1); }, { passive: true });
  let deep = 0, into = null;
  const files = (e) => now && now.entries && now.write && !whole() && !$("dialog").open && [...e.dataTransfer.types].includes("Files");
  const over = (r) => { if (into && into !== r) into.classList.remove("into"); into = r; if (r) r.classList.add("into"); };
  const clear = () => { deep = 0; over(null); $("drop").hidden = true; };
  addEventListener("dragenter", (e) => { if (files(e)) { deep++; $("drop").hidden = false; } });
  addEventListener("dragleave", (e) => { if (files(e) && --deep <= 0) clear(); });
  // Without this, the browser leaves the page and opens the file.
  addEventListener("dragover", (e) => {
    e.preventDefault();
    if (!files(e)) return;
    const r = e.target.closest && e.target.closest("[data-i]");
    over(r && r.entry.dir ? r : null);
    const text = "Upload to “" + (into ? into.entry.name : base(now.path) || now.drive) + "”"; if ($("drop").firstChild.textContent !== text) $("drop").firstChild.textContent = text;
  });
  addEventListener("drop", async (e) => {
    e.preventDefault(); const ok = files(e), to = into ? into.path : now && now.path, d = now && now.drive; clear();
    if (ok) try { const l = await dropped(e.dataTransfer.items); if (l.length) upload(l, d, to); } catch (x) { toast("The browser cannot read this: " + x.message, "bad"); }
  });
}

async function start() {
  const code = location.hash.slice(1);
  if (/^[0-9a-f]{32}$/.test(code)) {
    history.replaceState(null, "", "/");
    try { key = (await ask("enter", { code })).key; sessionStorage.setItem("key", key); } catch (e) { say(e.message); }
  }
  const closed = async () => {
    $("bar").hidden = $("foot").hidden = true; $("side").replaceChildren(); $("top").replaceChildren();
    const a = await ask("door").catch(() => ({}));
    if (!a.password) return $("main").replaceChildren(blank("lock", "This page is closed", ["To open it, start ", h("code", {}, "farfold ui"), " on the computer that it belongs to. With ", h("code", {}, "farfold ui --password"), ", it can have a password."]));
    const i = h("input", { type: "password", autocomplete: "current-password", "aria-label": "Password", placeholder: "Password", required: true });
    const go = async (e) => {
      e.preventDefault(); say();
      try { const k = (await ask("signin", { password: i.value })).key; localStorage.setItem("stay", k); location.reload(); } catch (x) { say(x.message); i.select(); }
    };
    $("main").replaceChildren(h("form", { class: "signin", onsubmit: go }, h("h1", {}, "farfold"), h("p", { class: "quiet" }, "This browser stays signed in for 30 days."), i, h("button", { class: "first" }, "Sign in")));
    i.focus();
  };
  if (!key) return closed();
  listen();
  let bad = false, first = true;
  for (;;) {
    try { if (!document.hidden || !state) { await load(); await show(!first); first = false; if (bad) say(); bad = false; } } catch (e) { say(e.message); bad = true; if (state) first = false; if (!key) return closed(); }
    await sleep(2000);
  }
}
start();
