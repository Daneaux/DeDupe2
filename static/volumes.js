(() => {
  const list = document.getElementById("volume-list");
  const feedback = document.getElementById("volume-feedback");
  const bar = document.getElementById("volume-progress");
  const tools = document.getElementById("database-tools");
  const restore = document.getElementById("cache-restore");
  const errors = document.getElementById("volume-errors");

  async function readProgress(response) {
    const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
    let buffer = "";
    for (;;) {
      const { done, value } = await reader.read();
      if (done) throw new Error("Connection lost. Check mounts to see updated counts.");
      const lines = (buffer + value).split("\n");
      buffer = lines.pop();
      for (const line of lines) {
        const record = JSON.parse(line);
        if (record.error) throw new Error(record.error);
        if (record.result) {
          const { scanned, reused, failed, missing, excluded_paths, errors: messages } = record.result;
          errors.hidden = !messages.length;
          errors.querySelector("ul").replaceChildren(...messages.map(message => {
            const li = document.createElement("li");
            li.textContent = message;
            return li;
          }));
          if (record.result.retry) {
            return scanned + " retried · " + record.result.recovered + " recovered · " + failed + " still unresolved";
          }
          return scanned + " checked · " + reused + " reused · " + (scanned - reused) +
            " hashed · " + failed + " skipped · " + missing + " missing" +
            (excluded_paths ? " · " + excluded_paths + " cached paths excluded from this scan" : "");
        }
        if (record.total) {
          bar.max = record.total;
          bar.value = record.done;
        }
        const cached = record.total ? " · " + record.done + " / " + record.total + " cached paths checked" : "";
        feedback.textContent = record.phase + " · " + record.checked + " files scanned" + cached + " · " + record.path;
      }
    }
  }

  async function run(action, body) {
    if (list.inert) return;
    list.inert = tools.inert = true;
    errors.hidden = true;
    bar.removeAttribute("value");
    bar.hidden = false;
    feedback.textContent = {
      clear: "Clearing cache…", refresh: "Loading cached paths…",
      backup: "Saving all volume data…", restore: "Checking backup and restoring data…",
    }[action];
    feedback.scrollIntoView({ block: "nearest" });
    try {
      const response = await fetch("/volumes/" + action, {method: "POST", body});
      if (!response.ok) throw new Error(await response.text());
      if (action === "backup") {
        const path = await response.json();
        feedback.textContent = "Backup saved to " + path;
        const input = restore.elements.namedItem("path");
        input.value = path;
        input.dispatchEvent(new Event("input", { bubbles: true }));
        return;
      }
      if (action === "restore") {
        feedback.textContent = "Database restored. Previous data saved to " + await response.json();
      } else {
        feedback.textContent = action === "clear"
          ? "Cleared cached results for " + await response.json() + " files."
          : await readProgress(response);
      }
      const page = await fetch("/volumes", {cache: "no-store"});
      if (!page.ok) throw new Error(await page.text());
      const updated = new DOMParser().parseFromString(await page.text(), "text/html");
      document.getElementById("volume-count").textContent = updated.getElementById("volume-count").textContent;
      // Keep the chosen subfolder when the same drive is still mounted here.
      for (const field of list.querySelectorAll('input[name="folder"]')) {
        const next = updated.getElementById(field.form.id)?.elements.namedItem("folder");
        if (next && next.defaultValue === field.defaultValue) {
          next.value = field.value;
          for (const box of field.form.querySelectorAll('input[type="checkbox"]')) {
            next.form.elements.namedItem(box.name).checked = box.checked;
          }
        }
      }
      list.replaceChildren(...updated.getElementById("volume-list").children);
    } catch (err) {
      feedback.textContent = err.message;
    } finally {
      bar.hidden = true;
      list.inert = tools.inert = false;
    }
  }

  tools.addEventListener("submit", event => {
    event.preventDefault();
    const data = new URLSearchParams(new FormData(event.target));
    if (event.target === restore) {
      if (!confirm("Restore all volume data and move history from " + data.get("path") +
        "? A recovery copy will be saved first. Media files will stay in place.")) return;
      data.set("confirm", "true");
      run("restore", data);
    } else {
      run("backup", data);
    }
  });

  // The volume inventory is cache-only. Inspect just the expanded format
  // when the drive is online. Never request a client-supplied file path.
  list.addEventListener("toggle", async event => {
    const group = event.target;
    if (!group.matches(".volume-format") || !group.open || group.dataset.loading) return;
    const form = group.closest(".volume-card").querySelector("form");
    if (!form.elements.namedItem("folder")) return;
    const status = group.querySelector('[role="status"]');
    group.dataset.loading = "true";
    status.textContent = "Inspecting headers…";
    try {
      const body = new URLSearchParams(new FormData(form));
      body.set("extension", group.dataset.format);
      const response = await fetch("/volumes/diagnose", {method: "POST", body});
      if (!response.ok) throw new Error(await response.text());
      const reasons = await response.json();
      for (const cell of group.querySelectorAll("[data-issue]")) {
        cell.textContent = reasons[cell.dataset.issue] || "Cache changed. Check mounts to refresh.";
      }
      status.textContent = "";
    } catch (e) {
      status.textContent = e.message;
    } finally {
      delete group.dataset.loading;
    }
  }, true);

  list.addEventListener("submit", event => {
    event.preventDefault();
    const data = new URLSearchParams(new FormData(event.target));
    data.set("mode", event.submitter?.value || "refresh");
    run("refresh", data);
  });
  list.addEventListener("click", event => {
    const button = event.target.closest("[data-clear]");
    if (!button) return;
    const card = button.closest(".volume-card");
    if (confirm("Clear hashes, dates and scan results for " + card.querySelector("h3").textContent +
      " (" + card.dataset.id + ")? Files and move history will stay in place.")) {
      run("clear", new URLSearchParams({signature: card.dataset.id, confirm: "true"}));
    }
  });
})();
