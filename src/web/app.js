const state = {
  q: "",
  mode: "typo",
  sort: "best",
  hasSubmitted: false,
  hits: [],
  selected: -1,
  searchAbort: null,
  previewAbort: null,
  hitsQuery: "", // the query that gave `hits`
  preview: null, // the file shown: hit, matches, current, first and last loaded line, count
  debounceTimer: null,
  stats: null,
  usage: null, // the disk usage view: address, files, bySize, data, selected
  usageAbort: null,
};

const app = document.getElementById("app");
const form = document.getElementById("search-form");
const input = document.getElementById("search-input");
const clearBtn = document.getElementById("clear-btn");
const grepToggleBtn = document.getElementById("grep-toggle-btn");
const reindexBtns = document.querySelectorAll("[data-reindex]");
const landingStats = document.getElementById("landing-stats");
const hitList = document.getElementById("hit-list");
const emptyState = document.getElementById("empty-state");
const resultsSummary = document.getElementById("results-summary");
const previewTitle = document.getElementById("preview-title");
const previewMeta = document.getElementById("preview-meta");
const previewBody = document.getElementById("preview-body");
const previewFolderBtn = document.getElementById("preview-folder-btn");
const previewOpenBtn = document.getElementById("preview-open-btn");
const previewCopyBtn = document.getElementById("preview-copy-btn");
const matchNav = document.getElementById("match-nav");
const matchCount = document.getElementById("match-count");
const matchPrevBtn = document.getElementById("match-prev-btn");
const matchNextBtn = document.getElementById("match-next-btn");
const tierLegend = document.getElementById("tier-legend");
const previewShowBtn = document.getElementById("preview-show-btn");
const sortSelect = document.getElementById("sort-select");
const keysDialog = document.getElementById("keys-dialog");
const toastEl = document.getElementById("toast");

const usageList = document.getElementById("usage-list");
const usageTitle = document.getElementById("usage-title");
const usageSummary = document.getElementById("usage-summary");
const usageUpBtn = document.getElementById("usage-up-btn");
const usageFilesBtn = document.getElementById("usage-files-btn");
const usageSizeBtn = document.getElementById("usage-size-btn");

const SORT_ORDER = ["best", "changed", "size"];
const TYPE_ORDER = ["all", "dir", "bin", "conf", "lib", "script", "doc", "code"];
const TYPE_NAMES = {
  DIR: "folder", LINK: "link", BIN: "program", CONF: "config", LIB: "library", SCR: "script",
  LOG: "log", CODE: "code", DOC: "document", ARC: "archive", MED: "media",
};
const MODE_ORDER = ["exact", "substring", "fuzzy", "typo"];

function showToast(msg) {
  toastEl.textContent = msg;
  toastEl.classList.add("show");
  clearTimeout(toastEl._t);
  toastEl._t = setTimeout(() => toastEl.classList.remove("show"), 1800);
}

async function copyPath(path) {
  try {
    await navigator.clipboard.writeText(path);
    showToast("Copied " + path);
  } catch {
    showToast(path);
  }
}

async function openInEditor(hit) {
  if (!hit || hit.badge === "DIR") {
    showToast("Only files can be opened in the editor.");
    return;
  }
  const params = new URLSearchParams({ index: hit.index, id: hit.id });
  const shown = state.preview && state.preview.hit === hit ? currentMatchLine() : null;
  const line = shown || hit.line_no;
  if (line) params.set("line", String(line));
  try {
    const res = await fetch("/api/open?" + params.toString(), {
      method: "POST",
      headers: { "X-Flocate-Action": "1" },
    });
    const data = await res.json();
    if (res.ok && data.ok) {
      showToast(`Opened ${hit.name} in ${data.editor}`);
    } else {
      showToast(data.error || "The editor could not be opened.");
    }
  } catch {
    showToast("The editor could not be opened.");
  }
}

