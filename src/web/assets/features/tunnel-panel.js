/* Lists and controls for the Tunnel dashboard. All snapshot text is literal. */
(function (root) {
  'use strict';
  const icons = {
    join: 'M10 17l5-5-5-5M3 12h12m0-9h4a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2h-4',
    plus: 'M12 5v14M5 12h14',
    link: 'M10 13a4 4 0 0 0 6 .5l4-4a4 4 0 0 0-6-6l-2 2m2 5a4 4 0 0 0-6-.5l-4 4a4 4 0 0 0 6 6l2-2',
    shield: 'M12 22s9-4 9-11V5l-9-3-9 3v6c0 7 9 11 9 11zm0-15v5m0 4h.01',
    check: 'm5 12 4 4L19 6',
    connected: 'M22 12a10 10 0 1 1-20 0 10 10 0 0 1 20 0ZM8 12l3 3 5-6',
    close: 'm6 6 12 12M18 6 6 18',
    down: 'M12 3v13m-5-5 5 5 5-5M5 21h14',
    up: 'M12 16V3m-5 5 5-5 5 5M5 21h14',
    ssh: 'M4 4h16a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2Zm2 5 3 3-3 3m6 0h5',
    web: 'M22 12a10 10 0 1 1-20 0 10 10 0 0 1 20 0ZM2 12h20m-10-10c5 5 5 15 0 20-5-5-5-15 0-20Z',
    db: 'M21 5c0 4-18 4-18 0s18-4 18 0ZM3 5v14c0 4 18 4 18 0V5M3 12c0 4 18 4 18 0',
    port: 'M6 3v6m12-6v6M4 9h16v3a8 8 0 0 1-16 0V9Zm8 11v2',
    activity: 'M2 12h4l3-7 5 14 3-7h5',
    clock: 'M22 12a10 10 0 1 1-20 0 10 10 0 0 1 20 0Zm-10-5v6l3 2',
    idle: 'M22 12a10 10 0 1 1-20 0 10 10 0 0 1 20 0Zm-7 0a3 3 0 1 1-6 0 3 3 0 0 1 6 0Z',
    broadcast: 'M14 12a2 2 0 1 1-4 0 2 2 0 0 1 4 0ZM7 7a7 7 0 0 0 0 10m10-10a7 7 0 0 1 0 10M4 4a11 11 0 0 0 0 16M20 4a11 11 0 0 1 0 16',
    fit: 'M9 3H3v6m12-6h6v6M3 15v6h6m12-6v6h-6M9 12h6m-3-3v6',
    maximize: 'M7 3H3v4m14-4h4v4M3 17v4h4m14-4v4h-4',
    restore: 'M3 8h5V3m8 0v5h5M8 21v-5H3m18 0h-5v5',
    more: 'M5 12h.01M12 12h.01M19 12h.01'
  };
  function icon(name) {
    const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('class', 'tn-icon');
    const path = document.createElementNS(svg.namespaceURI, 'path');
    path.setAttribute('d', icons[name]);
    svg.append(path);
    return svg;
  }
  function node(tag, className, text) {
    const element = document.createElement(tag);
    if (className) element.className = className;
    if (text != null) element.textContent = text;
    return element;
  }
  function button(text, className, action) {
    const element = node('button', className, text);
    element.type = 'button';
    element.addEventListener('click', action);
    return element;
  }
  const roomColors = new Map();
  function normalize(data) {
    data ||= {};
    const rooms = data.rooms || (data.room ? [{
      room: data.room, primary: true, running: !!data.running, graph: data.graph,
      self_id: data.self_id, peers: data.peers, join_error: data.join_error,
      join_state: data.join_state || 'joined'
    }] : []);
    for (const {room} of rooms) {
      if (!roomColors.has(room)) roomColors.set(room, roomColors.size);
    }
    const result = {...data, rooms};
    for (const key of ['forwards', 'pending_auth', 'pending_forwards', 'pending_outgoing']) {
      result[key] = (data[key] || []).map(item => item.room ? item : {...item, room: data.room});
    }
    return result;
  }
  function colorRoom(element, room) {
    const index = roomColors.get(room) ?? 0;
    element.setAttribute('data-room-color', index);
    // A session can visit more rooms than it can hold at once. Keep earlier
    // assignments and generate additional shades after the initial palette.
    if (index >= 8) {
      const hue = Math.round((index * 137.508) % 360);
      const saturation = 48 + (index % 3) * 9;
      const lightness = 32 + (index % 3) * 3;
      element.style.setProperty('--room-solid', `hsl(${hue} ${saturation}% ${lightness}%)`);
      element.style.setProperty('--room-ink', `hsl(${hue} ${saturation}% 30%)`);
      element.style.setProperty('--room-dark', `hsl(${hue} ${saturation + 10}% 76%)`);
    }
    return element;
  }
  function roomChip(room) {
    return colorRoom(node('span', 'tn-room-chip', room), room);
  }
  function portNumber(addr) {
    return /(?:^|:)(\d{1,5})$/.exec(addr || '')?.[1] || '';
  }
  function service(addr, t) {
    const port = Number(portNumber(addr));
    if (port === 22) return ['ssh', 'SSH'];
    if ([80, 443, 3000, 4200, 5000, 5173, 8000, 8008, 8080, 8123, 8443, 8888].includes(port)) return ['web', t('tunnel.ui.web')];
    const db = {5432: 'PostgreSQL', 3306: 'MySQL', 6379: 'Redis'}[port];
    if (db) return ['db', db];
    return ['port', {3389: 'RDP', 5900: 'VNC'}[port] || t('tunnel.ui.port')];
  }
  function proposalTime(timestamp) {
    const language = document.documentElement.lang;
    const minutes = Math.floor((Date.now() - timestamp) / 60000);
    if (minutes < 0 || minutes >= 60) return new Date(timestamp).toLocaleString(language);
    const format = new Intl.RelativeTimeFormat(language, {numeric: 'auto'});
    return minutes ? format.format(-minutes, 'minute') : format.format(0, 'second');
  }
  function connectDestination(forward, graph) {
    const target = forward.target || '';
    const at = target.lastIndexOf('@');
    const peer = at < 0 ? forward.approval_peer_id : target.slice(at + 1);
    const published = graph?.nodes?.find(n => n.id === peer)?.node?.forwards
      ?.find(f => f.direction === 'serve' && f.target === target);
    // Opaque service keys are not addresses. Resolve them only from the peer's advertised service.
    const base = at < 0 ? target : target.slice(0, at);
    const address = base.replace(/^(?:tcp|udp):(?:\/\/)?/i, '');
    const legacyAddress = /^(?:(?:\[[^\]]+\]|[^:]*):)?\d{1,5}$/.test(address) ? address : '';
    return {peer, address: published?.addr || legacyAddress || ''};
  }

  function controls(panel, t) {
    let openMenu;
    function closeMenu(restore) {
      if (!openMenu) return;
      const {trigger, popup} = openMenu;
      openMenu = null;
      popup.hidden = true;
      trigger.setAttribute('aria-expanded', 'false');
      if (restore) trigger.focus();
    }
    document.addEventListener('pointerdown', event => {
      if (openMenu && !openMenu.wrapper.contains(event.target)) closeMenu(false);
    });
    document.addEventListener('focusin', event => {
      if (openMenu && !openMenu.wrapper.contains(event.target)) closeMenu(false);
    });
    function menu(wrapper, trigger, popup, items) {
      trigger.setAttribute('aria-haspopup', 'menu');
      trigger.setAttribute('aria-expanded', 'false');
      popup.setAttribute('role', 'menu');
      popup.hidden = true;
      items.forEach(item => {
        item.setAttribute('role', 'menuitem');
        item.tabIndex = -1;
        item.addEventListener('click', () => {
          // Restore focus before the action can move it elsewhere.
          closeMenu(popup.contains(document.activeElement));
        }, true);
        popup.append(item);
      });
      function show(last) {
        closeMenu(false);
        openMenu = {wrapper, trigger, popup};
        popup.hidden = false;
        trigger.setAttribute('aria-expanded', 'true');
        const enabled = items.filter(item => !item.disabled);
        enabled[last ? enabled.length - 1 : 0]?.focus();
      }
      trigger.addEventListener('click', () => popup.hidden ? show(false) : closeMenu(true));
      wrapper.addEventListener('keydown', event => {
        const key = event.key;
        if (popup.hidden && event.target === trigger && ['ArrowDown', 'ArrowUp'].includes(key)) {
          event.preventDefault();
          show(key === 'ArrowUp');
          return;
        }
        if (popup.hidden) return;
        if (key === 'Escape') {
          event.preventDefault();
          closeMenu(true);
        } else if (['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(key)) {
          event.preventDefault();
          const enabled = items.filter(item => !item.disabled);
          const i = enabled.indexOf(document.activeElement);
          const next = key === 'Home' ? 0 : key === 'End' ? enabled.length - 1
            : (i + (key === 'ArrowDown' ? 1 : -1) + enabled.length) % enabled.length;
          enabled[next]?.focus();
        }
      });
      return () => { if (openMenu?.popup === popup) closeMenu(false); };
    }
    const tabs = [...panel.querySelectorAll('#tunnel-history [role=tab]')];
    function selectTab(tab) {
      tabs.forEach(item => {
        const active = item === tab;
        item.tabIndex = active ? 0 : -1;
        item.setAttribute('aria-selected', String(active));
        document.getElementById(item.getAttribute('aria-controls')).hidden = !active;
      });
    }
    tabs.forEach((tab, i) => {
      tab.addEventListener('click', () => selectTab(tab));
      tab.addEventListener('keydown', event => {
        const index = {ArrowLeft: (i + tabs.length - 1) % tabs.length, ArrowRight: (i + 1) % tabs.length, Home: 0, End: tabs.length - 1}[event.key];
        if (index === undefined) return;
        event.preventDefault();
        selectTab(tabs[index]);
        tabs[index].focus();
      });
    });
    panel.querySelectorAll('[data-tn-icon]').forEach(element => element.prepend(icon(element.dataset.tnIcon)));
    return {menu, more: () => {
      const trigger = button('', 'tn-more', () => {});
      trigger.setAttribute('aria-label', t('tunnel.ui.actions'));
      trigger.append(icon('more'));
      return trigger;
    }};
  }

  function roomCards({tile, t, menus, select, join, leave, invite, copy}) {
    const grid = tile.parentElement, cards = new Map();
    function makeCard(room, recent) {
      const card = colorRoom(node('div', 'tn-room-card ' + (recent ? 'tn-recent-room' : 'tn-current-room')), room);
      card.dataset.room = room;
      const heading = node('div', 'tn-room-heading');
      const name = node('strong', 'tn-room-chip', room);
      const state = node('span', 'tn-room-state');
      const counts = node('div', 'tn-room-counts');
      const actions = node('div', 'tn-room-actions');
      const model = {card, state, counts, recent};
      heading.append(name, state);
      card.append(heading, counts, actions);
      if (recent) {
        model.join = button('', '', event => join(event.currentTarget, room));
        actions.append(model.join);
      } else {
        const filter = button('', 'tn-room-select', () => select(room));
        filter.setAttribute('aria-pressed', 'false');
        card.prepend(filter);
        model.filter = filter;
        const targets = node('select', 'tn-invite-target');
        const inviteButton = button('', 'tn-invite', () => invite(inviteButton, room, targets.value));
        const wrapper = node('div', 'tn-room-menu'), trigger = menus.more(), popup = node('div', 'tn-popup');
        const copyRoom = button('', '', () => copy(room));
        const copyNode = button('', '', () => copy(model.entry.self_id || ''));
        const leaveRoom = button('', 'danger', () => leave(leaveRoom, model.entry));
        model.close = menus.menu(wrapper, trigger, popup, [copyRoom, copyNode, leaveRoom]);
        wrapper.append(trigger, popup);
        actions.append(targets, inviteButton, wrapper);
        Object.assign(model, {targets, inviteButton, trigger, copyNode, labels: [
          [copyRoom, 'tunnel.ui.copyRoom'], [copyNode, 'tunnel.ui.copyNode'], [leaveRoom, 'tunnel.room.leave']
        ]});
      }
      return model;
    }
    return function render(data, recentRooms, selected) {
      const ids = new Set(data.rooms.map(entry => entry.room));
      const entries = [
        ...data.rooms.map(entry => [entry, false]),
        ...recentRooms.filter(entry => !ids.has(entry.room)).slice(0, 2).map(entry => [entry, true])
      ];
      const keys = entries.map(([entry, recent]) => JSON.stringify([entry.room, recent]));
      const wanted = new Set(keys);
      for (const [key, model] of cards) {
        if (wanted.has(key)) continue;
        model.close?.();
        model.card.remove();
        cards.delete(key);
      }
      entries.forEach(([entry, recent], index) => {
        const key = keys[index], room = entry.room;
        if (!cards.has(key)) cards.set(key, makeCard(room, recent));
        const model = cards.get(key);
        model.entry = entry;
        const running = data.running && entry.running;
        model.card.classList.toggle('tn-running-room', !!running);
        model.card.classList.toggle('tn-selected-room', selected === room);
        if (!recent) colorRoom(model.card, room);
        const error = !!entry.error || (running && ['error', 'failed'].includes(entry.join_state));
        const connected = running && entry.join_state === 'joined';
        const stateKey = recent ? 'tunnel.ui.disconnected' : error ? 'tunnel.ui.roomError' : connected
          ? 'tunnel.ui.connected' : running ? (entry.join_error ? 'tunnel.ui.reconnecting' : 'roomJoin.waiting') : 'tunnel.state.stopped';
        const stateText = t(stateKey);
        if (model.state.dataset.state !== stateKey || model.state.textContent !== stateText) {
          model.state.dataset.state = stateKey;
          model.state.dataset.tone = error ? 'error' : connected ? 'green' : running ? 'warm' : '';
          model.state.replaceChildren(...(recent ? [] : [icon(error ? 'shield' : connected ? 'connected' : running ? 'clock' : 'idle')]), stateText);
        }
        model.state.title = entry.error || (running ? entry.join_error || '' : '');
        if (recent) {
          model.counts.textContent = t('tunnel.ui.recent');
          model.join.textContent = t('tunnel.room.joinAction');
        } else {
          model.filter.setAttribute('aria-label', t('tunnel.room.filter', {room}));
          model.filter.setAttribute('aria-pressed', String(selected === room));
          model.filter.hidden = !running;
          const forwards = data.forwards.filter(f => f.room === room);
          const peers = new Set(entry.peers || []);
          const pending = [...data.pending_auth, ...data.pending_forwards].filter(f => f.room === room).length;
          const labels = [
            t('tunnel.peerCount', {count: peers.size}),
            t('tunnel.ui.forwardCount', {count: forwards.length}),
            pending ? t('tunnel.ui.pendingCount', {count: pending}) : ''
          ].filter(Boolean);
          const signature = JSON.stringify(labels);
          if (signature !== model.countSignature) {
            model.countSignature = signature;
            model.counts.replaceChildren(...labels.map((label, i) => {
              const span = node('span', '', label);
              if (i === 2) span.dataset.tone = 'warm';
              return span;
            }));
          }
          model.counts.hidden = !data.running;
          model.inviteButton.hidden = !running;
          model.copyNode.disabled = !entry.self_id;
          model.trigger.setAttribute('aria-label', t('tunnel.ui.actions'));
          model.targets.setAttribute('aria-label', t('tunnel.invite.target'));
          if (model.lang !== document.documentElement.lang) {
            model.lang = document.documentElement.lang;
            model.inviteButton.replaceChildren(icon('link'), t('tunnel.ui.invite'));
            model.labels.forEach(([element, label]) => { element.textContent = t(label); });
          }
          const targets = [...new Set(forwards.filter(f => f.direction === 'serve')
            .map(f => String(f.target || '').split('@')[0]).filter(target => /^(tcp|udp):\d+$/.test(target)))];
          model.targets.hidden = !running || targets.length < 2;
          if (JSON.stringify(targets) !== model.targetSignature) {
            model.targetSignature = JSON.stringify(targets);
            const selected = model.targets.value;
            model.targets.replaceChildren(...targets.map(target => node('option', '', target)));
            if (targets.includes(selected)) model.targets.value = selected;
          }
        }
        if (grid.children[index] !== model.card) grid.insertBefore(model.card, grid.children[index] || tile);
      });
    };
  }

  function forwards(options) {
    const {host, t, graph, menus, copy, add, peerLabel, select} = options;
    const filterGroup = host.querySelector('.tn-filters'), filters = new Map();
    const sections = ['connect', 'serve'].map(dir => ({
      dir, section: host.querySelector('[data-forward-section="' + dir + '"]'), rows: new Map()
    }));
    const empty = host.querySelector('.tn-forward-empty');
    empty.querySelector('button').addEventListener('click', add);

    function makeRow(pending, serving, members) {
      const row = node('div', 'tn-forward-row');
      const tile = node('span', 'tn-service-tile');
      const text = node('div', 'tn-forward-text');
      const main = node('div', 'tn-forward-main');
      const meta = node('div', 'tn-forward-meta');
      const status = node('div', 'tn-forward-status');
      const details = node('span');
      const actions = node('div', 'tn-forward-actions');
      const model = {row, tile, main, meta, status, details};
      text.append(main, meta);
      row.append(tile, text, status, actions);
      if (pending) {
        const cancel = button('', 'tn-cancel', event => {
          const trigger = event.currentTarget;
          trigger.disabled = true;
          Promise.resolve(graph.cancelProposal(model.forward.req_id, model.forward.room)).finally(() => { trigger.disabled = false; });
        });
        actions.append(cancel);
        model.cancel = cancel;
      } else {
        const trigger = menus.more();
        const popup = node('div', 'tn-popup');
        const copyAddress = button('', '', () => copy(model.copyAddress));
        const removals = members.map((f, index) => {
          const remove = button('', 'danger', () => graph.removeLocalForward(model.members[index]));
          remove.dataset.room = f.room || '';
          return remove;
        });
        model.close = menus.menu(actions, trigger, popup, [copyAddress, ...removals]);
        model.trigger = trigger;
        model.labels = [[copyAddress, 'tunnel.ui.copyAddress'], ...removals.map(remove => [
          remove, serving && members.length > 1 ? 'tunnel.ui.removeInRoom' : 'tunnel.ui.removeForward'
        ])];
        actions.append(trigger, popup);
      }
      return model;
    }
    function updateRow(row, roomGraph, members, pending) {
      const forward = members[0];
      row.forward = forward;
      row.members = members;
      const serving = forward.direction === 'serve';
      const destination = pending ? {peer: forward.peer_id, address: forward.remote_addr}
        : serving ? {} : connectDestination(forward, roomGraph);
      const raw = pending ? forward.local_addr || String(forward.listen_port || '') : forward.addr;
      const endpoint = !serving && /^(?::)?\d+$/.test(raw || '') ? 'localhost:' + portNumber(raw) : raw;
      const local = serving ? raw : (endpoint || '').replace(/^(?:127(?:\.\d+){3}|\[::1\]):/, 'localhost:');
      const target = serving ? raw : destination.address;
      row.copyAddress = endpoint || '';
      const age = pending && Number(forward.sent_at_ms) > 0
        ? t('tunnel.ui.proposed', {time: proposalTime(forward.sent_at_ms)}) : '';
      const [kind, name] = service(target, t);
      const ssh = !serving && kind === 'ssh' && local.startsWith('localhost:') && forward.proto === 'tcp'
        ? 'ssh -p ' + portNumber(local) + ' localhost' : '';
      const peer = destination.peer && peerLabel(destination.peer);
      const rooms = [...new Set(members.map(f => f.room).filter(Boolean))];
      const labels = {address: local || '–', peer, target: destination.address || (!serving ? forward.target : ''),
        rooms, colors: rooms.map(room => roomColors.get(room)), kind, name, proto: String(forward.proto || '').toUpperCase(), age, ssh};
      const signature = JSON.stringify(labels);
      if (signature !== row.signature) {
        row.signature = signature;
        row.tile.dataset.service = kind;
        row.tile.replaceChildren(icon(serving ? 'broadcast' : kind));
        row.tile.classList.toggle('tn-service-serve', serving);
        row.main.replaceChildren(node('code', '', labels.address), node('span', 'tn-arrow', '→'));
        if (serving) row.main.append(...rooms.map(roomChip));
        if (peer) row.main.append(node('strong', '', peer));
        if (labels.target) row.main.append(node('code', 'tn-address', labels.target));
        row.meta.replaceChildren();
        if (forward.room && !serving) row.meta.append(roomChip(forward.room), document.createTextNode(' · '));
        row.meta.append([name, labels.proto, age].filter(Boolean).join(' · '));
        if (ssh) row.meta.append(' · ', node('code', '', ssh));
      }
      const count = members.reduce((sum, f) => sum + (Number(f.active_conns) || 0), 0);
      const error = members.find(f => f.state === 'error');
      const [key, glyph, tone] = error ? ['error', 'shield', 'error']
        : pending || forward.awaiting_approval ? ['waiting', 'clock', 'warm']
        : forward.denied_at_ms ? ['denied', 'close', 'error']
        : members.every(f => f.state === 'stopped') ? ['stopped', 'idle', '']
        : serving ? ['published', 'broadcast', 'green'] : count ? ['active', 'activity', 'green'] : ['idle', 'idle', 'green'];
      const label = t('tunnel.ui.status.' + key, {count, error: error?.error || ''});
      if (row.status.dataset.state !== key || row.details.textContent !== label) {
        row.status.dataset.state = key;
        row.status.dataset.tone = tone;
        row.details.textContent = label;
        row.status.replaceChildren(icon(glyph), row.details);
      }
      const lang = document.documentElement.lang;
      if (lang !== row.lang) {
        row.lang = lang;
        if (row.trigger) row.trigger.setAttribute('aria-label', t('tunnel.ui.actions'));
        if (row.cancel) row.cancel.replaceChildren(icon('close'), document.createTextNode(t('tunnel.ui.cancel')));
        row.labels?.forEach(([element, key]) => { element.textContent = t(key, {room: element.dataset.room}); });
      }
    }
    function render(data, selected) {
      const active = data.running ? data.forwards : [];
      const outgoing = data.running ? data.pending_outgoing : [];
      const roomGraphs = new Map(data.rooms.map(room => [room.room, room.graph]));
      const roomOrder = new Map(data.rooms.map((entry, index) => [entry.room, index]));
      const counts = new Map([['', 0], ...data.rooms.filter(room => room.running).map(room => [room.room, 0])]);
      const serveGroups = new Map();
      for (const f of active.filter(f => f.direction === 'serve')) {
        const key = JSON.stringify([f.proto, f.addr]);
        if (!serveGroups.has(key)) serveGroups.set(key, []);
        serveGroups.get(key).push(f);
      }
      for (const {dir, section, rows} of sections) {
        const list = section.querySelector('.tn-forward-rows');
        const entries = dir === 'serve'
          ? [...serveGroups.values()].map(group => [group, false])
          : [...active.filter(f => f.direction === 'connect').map(f => [[f], false]), ...outgoing.map(f => [[f], true])];
        const keys = new Set();
        let shown = 0;
        entries.forEach(([group, pending], index) => {
          const members = [...group].sort((a, b) => (roomOrder.get(a.room) ?? 0) - (roomOrder.get(b.room) ?? 0) || (a.key || a.target || '').localeCompare(b.key || b.target || ''));
          const key = JSON.stringify([dir, pending, members.map(f => [f.room, pending ? f.req_id : f.key || f.target, f.addr, f.proto])]);
          keys.add(key);
          if (!rows.has(key)) rows.set(key, makeRow(pending, dir === 'serve', members));
          const row = rows.get(key);
          updateRow(row, roomGraphs.get(members[0].room), members, pending);
          const rooms = new Set(members.map(f => f.room));
          row.row.hidden = !!selected && !rooms.has(selected);
          if (!row.row.hidden) shown++;
          counts.set('', counts.get('') + 1);
          rooms.forEach(room => { if (room && counts.has(room)) counts.set(room, counts.get(room) + 1); });
          if (list.children[index] !== row.row) list.insertBefore(row.row, list.children[index] || null);
        });
        for (const [key, row] of rows) {
          if (keys.has(key)) continue;
          row.close?.();
          row.row.remove();
          rows.delete(key);
        }
        section.hidden = !shown;
      }
      let index = 0;
      for (const [room, count] of counts) {
        if (!filters.has(room)) {
          const chip = button('', '', () => select(room));
          if (room) chip.dataset.roomFilter = room;
          else chip.dataset.direction = 'all';
          filters.set(room, chip);
        }
        const chip = filters.get(room);
        chip.setAttribute('aria-pressed', String(room === selected));
        const label = (room || t('tunnel.ui.filter.all')) + ' ' + count;
        if (chip.textContent !== label) chip.textContent = label;
        if (filterGroup.children[index] !== chip) filterGroup.insertBefore(chip, filterGroup.children[index] || null);
        index++;
      }
      for (const [room, chip] of filters) {
        if (counts.has(room)) continue;
        chip.remove();
        filters.delete(room);
      }
      empty.hidden = Boolean(counts.get(selected));
      return counts.get('');
    }
    return {render};
  }

  root.MistlTunnelPanel = {icon, roomChip, colorRoom, roomColor: room => roomColors.get(room) ?? 0, normalize, roomCards, service, portNumber, connectDestination, controls, forwards};
})(window);
