/* AI → Local Models; the composition root supplies the authenticated search adapter. */
(function (root) {
  "use strict";
  var words = {
    en: {
      query:"Model name", search:"Check device and search", hint:"Search the local catalog and check this machine. This does not download or run a model.",
      unknown:"Unknown", running:"Checking the device…", error:"Could not check this device. Use the dashboard on the host and retry.",
      none:"No matching models.", device:"This machine", cpu:"CPU", cores:"logical CPUs", ram:"Memory (RAM)", disk:"Free cache disk",
      gpu:"GPU", noGpu:"No GPU reported", shared:"Shared system memory", dedicated:"Dedicated VRAM", memoryUnknown:"GPU memory type unknown",
      available:"available", total:"total", recommendation:"Recommended", installed:"Installed", latest:"New", cached:"Cached (not verified)",
      model:"Model", parameters:"Parameters", quant:"Quantization", download:"Download size", speed:"Generation speed", fit:"Fit and reason",
      estimated:"Low-load guide", measured_local_cpu:"Measured earlier on this CPU", estimateFrom:"estimated from {model} measured earlier on this CPU", estimateError:"(9 of 10 checks within {percent}%)", speedLow:"at low load", speedBusy:"while the machine was busy (load {load})", speedLoadUnknown:"at an unknown load", speedAt:"measured {date}", speedNow:"Speeds come from saved measurements, not from this moment. They are lower while the machine is busy.", incompatible:"Does not fit", likely:"Likely fits", unknownFit:"Fit unknown",
      insufficient_ram_estimate:"Estimated RAM requirement exceeds available RAM.",
      insufficient_cache_disk:"Not enough cache disk space.",
      ram_unknown:"Available RAM could not be measured.",
      cache_disk_unknown:"Free cache disk could not be measured.",
      engine_unavailable:"No compatible engine was found.",
      not_cached:"Model is not cached.",
      fits_estimate:"Estimated requirements fit available RAM and disk.",
      offload:"Estimated GPU fit", yes:"Yes", no:"No", fitOnly:"Fits only", best:"Largest model", fastest:"Fastest",
      catalogOnly:"Local catalog", all:"Include cached discovery", discoveryTitle:"Cached model metadata", discoveryNote:"Unverified information. These models are not available for execution.", uncensored:"Explicitly uncensored", task:"Task", installedOnly:"Installed only", latestOnly:"Release recency when known", latestUnknown:"Release recency unknown", ranking:"Selection preference", balanced:"Balanced", filter:"Filter models", catalog:"Curated catalog of pinned versions.", uncensoredUnknown:"No model is explicitly classified as uncensored in this catalog.", taskUnknown:"No validated task-specific ranking is available.",
      target:"Runs on", targetCpu:"CPU", targetGpu:"GPU if its engine finds one, otherwise the CPU", targetNone:"Cannot be used",
      published:"Published", no_name_match:"No model in the catalog matches this name.", no_uncensored:"No curated model is classified as uncensored.", not_installed:"No matching model is installed.", nothing_fits:"No model passed the fit checks.", device_unavailable:"The selected device cannot be used.",
      taskUnrecognized:"This task is not known and did not affect the result. Use coding, agent, creative or japanese.",
      not_evaluated:"Answer quality: not evaluated.",
      largest_fitting:"Chosen by size: the largest model file among the candidates that fit.",
      smallest_fitting:"Chosen by size: the smallest model file among the candidates that fit; not measured speed.",
      default_model:"Chosen as the default: the mid-size model, because it fits.",
      measured_speed:"Fastest by saved speeds on this CPU, not by the speed right now; models without one may be faster.",
      estimated_speed:"Fastest by a low-load estimate from another model measured earlier on this CPU, not by the speed right now; not measured itself.",
      provisional:"Fit is an estimate. A model measured while the machine was busy may be faster than shown."
    },
    ja: {
      query:"モデル名", search:"端末を確認して検索", hint:"この端末の性能とローカルカタログを照合します。モデルの取得や実行は行いません。",
      unknown:"不明", running:"端末を確認中…", error:"端末を確認できませんでした。ホスト上の管理画面から再試行してください。",
      none:"該当するモデルはありません。", device:"この端末", cpu:"CPU", cores:"論理CPU", ram:"メモリ（RAM）", disk:"キャッシュの空き容量",
      gpu:"GPU", noGpu:"GPUは検出されませんでした", shared:"システムメモリと共有", dedicated:"専用VRAM", memoryUnknown:"GPUメモリの種類は不明",
      available:"空き", total:"総量", recommendation:"おすすめ", installed:"導入済み", latest:"新着", cached:"キャッシュあり（整合性未確認）",
      model:"モデル", parameters:"パラメータ数", quant:"量子化", download:"ダウンロード容量", speed:"生成速度", fit:"動作の目安と理由",
      estimated:"低負荷時の目安", measured_local_cpu:"以前の実測（このCPU）", estimateFrom:"（このCPUで以前に測った{model}の実測から推定）", estimateError:"検証の9割で誤差{percent}%以内", speedLow:"低負荷時", speedBusy:"高負荷時（負荷{load}）", speedLoadUnknown:"測定時の負荷は不明", speedAt:"測定日時 {date}", speedNow:"速度は保存済みの実測に基づき、検索した瞬間の速度ではありません。他の処理で混んでいる間は遅くなります。", incompatible:"動作条件を満たさない", likely:"動作条件を満たす見込み", unknownFit:"判定できません",
      insufficient_ram_estimate:"推定必要メモリが空きRAMを上回ります。",
      insufficient_cache_disk:"キャッシュの空き容量が不足しています。",
      ram_unknown:"空きRAMを取得できませんでした。",
      cache_disk_unknown:"キャッシュの空き容量を取得できませんでした。",
      engine_unavailable:"利用できる推論エンジンが見つかりません。",
      not_cached:"モデルがキャッシュにありません。",
      fits_estimate:"推定必要量はRAMとディスクの空き容量内です。",
      offload:"GPU適合の目安", yes:"あり", no:"なし", fitOnly:"動作見込みありのみ", best:"大きいモデル優先", fastest:"速度重視",
      catalogOnly:"ローカルカタログ", all:"キャッシュされた検索結果も含める", discoveryTitle:"キャッシュされたモデル情報", discoveryNote:"未検証の情報です。これらのモデルは実行できません。", uncensored:"無検閲と明示されたモデルのみ", task:"用途", installedOnly:"導入済みのみ", latestOnly:"公開時期（確認済みの情報のみ）", latestUnknown:"公開時期不明", ranking:"選び方", balanced:"バランス", filter:"絞り込み", catalog:"固定版のカタログです。", uncensoredUnknown:"このカタログに無検閲と明示されたモデルはありません。", taskUnknown:"用途別の順位は検証されていません。",
      target:"実行に使うデバイス", targetCpu:"CPU", targetGpu:"GPU（エンジンが検出できない場合はCPU）", targetNone:"利用できません",
      published:"公開日", no_name_match:"この名前に一致するモデルはカタログにありません。", no_uncensored:"無検閲と明示されたモデルはカタログにありません。", not_installed:"該当する導入済みモデルはありません。", nothing_fits:"動作条件を満たすモデルはありません。", device_unavailable:"選択したデバイスは利用できません。",
      taskUnrecognized:"この用途名は未対応のため、結果に反映していません。coding、agent、creative、japanese を指定できます。",
      not_evaluated:"回答の品質: 未評価。",
      largest_fitting:"容量で選択: 動作条件を満たす候補のうち、モデルファイルが最も大きいもの。",
      smallest_fitting:"容量で選択: 動作条件を満たす候補のうち、モデルファイルが最も小さいもの。速度の実測ではありません。",
      default_model:"既定のモデルを選択: 中間サイズのモデルが動作条件を満たすため。",
      measured_speed:"このCPUで保存した速度が最も速いもの。現在の速度ではありません。速度が不明なモデルの方が速い可能性があります。",
      estimated_speed:"このCPUで以前に測った別のモデルから推定した、低負荷時の速度が最も速いもの。現在の速度ではなく、このモデル自体は測っていません。",
      provisional:"動作可否は推定です。高負荷時に測ったモデルは、表示より速い可能性があります。"
    }
  };
  function showNumber(value) { return typeof value === "number" && Number.isFinite(value) && value >= 0; }
  function node(tag, value, attr) {
    var item = document.createElement(tag);
    if (value !== undefined) item.textContent = value;
    Object.keys(attr || {}).forEach(function (key) { item.setAttribute(key, attr[key]); });
    return item;
  }
  function create(host, options) {
    var ui = node("div", undefined, {class:"lm-local"});
    var form = node("form", undefined, {class:"lm-local__form"});
    var name = node("label");
    var input = node("input", undefined, {type:"search", name:"query", maxlength:"128", autocomplete:"off"});
    var submit = node("button", undefined, {type:"submit", class:"primary"});
    var help = node("p", undefined, {class:"muted"});
    var state = node("p", "", {role:"status", "aria-live":"polite"});
    var out = node("div", undefined, {class:"lm-local__out"});
    var controls = {}, report, optionsUsed = {}, phase = "idle";
    function control(key, element) {
      var title = node("span");
      var label = node("label", undefined, {class:"lm-local__filter"});
      label.append(title);
      if (element.type === "checkbox") {
        var toggle = node("span", undefined, {class:"toggle-switch"});
        element.setAttribute("role","switch");
        toggle.append(element, node("span", undefined, {class:"slider", "aria-hidden":"true"}));
        label.append(toggle);
      } else {
        label.append(element);
      }
      controls[key] = {label:label, title:title, input:element};
      return label;
    }
    var scope = node("select", undefined, {name:"scope"});
    ["catalogOnly","fitOnly","all"].forEach(function(key) { scope.append(node("option", undefined, {value:key})); });
    var ranking = node("select", undefined, {name:"ranking"});
    ["balanced","best","fastest"].forEach(function(key) { ranking.append(node("option", undefined, {value:key})); });
    var task = node("input", undefined, {type:"text", maxlength:"64", name:"task"});
    var filters = node("fieldset", undefined, {class:"lm-local__filters"});
    var legend = node("legend");
    filters.append(legend, control("filter",scope), control("ranking",ranking), control("task",task));
    ["installedOnly","latestOnly","uncensored"].forEach(function(key) {
      filters.append(control(key,node("input", undefined, {type:"checkbox", name:key})));
    });
    name.append(node("span"), input);
    var searchRow = node("div", undefined, {class:"lm-local__query"});
    searchRow.append(name, submit);
    form.append(searchRow, filters);
    ui.append(help, form, state, out);
    host.append(ui);

    function w(key) { return (words[options.lang()] || words.en)[key] || words.en[key]; }
    function unknownString(value) { return typeof value === "string" && value.length ? value : w("unknown"); }
    function bytes(value) {
      if (!showNumber(value)) return w("unknown");
      var units = ["B", "KiB", "MiB", "GiB", "TiB"], index = 0;
      while(value >= 1024 && index < units.length - 1) { value /= 1024; index += 1; }
      return value.toFixed(index > 0 && value < 100 ? 1 : 0) + " " + units[index];
    }
    function amount(free, total) { return bytes(free) + " " + w("available") + " / " + bytes(total) + " " + w("total"); }
    function target(device) {
      var text = device.status === "confirmed" ? w("targetCpu") : device.status === "expected" ? w("targetGpu") : w("targetNone");
      return device.reason ? text + " · " + device.reason : text;
    }
    function hardware(h, device) {
      var box = node("div", undefined, {class:"lm-local__device"});
      box.append(node("h3", w("device")));
      var list = node("dl");
      function fact(title,text) { list.append(node("dt",title), node("dd",text)); }
      var cpu = unknownString(h.cpu_model);
      if (showNumber(h.logical_cpus)) cpu += " · " + h.logical_cpus + " " + w("cores");
      fact(w("cpu"), cpu);
      fact(w("ram"), amount(h.ram_available_bytes, h.ram_total_bytes));
      fact(w("disk"), bytes(h.free_cache_disk_bytes));
      var gpus = Array.isArray(h.gpus) ? h.gpus : [];
      if (!gpus.length) fact(w("gpu"), w("noGpu"));
      gpus.forEach(function (gpu, index) {
        var mem = gpu.memory === "shared" ? "shared" : gpu.memory === "dedicated" ? "dedicated" : "memoryUnknown";
        var label = unknownString(gpu.name) + " · " + w(mem);
        // Shared memory is not a second independent pool in addition to RAM.
        if (mem !== "shared" || showNumber(gpu.free) || showNumber(gpu.total)) label += " · " + amount(gpu.free, gpu.total);
        if (gpu.blocked) label += " · " + gpu.blocked;
        fact(w("gpu") + (gpus.length > 1 ? " " + (index + 1) : ""), label);
      });
      if (device) fact(w("target"), target(device));
      box.append(list);
      return box;
    }
    function throughput(model) {
      var basis = model.speed_source;
      var value = basis === "measured_local_cpu" ? model.measured_tokens_per_second : model.estimated_tokens_per_second;
      if (!showNumber(value) || (basis !== "measured_local_cpu" && basis !== "estimated")) return w("unknown");
      var text = value.toFixed(1) + " tokens/s · " + w(basis);
      var on = model.speed_conditions;
      if (on && basis !== "estimated") {
        text += " · " + (on.low_load === true ? w("speedLow") :
          on.low_load === false && showNumber(on.load_average_at_start) ? w("speedBusy").replace("{load}", on.load_average_at_start.toFixed(1)) : w("speedLoadUnknown"));
      }
      var at = on && showNumber(on.measured_at_unix) && on.measured_at_unix <= 8640000000000
        ? " · " + w("speedAt").replace("{date}", new Date(on.measured_at_unix * 1000).toLocaleString(options.lang())) : "";
      if (basis !== "estimated") return text + at;
      if (model.estimate_from) text += " " + w("estimateFrom").replace("{model}", model.estimate_from);
      if (showNumber(model.estimate_error_percent)) text += " " + w("estimateError").replace("{percent}", model.estimate_error_percent);
      return "~" + text + at;
    }
    function fit(model) {
      var code = model.status;
      var label = code === "fits_estimate" ? w("likely") :
        (/^insufficient_/.test(code || "") || code === "engine_unavailable" ? w("incompatible") : w("unknownFit"));
      var reason = w(code) || (typeof model.fit_reason === "string" ? model.fit_reason : "");
      var gpu = model.dedicated_gpu_fit_estimate;
      if (typeof gpu === "boolean") reason += (reason ? " " : "") + w("offload") + ": " + w(gpu ? "yes" : "no");
      var cell = node("td");
      cell.append(node("strong", label));
      if (reason) cell.append(node("div", reason, {class:"muted"}));
      return cell;
    }
    // The same facts as the CLI's "Recommended: …" line, from the same codes.
    function choice(recommendation) {
      var text = recommendation.selected ? [w("recommendation") + ": " + recommendation.selected + "."] : [];
      [recommendation.selected ? recommendation.selected_by : recommendation.no_selection, recommendation.quality].forEach(function (code) {
        if (code && w(code)) text.push(w(code));
      });
      return node("p", text.join(" "));
    }
    function results(value) {
      var recommendation = value.recommendation || {};
      var rows = recommendation.candidates;
      var headings = ["model", "parameters", "quant", "download", "speed", "fit"];
      if (!Array.isArray(rows) || rows.length === 0) return node("p", w(recommendation.no_selection) || w("none"), {class:"muted"});
      var wrap = node("div", undefined, {class:"lm-local__table", tabindex:"0", role:"region", "aria-label":w("fit")});
      var table = node("table"), head = node("thead"), heading = node("tr"), body = node("tbody");
      headings.forEach(function (key) { heading.append(node("th", w(key), {scope:"col"})); });
      head.append(heading);
      rows.forEach(function (model) {
        var row = node("tr"), label = node("th", unknownString(model.model), {scope:"row"});
        var badges = [];
        if (model.model === recommendation.selected || model.recommended === true) badges.push(w("recommendation"));
        if (model.installed === true) badges.push(w("installed"));
        else if (model.cached_hint === true) badges.push(w("cached"));
        if (model.latest === true) badges.push(w("latest"));
        else if (optionsUsed.latest && model.latest == null) badges.push(w("latestUnknown"));
        if (optionsUsed.latest && typeof model.published === "string") badges.push(w("published") + " " + model.published);
        if (badges.length) label.append(node("div", badges.join(" · "), {class:"muted"}));
        var count = typeof model.parameters === "string" ? unknownString(model.parameters) : showNumber(model.parameters) ? Intl.NumberFormat(options.lang(), {notation:"compact", maximumFractionDigits:1}).format(model.parameters) : w("unknown");
        row.append(label, node("td",count), node("td",unknownString(model.quantization)), node("td",bytes(model.model_bytes)),
          node("td",throughput(model)), fit(model));
        body.append(row);
      });
      table.append(head, body);
      wrap.append(table);
      var box = node("div");
      box.append(choice(recommendation), wrap);
      return box;
    }
    function discovery(snapshot) {
      if (!snapshot || !Array.isArray(snapshot.candidates) || !snapshot.candidates.length) return null;
      var panel = node("section", undefined, {class:"lm-local__discovery"});
      panel.append(node("h3", w("discoveryTitle")), node("p", w("discoveryNote"), {class:"muted"}));
      if (showNumber(snapshot.fetched_at_unix) && snapshot.fetched_at_unix <= 8640000000000) {
        var date = new Date(snapshot.fetched_at_unix * 1000).toLocaleString(options.lang());
        panel.append(node("p", "Hugging Face · " + date, {class:"muted"}));
      }
      var entries = node("ul");
      snapshot.candidates.forEach(function (candidate) {
        var line = node("li", unknownString(candidate.id));
        if (typeof candidate.task === "string" && candidate.task) line.append(node("span", " · " + candidate.task));
        line.append(node("span", " · " + w("unknownFit") + " · " + w("speed") + ": " + w("unknown"), {class:"muted"}));
        entries.append(line);
      });
      panel.append(entries);
      return panel;
    }
    function render() {
      name.firstChild.textContent = w("query");
      submit.textContent = w("search");
      submit.disabled = input.disabled = phase === "busy";
      help.textContent = w("hint");
      legend.textContent = w("filter");
      filters.disabled = phase === "busy";
      Object.keys(controls).forEach(function(key) { controls[key].title.textContent = w(key); });
      [scope, ranking].forEach(function(select) {
        Array.from(select.options).forEach(function(option) { option.textContent = w(option.value); });
      });
      state.textContent = phase === "busy" ? w("running") : phase === "error" ? w("error") : "";
      out.replaceChildren();
      if (phase === "ok") {
        var caveats = [w("catalog"), w("provisional")];
        if (((report.recommendation || {}).candidates || []).some(function(c) { return c.speed_source !== undefined && c.speed_source !== "unknown"; })) caveats.unshift(w("speedNow"));
        if (optionsUsed.uncensored) caveats.push(w("uncensoredUnknown"));
        if (optionsUsed.task) caveats.push(w(report.task && report.task.known === false ? "taskUnrecognized" : "taskUnknown"));
        out.append(hardware(report.hardware || {}, (report.recommendation || {}).device), results(report), node("p", caveats.join(" "), {class:"muted"}));
        var cachedDiscovery = discovery(report.discovery);
        if (cachedDiscovery) out.append(cachedDiscovery);
      }
    }
    form.addEventListener("submit", function(event) {
      event.preventDefault();
      if (phase === "busy") return;
      var query = input.value.trim();
      optionsUsed = {fit:scope.value === "fitOnly", all:scope.value === "all", best:ranking.value === "best",
        fastest:ranking.value === "fastest", installed:controls.installedOnly.input.checked,
        latest:controls.latestOnly.input.checked, uncensored:controls.uncensored.input.checked, task:task.value.trim() || null};
      phase = "busy";
      render();
      Promise.resolve().then(function() { return options.search({query:query, filters:optionsUsed}); })
        .then(function(result) {
          if (!result || !result.hardware || !result.recommendation) throw new Error("unavailable");
          report = result; phase = "ok"; render();
        }).catch(function() { phase = "error"; render(); });
    });
    render();
    return {refreshLanguage:render};
  }
  root.MistlLocalModels = {create:create};
})(window);