async function openFolder(hit) {
  // Roots in the disk usage view have no id. Their address is already encoded.
  const which = hit.id === null ? `path=${hit.address}` : `id=${hit.id}`;
  try {
    const res = await fetch(`/api/open?index=${hit.index}&folder=1&${which}`, {
      method: "POST",
      headers: { "X-Flocate-Action": "1" },
    });
    const data = await res.json();
    showToast(res.ok && data.ok ? `Opening ${data.folder}` : data.error || "The folder could not be opened.");
  } catch {
    showToast("The folder could not be opened.");
  }
}

const KNOWN_TYPES = new Set(["dir", "bin", "conf", "lib", "script", "doc", "code", "log", "archive", "media", "link"]);

function hasContentSlash(str) {
  return /(^|\s)\//.test(str);
}

function splitAtGrep(str) {
  const m = str.match(/(^|\s)(\/.*)$/);
  if (!m) return { before: str, grep: "" };
  const slashPos = m.index + m[1].length;
  return { before: str.slice(0, slashPos).trimEnd(), grep: str.slice(slashPos) };
}

function activeInlineTypes(str) {
  const { before } = splitAtGrep(str);
  const found = new Set();
  for (const tok of before.split(/\s+/)) {
    if (tok.startsWith("@")) {
      const t = tok.slice(1).toLowerCase();
      if (KNOWN_TYPES.has(t)) found.add(t);
    }
  }
  return found;
}

function toggleTypeInQuery(typeName) {
  const { before, grep } = splitAtGrep(state.q);
  const tokens = before.trim() ? before.trim().split(/\s+/) : [];
  let nextTokens;

  if (typeName === "all") {
    nextTokens = tokens.filter(
      (tok) => !(tok.startsWith("@") && KNOWN_TYPES.has(tok.slice(1).toLowerCase()))
    );
  } else {
    const tag = "@" + typeName;
    const exists = tokens.some((tok) => tok.toLowerCase() === tag);
    if (exists) {
      nextTokens = tokens.filter((tok) => tok.toLowerCase() !== tag);
    } else {
      nextTokens = [...tokens, tag];
    }
  }

  let rebuilt = nextTokens.join(" ");
  if (grep) {
    rebuilt = rebuilt ? rebuilt + " " + grep : grep;
  } else if (rebuilt && !rebuilt.endsWith(" ")) {
    rebuilt += " ";
  }

  state.q = rebuilt;
  input.value = state.q;
  input.focus();
  input.setSelectionRange(state.q.length, state.q.length);
  scheduleSearch(true);
}

function resetToLanding() {
  closeUsage();
  state.q = "";
  state.hasSubmitted = false;
  input.value = "";
  input.focus();
  scheduleSearch(true);
}

function updateModeIndicators() {
  const isGrep = hasContentSlash(state.q);
  form.classList.toggle("grep-active", isGrep);
  grepToggleBtn.classList.toggle("active", isGrep);
  clearBtn.hidden = state.q.length === 0;

  const activeTypes = activeInlineTypes(state.q);
  grepToggleBtn.setAttribute("aria-pressed", isGrep);
  document.querySelectorAll("#type-pills [data-type]").forEach((btn) => {
    const t = btn.dataset.type;
    const isActive = t === "all" ? activeTypes.size === 0 : activeTypes.has(t);
    btn.classList.toggle("active", isActive);
    btn.setAttribute("aria-pressed", isActive);
  });
  sortSelect.value = state.sort;
  const level = MODE_ORDER.indexOf(state.mode);
  document.querySelectorAll("#mode-scale .stop").forEach((stop, i) => {
    stop.classList.toggle("on", i <= level);
    stop.classList.toggle("current", i === level);
    stop.querySelector(".stop-btn").setAttribute("aria-pressed", i === level);
  });

  app.classList.toggle("usage", state.usage !== null);
  const isLanding = !state.hasSubmitted && !state.usage;
  app.classList.toggle("landing", isLanding);
  app.classList.toggle("results", !isLanding);
}

