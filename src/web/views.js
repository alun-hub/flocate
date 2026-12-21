function clearPreview() {
  if (state.previewAbort) state.previewAbort.abort();
  state.preview = null;
  updateMatchNav();
  previewOpenBtn.hidden = true;
  previewFolderBtn.hidden = true;
  previewCopyBtn.hidden = true;
  previewMeta.replaceChildren();
  previewBody.replaceChildren();
  previewTitle.textContent = "";
}

async function fetchPreview(hit, extra, signal) {
  const params = new URLSearchParams({ index: hit.index, id: hit.id, q: state.hitsQuery, ...extra });
  const res = await fetch("/api/preview?" + params.toString(), { signal });
  return res.json();
}

// Load a file at `line`, or at its first match.
async function loadPreview(hit, line = hit.line_no) {
  if (state.previewAbort) state.previewAbort.abort();
  const controller = new AbortController();
  state.previewAbort = controller;

  previewFolderBtn.hidden = false;
  previewFolderBtn.onclick = () => openFolder(hit);
  previewCopyBtn.hidden = false;
  previewCopyBtn.onclick = () => copyPath(hit.path);
  if (hit.badge !== "DIR") {
    previewOpenBtn.hidden = false;
    previewOpenBtn.onclick = () => openInEditor(hit);
  } else {
    previewOpenBtn.hidden = true;
    previewOpenBtn.onclick = null;
  }

  try {
    const data = await fetchPreview(hit, line ? { line: String(line) } : {}, controller.signal);
    if (controller.signal.aborted) return;

    const lines = data.lines || [];
    const matches = data.matches || [];
    state.preview = {
      hit,
      matches,
      current: Math.max(0, matches.indexOf(line)),
      first: data.first_line,
      last: data.first_line ? data.first_line + lines.length - 1 : 0,
      count: data.line_count || 0,
      loading: false,
    };

    previewTitle.textContent = hit.name;
    // "Type: CONF  |  Mode: -rw-r--r-- (0644)" and so on; the path is shown from the hit.
    const facts = (data.metadata || []).slice(1).flatMap((l) => l.split("  |  "))
      .map((fact) => fact.match(/^(\w+):\s+(.*)$/))
      .filter((m) => m && m[1] !== "Type")
      .map(([, key, value]) => (key === "Modified" ? "changed " + value : value));
    facts.unshift(TYPE_NAMES[hit.badge] || "file");
    if (data.truncated) facts.push("showing the first 2 MiB");
    previewMeta.replaceChildren(element("div", "path", hit.dir), element("div", "", facts.join(", ")));
    if (data.error) lines.push(data.error);
    previewBody.replaceChildren(previewLines(lines, data.first_line));
    previewBody.scrollTop = 0;
    updateMatchNav();
    const current = currentMatchLine();
    // The file has changed since the search, and its first match is in another part.
    if (!revealMatch() && current && current !== line) loadPreview(hit, current);
  } catch (err) {
    if (err.name !== "AbortError") {
      state.preview = null;
      updateMatchNav();
      previewBody.replaceChildren(previewLines(["The file could not be read."], null));
    }
  }
}

// Lines of text, numbered from `first` unless it is null (directories and messages).
function previewLines(lines, first) {
  const frag = document.createDocumentFragment();
  const matches = new Set(state.preview ? state.preview.matches : []);
  lines.forEach((line, idx) => {
    const div = document.createElement("div");
    div.className = "preview-line";
    if (first) {
      const no = first + idx;
      div.classList.add("numbered");
      div.classList.add("k-content");
      const num = document.createElement("span");
      num.className = "num";
      num.textContent = no;
      const txt = document.createElement("span");
      txt.className = "txt";
      if (matches.has(no)) renderContentMatches(txt, line);
      else txt.textContent = line;
      div.append(num, txt);
    } else {
      div.textContent = line;
    }
    frag.appendChild(div);
  });
  return frag;
}

