(() => {
  const form = document.getElementById("backups-form");
  const status = document.getElementById("backup-status");
  const preview = document.getElementById("backup-preview");
  const verify = document.getElementById("backup-verify");
  const move = document.getElementById("backup-move");
  const errors = document.getElementById("backup-errors");
  const reset = document.getElementById("backup-reset");
  const bar = document.getElementById("backup-progress");
  const current = document.getElementById("backup-file");
  const layout = new Map();
  let busy = false;
  let updatingSources = false;
  let table;
  let token;

  const scans = document.getElementById("backup-scans");
  const skips = document.getElementById("backup-skips");
  const skipList = document.getElementById("backup-skip-list");
  const skipCount = document.getElementById("backup-skip-count");
  let cards = [];

  function showSkipped(messages) {
    skips.hidden = !messages.length;
    skipCount.textContent = "Skipped (" + messages.length.toLocaleString() + ")";
    skipList.replaceChildren();
    for (const message of messages) {
      const item = document.createElement("li");
      item.textContent = message;
      skipList.append(item);
    }
  }

  function startScan(body) {
    const roots = [body.get("authority").trim(), ...body.get("sources").split("\n").map(s => s.trim()).filter(Boolean)];
    scans.replaceChildren();
    cards = roots.map((root, index) => {
      const card = document.createElement("section");
      card.className = "backup-scan";
      const title = document.createElement("strong");
      title.textContent = index ? "Source " + index : "Authority";
      const path = document.createElement("small");
      path.textContent = root;
      const meter = document.createElement("progress");
      meter.setAttribute("aria-label", title.textContent + " scan progress");
      if (index) meter.value = 0;
      const counts = document.createElement("small");
      counts.textContent = index ? "Waiting" : "Starting…";
      card.append(title, path, meter, counts);
      scans.append(card);
      return { path, meter, counts };
    });
    showSkipped([]);
  }

  function updateScan(p) {
    const card = cards[p.side];
    if (!card) return;
    card.path.textContent = p.directory;
    card.meter.value = p.fraction;
    const label = p.done ? "Complete" : "≈ " + Math.min(99, Math.floor(p.fraction * 100)) + "%";
    card.counts.textContent = [label, p.folders.toLocaleString() + " folders",
      p.files.toLocaleString() + " files", p.skipped + " skipped"].join(" · ");
  }

  async function readScan(response) {
    let pending = "";
    const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
    for (;;) {
      const { value, done } = await reader.read();
      if (done) throw new Error("The scan stopped before it returned results. Preview again.");
      const lines = value.split("\n");
      lines[0] = pending + lines[0];
      pending = lines.pop();
      for (const line of lines) {
        const event = JSON.parse(line);
        if (event.error) throw new Error(event.error);
        if (event.entries) return event;
        if (event.phase === "scanning") updateScan(event);
        if (event.phase === "planning") {
          bar.hidden = false;
          bar.max = event.total;
          bar.value = event.checked;
          status.textContent = "Checking destinations · " + event.checked + " / " + event.total;
        }
      }
    }
  }

  function clear() {
    scans.replaceChildren();
    cards = [];
    showSkipped([]);
    token = null;
    preview.hidden = true;
    table?.destroy();
    table = null;
    status.textContent = "";
    errors.replaceChildren();
    bar.hidden = true;
    current.textContent = "";
  }

  function chooseFolder(branch, start) {
    if (busy) return;
    for (const path of layout.keys()) {
      if (path.startsWith(branch + "/")) layout.delete(path);
    }
    layout.set(branch, start);
    submit(false, true);
  }

  function sourcePath(cell, roots) {
    const row = cell.getData();
    const root = roots[row.root_index];
    const parts = row.source.split("/");
    const filename = parts.pop();
    const path = document.createElement("span");
    path.className = "backup-path";
    let selected = null;
    let prefix = "";
    for (const name of parts.slice(1)) {
      prefix += "/" + name;
      const start = prefix;
      const branch = start.length < root.length ? root : start;
      if (layout.has(branch)) selected = layout.get(branch);
      const button = document.createElement("button");
      button.type = "button";
      button.textContent = name;
      button.dataset.start = start;
      button.title = "Keep " + name + " and its subfolders for files under " + branch;
      button.addEventListener("click", () => chooseFolder(branch, start));
      path.append("/", button);
    }
    for (const button of path.children) {
      button.setAttribute("aria-pressed", String(button.dataset.start === selected));
    }
    path.append("/" + filename);
    return path;
  }

  const dialog = document.getElementById("backup-delete");
  const folder = document.getElementById("backup-folder");
  const folderPath = document.getElementById("backup-folder-path");
  const inventory = document.getElementById("backup-inventory");
  const permanent = document.getElementById("backup-permanent");
  const cancel = document.getElementById("backup-cancel");
  const remove = document.getElementById("backup-remove");
  let selectedRow;
  let review;
  let requestId = 0;

  function deleteButton(cell, roots) {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "btn btn-small btn-danger";
    button.textContent = "Delete folder…";
    button.addEventListener("click", () => {
      if (busy || !token) return;
      const row = cell.getData();
      const root = roots[row.root_index];
      selectedRow = { root, index: row.root_index };
      folder.replaceChildren();
      let path = row.source.slice(0, row.source.lastIndexOf("/"));
      while (path.startsWith(root + "/")) {
        folder.add(new Option(path.slice(root.length + 1), path));
        path = path.slice(0, path.lastIndexOf("/"));
      }
      folder.add(new Option("Entire source folder · " + root, root));
      dialog.showModal();
      reviewFolder();
    });
    return button;
  }

  async function folderRequest(action) {
    const body = new URLSearchParams(new FormData(form));
    body.set("authority", body.get("authority").trim());
    body.set("layout", JSON.stringify(Object.fromEntries(layout)));
    body.set("token", token);
    body.set("folder", folder.value);
    if (action === "remove") {
      body.set("confirmation", review.confirmation);
      body.set("permanent", String(permanent.checked));
    }
    const response = await fetch("/backups/folder/" + action, { method: "POST", body });
    if (!response.ok) throw new Error(await response.text());
    return response.json();
  }

  async function reviewFolder() {
    const id = ++requestId;
    review = null;
    remove.disabled = true;
    permanent.checked = false;
    remove.textContent = "Move to Trash";
    folderPath.textContent = folder.value;
    inventory.textContent = "Checking the comparison and counting folder contents…";
    try {
      const data = await folderRequest("review");
      if (id !== requestId) return;
      review = data;
      inventory.textContent = data.items.toLocaleString() + " items inside · " + data.bytes.toLocaleString() + " bytes";
      remove.disabled = false;
    } catch (error) {
      if (id === requestId) inventory.textContent = error.message;
    }
  }

  folder.addEventListener("change", reviewFolder);
  permanent.addEventListener("change", () => {
    remove.textContent = permanent.checked ? "Delete permanently" : "Move to Trash";
  });
  cancel.addEventListener("click", () => dialog.close());
  dialog.addEventListener("cancel", event => {
    if (busy) event.preventDefault();
  });
  dialog.addEventListener("close", () => { requestId++; });

  remove.addEventListener("click", async () => {
    if (busy || !review || review.folder !== folder.value) return;
    busy = true;
    remove.disabled = cancel.disabled = folder.disabled = permanent.disabled = true;
    inventory.textContent = "Rechecking and removing the folder…";
    const path = folder.value;
    try {
      await folderRequest("remove");
    } catch (error) {
      inventory.textContent = error.message;
      remove.disabled = false;
      return;
    } finally {
      cancel.disabled = folder.disabled = permanent.disabled = false;
      busy = false;
    }
    dialog.close();
    for (const key of layout.keys()) {
      if (key === path || key.startsWith(path + "/")) layout.delete(key);
    }
    if (path === selectedRow.root) {
      const sources = form.elements.namedItem("sources");
      const lines = sources.value.split("\n").map(line => line.trim()).filter(Boolean);
      lines.splice(selectedRow.index, 1);
      sources.value = lines.join("\n");
      updatingSources = true;
      sources.dispatchEvent(new Event("input", { bubbles: true }));
      updatingSources = false;
      if (!lines.length) {
        status.textContent = "Removed " + path + ". No source folders left.";
        return;
      }
    }
    await submit(false);
    status.textContent = "Removed " + path + ". " + status.textContent;
  });

  async function showPlan(plan, refreshing) {
    bar.hidden = true;
    showSkipped(plan.skipped);
    const count = plan.entries.length;
    status.textContent = [
      plan.authority_files + " files in authority",
      plan.already_present + " source files already present",
      plan.repeated + " repeated source copies",
      plan.skipped.length + " skipped",
      count ? count + " to move" : "Nothing to move",
    ].join(" · ");
    if (!count) {
      preview.hidden = true;
      return;
    }
    preview.hidden = false;
    if (refreshing) {
      const page = table.getPage();
      await table.replaceData(plan.entries);
      await table.setPage(Math.min(page, table.getPageMax()));
    } else {
      table = new Tabulator("#backup-table", {
        data: plan.entries,
        index: "source",
        layout: "fitColumns",
        pagination: true,
        paginationSize: 25,
        columns: [
          { title: "Source", field: "source", minWidth: 240, formatter: (cell) => sourcePath(cell, plan.roots), variableHeight: true },
          { title: "Destination", field: "target", minWidth: 240, formatter: "textarea" },
          { title: "Source folder", width: 145, headerSort: false, formatter: cell => deleteButton(cell, plan.roots) },
          { title: "Bytes", field: "bytes", width: 130, hozAlign: "right", sorter: "number" },
        ],
      });
    }
    token = plan.token;
    move.textContent = "Move " + count + (count === 1 ? " file" : " files");
  }

  function showProgress({ progress: p, elapsed }) {
    const time = Math.floor(elapsed / 60) + "m " + elapsed % 60 + "s";
    bar.hidden = false;
    if (p.phase === "scanning") {
      bar.removeAttribute("value");
      status.textContent = "Rechecking " + (p.side ? "source " + p.side : "authority") +
        " · " + p.files + " files · " + p.folders + " folders · " + time;
      current.textContent = p.directory;
      return;
    }
    if (p.phase === "rechecking") {
      bar.removeAttribute("value");
      status.textContent = "Rechecking folders · " + p.checked + " files checked · " + time;
      return;
    }
    bar.max = p.total;
    if (p.phase === "planning") {
      bar.value = p.checked;
      status.textContent = "Checking destinations · " + p.checked + " / " + p.total + " · " + time;
      return;
    }
    bar.value = p.completed;
    status.textContent = "Moving file " + (bar.value + 1) + " of " + p.total +
      " · " + p.moved + " moved · " + p.failed + " failed · " + time;
    current.textContent = p.source + " (" + p.bytes.toLocaleString() + " bytes)";
  }

  async function monitor(resuming) {
    let retries = 0;
    for (;;) {
      let batch;
      try {
        const response = await fetch("/backups/status", { cache: "no-store", signal: AbortSignal.timeout(10000) });
        if (!response.ok) throw new Error(await response.text());
        batch = await response.json();
        retries = 0;
      } catch (error) {
        if (++retries >= 3) throw new Error("Lost contact with the service. Reopen Merge Backups to check the move before retrying.");
        status.textContent = "Reconnecting to the backup service…";
        await new Promise(resolve => setTimeout(resolve, 1500));
        continue;
      }
      if (batch.state === "idle") {
        if (resuming) return;
        throw new Error("The service lost the move status. Preview again to check remaining files.");
      }
      if (batch.state === "error") throw new Error(batch.message);
      if (batch.state === "finished") {
        const data = batch.outcome;
        bar.hidden = true;
        current.textContent = "";
        showSkipped(data.skipped);
        status.textContent = (resuming ? "Last backup move · " : "") + data.moved + " moved · " + data.errors.length + " failed · " + data.skipped.length + " skipped";
        for (const message of data.errors) {
          const item = document.createElement("li");
          item.textContent = message;
          errors.append(item);
        }
        return;
      }
      showProgress(batch);
      resuming = false;
      await new Promise(resolve => setTimeout(resolve, 1000));
    }
  }

  async function submit(moving, refreshing = false) {
    if (busy) return;
    busy = true;
    const body = new URLSearchParams(new FormData(form));
    if (moving) {
      body.set("token", token);
      body.set("background", "true");
      body.set("verify_hash", String(verify.checked));
    }
    body.set("layout", JSON.stringify(Object.fromEntries(layout)));
    if (!refreshing) clear();
    if (!moving) {
      body.set("stream", "true");
      startScan(body);
    }
    token = null;
    move.disabled = reset.disabled = true;
    preview.inert = true;
    for (const field of form.elements) field.disabled = true;
    status.textContent = moving ? "Starting backup move…" : "Reading filenames and sizes…";
    if (refreshing) status.textContent = "Checking updated destinations…";
    try {
      const response = await fetch(moving ? "/backups/run" : form.action, { method: "POST", body });
      if (!response.ok) throw new Error(await response.text());
      if (moving) await monitor(false);
      else await showPlan(await readScan(response), refreshing);
    } catch (err) {
      clear();
      status.textContent = err.message;
    } finally {
      busy = false;
      preview.inert = false;
      move.disabled = !token;
      reset.disabled = !layout.size;
      for (const field of form.elements) field.disabled = false;
    }
  }

  busy = true;
  for (const field of form.elements) field.disabled = true;
  monitor(true).catch(err => {
    clear();
    status.textContent = err.message;
  }).finally(() => {
    busy = false;
    for (const field of form.elements) field.disabled = false;
  });

  reset.addEventListener("click", () => {
    layout.clear();
    submit(false, true);
  });
  form.addEventListener("input", () => {
    if (!updatingSources) layout.clear();
    clear();
  });
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    submit(false);
  });
  move.addEventListener("click", () => {
    if (token) submit(true);
  });
})();