async function fetchStats() {
  try {
    const res = await fetch("/api/stats");
    const data = await res.json();
    state.stats = data;
    reindexBtns.forEach((btn) => { btn.hidden = !data.can_reindex; });
    if (!data.ready) {
      landingStats.textContent = "There is no index yet. Update the index to make your files searchable.";
      return;
    }
    const count = Number(data.entry_count).toLocaleString();
    landingStats.textContent =
      `${count} files and folders in the ${data.scope}, updated ${data.updated}.`;
  } catch {
    landingStats.textContent = "flocate is not running. Start it again with flocate --web.";
  }
}

function scheduleSearch(immediate = false) {
  closeUsage();
  if (state.q.trim() === "") {
    state.hasSubmitted = false;
  }
  updateModeIndicators();
  updateAddress(!immediate);
  clearTimeout(state.debounceTimer);
  if (!state.hasSubmitted) {
    if (state.searchAbort) state.searchAbort.abort();
    state.hits = [];
    state.selected = -1;
    hitList.replaceChildren();
    return;
  }
  const delay = immediate ? 0 : (hasContentSlash(state.q) ? 90 : 30);
  state.debounceTimer = setTimeout(runSearch, delay);
}

async function runSearch() {
  if (state.searchAbort) state.searchAbort.abort();
  const controller = new AbortController();
  state.searchAbort = controller;

  const params = new URLSearchParams({
    q: state.q,
    mode: state.mode,
    sort: state.sort,
  });

  resultsSummary.textContent = hasContentSlash(state.q) ? "Searching inside files…" : "Searching…";

  try {
    const res = await fetch("/api/search?" + params.toString(), { signal: controller.signal });
    const data = await res.json();
    if (controller.signal.aborted) return;

    if (data.error) {
      state.hits = [];
      state.selected = -1;
      renderHits();
      emptyState.hidden = true;
      resultsSummary.textContent = data.error;
      return;
    }

    state.hits = (data.hits || []).map(hit => ({ ...hit, index: data.index }));
    state.hitsQuery = params.get("q");
    state.selected = state.hits.length > 0 ? 0 : -1;

    const total = Number(data.total_matches || 0);
    const ms = Number(data.elapsed_ms || 0).toFixed(1);
    const read = data.files_scanned;
    let summary = `${total.toLocaleString()} ${total === 1 ? "match" : "matches"} in ${ms} ms`;
    if (data.limited) {
      summary = `The first ${total.toLocaleString()} files found with the text, ${ms} ms`;
    } else if (read !== null && read !== undefined) {
      summary = `${total.toLocaleString()} of ${Number(read).toLocaleString()} files read contain the text, ${ms} ms`;
    } else if (total > state.hits.length) {
      summary += `, showing the first ${state.hits.length}`;
    }
    resultsSummary.textContent = data.problem || summary;

    renderHits();
    if (state.selected >= 0) {
      loadPreview(state.hits[state.selected]);
    } else {
      clearPreview();
    }
  } catch (err) {
    if (err.name !== "AbortError") {
      resultsSummary.textContent = "The search failed. Check that flocate --web is still running.";
    }
  }
}

function renderHighlightedName(container, name, highlights) {
  const hlSet = new Set(highlights || []);
  let i = 0;
  while (i < name.length) {
    const isHl = hlSet.has(i);
    let j = i + 1;
    while (j < name.length && hlSet.has(j) === isHl) j++;
    const chunk = name.slice(i, j);
    if (isHl) {
      const mark = document.createElement("span");
      mark.className = "hl";
      mark.textContent = chunk;
      container.appendChild(mark);
    } else {
      container.appendChild(document.createTextNode(chunk));
    }
    i = j;
  }
}

function element(tag, className, text) {
  const el = document.createElement(tag);
  if (className) el.className = className;
  if (text !== undefined) el.textContent = text;
  return el;
}

function actionButton(label, title, action) {
  const btn = element("button", "btn", label);
  btn.type = "button";
  btn.title = title;
  btn.addEventListener("click", (ev) => {
    ev.stopPropagation();
    action();
  });
  return btn;
}