function currentMatchLine() {
  const p = state.preview;
  return p && p.matches.length > 0 ? p.matches[p.current] : null;
}

function updateMatchNav() {
  const p = state.preview;
  const count = p ? p.matches.length : 0;
  matchNav.hidden = count === 0;
  if (count === 0) {
    matchCount.textContent = "";
    return;
  }
  matchCount.textContent = `Match ${p.current + 1} of ${count}, line ${currentMatchLine()}`;
  matchPrevBtn.hidden = matchNextBtn.hidden = count < 2;
}

// Mark the current match and scroll to it, if its line is loaded.
function revealMatch() {
  const p = state.preview;
  const line = currentMatchLine();
  const old = previewBody.querySelector(".hl-line");
  if (old) old.classList.remove("hl-line");
  if (!line || line < p.first || line > p.last) return false;
  const el = previewBody.children[line - p.first];
  el.classList.add("hl-line");
  const box = previewBody.getBoundingClientRect();
  const pos = el.getBoundingClientRect();
  if (pos.top < box.top || pos.bottom > box.bottom) el.scrollIntoView({ block: "center" });
  return true;
}

// Go to the next or previous match in the file, starting over at the ends.
function stepMatch(forward) {
  const p = state.preview;
  if (!p || p.matches.length === 0) {
    showToast(hasContentSlash(state.q) ? "No matches in the preview." : "Add /text to search inside files.");
    return;
  }
  if (p.hit !== state.hits[state.selected]) return; // another file is being loaded
  const count = p.matches.length;
  p.current = (p.current + (forward ? 1 : count - 1)) % count;
  updateMatchNav();
  togglePreview(true);
  if (revealMatch()) {
    // Stop an earlier step that is still loading, or it would move the match again.
    state.previewAbort.abort();
    state.previewAbort = new AbortController();
  } else {
    loadPreview(p.hit, currentMatchLine());
  }
}

// Load more of a long file when scrolling near the end of what is shown.
async function extendPreview() {
  const p = state.preview;
  if (!p || !p.first || p.loading) return;
  const rest = previewBody.scrollHeight - previewBody.scrollTop - previewBody.clientHeight;
  const down = rest < 600 && p.last < p.count;
  const up = !down && previewBody.scrollTop < 600 && p.first > 1;
  if (!down && !up) return;
  p.loading = true;
  try {
    const from = down ? p.last + 1 : Math.max(1, p.first - 500);
    const data = await fetchPreview(p.hit, { from: String(from) }, state.previewAbort.signal);
    if (state.preview !== p) return;
    const lines = data.lines || [];
    if (data.first_line !== from || lines.length < (down ? 1 : p.first - from)) {
      loadPreview(p.hit, currentMatchLine()); // the file has been removed or become shorter
      return;
    }
    if (down) {
      previewBody.appendChild(previewLines(lines, from));
      p.last += lines.length;
    } else {
      const height = previewBody.scrollHeight;
      const top = previewBody.scrollTop;
      previewBody.prepend(previewLines(lines.slice(0, p.first - from), from));
      p.first = from;
      previewBody.scrollTop = top + previewBody.scrollHeight - height;
    }
    const line = currentMatchLine();
    const el = line >= p.first && line <= p.last ? previewBody.children[line - p.first] : null;
    if (el) el.classList.add("hl-line");
  } catch {
    // Aborted, or the server is gone. Scrolling again retries.
  } finally {
    p.loading = false;
  }
}

function toggleGrep() {
  const m = state.q.match(/(^|\s)\/.*$/);
  if (m) {
    state.q = state.q.slice(0, m.index).trimEnd();
  } else {
    state.q = state.q.trimEnd();
    state.q = state.q ? state.q + " /" : "/";
  }
  input.value = state.q;
  input.focus();
  scheduleSearch(true);
}

