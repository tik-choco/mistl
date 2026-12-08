/* Diagnostics: one independent check per daemon feature. The shell supplies
   the checks and their transport; this view runs one when asked and shows the
   outcome. Checks never run on their own or trigger each other. */
(function (global) {
  "use strict";

  function create(options) {
    const t = options.t;
    const list = options.root.querySelector("[data-diag-checks]");
    const doc = list.ownerDocument;

    function el(tag, className, parent) {
      const node = doc.createElement(tag);
      if (className) node.className = className;
      if (parent) parent.append(node);
      return node;
    }

    const cards = options.checks.map((check) => {
      const key = "diag." + check.id + ".";
      const card = el("section", "flow-card diag-check", list);
      card.dataset.diagCheck = check.id;
      const title = el("h3", "", card);
      const desc = el("p", "", card);
      const row = el("div", "row", card);
      const run = el("button", "primary", row);
      const open = el("button", "", row);
      run.type = open.type = "button";
      run.dataset.diagRun = "";
      const result = el("div", "diag-result", card);
      result.setAttribute("role", "status");
      let busy = false, outcome = null;

      function render() {
        title.textContent = t(key + "title");
        desc.textContent = t(key + "desc");
        open.textContent = t(key + "open");
        run.textContent = t(busy ? "diag.running" : "diag.run");
        // aria-disabled keeps keyboard focus on the button while it runs.
        run.setAttribute("aria-disabled", String(busy));
        result.replaceChildren();
        result.dataset.state = outcome ? (outcome.ok ? "ok" : "failed") : "";
        if (!outcome) return;
        if (outcome.ok) {
          el("strong", "", result).textContent = t("diag.ok", { ms: outcome.duration_ms });
          return;
        }
        el("strong", "", result).textContent = t(outcome.reason ? "diag.failed" : "diag.unavailable");
        if (outcome.reason) {
          const hint = key + outcome.reason, text = t(hint);
          // A newer daemon may report a reason this page has no text for.
          el("p", "", result).textContent = text === hint ? t(key + "failed") : text;
        }
        if (outcome.error) el("p", "diag-detail mono", result).textContent = outcome.error;
      }

      run.addEventListener("click", async () => {
        if (busy) return;
        busy = true; outcome = null;
        render();
        try { outcome = await check.run(); }
        catch (error) { outcome = { ok: false, error: (error && error.message) || String(error) }; }
        busy = false;
        render();
      });
      open.addEventListener("click", check.open);
      render();
      return render;
    });

    return { refreshLanguage() { cards.forEach((render) => render()); } };
  }

  global.MistlDiagnostics = { create };
})(window);