// Mark the text of the content search, e.g. `listen` for `@conf /listen`.
function renderContentMatches(container, text) {
  const needle = splitAtGrep(state.hitsQuery).grep.slice(1).trim().toLowerCase();
  const lower = text.toLowerCase();
  let pos = 0;
  // Some letters change length in lower case, and then the positions would be wrong.
  if (needle && lower.length === text.length) {
    for (let at = lower.indexOf(needle); at >= 0; at = lower.indexOf(needle, pos)) {
      container.append(text.slice(pos, at), element("span", "hl", text.slice(at, at + needle.length)));
      pos = at + needle.length;
    }
  }
  container.append(text.slice(pos));
}

// The kinds of matches among the results, in the same colors. Choosing one goes to its first result.
function renderLegend() {
  const kinds = new Map();
  state.hits.forEach((hit, idx) => {
    if (!kinds.has(hit.kind)) kinds.set(hit.kind, { idx, tier: hit.tier });
  });
  const sorted = [...kinds].sort((a, b) => a[1].tier - b[1].tier);
  tierLegend.replaceChildren(...sorted.map(([kind, { idx }]) => {
    const btn = element("button", "k-" + kind.toLowerCase());
    btn.type = "button";
    btn.title = `Go to the first ${kind.toLowerCase()} match`;
    btn.appendChild(element("span", "hl", kind));
    btn.addEventListener("click", () => selectHit(idx));
    return btn;
  }));
}

function renderEmptyState() {
  emptyState.hidden = state.hits.length > 0 || !state.hasSubmitted;
  if (emptyState.hidden) return;
  const { before, grep } = splitAtGrep(state.q);
  emptyState.replaceChildren(
    element("p", "", grep ? `No file contains “${grep.slice(1).trim()}”.` : `No name matches “${before}”.`)
  );
  const suggest = (label, action) => {
    const btn = element("button", "btn", label);
    btn.type = "button";
    btn.addEventListener("click", action);
    emptyState.append(btn, " ");
  };
  if (activeInlineTypes(state.q).size > 0) suggest("Search all types", () => toggleTypeInQuery("all"));
  if (state.mode !== "typo") suggest("Allow misspellings", () => setMode("typo"));
  if (emptyState.children.length === 1) {
    emptyState.append(element("p", "", "Use fewer letters, or update the index if the file is new."));
  }
}

function setSort(sort) {
  state.sort = sort;
  input.focus();
  scheduleSearch(true);
}

// The search is kept in the address after #, so that Back, reloading and bookmarks work.
// Browsers never send that part to the server.
function searchAddress() {
  if (state.usage) {
    const { address, files, bySize } = state.usage;
    return location.pathname + "#du=" + address + (files ? "&files=1" : "") + (bySize ? "&by=size" : "");
  }
  if (!state.hasSubmitted) return location.pathname;
  const params = new URLSearchParams({ q: state.q.trim() });
  if (state.mode !== "typo") params.set("mode", state.mode);
  if (state.sort !== "best") params.set("sort", state.sort);
  return location.pathname + "#" + params;
}

let lastTyped = 0;
let openingAddress = false; // following Back must not add a new step
function updateAddress(typing) {
  document.title = state.usage ? "Disk usage - flocate" : state.hasSubmitted ? `${state.q.trim()} - flocate` : "flocate";
  // Letters typed after each other are one step for Back; a pause starts a new one.
  const continued = typing && Date.now() - lastTyped < 1500;
  lastTyped = typing ? Date.now() : 0;
  const address = searchAddress();
  if (address === location.pathname + location.hash) return;
  if (continued || openingAddress) history.replaceState(null, "", address);
  else history.pushState(null, "", address);
}