// Show the disk usage of a folder: `path` as the server wrote it in `address`, or the folder of a search
// result `hit`, or neither for where indexing started.
async function showUsage({ path = "", hit = null, files = false, bySize = false }, { focus = null, replace = false } = {}) {
  if (state.usageAbort) state.usageAbort.abort();
  const controller = new AbortController();
  state.usageAbort = controller;
  let query = (files ? "&files=1" : "") + (bySize ? "&by=size" : "");
  query = (hit ? `index=${hit.index}&id=${hit.id}` : `path=${path}`) + query;
  let data;
  try {
    const res = await fetch("/api/usage?" + query, { signal: controller.signal });
    data = await res.json();
  } catch (err) {
    if (err.name !== "AbortError") showToast("Disk usage could not be shown. Check that flocate --web is still running.");
    return;
  }
  if (controller.signal.aborted) return;
  if (data.error) {
    showToast(data.error);
    openingAddress = replace;
    if (!state.usage) scheduleSearch(true);
    openingAddress = false;
    return;
  }
  if (data.moved) showToast("That folder is not in the index. This is the closest one that is.");
  clearTimeout(state.debounceTimer);
  const found = focus === null ? -1 : data.rows.findIndex((row) => row.address === focus);
  state.usage = { address: data.address, files, bySize, data, selected: data.rows.length ? Math.max(0, found) : -1 };
  updateModeIndicators();
  openingAddress = replace;
  updateAddress(false);
  openingAddress = false;
  renderUsage();
}

function closeUsage() {
  if (state.usageAbort) state.usageAbort.abort();
  state.usage = null;
}

// Back to the search, with its results as they were.
function leaveUsage() {
  closeUsage();
  updateModeIndicators();
  updateAddress(false);
  if (state.hasSubmitted && state.hitsQuery !== state.q) scheduleSearch(true);
  input.focus();
}

function renderUsage() {
  const { data, files, bySize, selected } = state.usage;
  usageTitle.textContent = data.title;
  usageSummary.textContent = `${data.total}. Index updated ${data.updated}.`;
  usageUpBtn.disabled = !files && data.up === null;
  usageFilesBtn.setAttribute("aria-pressed", files);
  usageSizeBtn.setAttribute("aria-pressed", bySize);
  const overview = data.is_top && !files;
  usageList.replaceChildren(...data.rows.map((row, idx) => {
    const hit = { ...row, index: data.index };
    const li = element("li", "usage-row");
    li.classList.toggle("folder", row.badge === "DIR");
    li.classList.toggle("selected", idx === selected);
    li.title = row.path;
    const bar = element("span", "usage-bar");
    if (overview) bar.title = "How full the file system is";
    const fill = element("span");
    fill.style.width = `${row.share * 100}%`;
    bar.append(fill);
    const actions = element("div", "hit-actions");
    if (row.badge !== "DIR") actions.append(actionButton("Open", "Open in editor (Ctrl+E)", () => openInEditor(hit)));
    actions.append(actionButton("Folder", "Open the folder (Alt+L)", () => openFolder(hit)));
    actions.append(actionButton("Copy", "Copy the path (Alt+C)", () => copyPath(row.path)));
    li.append(
      element("span", "usage-amount", row.amount),
      element("span", "usage-share", `${Math.round(row.share * 100)}%`),
      bar,
      element("span", "usage-name", row.name),
      element("span", "usage-note", row.note),
      actions
    );
    li.addEventListener("click", () => {
      selectUsageRow(idx);
      if (row.can_enter) enterUsageRow();
    });
    return li;
  }));
  if (data.rows.length === 0) usageList.append(element("li", "usage-rest", "Nothing here."));
  if (data.rest) usageList.append(element("li", "usage-rest", data.rest));
  usageList.focus({ preventScroll: true });
  usageList.scrollTop = 0;
  selectUsageRow(selected);
}

function selectUsageRow(idx) {
  const { data, selected } = state.usage;
  if (data.rows.length === 0) return;
  usageList.children[selected].classList.remove("selected");
  state.usage.selected = Math.min(Math.max(idx, 0), data.rows.length - 1);
  const el = usageList.children[state.usage.selected];
  el.classList.add("selected");
  el.scrollIntoView({ block: "nearest" });
}

