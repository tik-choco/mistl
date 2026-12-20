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
  function roomChip(room) {
    return node('span', 'tn-room-chip', room);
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
        items[last ? items.length - 1 : 0].focus();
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
          const i = items.indexOf(document.activeElement);
          const next = key === 'Home' ? 0 : key === 'End' ? items.length - 1
            : (i + (key === 'ArrowDown' ? 1 : -1) + items.length) % items.length;
          items[next].focus();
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

  function forwards(options) {
    const {host, t, graph, menus, copy, add, peerLabel} = options;
    const filters = [...host.querySelectorAll('[data-direction]')];
    const sections = ['connect', 'serve'].map(dir => ({
      dir, section: host.querySelector('[data-forward-section="' + dir + '"]'), rows: new Map()
    }));
    const empty = host.querySelector('.tn-forward-empty');
    let direction = 'all', counts = {connect: 0, serve: 0};
    function filter() {
      const total = counts.connect + counts.serve;
      for (const chip of filters) {
        const dir = chip.dataset.direction;
        chip.setAttribute('aria-pressed', String(dir === direction));
        chip.textContent = t('tunnel.ui.filter.' + dir) + ' ' + (dir === 'all' ? total : counts[dir]);
      }
      sections.forEach(({dir, section}) => { section.hidden = !counts[dir] || (direction !== 'all' && direction !== dir); });
      empty.hidden = Boolean(direction === 'all' ? total : counts[direction]);
    }
    filters.forEach(chip => chip.addEventListener('click', () => { direction = chip.dataset.direction; filter(); }));
    empty.querySelector('button').addEventListener('click', add);

    function makeRow(pending) {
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
          Promise.resolve(graph.cancelProposal(model.forward.req_id)).finally(() => { trigger.disabled = false; });
        });
        actions.append(cancel);
        model.cancel = cancel;
      } else {
        const trigger = menus.more();
        const popup = node('div', 'tn-popup');
        const copyAddress = button('', '', () => copy(model.copyAddress));
        const remove = button('', 'danger', () => graph.removeLocalForward(model.forward));
        model.close = menus.menu(actions, trigger, popup, [copyAddress, remove]);
        model.trigger = trigger;
        model.labels = [[copyAddress, 'copyAddress'], [remove, 'removeForward']];
        actions.append(trigger, popup);
      }
      return model;
    }
    function updateRow(row, data, forward, pending) {
      row.forward = forward;
      const serving = forward.direction === 'serve';
      const destination = pending ? {peer: forward.peer_id, address: forward.remote_addr}
        : serving ? {} : connectDestination(forward, data.graph);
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
      const labels = {address: local || '–', peer, target: destination.address || (!serving ? forward.target : ''),
        room: data.room, kind, name, proto: String(forward.proto || '').toUpperCase(), age, ssh};
      const signature = JSON.stringify(labels);
      if (signature !== row.signature) {
        row.signature = signature;
        row.tile.dataset.service = kind;
        row.tile.replaceChildren(icon(kind));
        row.main.replaceChildren(node('code', '', labels.address));
        row.main.append(node('span', 'tn-arrow', '→'));
        if (serving && data.room) row.main.append(roomChip(data.room));
        if (peer) row.main.append(node('strong', '', peer));
        if (labels.target) row.main.append(node('code', 'tn-address', labels.target));
        row.meta.replaceChildren();
        if (data.room && !serving) row.meta.append(roomChip(data.room), document.createTextNode(' · '));
        row.meta.append([name, labels.proto, age].filter(Boolean).join(' · '));
        if (ssh) row.meta.append(' · ', node('code', '', ssh));
      }
      const count = Number(forward.active_conns) || 0;
      const [key, glyph, tone] = forward.state === 'error' ? ['error', 'shield', 'error']
        : pending || forward.awaiting_approval ? ['waiting', 'clock', 'warm']
        : forward.denied_at_ms ? ['denied', 'close', 'error']
        : forward.state === 'stopped' ? ['stopped', 'idle', '']
        : serving ? ['published', 'broadcast', 'green'] : count ? ['active', 'activity', 'green'] : ['idle', 'idle', 'green'];
      const label = t('tunnel.ui.status.' + key, {count, error: forward.error || ''});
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
        row.labels?.forEach(([element, key]) => { element.textContent = t('tunnel.ui.' + key); });
      }
    }
    function render(data) {
      const active = data?.running ? data.forwards || [] : [];
      const outgoing = data?.running ? data.pending_outgoing || [] : [];
      for (const {dir, section, rows} of sections) {
        const list = section.querySelector('.tn-forward-rows');
        const entries = active.filter(f => f.direction === dir).map(f => [JSON.stringify([data.room, f.key || f.target]), f, false]);
        if (dir === 'connect') outgoing.forEach(f => entries.push([JSON.stringify([data.room, 'pending', f.req_id]), f, true]));
        const keys = new Set(entries.map(([key]) => key));
        for (const [key, row] of rows) {
          if (!keys.has(key)) {
            row.close?.();
            row.row.remove();
            rows.delete(key);
          }
        }
        entries.forEach(([key, forward, pending], index) => {
          if (!rows.has(key)) rows.set(key, makeRow(pending));
          const row = rows.get(key);
          updateRow(row, data, forward, pending);
          const current = list.children[index];
          if (current !== row.row) list.insertBefore(row.row, current || null);
        });
        counts[dir] = entries.length;
      }
      filter();
      return counts.connect + counts.serve;
    }
    return {render};
  }

  root.MistlTunnelPanel = {icon, roomChip, service, portNumber, connectDestination, controls, forwards};
})(window);
