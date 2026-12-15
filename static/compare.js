(function () {
  const pick = (suffix) =>
    document.getElementById("compare-" + suffix) ||
    document.getElementById("sets-" + suffix) ||
    document.getElementById("verify-" + suffix) ||
    document.getElementById("organize-" + suffix) ||
    document.getElementById("similar-" + suffix);
  const progress = pick("progress");
  const fill = pick("progress-fill");
  const text = pick("progress-text");
  const result = pick("result");

  let phaseLabel = "Working";
  const stages = document.getElementById("similar-stages");
  const stageList = document.getElementById("similar-stage-list");
  const rows = new Map();

  function showStage({ label, done, total }) {
    if (!stages) return;
    progress.hidden = true;
    stages.hidden = false;
    if (!rows.has(label)) {
      const row = document.createElement("div");
      row.className = "similar-stage";
      const name = document.createElement("span");
      name.textContent = label;
      const count = document.createElement("span");
      const bar = document.createElement("progress");
      bar.setAttribute("aria-label", label);
      row.append(name, count, bar);
      stageList.append(row);
      rows.set(label, { row, bar, count });
    }
    const { row, bar, count } = rows.get(label);
    if (total === null) {
      count.textContent = "Working…";
      return;
    }
    const complete = done === total;
    row.classList.toggle("complete", complete);
    bar.max = total || 1;
    bar.value = total ? done : 1;
    count.textContent = total === 0 ? "No files" :
      (complete ? "Done · " : "") + done.toLocaleString() + " / " + total.toLocaleString();
  }

  // Compact "…/parent/leaf" form of a path for progress labels.
  function shortPath(value) {
    if (!value) return "";
    const clean = String(value).trim().replace(/\/+$/, "");
    const parts = clean.split("/").filter(Boolean);
    if (parts.length === 0) return "";
    return "…/" + parts.slice(-2).join("/");
  }

  function fieldValue(form, name) {
    const el = form.querySelector('[name="' + name + '"]');
    return el ? el.value : "";
  }

  function handleEvent(raw) {
    let event = "message";
    const data = [];
    for (const line of raw.split("\n")) {
      if (line.startsWith("event:")) event = line.slice(6).trim();
      else if (line.startsWith("data:")) data.push(line.slice(5).trimStart());
    }
    const body = data.join("\n");

    if (event === "stage") {
      showStage(JSON.parse(body));
    } else if (event === "progress") {
      const parts = body.split(" ");
      const done = Number(parts[0]);
      const total = Number(parts[1]);
      const pct = total > 0 ? Math.round((done / total) * 100) : 0;
      fill.style.width = pct + "%";
      text.textContent = phaseLabel + " " + done + " / " + total;
    } else if (event === "done") {
      progress.hidden = true;
      result.innerHTML = body;
      // Result pages that embed JSON payloads render client-side.
      if (document.getElementById("verify-mismatches-data")) renderVerify();
      if (document.getElementById("compare-a-data")) initCompareTables();
      if (document.getElementById("similar-rows-data") || document.getElementById("similar-matches-data")) {
        initSimilarTables();
      }
      // The scan just fed the cache — update the path-field hints.
      if (window.refreshCacheHints) window.refreshCacheHints();
    } else if (event === "error") {
      progress.hidden = false;
      text.textContent = "Error: " + body;
      text.classList.add("error");
      fill.style.width = "100%";
      if (window.refreshCacheHints) window.refreshCacheHints();
    }
  }

  document.addEventListener("change", function (e) {
    if (e.target && e.target.id === "copy-op-select") {
      const label = document.getElementById("transfer-label");
      if (label) label.textContent = e.target.value === "move" ? "Move" : "Copy";
    }
  });

  document.addEventListener("submit", function (e) {
    const form = e.target;
    let url = null;
    if (form.matches("form[data-table]")) {
      const table =
        window.__tables && window.__tables["compare-table-" + form.dataset.table];
      const files = table
        ? table.getRows("active").map((row) => row.getData().path)
        : [];
      if (files.length === 0) {
        e.preventDefault();
        text.textContent = "Error: no rows match this table's filter.";
        text.classList.add("error");
        progress.hidden = false;
        return;
      }
      const hidden = form.querySelector('input[name="files"]');
      if (hidden) hidden.value = files.join("\n");
      url = "/compare/transfer";
      const op = form.querySelector('select[name="op"]');
      phaseLabel =
        (op && op.value === "move" ? "Moving " : "Copying ") +
        files.length + " filtered file(s) to " +
        shortPath(form.querySelector('input[name="destination"]').value);
    } else if (form.id === "compare-form") {
      url = "/compare/run";
      phaseLabel = "Scanning " + shortPath(fieldValue(form, "a")) +
        " vs " + shortPath(fieldValue(form, "b"));
    } else if (form.id === "compare-exif-form") {
      url = "/compare/exif";
      phaseLabel = "Reading EXIF";
    } else if (form.id === "compare-copy-form") {
      url = "/compare/copy";
      phaseLabel = "Copying into " + shortPath(fieldValue(form, "destination"));
    } else if (form.id === "sets-form") {
      url = "/sets/run";
      const candidates = fieldValue(form, "candidates")
        .split("\n")
        .filter((line) => line.trim() !== "").length;
      phaseLabel = "Scanning " + shortPath(fieldValue(form, "a")) +
        " vs " + candidates + " candidate tree(s)";
    } else if (form.id === "compare-deep-form") {
      url = "/compare/deep";
      phaseLabel = "Deep scan (" + form.dataset.pairs + " possible pairs) · files";
    } else if (form.id === "purgatory-form") {
      url = "/compare/purgatory";
      phaseLabel = "Moving from " + shortPath(fieldValue(form, "b_root"));
    } else if (form.id === "purgatory-form-confirmed") {
      url = "/compare/purgatory-duplicates";
      phaseLabel = "Re-checking and moving proven duplicates from " +
        shortPath(fieldValue(form, "b_root"));
    } else if (form.id === "purgatory-form-dups") {
      url = "/compare/purgatory-duplicates";
      phaseLabel = "Moving exact copies from " + shortPath(fieldValue(form, "b_root"));
    } else if (form.id === "organize-form") {
      url = "/organize/scan";
      phaseLabel = "Scanning " + shortPath(fieldValue(form, "source"));
    } else if (form.id === "organize-move-form") {
      url = "/organize/run";
      phaseLabel = "Organizing into " + shortPath(fieldValue(form, "destination"));
    } else if (form.id === "similar-form") {
      url = "/similar/run";
      const against = fieldValue(form, "compare");
      phaseLabel = "Finding similar in " + shortPath(fieldValue(form, "root")) +
        (against.trim() ? " vs " + shortPath(against) : "");
    } else if (form.id === "verify-form") {
      url = "/verify/run";
      phaseLabel = "Verifying " + shortPath(fieldValue(form, "root"));
    } else if (form.id === "verify-rehome-form") {
      url = "/verify/rehome";
      phaseLabel = "Re-homing " + shortPath(fieldValue(form, "root"));
    }
    if (!url) return;
    e.preventDefault();

    const scanButton = form.id === "similar-form" && form.querySelector('button[type="submit"]');
    if (scanButton) {
      if (scanButton.disabled) return;
      scanButton.disabled = true;
      rows.clear();
      stageList.replaceChildren();
      stages.hidden = true;
    } else if (stages) {
      stages.hidden = true;
    }
    progress.hidden = false;
    fill.style.width = "0%";
    text.textContent = "Working…";
    text.classList.remove("error");
    result.innerHTML = "";

    const body = new URLSearchParams(new FormData(form)).toString();
    fetch(url, {
      method: "POST",
      headers: { "Content-Type": "application/x-www-form-urlencoded", "Accept": "text/event-stream" },
      body: body,
    }).then(async (res) => {
      if (!res.ok) {
        text.textContent = "Error: " + (await res.text());
        text.classList.add("error");
        return;
      }
      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      // A large result can span thousands of chunks. Search each chunk
      // once and join the event only when its blank line arrives.
      const parts = [];
      let trailingNewline = false;
      let terminal = false;
      const onEvent = function (raw) {
        if (/^event:\s*(done|error)\s*$/m.test(raw)) terminal = true;
        handleEvent(raw);
      };
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        let chunk = decoder.decode(value, { stream: true });
        if (trailingNewline) chunk = "\n" + chunk;
        let start = 0;
        for (let end; (end = chunk.indexOf("\n\n", start)) !== -1; start = end + 2) {
          parts.push(chunk.slice(start, end));
          onEvent(parts.join(""));
          parts.length = 0;
        }
        trailingNewline = start < chunk.length && chunk.endsWith("\n");
        if (start < chunk.length) parts.push(chunk.slice(start, trailingNewline ? -1 : undefined));
      }
      // A stream that ends without done/error means the worker died (panic)
      // or the connection dropped — never leave the UI on "Working…".
      if (!terminal) {
        progress.hidden = false;
        text.textContent =
          "Error: the scan stopped before finishing — check the server console for a panic.";
        text.classList.add("error");
        fill.style.width = "100%";
      }
    }).catch((err) => {
      progress.hidden = false;
      text.textContent = "Error: " + err.message;
      text.classList.add("error");
    }).finally(() => {
      if (scanButton) scanButton.disabled = false;
    });
  });
})();