function selectedUsageRow() {
  const row = state.usage.data.rows[state.usage.selected];
  return row ? { ...row, index: state.usage.data.index } : null;
}

function enterUsageRow() {
  const row = selectedUsageRow();
  if (row && row.can_enter) showUsage({ path: row.address, bySize: state.usage.bySize });
}

function usageUp() {
  const { data, address, files, bySize } = state.usage;
  if (files) showUsage({ path: address, bySize });
  else if (data.up !== null) showUsage({ path: data.up, bySize }, { focus: address });
}

function toggleUsageFiles() {
  const { address, files, bySize } = state.usage;
  showUsage({ path: address, files: !files, bySize });
}

function toggleUsageSize() {
  const { address, files, bySize } = state.usage;
  const row = selectedUsageRow();
  showUsage({ path: address, files, bySize: !bySize }, { focus: row && row.address });
}

function toggleUsage() {
  if (state.usage) leaveUsage();
  else showUsage({ hit: state.hasSubmitted ? state.hits[state.selected] : null });
}

// The keys of the disk usage view, the same as in the TUI. Returns false for other keys.
function usageKey(e) {
  const row = selectedUsageRow();
  const typing = document.activeElement === input;
  const key = e.key.length === 1 ? e.key.toLowerCase() : e.key;
  if (key === "Escape") leaveUsage();
  else if (e.altKey && key === "c") { if (row) copyPath(row.path); }
  else if (e.altKey && key === "l") { if (row) openFolder(row); }
  else if (e.ctrlKey && key === "e") { if (row) openInEditor(row); }
  else if (e.altKey || e.ctrlKey || e.metaKey) return false;
  else if (key === "ArrowDown") selectUsageRow(state.usage.selected + 1);
  else if (key === "ArrowUp") selectUsageRow(state.usage.selected - 1);
  else if (typing || e.target.closest("button")) return false;
  else if (key === "j") selectUsageRow(state.usage.selected + 1);
  else if (key === "k") selectUsageRow(state.usage.selected - 1);
  else if (key === "PageDown") selectUsageRow(state.usage.selected + 15);
  else if (key === "PageUp") selectUsageRow(state.usage.selected - 15);
  else if (key === "Home") selectUsageRow(0);
  else if (key === "End") selectUsageRow(Infinity);
  else if (key === "ArrowRight" || key === "l") enterUsageRow();
  else if (key === "Enter") {
    if (row && row.can_enter) enterUsageRow();
    else if (row && row.badge !== "DIR") copyPath(row.path);
  }
  else if (key === "ArrowLeft" || key === "Backspace" || key === "h") usageUp();
  else if (key === "f") toggleUsageFiles();
  else if (key === "a") toggleUsageSize();
  else if (key === "q") leaveUsage();
  else return false;
  return true;
}

async function triggerReindex() {
  const setBusy = (busy) => reindexBtns.forEach((btn) => {
    btn.disabled = busy;
    btn.textContent = busy ? "Updating index…" : "Update index";
  });
  setBusy(true);
  try {
    const res = await fetch("/api/reindex", {
      method: "POST",
      headers: { "X-Flocate-Action": "1" },
    });
    const data = await res.json();
    if (data.ok) {
      showToast(`Index updated in ${data.elapsed_ms} ms`);
      await fetchStats();
      if (state.usage) {
        const { address, files, bySize } = state.usage;
        const row = selectedUsageRow();
        state.hitsQuery = null; // search again when leaving
        showUsage({ path: address, files, bySize }, { focus: row && row.address, replace: true });
      } else if (state.hasSubmitted) {
        scheduleSearch(true);
      }
    } else {
      showToast(data.error || "The index could not be updated.");
    }
  } catch {
    showToast("The index could not be updated.");
  } finally {
    setBusy(false);
  }
}

