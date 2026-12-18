(function () {
  const progress = document.getElementById("consolidate-progress");
  const fill = document.getElementById("consolidate-progress-fill");
  const text = document.getElementById("consolidate-progress-text");
  const result = document.getElementById("consolidate-result");

  function destination(group) {
    const input = group.querySelector(".event-suffix");
    const buttons = group.querySelectorAll("[data-source]");
    const sources = Array.from(buttons, el => el.dataset.source);
    const suffix = input.value.trim();
    const date = group.dataset.date;
    const name = sources.find(source => source.slice(5).trim() === suffix)
      || (suffix ? date + " " + suffix : date);
    input.setCustomValidity(/[\\/\x00-\x1f]/.test(suffix) ? "Enter one folder name without slashes."
      : new TextEncoder().encode(name).length > 255 ? "Please shorten the folder name." : "");
    buttons.forEach(el => el.setAttribute("aria-pressed", String(el.dataset.source === name)));
    group.querySelector(".event-target").textContent =
      (sources.includes(name) ? "Into existing folder " : "Into new folder ") + name;
    return { sources, suffix };
  }

  result.addEventListener("click", e => {
    const button = e.target.closest("[data-source]");
    if (!button) return;
    const group = button.closest(".event-group");
    group.querySelector(".event-suffix").value = button.dataset.source.slice(5).trim();
    destination(group);
  });

  result.addEventListener("input", e => {
    if (e.target.matches(".event-suffix")) destination(e.target.closest(".event-group"));
  });

  function handleEvent(raw) {
    let event = "message";
    const data = [];
    for (const line of raw.split("\n")) {
      if (line.startsWith("event:")) event = line.slice(6).trim();
      else if (line.startsWith("data:")) data.push(line.slice(5).trimStart());
    }
    const body = data.join("\n");

    if (event === "progress") {
      const parts = body.split(" ");
      const done = Number(parts[0]);
      const total = Number(parts[1]);
      const pct = total > 0 ? Math.round((done / total) * 100) : 0;
      fill.style.width = pct + "%";
      text.textContent = (phaseLabel ? phaseLabel + " " : "") + done + " / " + total;
    } else if (event === "done") {
      progress.hidden = true;
      result.innerHTML = body;
      result.querySelectorAll(".event-group").forEach(destination);
    } else if (event === "error") {
      text.textContent = "Error: " + body;
      text.classList.add("error");
      fill.style.width = "100%";
    }
  }

  let phaseLabel = "";

  async function run(url, form, label) {
    phaseLabel = label || "";
    progress.hidden = false;
    fill.style.width = "0%";
    text.textContent = (phaseLabel ? phaseLabel + " " : "") + "working…";
    text.classList.remove("error");
    const params = new URLSearchParams(new FormData(form));
    if (form.id === "consolidate-run-form") {
      const choices = {};
      form.querySelectorAll(".event-group").forEach(group => {
        choices[group.dataset.date] = destination(group);
      });
      params.set("choices", JSON.stringify(choices));
    } else {
      result.innerHTML = "";
    }
    const body = params.toString();
    const res = await fetch(url, {
      method: "POST",
      headers: { "Content-Type": "application/x-www-form-urlencoded", "Accept": "text/event-stream" },
      body: body,
    });

    if (!res.ok) {
      text.textContent = "Error: " + (await res.text());
      text.classList.add("error");
      return;
    }

    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      let idx;
      while ((idx = buffer.indexOf("\n\n")) !== -1) {
        const raw = buffer.slice(0, idx);
        buffer = buffer.slice(idx + 2);
        handleEvent(raw);
      }
    }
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

  document.addEventListener("submit", async function (e) {
    const form = e.target;
    if (!["consolidate-form", "consolidate-run-form"].includes(form.id)) return;
    e.preventDefault();
    const controls = document.querySelectorAll("#consolidate-form button, #consolidate-run-form button, .event-suffix");
    controls.forEach(el => el.disabled = true);
    try {
      await run(form.action, form, shortPath(fieldValue(form, "dir")));
    } catch (err) {
      text.textContent = "Connection interrupted. Preview again to check the current folders.";
      text.classList.add("error");
    } finally {
      controls.forEach(el => el.disabled = false);
    }
  });
})();