// --- Reveal in folder -------------------------------------------------------
document.addEventListener("click", function (e) {
  const el = e.target.closest("[data-reveal]");
  if (!el) return;
  e.preventDefault();
  fetch("/reveal?path=" + encodeURIComponent(el.dataset.reveal)).catch(function () {});
});

// --- Destination column live recompute (exif view) -------------------------
function padNum(n, w) {
  return String(n).padStart(w, "0");
}

function computeDestination(sourcePath, dateStr, format, destRoot) {
  const digits = String(dateStr).split(/\D+/).filter(Boolean).map(Number);
  if (digits.length < 3) return "";
  const [y, m, d] = digits;

  const parts = String(sourcePath).split("/").filter(Boolean);
  const filename = parts.pop() || "";
  const folder = parts.pop() || "";
  const ymd = folder.match(/^\d{4}-\d{2}-\d{2}\s*(.*)$/);
  const mmdd = folder.match(/^\d{2}-\d{2}\s*(.*)$/);
  const desc = ymd ? (ymd[1] || "").trim() : mmdd ? mmdd[1].trim() : folder.trim();

  // Bind the date tokens FIRST (template only), then splice the description
  // so description text like "MM" can never be rewritten by a token.
  let out0 = format
    .replace(/YYYY/g, padNum(y, 4))
    .replace(/MM/g, padNum(m, 2))
    .replace(/DD/g, padNum(d, 2));

  let out;
  if (!desc) {
    out = out0.replace(/<folder description>/g, "").replace(/<desc>/g, "").replace(/DESC/g, "");
    out = out.split("/").map((s) => s.replace(/^[-_\s]+|[-_\s]+$/g, "").trim()).join("/");
  } else {
    out = out0.replace(/<folder description>/g, desc).replace(/<desc>/g, desc).replace(/DESC/g, desc);
  }


  // If the destination root already ends with the year, don't double it.
  const rootSegs = String(destRoot).split("/").filter(Boolean);
  const outSegs = out.split("/").filter(Boolean);
  if (outSegs.length > 0 && rootSegs[rootSegs.length - 1] === outSegs[0]) {
    outSegs.shift();
  }

  return rootSegs.join("/") + "/" + outSegs.join("/") + "/" + filename;
}