// Event wiring
input.addEventListener("input", () => {
  state.q = input.value;
  if (state.usage) state.hasSubmitted = true;
  scheduleSearch(false);
});

// IME-safe Enter handling per modern web guidance
input.addEventListener("keydown", (e) => {
  if (e.key === "Enter") {
    e.preventDefault();
    if (e.isComposing || e.keyCode === 229) return;
    if (!state.hasSubmitted) {
      if (state.q.trim() !== "") {
        state.hasSubmitted = true;
        scheduleSearch(true);
      }
    } else if (!state.usage && state.selected >= 0 && state.hits[state.selected]) {
      copyPath(state.hits[state.selected].path);
    } else if (state.q.trim() !== "") {
      scheduleSearch(true);
    }
  }
});

form.addEventListener("submit", (e) => {
  e.preventDefault();
  state.q = input.value;
  if (state.q.trim() !== "") {
    state.hasSubmitted = true;
  }
  scheduleSearch(true);
});

clearBtn.addEventListener("click", resetToLanding);

document.getElementById("logo-btn").addEventListener("click", (e) => {
  e.preventDefault();
  resetToLanding();
});

grepToggleBtn.addEventListener("click", toggleGrep);
matchPrevBtn.addEventListener("click", () => stepMatch(false));
matchNextBtn.addEventListener("click", () => stepMatch(true));
// After a click with the mouse, the keys go to the search field again, e.g. Enter copies the path.
app.addEventListener("click", (e) => {
  const selecting = !window.getSelection().isCollapsed;
  if (e.detail > 0 && !keysDialog.open && !selecting && !previewBody.contains(e.target) && !form.contains(e.target)) (state.usage ? usageList : input).focus();
});
keysDialog.addEventListener("close", () => (state.usage ? usageList : input).focus());
previewBody.addEventListener("scroll", extendPreview, { passive: true });
// With the preview focused, arrows and page keys scroll it, as in the TUI.
previewBody.addEventListener("keydown", (e) => {
  if (e.ctrlKey || e.altKey || e.metaKey) return;
  if (e.key === "n" || e.key === "N" || e.key === "p") {
    e.preventDefault();
    stepMatch(e.key === "n");
  } else if (e.key === "Escape") {
    e.preventDefault();
    input.focus();
  } else if (e.key !== "ArrowDown" && e.key !== "ArrowUp") {
    return;
  }
  e.stopPropagation();
});
reindexBtns.forEach((btn) => btn.addEventListener("click", triggerReindex));
document.querySelectorAll("[data-usage]").forEach((btn) => btn.addEventListener("click", toggleUsage));
usageUpBtn.addEventListener("click", usageUp);
usageFilesBtn.addEventListener("click", toggleUsageFiles);
usageSizeBtn.addEventListener("click", toggleUsageSize);
document.getElementById("usage-close-btn").addEventListener("click", leaveUsage);
document.querySelectorAll("[data-theme-toggle]").forEach((btn) => btn.addEventListener("click", () => {
  chosenTheme = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
  try { localStorage.setItem("flocate-theme", chosenTheme); } catch { /* lasts until the page is closed */ }
  applyTheme();
}));
applyTheme();

document.querySelectorAll("#type-pills [data-type]").forEach((btn) => {
  btn.addEventListener("click", () => toggleTypeInQuery(btn.dataset.type));
});
document.querySelectorAll("#mode-scale .stop").forEach((stop) => {
  stop.querySelector(".stop-btn").addEventListener("click", () => setMode(stop.dataset.mode));
});
document.querySelectorAll("[data-example]").forEach((btn) => {
  btn.addEventListener("click", () => {
    const stop = btn.closest(".stop");
    if (stop) state.mode = stop.dataset.mode;
    state.q = btn.dataset.example;
    state.hasSubmitted = true;
    input.value = state.q;
    input.focus();
    scheduleSearch(true);
  });
});
document.querySelectorAll("[data-keys]").forEach((btn) => {
  btn.addEventListener("click", () => keysDialog.showModal());
});
sortSelect.addEventListener("change", () => setSort(sortSelect.value));
window.addEventListener("popstate", openAddress);
previewShowBtn.addEventListener("click", () => togglePreview(true));
document.getElementById("preview-hide-btn").addEventListener("click", () => togglePreview(false));

