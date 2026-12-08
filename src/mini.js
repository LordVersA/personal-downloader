// The menu bar / tray panel. The main window owns the queue: this page sends it links and shows what it reports.
const { invoke } = window.__TAURI__.core;
const { listen, emit } = window.__TAURI__.event;
const $ = (s) => document.querySelector(s);
const link = $("#link");

// asks every time unless a fixed quality was set under Advanced; the summary says so when one is
const quality = $("#quality");
const showFixed = () => ($("#advanced").textContent = quality.value === "ask" ? "Advanced" : `Advanced · ${quality.selectedOptions[0].text}`);
quality.value = localStorage.miniFixed || "ask";
showFixed();
quality.addEventListener("change", () => { localStorage.miniFixed = quality.value; showFixed(); });

function add(text) {
  const links = text.split(/\s+/).filter((l) => /^(https?:\/\/|magnet:)\S+$/.test(l));
  if (!links.length) return ($("#note").textContent = "Paste a web or magnet link.");
  if ($("#quality").value === "ask") return ask(links);
  send(links, $("#quality").value);
}
// quality: a preset's key, or [label, format, audio, convert] picked from the video's own formats
function send(links, quality, title) {
  emit("mini-add", { links, quality, title });
  closeChoices();
  link.value = "";
  $("#note").textContent = links.length > 1 ? `${links.length} links added` : "Added";
}

const GENERAL = [["Best video", "best"], ["1080p video", "1080"], ["720p video", "720"], ["Music MP3", "mp3"], ["Original audio", "audio"]];
let proxy = "", probeId = 1e9, found = null; // probe ids stay clear of the main window's
listen("mini-proxy", ({ payload }) => (proxy = payload));
listen("probe-entry", ({ payload: { id, entry } }) => id === probeId && (found ??= entry));

function closeChoices() {
  invoke("cancel", { id: probeId });
  probeId++;
  $("#choices").hidden = true;
  $("#list").hidden = false;
}
function choose(heading, options) {
  $("#note").textContent = heading;
  $("#choices").replaceChildren(...[...options, ["Cancel", null]].map(([label, run]) => {
    const b = document.createElement("button");
    b.type = "button";
    b.className = run ? "btn" : "link-btn";
    b.textContent = label;
    b.onclick = run ?? (() => { closeChoices(); $("#note").textContent = ""; });
    return b;
  }));
  $("#choices").hidden = false;
  $("#list").hidden = true;
}

async function ask(links) {
  closeChoices();
  const general = () => choose(links.length > 1 ? `${links.length} links` : "Choose quality", GENERAL.map(([label, key]) => [label, () => send(links, key)]));
  // several links, files and other tools have no format list to show
  if (links.length > 1 || (await invoke("route", { url: links[0] })) !== "yt-dlp") return links.length > 1 ? general() : send(links, "best");
  const id = probeId;
  found = null;
  choose("Reading the link…", []);
  try {
    await invoke("probe", { id, url: links[0], proxy });
  } catch (e) {
    if (id === probeId) choose(String(e).split("\n")[0], []);
    return;
  }
  if (id !== probeId) return;
  // a playlist needs its list of videos: that's the main window
  if (!found || found.playlist_index != null || found._type === "url") {
    return choose("This is a playlist", [["Choose videos in the app", () => { emit("mini-open", links[0]); closeChoices(); }]]);
  }
  const heights = [...new Set((found.formats ?? []).filter((f) => f.vcodec !== "none" && f.height).map((f) => f.height))].sort((a, b) => b - a);
  const options = [
    ...(heights.length ? heights.map((h) => [`${h}p`, [`${h}p`, `bv*[height<=${h}]+ba/b[height<=${h}]`]]) : [["Best", "best"]]),
    ["Music MP3", "mp3"],
    ["Original audio", "audio"],
  ];
  choose(found.title ?? "Choose quality", options.map(([label, quality]) => [label, () => send(links, quality, found.title)]));
}
$("#add").addEventListener("submit", (e) => { e.preventDefault(); add(link.value); });
// a single-line field would glue pasted lines together
link.addEventListener("paste", (e) => {
  const text = e.clipboardData.getData("text");
  if (!/\s/.test(text.trim())) return;
  e.preventDefault();
  add(text);
});

listen("mini-state", ({ payload }) => {
  $("#list").replaceChildren(...payload.map((it) => {
    const li = document.createElement("li");
    li.innerHTML = '<span dir="auto"></span><small class="nums"></small><b></b><i class="tool-bar"><i></i></i>';
    const actions = it.status === "failed" ? [["Retry", "retry"], ["Remove", "dismiss"]]
      : [it.status === "paused" ? ["Resume", "resume"] : it.status === "active" && it.pausable ? ["Pause", "pause"] : null, ["Cancel", "stop"]].filter(Boolean);
    li.querySelector("b").append(...actions.map(([label, act]) => {
      const b = document.createElement("button");
      b.type = "button";
      b.className = "link-btn";
      b.textContent = label;
      b.onclick = () => emit("mini-act", { id: it.id, act });
      return b;
    }));
    li.querySelector("span").textContent = it.title;
    li.querySelector("small").textContent = it.status === "active" ? (it.live ? "Recording" : [`${Math.floor(it.progress)}%`, it.detail].filter(Boolean).join(" · ")) : it.status;
    li.querySelector(".tool-bar i").style.width = `${it.progress}%`;
    return li;
  }));
});
// the last saved files, from the history the main window keeps
function renderLibrary() {
  let history = [];
  try { history = JSON.parse(localStorage.history) ?? []; } catch {}
  $("#library").replaceChildren(...history.slice(0, 30).map((h) => {
    const li = document.createElement("li");
    li.innerHTML = '<span dir="auto"></span><button class="link-btn" type="button">Open</button><button class="link-btn" type="button">Folder</button>';
    li.firstChild.textContent = li.title = h.title;
    const [open, folder] = li.querySelectorAll("button");
    open.onclick = () => window.__TAURI__.opener.openPath(h.path).catch(() => ($("#note").textContent = "File not found"));
    folder.onclick = () => window.__TAURI__.opener.revealItemInDir(h.path).catch(() => {});
    return li;
  }));
}
$("#tabs").addEventListener("click", (e) => {
  const tab = e.target.dataset.tab;
  if (!tab) return;
  for (const b of $("#tabs").children) b.setAttribute("aria-pressed", b.dataset.tab === tab);
  $("#add").hidden = $("#list").hidden = tab !== "add";
  $("#library").hidden = tab !== "library";
  if (tab === "library") renderLibrary();
});
$("#quit").addEventListener("click", () => invoke("quit"));
addEventListener("focus", () => { emit("mini-hello"); renderLibrary(); $("#note").textContent = ""; link.focus(); });
addEventListener("keydown", (e) => e.key === "Escape" && invoke("hide_mini"));
$("#open").addEventListener("click", () => invoke("open_main"));
emit("mini-hello");