function recomputeDestinations() {
  const dest = document.getElementById("exif-destination");
  const fmt = document.getElementById("exif-format");
  if (!dest || !fmt) return;
  document.querySelectorAll("tr[data-path][data-date]").forEach((tr) => {
    const cell = tr.querySelector(".dest-cell");
    if (!cell) return;
    cell.textContent = computeDestination(
      tr.dataset.path,
      tr.dataset.date,
      fmt.value,
      dest.value
    );
  });
}

document.addEventListener("input", function (e) {
  if (e.target.id === "exif-destination" || e.target.id === "exif-format") {
    recomputeDestinations();
  }
});

// --- Verify results: client-side render + days-off filter -------------------
const VERIFY_ROW_CAP = 300;

function verifyData(id) {
  const tag = document.getElementById(id);
  if (!tag) return [];
  try {
    return JSON.parse(tag.textContent);
  } catch (err) {
    return [];
  }
}

function buildRow(cells, cls) {
  const tr = document.createElement("tr");
  if (cls) tr.className = cls;
  for (const c of cells) {
    const td = document.createElement("td");
    if (c.cls) td.className = c.cls;
    td.textContent = c.text === undefined ? c : c.text;
    if (c.reveal) {
      td.classList.add("clickable");
      td.dataset.reveal = c.reveal;
    }
    tr.appendChild(td);
  }
  return tr;
}

