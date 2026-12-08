(function (global) {
  "use strict";

  function renderRows(body, values, columns) {
    var document = body.ownerDocument;
    if (!values.length) values = [Array(columns).fill("—")];
    var rows = values.map(function (cells) {
      var row = document.createElement("tr");
      cells.forEach(function (value) {
        var cell = document.createElement("td");
        cell.textContent = value || "—";
        row.appendChild(cell);
      });
      return row;
    });
    body.replaceChildren(...rows);
  }

  function create(options) {
    var root = options.root, t = options.t;
    var status = root.querySelector("[data-agentnet-status]");
    var networks = root.querySelector("[data-agentnet-networks]");
    var cards = root.querySelector("[data-agentnet-cards]");
    var agreements = root.querySelector("[data-agentnet-agreements]");
    var refresh = root.querySelector("[data-agentnet-refresh]");
    var data;
    refresh.addEventListener("click", function () { options.refresh(refresh); });

    function error(message) {
      status.textContent = message || "";
      status.hidden = !message;
    }

    function renderTables() {
      if (!data) return;
      renderRows(networks, (data.networks || []).map(function (network) {
        var state = network.active ? "active" : network.joined ? "joined" : "offline";
        return [network.name, network.net, t("agentnet." + state), String(network.peers)];
      }), 4);
      renderRows(cards, (data.cards || []).map(function (card) {
        return [card.name, card.did, card.net,
          card.caps.map(function (cap) { return cap.id; }).join(", "), card.topics.join(", ")];
      }), 5);
      renderRows(agreements, (data.agreements || []).map(function (record) {
        var outcome = record.outcome;
        var state = t("agentnet." + (outcome ? outcome.kind : "accepted"));
        if (outcome && outcome.code) state += " (" + outcome.code + ")";
        return [record.task, record.net, t("agentnet." + record.role),
          state, new Date(record.recorded_ms).toLocaleString(root.ownerDocument.documentElement.lang)];
      }), 5);
    }

    return {
      error: error,
      refreshLanguage: renderTables,
      render: function (overview) {
        data = overview;
        error(data.journal_error || data.private_state_error);
        renderTables();
      }
    };
  }

  global.MistlAgentNet = { create: create };
}(window));