function openAddress() {
  const params = new URLSearchParams(location.hash.slice(1));
  // Not from `params`, which would change names that are not valid text.
  const du = location.hash.match(/[#&]du=([^&]*)/);
  if (du) { // the search stays as it is, to return to
    showUsage({ path: du[1], files: params.get("files") === "1", bySize: params.get("by") === "size" }, { replace: true });
    return;
  }
  const known = (value, list, fallback) => (list.includes(value) ? value : fallback);
  state.q = params.get("q") || "";
  state.mode = known(params.get("mode"), MODE_ORDER, "typo");
  state.sort = known(params.get("sort"), SORT_ORDER, "best");
  state.hasSubmitted = state.q.trim() !== "";
  input.value = state.q;
  lastTyped = 0;
  openingAddress = true;
  scheduleSearch(true);
  openingAddress = false;
  input.focus();
}

function setMode(mode) {
  state.mode = mode;
  input.focus();
  scheduleSearch(true);
}

function togglePreview(show = app.classList.contains("no-preview")) {
  app.classList.toggle("no-preview", !show);
  previewShowBtn.hidden = show;
  if (show) revealMatch(); // scrolling does not work while it is hidden
}

function renderHits() {
  hitList.replaceChildren();
  hitList.hidden = state.hits.length === 0;
  app.classList.toggle("no-hits", state.hits.length === 0);
  renderLegend();
  renderEmptyState();

  const frag = document.createDocumentFragment();
  state.hits.forEach((hit, idx) => {
    const li = document.createElement("li");
    li.className = "hit-row";
    if (idx === state.selected) li.classList.add("selected");
    if (hit.noise >= 2) li.classList.add("noisy");
    li.dataset.idx = String(idx);

    li.classList.add("k-" + hit.kind.toLowerCase());
    li.title = hit.path;

    const row = element("div", "hit-path");
    const name = element("span", "hit-name");
    renderHighlightedName(name, hit.name, hit.highlights);
    const dir = element("span", "hit-dir");
    dir.appendChild(element("bdi", "", hit.dir.length > 1 ? hit.dir.replace(/\/$/, "") : hit.dir));
    const actions = element("div", "hit-actions");
    row.append(name, dir, actions);
    row.append(element("span", "hit-type", hit.detail !== null ? hit.detail : TYPE_NAMES[hit.badge] || ""));
    li.appendChild(row);

    if (hit.line_no) {
      const text = element("div", "hit-text k-content");
      const txt = element("span", "txt");
      renderContentMatches(txt, hit.snippet || "");
      text.append(element("span", "num", hit.line_no), txt);
      li.appendChild(text);
    }

    if (hit.badge !== "DIR") {
      actions.appendChild(actionButton("Open", "Open in editor (Ctrl+E)", () => openInEditor(hit)));
    }
    actions.appendChild(actionButton("Folder", "Open the folder (Alt+L)", () => openFolder(hit)));
    actions.appendChild(actionButton("Copy", "Copy the path (Enter)", () => copyPath(hit.path)));

    li.addEventListener("click", () => selectHit(idx));
    li.addEventListener("dblclick", () => copyPath(hit.path));

    frag.appendChild(li);
  });

  hitList.appendChild(frag);
}

function selectHit(idx) {
  if (idx < 0 || idx >= state.hits.length) return;
  const prevEl = hitList.children[state.selected];
  if (prevEl) prevEl.classList.remove("selected");
  state.selected = idx;
  const nextEl = hitList.children[state.selected];
  if (nextEl) {
    nextEl.classList.add("selected");
    nextEl.scrollIntoView({ block: "nearest" });
  }
  loadPreview(state.hits[state.selected]);
}

function jumpTier(forward) {
  if (state.hits.length === 0) return;
  const cur = Math.max(0, state.selected);
  const curTier = state.hits[cur].tier;
  if (forward) {
    for (let i = cur + 1; i < state.hits.length; i++) {
      if (state.hits[i].tier !== curTier) {
        selectHit(i);
        return;
      }
    }
    selectHit(state.hits.length - 1);
  } else {
    let i = cur;
    while (i > 0 && state.hits[i].tier === curTier) i--;
    if (state.hits[i].tier !== curTier) {
      const target = state.hits[i].tier;
      while (i > 0 && state.hits[i - 1].tier === target) i--;
      selectHit(i);
    } else {
      selectHit(0);
    }
  }
}