function renderVerify() {
  const mismatches = verifyData("verify-mismatches-data");
  const files = verifyData("verify-files-data");
  const daysInput = document.getElementById("verify-days");
  const statusInput = document.getElementById("verify-status-filter");
  if (!daysInput) return;

  const threshold = Number(daysInput.value) || 0;

  // Mismatches filtered by days-off threshold (default 10).
  const movable = mismatches.filter((m) => (m.days || 0) >= threshold);
  const rowsBody = document.getElementById("verify-mismatch-rows");
  rowsBody.textContent = "";
  movable.slice(0, VERIFY_ROW_CAP).forEach((m) => {
    rowsBody.appendChild(buildRow([
      { text: m.path, cls: "path", reveal: m.path },
      { text: m.exif, cls: "muted" },
      { text: m.folder, cls: "muted" },
      { text: m.days, cls: "muted" },
    ], "row-b"));
  });
  if (movable.length > VERIFY_ROW_CAP) {
    rowsBody.appendChild(buildRow([
      { text: "… " + (movable.length - VERIFY_ROW_CAP) + " more not shown", cls: "muted" },
    ]));
  }
  if (mismatches.length === 0) {
    rowsBody.appendChild(buildRow([{ text: "None — every file is in its date-correct folder.", cls: "muted" }]));
  }

  // The re-home form operates on the filtered subset.
  const hidden = document.getElementById("rehome-mismatches");
  if (hidden) hidden.value = movable.map((m) => m.path + "\t" + m.exif).join("\n");
  const count = document.getElementById("rehome-count");
  if (count) count.textContent = movable.length;
  const note = document.getElementById("verify-days-note");
  if (note) {
    note.textContent = movable.length + " of " + mismatches.length + " mismatches shown (≥ " + threshold + " days off)";
  }
  const badge = document.getElementById("verify-mismatch-badge");
  if (badge) badge.textContent = mismatches.length;

  // All files, filtered by status.
  const statusFilter = statusInput ? statusInput.value : "all";
  const shown = statusFilter === "all" ? files : files.filter((f) => f.status === statusFilter);
  const filesBody = document.getElementById("verify-files-rows");
  filesBody.textContent = "";
  shown.slice(0, VERIFY_ROW_CAP).forEach((f) => {
    filesBody.appendChild(buildRow([
      { text: f.path, cls: "path", reveal: f.path },
      { text: f.status, cls: "muted" },
      { text: f.exif || "", cls: "muted" },
      { text: f.folder || "", cls: "muted" },
      { text: f.days === null || f.days === undefined ? "" : f.days, cls: "muted" },
    ], f.status === "mismatch" ? "row-b" : "row-a"));
  });
  if (shown.length > VERIFY_ROW_CAP) {
    filesBody.appendChild(buildRow([
      { text: "… " + (shown.length - VERIFY_ROW_CAP) + " more not shown (use the status filter)", cls: "muted" },
    ]));
  }
  if (shown.length === 0) {
    filesBody.appendChild(buildRow([{ text: "No files match this filter.", cls: "muted" }]));
  }
  const filesNote = document.getElementById("verify-files-note");
  if (filesNote) {
    filesNote.textContent = "Showing " + Math.min(shown.length, VERIFY_ROW_CAP) + " of " + shown.length + " filtered files (" + files.length + " total).";
  }
}

document.addEventListener("input", function (e) {
  if (e.target.id === "verify-days") renderVerify();
});
document.addEventListener("change", function (e) {
  if (e.target.id === "verify-status-filter" || e.target.id === "verify-days") renderVerify();
});

// --- Cached-tree hints ------------------------------------------------------
// Path fields with [data-cache-status] get a live hint saying what that tree
// already has cached, layer by layer (green = cached, red = not yet).
(function () {
  const spans = new WeakMap();
  const n = (v) => Number(v || 0).toLocaleString();

  function layer(name, value, total) {
    const cls = value > 0 ? "cache-on" : "cache-off";
    return name + ' <span class="' + cls + '">' + n(value) + "</span>";
  }

  function update(el) {
    let span = spans.get(el);
    if (!span) {
      span = document.createElement("span");
      span.className = "hint cache-hint";
      el.insertAdjacentElement("afterend", span);
      spans.set(el, span);
    }
    const path = el.value.trim();
    if (!path) {
      span.textContent = "";
      return;
    }
    fetch("/cache-status?path=" + encodeURIComponent(path))
      .then((r) => r.json())
      .then((j) => {
        if (j.cached_files > 0) {
          span.innerHTML =
            "cached: " + n(j.cached_files) + " file(s) · " +
            layer("shallow", j.shallow) + " · " +
            layer("deep", j.deep) + " · " +
            layer("phash", j.phash) + " · " +
            layer("exif", j.exif);
        } else {
          span.innerHTML = 'not cached <span class="cache-off">0</span>';
        }
      })
      .catch(function () {});
  }

  let timer = null;
  document.addEventListener("input", function (e) {
    const el = e.target && e.target.closest && e.target.closest("[data-cache-status]");
    if (!el) return;
    clearTimeout(timer);
    timer = setTimeout(() => update(el), 300);
  });

  function refreshAll() {
    document.querySelectorAll("[data-cache-status]").forEach((el) => {
      if (el.value.trim()) update(el);
    });
  }
  // Scans feed the cache, so refresh whenever one finishes (or fails partway).
  window.refreshCacheHints = refreshAll;
  refreshAll();
  // fields.js restores remembered values after this script runs.
  setTimeout(refreshAll, 600);
})();