// Global keyboard shortcuts matching TUI ergonomics
window.addEventListener("keydown", (e) => {
  if (keysDialog.open) return;
  if (e.altKey && e.key.toLowerCase() === "d") {
    e.preventDefault();
    toggleUsage();
    return;
  }
  if (state.usage && usageKey(e)) {
    e.preventDefault();
    return;
  }
  // The rest is about the search, except updating the index.
  if (state.usage && !(e.altKey && e.key.toLowerCase() === "u")) return;
  if (e.key === "Escape") {
    e.preventDefault();
    resetToLanding();
    return;
  }

  if (e.ctrlKey && e.key.toLowerCase() === "g") {
    e.preventDefault();
    toggleGrep();
    return;
  }

  if (e.ctrlKey && e.key.toLowerCase() === "e") {
    e.preventDefault();
    if (state.hasSubmitted && state.selected >= 0 && state.hits[state.selected]) {
      openInEditor(state.hits[state.selected]);
    }
    return;
  }

  if (e.key === "F2") {
    e.preventDefault();
    if (state.hasSubmitted) togglePreview();
    return;
  }

  if (e.key === "F3") {
    e.preventDefault();
    const idx = MODE_ORDER.indexOf(state.mode);
    const next = e.shiftKey
      ? (idx + MODE_ORDER.length - 1) % MODE_ORDER.length
      : (idx + 1) % MODE_ORDER.length;
    state.mode = MODE_ORDER[next];
    scheduleSearch(true);
    return;
  }

  if (e.altKey) {
    if (e.key >= "1" && e.key <= "8") {
      e.preventDefault();
      toggleTypeInQuery(TYPE_ORDER[Number(e.key) - 1]);
      return;
    }
    const k = e.key.toLowerCase();
    if (k === "c") {
      e.preventDefault();
      if (state.selected >= 0) copyPath(state.hits[state.selected].path);
      return;
    }
    if (k === "l") {
      e.preventDefault();
      if (state.selected >= 0 && state.hits[state.selected]) openFolder(state.hits[state.selected]);
      return;
    }
    if (k === "u") {
      e.preventDefault();
      if (state.stats && !state.stats.can_reindex) {
        showToast("Only root can update the system index: sudo flocate --update");
      } else if (!reindexBtns[0].disabled) {
        triggerReindex();
      }
      return;
    }
    if (k === "o") {
      e.preventDefault();
      setSort(SORT_ORDER[(SORT_ORDER.indexOf(state.sort) + 1) % SORT_ORDER.length]);
      return;
    }
    if (k === "e") { e.preventDefault(); state.mode = "exact"; scheduleSearch(true); return; }
    if (k === "s") { e.preventDefault(); state.mode = "substring"; scheduleSearch(true); return; }
    if (k === "f") { e.preventDefault(); state.mode = "fuzzy"; scheduleSearch(true); return; }
    if (k === "b") { e.preventDefault(); state.mode = "typo"; scheduleSearch(true); return; }
    if (k === "n" || k === "p") {
      e.preventDefault();
      if (state.hasSubmitted) stepMatch(k === "n");
      return;
    }
    if (e.key === "ArrowDown") { e.preventDefault(); jumpTier(true); return; }
    if (e.key === "ArrowUp") { e.preventDefault(); jumpTier(false); return; }
  }

  if (e.key === "ArrowDown" && state.hits.length > 0) {
    e.preventDefault();
    selectHit(Math.min(state.hits.length - 1, state.selected + 1));
  } else if (e.key === "ArrowUp" && state.hits.length > 0) {
    e.preventDefault();
    selectHit(Math.max(0, state.selected - 1));
  }
});

openAddress();
fetchStats();