// --- Result tables (Tabulator) ---------------------------------------------
// The compare/similar result tables embed their full data as JSON; Tabulator
// handles column resizing (visible, aligned handles), select-all checkboxes,
// pagination, and width persistence.
let initCompareTables = function () {};
let initSimilarTables = function () {};
(function () {
  const tables = (window.__tables = window.__tables || {});

  const payload = (id) => {
    const el = document.getElementById(id);
    if (!el) return null;
    try {
      return JSON.parse(el.textContent || "[]");
    } catch (e) {
      return null;
    }
  };

  function makeHost(id) {
    const tbody = document.getElementById(id);
    if (!tbody) return null;
    const legacy = tbody.closest("table");
    const div = document.createElement("div");
    div.id = id;
    div.className = "tabulator-host";
    legacy.replaceWith(div);
    return div;
  }

  function pathFormatter(cell) {
    const span = document.createElement("span");
    span.className = "path clickable";
    const value = cell.getValue() || "";
    span.dataset.reveal = value;
    span.title = value;
    span.textContent = value;
    return span;
  }

  function badgeFormatter(cell) {
    const span = document.createElement("span");
    const data = cell.getData();
    span.className = "badge " + (data.removable ? "badge-dirty" : "badge-ok");
    span.textContent = cell.getValue() || "";
    return span;
  }

  function previewFormatter(cell) {
    const data = cell.getData();
    const paths = "a" in data ? [data.a, data.b] : [data.keeper, data.candidate];
    // Tabulator re-runs formatters when it restores a persisted column
    // layout; drop any previous preview block so the cell never accumulates
    // duplicates (this caused 4 images per cell).
    const cellEl = cell.getElement();
    if (cellEl) {
      cellEl.querySelectorAll(".previews").forEach((node) => node.remove());
    }
    const div = document.createElement("div");
    div.className = "previews";
    for (const path of paths) {
      const img = document.createElement("img");
      img.className = "thumb";
      img.loading = "lazy";
      img.alt = "";
      img.title = path;
      img.src = "/thumb?path=" + encodeURIComponent(path);
      img.addEventListener("error", () => img.remove());
      div.appendChild(img);
    }
    return div;
  }

  function bytesFmt(n) {
    if (n === undefined || n === null) return "?";
    const units = ["B", "KB", "MB", "GB", "TB"];
    let v = Number(n);
    let u = 0;
    while (v >= 1024 && u < units.length - 1) {
      v /= 1024;
      u += 1;
    }
    return (u === 0 ? v : v.toFixed(1)) + " " + units[u];
  }

  function deltaText(copyBytes, keepBytes) {
    if (!keepBytes || copyBytes === undefined || copyBytes === null) return "?";
    const diff = copyBytes - keepBytes;
    const pct = Math.round((diff / keepBytes) * 100);
    const sign = diff > 0 ? "+" : "−";
    return sign + Math.abs(pct) + "% (" + sign + bytesFmt(Math.abs(diff)) + ")";
  }

  function deltaFormatter(cell) {
    const data = cell.getData();
    const copy = "b_bytes" in data ? data.b_bytes : data.candidate_bytes;
    const keep = "a_bytes" in data ? data.a_bytes : data.keeper_bytes;
    return deltaText(copy, keep);
  }

  function reviewControls(form) {
    const get = (id) => document.getElementById(id);
    const selected = { similar: new Set(), exact: new Set() };
    const submit = form.querySelector("button");
    const dialog = get("similar-review");
    const status = get("review-status");
    const summary = get("review-summary");
    const list = get("review-list");
    const confirm = get("review-confirm");
    const back = get("review-back");
    const more = get("review-more");
    let selection, plan, shown, applying = false, finished = false;

    const filtered = {};
    function include(key, rows) {
      const set = key === "dups" ? selected.exact : selected.similar;
      const all = get("select-" + key);
      const clear = get("clear-" + key);
      const boxes = new WeakMap();
      rows.forEach((row, i) => { row.index = i; });
      function update() {
        get("selected-" + key).textContent = set.size + " selected";
        clear.disabled = !set.size;
        const n = selected.similar.size + selected.exact.size;
        get("similar-total").textContent = n + (n === 1 ? " pair selected" : " pairs selected");
        submit.disabled = !n;
      }
      function toggle(row, checked) {
        if (checked) set.add(row.index);
        else set.delete(row.index);
        const box = boxes.get(row);
        if (box) box.checked = checked;
      }
      filtered[key] = (visible) => {
        all.textContent = "Select all " + visible.length + " filtered (all pages)";
        if (!set.size) return;
        const active = new Set(visible.map(row => row.getData().index));
        for (const i of set) if (!active.has(i)) toggle(rows[i], false);
        update();
      };
      all.onclick = () => {
        for (const row of tables["similar-table-" + key].getRows("active")) toggle(row.getData(), true);
        update();
      };
      clear.onclick = () => {
        for (const i of set) toggle(rows[i], false);
        update();
      };
      return {
        title: "Include", field: "include", width: 88, hozAlign: "center", headerSort: false,
        formatter(cell) {
          const row = cell.getData();
          const box = document.createElement("input");
          box.type = "checkbox";
          box.checked = set.has(row.index);
          box.setAttribute("aria-label", "Include in review — " + (row.b || row.path || row.candidate));
          boxes.set(row, box);
          box.onchange = () => { toggle(row, box.checked); update(); };
          return box;
        }
      };
    }
    async function post(url, body) {
      const response = await fetch(url, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });
      if (!response.ok) throw new Error(await response.text());
      return response;
    }
    function showMore() {
      const end = Math.min(shown + 100, plan.moves.length);
      while (shown < end) {
        const move = plan.moves[shown++];
        const item = document.createElement("li");
        item.textContent = move.home ? "Upgrade home (A)" : move.keeper ? "Exact copy to purgatory" : "To purgatory";
        for (const path of ["From  " + move.from, "To  " + move.to]) {
          const line = document.createElement("span");
          line.textContent = path;
          item.appendChild(line);
        }
        list.appendChild(item);
      }
      more.hidden = shown === plan.moves.length;
    }
    more.onclick = showMore;
    dialog.oncancel = (e) => { if (applying) e.preventDefault(); };
    back.onclick = () => dialog.close();
    dialog.onclose = () => {
      if (finished) {
        const result = get("similar-result");
        const receipt = document.createElement("section");
        receipt.className = "panel";
        receipt.append(status, summary, list, more);
        result.replaceChildren(receipt);
        receipt.scrollIntoView();
      }
    };
    form.onsubmit = async (e) => {
      e.preventDefault();
      if (submit.disabled || dialog.open) return;
      selection = { scan_id: form.dataset.scan, purgatory: form.elements.purgatory.value.trim(),
        similar: [...selected.similar], exact: [...selected.exact] };
      list.replaceChildren();
      shown = 0;
      more.hidden = confirm.hidden = true;
      summary.textContent = "";
      status.textContent = "Checking files and destinations…";
      dialog.showModal();
      const current = selection;
      try {
        const response = await post("/similar/review", selection);
        const data = await response.json();
        if (selection !== current || !dialog.open) return;
        plan = data;
        const home = plan.moves.filter(m => m.home).length;
        status.textContent = home + " to home (A) · " + (plan.moves.length - home) + " to purgatory · No permanent deletions";
        summary.textContent = plan.shared ? "Several pairs share an original. Each group keeps its highest-ranked selected version at home." : "";
        showMore();
        confirm.textContent = "Confirm " + plan.moves.length + (plan.moves.length === 1 ? " move" : " moves");
        confirm.hidden = false;
      } catch (err) { if (current === selection) status.textContent = err.message; }
    };
    confirm.onclick = async () => {
      if (applying || !plan) return;
      applying = true;
      back.disabled = true;
      confirm.hidden = true;
      status.textContent = "Rechecking the reviewed plan…";
      try {
        const res = await post("/similar/apply", { selection, token: plan.token });
        const reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
        let pending = "";
        for (;;) {
          const chunk = await reader.read();
          if (chunk.done) throw new Error("Connection closed.");
          const lines = (pending + chunk.value).split("\n");
          pending = lines.pop();
          for (const line of lines) {
            const info = JSON.parse(line);
            status.textContent = "Moved " + info.done + " of " + plan.moves.length + " files.";
            if (info.finished) {
              if (info.error) status.textContent += " Stopped before completing move " + (info.done + 1) + ". " + info.error;
              return;
            }
          }
        }
      } catch (err) {
        status.textContent = "Cannot verify completion. Check both locations before retrying. " + err.message;
      } finally {
        finished = true;
        applying = back.disabled = false;
        get("review-title").textContent = "Move report";
        summary.textContent = "Reviewed moves in execution order. Run Find similar again for current results.";
        back.textContent = "Close report";
      }
    };
    return { include, filtered };
  }

  const PATH_FIELDS = ["path", "keeper", "candidate", "a", "b"];

  function makeTable(spec) {
    const host = makeHost(spec.id);
    if (!host) return null;
    const table = new Tabulator(host, {
      data: spec.rows,
      columns: spec.columns,
      layout: "fitDataFill",
      height: "65vh",
      resizableColumns: true,
      selectableRows: spec.selectable ? true : false,
      pagination: true,
      paginationSize: 200,
      paginationSizeSelector: [100, 200, 500, 1000],
      persistence: { columns: ["width"] },
      persistenceID: "dedupe2.tab." + spec.id,
      placeholder: "none",
    });
    tables[spec.id] = table;

    // Text filter + similarity slider (both optional).
    const filter = spec.filter ? document.getElementById(spec.filter) : null;
    const slider = spec.slider ? document.getElementById(spec.slider) : null;
    const count = spec.count ? document.getElementById(spec.count) : null;
    const apply = () => {
      const q = (filter && filter.value ? filter.value : "").trim().toLowerCase();
      const limit = slider ? Number(slider.value) : Infinity;
      table.setFilter((data) => {
        if (q) {
          const hit = PATH_FIELDS.some((field) =>
            String(data[field] || "").toLowerCase().includes(q)
          );
          if (!hit) return false;
        }
        if (typeof data.distance === "number" && data.distance > limit) return false;
        return true;
      });
    };
    if (filter) filter.addEventListener("input", apply);
    if (slider) {
      const label = document.getElementById(spec.slider + "-value");
      const sync = () => {
        if (label) label.textContent = slider.value;
      };
      slider.addEventListener("input", () => {
        sync();
        apply();
      });
      sync();
    }
    table.on("dataFiltered", (filters, rows) => {
      if (spec.filtered) spec.filtered(rows);
      if (count) count.textContent = "showing " + rows.length + " row(s)";
    });

    // Frame: corner resize + fullscreen with Escape and an in-frame exit.
    // It replaces the legacy .table-scroll so there are no nested scrollers
    // (Tabulator scrolls internally).
    const frame = document.createElement("div");
    frame.className = "table-frame";
    const legacyScroller = host.closest(".table-scroll") || host;
    legacyScroller.replaceWith(frame);
    frame.appendChild(host);

    const corner = document.createElement("div");
    corner.className = "corner-resizer";
    corner.title = "Drag to resize the table area";
    frame.appendChild(corner);
    corner.addEventListener("pointerdown", (e) => {
      e.preventDefault();
      const startX = e.clientX;
      const startY = e.clientY;
      const startWidth = frame.getBoundingClientRect().width;
      const startHeight = host.getBoundingClientRect().height;
      const onMove = (move) => {
        frame.style.width = Math.max(320, startWidth + (move.clientX - startX)) + "px";
        host.style.height = Math.max(160, startHeight + (move.clientY - startY)) + "px";
      };
      const onUp = () => {
        window.removeEventListener("pointermove", onMove);
        window.removeEventListener("pointerup", onUp);
        table.redraw();
      };
      window.addEventListener("pointermove", onMove);
      window.addEventListener("pointerup", onUp);
    });

    const tools = frame.previousElementSibling;
    const hostTools = tools && tools.classList.contains("table-tools") ? tools : null;
    if (hostTools && !hostTools.querySelector(".fullscreen-toggle")) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "btn btn-small btn-secondary fullscreen-toggle";
      button.textContent = "⛶ Full screen";
      const exit = document.createElement("button");
      exit.type = "button";
      exit.className = "btn btn-small btn-secondary fullscreen-exit";
      exit.textContent = "⤡ Exit full screen";
      exit.hidden = true;
      frame.appendChild(exit);
      const setFullscreen = (on) => {
        frame.classList.toggle("fullscreen", on);
        button.textContent = on ? "⤡ Exit full screen" : "⛶ Full screen";
        exit.hidden = !on;
        setTimeout(() => table.redraw(), 30);
      };
      button.addEventListener("click", () =>
        setFullscreen(!frame.classList.contains("fullscreen"))
      );
      exit.addEventListener("click", () => setFullscreen(false));
      document.addEventListener("keydown", (e) => {
        if (e.key === "Escape" && frame.classList.contains("fullscreen")) {
          setFullscreen(false);
        }
      });
      hostTools.appendChild(button);
    }
    return table;
  }

  initCompareTables = function () {
    const a = payload("compare-a-data");
    const b = payload("compare-b-data");
    const dup = payload("compare-dup-data");
    const unread = payload("compare-unreadable-data");
    if (!a && !b && !dup && !unread) return;
    const pathColumn = (title) => [
      { title, field: "path", minWidth: 260, formatter: pathFormatter },
    ];
    if (a) {
      makeTable({
        id: "compare-table-a",
        columns: pathColumn("Path"),
        rows: a.map((path) => ({ path })),
        filter: "compare-filter-a",
        count: "compare-count-a",
      });
    }
    if (dup) {
      makeTable({
        id: "compare-table-dups",
        columns: [
          { title: "Tree", field: "tree", width: 70, hozAlign: "center" },
          { title: "Path", field: "path", minWidth: 260, formatter: pathFormatter },
        ],
        rows: dup,
        filter: "compare-filter-dups",
        count: "compare-count-dups",
      });
    }
    if (b) {
      makeTable({
        id: "compare-table-b",
        columns: pathColumn("Path"),
        rows: b.map((path) => ({ path })),
        filter: "compare-filter-b",
        count: "compare-count-b",
      });
    }
    if (unread) {
      makeTable({
        id: "compare-table-unreadable",
        columns: pathColumn("Path"),
        rows: unread.map((path) => ({ path })),
        filter: "compare-filter-unreadable",
        count: "compare-count-unreadable",
      });
    }
  };

  initSimilarTables = function () {
    const dups = payload("similar-dups-data");
    const groups = payload("similar-rows-data");
    const matches = payload("similar-matches-data");
    const form = document.getElementById("similar-review-form");
    if (!form) return;
    const review = reviewControls(form);
    if (dups && dups.length) {
      makeTable({
        id: "similar-table-dups",
        filtered: rows => review.filtered.dups(rows),
        columns: [
          review.include("dups", dups),
          { title: "Original", field: "keeper", minWidth: 220, formatter: pathFormatter },
          { title: "Copy to purgatory", field: "path", minWidth: 220, formatter: pathFormatter },
        ],
        rows: dups,
        filter: "similar-filter-dups",
        count: "similar-count-dups",
      });
    }
    if (groups && groups.length) {
      makeTable({
        id: "similar-table-rows",
        filtered: rows => review.filtered.rows(rows),
        columns: [
          review.include("rows", groups),
          { title: "Suggestion", field: "suggestion", width: 205, formatter: () => "Keep left · right → purgatory" },
          { title: "Preview", field: "preview", width: 440, headerSort: false, formatter: previewFormatter },
          { title: "Keep (biggest file)", field: "keeper", minWidth: 220, formatter: pathFormatter },
          { title: "Copy to purgatory", field: "candidate", minWidth: 220, formatter: pathFormatter },
          { title: "Distance", field: "distance", width: 90, hozAlign: "right" },
          { title: "Keep px", field: "keeper_pixels", width: 90, hozAlign: "right" },
          { title: "Copy px", field: "candidate_pixels", width: 90, hozAlign: "right" },
          { title: "Keep size", field: "keeper_bytes", width: 100, hozAlign: "right", formatter: (c) => bytesFmt(c.getValue()) },
          { title: "Copy size", field: "candidate_bytes", width: 100, hozAlign: "right", formatter: (c) => bytesFmt(c.getValue()) },
          { title: "Size Δ", field: "candidate_bytes", width: 140, hozAlign: "right", formatter: deltaFormatter },
        ],
        rows: groups,
        filter: "similar-filter-rows",
        count: "similar-count-rows",
        slider: "similar-similarity-rows",
      });
    }
    if (matches && matches.length) {
      makeTable({
        id: "similar-table-matches",
        filtered: rows => review.filtered.matches(rows),
        columns: [
          review.include("matches", matches),
          { title: "Suggestion", field: "verdict", width: 238, formatter: badgeFormatter },
          { title: "Preview", field: "preview", width: 440, headerSort: false, formatter: previewFormatter },
          { title: "Home (A)", field: "a", minWidth: 220, formatter: pathFormatter },
          { title: "Source (B)", field: "b", minWidth: 220, formatter: pathFormatter },
          { title: "Distance", field: "distance", width: 90, hozAlign: "right" },
          { title: "A px", field: "a_pixels", width: 90, hozAlign: "right" },
          { title: "B px", field: "b_pixels", width: 90, hozAlign: "right" },
          { title: "A size", field: "a_bytes", width: 100, hozAlign: "right", formatter: (c) => bytesFmt(c.getValue()) },
          { title: "B size", field: "b_bytes", width: 100, hozAlign: "right", formatter: (c) => bytesFmt(c.getValue()) },
          { title: "Size Δ", field: "b_bytes", width: 140, hozAlign: "right", formatter: deltaFormatter },
        ],
        rows: matches,
        filter: "similar-filter-matches",
        count: "similar-count-matches",
        slider: "similar-similarity-matches",
      });
    }
  };

  initCompareTables();
  initSimilarTables();
})();

window.__initSimilarTables = initSimilarTables;
