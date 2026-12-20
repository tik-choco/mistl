(function (root) {
  'use strict';
  const words = {
    ja: {
      self:'このノード', fit:'全体表示', maximize:'最大化', restore:'元に戻す', legacy:'グラフ未対応・状態待ち',
      broadcast:'Broadcast', broadcastHelp:'ON: ルーム全体から接続を受付。OFF: 線で結んだ相手だけ。各転送の承認は別途必要です。TCP のデータ複製ではありません。',
      lock:'編集ロック', lockHelp:'他ノードによる線・転送設定の変更を止めます。既存の通信は続きます。所有者は編集できます。',
      locked:'ロック中', settings:'ノードの設定',
      add:'＋ ポート転送', addTitle:'ポート転送を追加', empty:'ポート転送はまだありません', remove:'削除', permissions:'接続・編集権限', connect:'リンク', choose:'接続先を選択（Esc で取消）',
      save:'追加', direct:'直接接続', room:'ルーム公開', pending:'片側のみ設定済み', disconnect:'線を削除',
      permissionHelp:'このノードに対する操作を、相手ごとに許可します。通信自体には従来の転送承認も適用されます。',
      links:'このノードにつながる線を変更', addGrant:'ポート転送を追加（ローカルサービス公開を含む）', removeGrant:'ポート転送を削除',
      peerId:'相手の Node ID', grant:'権限を設定', close:'閉じる',
      unavailable:'相手の状態を取得できていません。相手も対応版で接続してください。', denied:'編集権限がありません。相手側の「接続・編集権限」で許可してください。',
      applied:'設定を反映しました', failed:'変更できませんでした', partial:'片側の変更後に失敗しました。表示を確認して再試行してください。',
      broadcastDisconnect:'Broadcast が ON のノードがあります。線を削除してもルーム公開による通信は続きます。限定するには各ノードで Broadcast を OFF にしてください。',
      legacyForward:'旧形式の転送（このグラフからは削除できません）', waiting:'相手の確認を待っています…',
      error:'エラー', conns:'接続', removeConfirm:'「{target}」への転送を削除しますか？',
      back:'戻る', next:'次へ', step:'{n} / {total}',
      askType:'何をしますか？',
      typePropose:'相手側のポートを使う', typeProposeHelp:'相手側の 127.0.0.1:22 などを、このノードのポートとして使えるようにします。相手の承認が必要です。',
      typeConnect:'相手が公開したサービスに接続', typeConnectHelp:'相手がすでに公開しているサービスを、このノードのポートで受けます。',
      typeServe:'このノードのサービスを公開', typeServeHelp:'このノードで動いているサービスを、ルームの相手が使えるようにします。',
      askPeer:'どのノードへ転送しますか？', noPeers:'ルームに相手のノードがいません。',
      askRemote:'相手側のどのアドレスへ転送しますか？', remoteHint:'相手のノードから見たアドレスです（例: SSH なら 127.0.0.1:22）。ポート番号だけ（22 や :22）なら 127.0.0.1 として扱います。',
      askLocal:'このノードのどのアドレスで受けますか？', localHint:'ここに接続すると、通信が相手側へ転送されます。ポート番号だけでも入力できます。',
      askService:'どのサービスに接続しますか？', noService:'公開されているサービスがありません。先に相手のノードでサービスを公開してください。',
      askServe:'公開するサービスのアドレスは？', serveHint:'このノードで待ち受けているサービスです（例: Web サーバーなら 127.0.0.1:8080 または :8080）。',
      askConfirm:'この内容で追加しますか？', published:'ルームに公開', sendProposal:'提案を送る',
      proposeNote:'相手が承認すると転送が始まります。', proposeSent:'相手に提案しました。相手が受け入れると転送が始まります。',
      badAddr:'「ホスト:ポート」かポート番号を入力してください（例: 127.0.0.1:8080、:8080）。', proto:'プロトコル',
      portBusy:'このアドレスは他のプログラムが使用中です。別のポートを指定してください。', portUnusable:'このアドレスでは待ち受けできません', useSuggestion:'{addr} を使う',
      waitAccept:'{peer} の承認待ち', waitApprove:'{peer} の接続承認待ち', deniedBy:'{peer} が接続を拒否しました',
      cancel:'提案を取り消す', cancelled:'提案を取り消しました。', proposalWire:'承認待ち', toPeer:'→ {peer}（{addr}）',
      nDenied:'{peer} が提案を断りました（{target}）。', nTimeout:'{peer} から応答がなく、提案がタイムアウトしました（{target}）。',
      nPeerLeft:'{peer} が応答する前に退出しました（{target}）。', nFailed:'提案が失敗しました（{target}）: {detail}',
      nAccepted:'{peer} が承認しました。{local} への接続が {target} へ転送されます。', nAddFailed:'{peer} は承認しましたが、このノードでポートを開けませんでした: {detail}',
      useTitle:'このノードからつなぐ', useService:'{proto} {addr} に接続', useServiceHelp:'相手が公開しているサービスです。',
      usePort:'相手のポートを指定してつなぐ', usePortHelp:'例: 相手の SSH (127.0.0.1:22) をこのノードのポートで使う。相手の承認が必要です。',
      ourForwards:'このノードとの転送', peerForwards:'相手ノード上の転送', addRemote:'＋ 相手ノードに転送を追加', toNode:'→ {peer}',
    },
    en: {
      self:'This node', fit:'Fit', maximize:'Maximize', restore:'Restore', legacy:'Graph unsupported or waiting for state',
      broadcast:'Broadcast', broadcastHelp:'ON accepts connections from the room. OFF limits traffic to linked peers. Forward approval still applies. TCP data is not duplicated.',
      lock:'Edit lock', lockHelp:'Stops remote changes to links and forwards. Existing traffic continues. The owner can still edit.',
      locked:'Locked', settings:'Node settings',
      add:'+ Port forward', addTitle:'Add a port forward', empty:'No port forwards yet', remove:'Remove', permissions:'Connection permissions', connect:'Link', choose:'Choose a node (Esc to cancel)',
      save:'Add', direct:'Direct link', room:'Room broadcast', pending:'One side configured', disconnect:'Remove link',
      permissionHelp:'Grant each peer permission to modify this node. Existing forward authorization still applies to traffic.',
      links:'Change links involving this node', addGrant:'Add forwards (including publishing local services)', removeGrant:'Remove forwards',
      peerId:'Peer Node ID', grant:'Set permissions', close:'Close',
      unavailable:'Peer graph is unavailable. Connect the peer using a compatible version.', denied:'Permission required. Ask the peer owner to grant access in Connection permissions.',
      applied:'Changes applied', failed:'Could not apply change', partial:'One side changed before an error. Inspect the graph before retrying.',
      broadcastDisconnect:'Broadcast is enabled on a node. Removing the explicit link leaves room traffic enabled. Turn Broadcast OFF on each node to restrict it.',
      legacyForward:'Legacy forward (cannot be removed from the graph)', waiting:'Waiting for the peer to confirm…',
      error:'Error', conns:'conns', removeConfirm:'Remove the forward to "{target}"?',
      back:'Back', next:'Next', step:'{n} / {total}',
      askType:'What do you want to do?',
      typePropose:'Use a port on a peer', typeProposeHelp:'Make an address on the peer, such as 127.0.0.1:22, reachable through a port on this node. The peer must accept.',
      typeConnect:'Connect to a service a peer published', typeConnectHelp:'Receive a service the peer already published on a port of this node.',
      typeServe:'Publish a service on this node', typeServeHelp:'Let peers in the room use a service running on this node.',
      askPeer:'Which node should receive the traffic?', noPeers:'There are no other nodes in the room.',
      askRemote:'Which address on the peer?', remoteHint:'As seen from the peer (for SSH, 127.0.0.1:22). A bare port (22 or :22) means 127.0.0.1.',
      askLocal:'Which address on this node should receive?', localHint:'Connections to this address are forwarded to the peer. A bare port is fine.',
      askService:'Which service do you want to connect to?', noService:'No services are published. Publish a service on the peer first.',
      askServe:'What is the address of the service?', serveHint:'A service listening on this node (for a web server, 127.0.0.1:8080 or :8080).',
      askConfirm:'Add this forward?', published:'Published to the room', sendProposal:'Send proposal',
      proposeNote:'The forward starts once the peer accepts.', proposeSent:'Proposal sent. The forward starts once the peer accepts.',
      badAddr:'Enter host:port or a port (for example 127.0.0.1:8080 or :8080).', proto:'Protocol',
      portBusy:'Another program is using this address. Choose a different port.', portUnusable:'Cannot listen on this address', useSuggestion:'Use {addr}',
      waitAccept:'Waiting for {peer} to accept', waitApprove:'Waiting for {peer} to approve the connection', deniedBy:'{peer} denied the connection',
      cancel:'Cancel proposal', cancelled:'Proposal cancelled.', proposalWire:'Waiting for approval', toPeer:'→ {peer} ({addr})',
      nDenied:'{peer} denied your proposal for {target}.', nTimeout:'{peer} did not answer your proposal for {target} (timed out).',
      nPeerLeft:'{peer} left before answering your proposal for {target}.', nFailed:'Proposal for {target} failed: {detail}',
      nAccepted:'{peer} accepted. Connections to {local} are now forwarded to {target}.', nAddFailed:'{peer} accepted, but this node could not open the port: {detail}',
      useTitle:'Connect from this node', useService:'Connect to {proto} {addr}', useServiceHelp:'A service the peer published.',
      usePort:'Connect to a port on this peer', usePortHelp:'For example, use the peer\'s SSH (127.0.0.1:22) through a port on this node. The peer must accept.',
      ourForwards:'Forwards with this node', peerForwards:'Forwards on the peer', addRemote:'+ Add a forward on the peer', toNode:'→ {peer}',
    },
    // Only the strings added after the first release; the rest fall back to English.
    zh: {
      maximize:'最大化', restore:'还原',
      waitAccept:'等待 {peer} 接受', waitApprove:'等待 {peer} 批准连接', deniedBy:'{peer} 拒绝了连接',
      cancel:'取消提议', cancelled:'提议已取消。', proposalWire:'等待批准', toPeer:'→ {peer}（{addr}）',
      nDenied:'{peer} 拒绝了你的提议（{target}）。', nTimeout:'{peer} 未回应，提议已超时（{target}）。',
      nPeerLeft:'{peer} 在回应之前已离开（{target}）。', nFailed:'提议失败（{target}）：{detail}',
      nAccepted:'{peer} 已接受。到 {local} 的连接将转发到 {target}。', nAddFailed:'{peer} 已接受，但本节点无法打开端口：{detail}',
      useTitle:'从本节点连接', useService:'连接到 {proto} {addr}', useServiceHelp:'对方发布的服务。',
      usePort:'连接到对方的端口', usePortHelp:'例如：通过本节点的端口使用对方的 SSH (127.0.0.1:22)。需要对方接受。',
      ourForwards:'与本节点之间的转发', peerForwards:'对方节点上的转发', addRemote:'+ 在对方节点添加转发', toNode:'→ {peer}',
    }
  };
  const roomWords = {
    en: { pickRoom: 'Which room?', publishRooms: 'Which rooms should publish this service?', noCommonRoom: 'These nodes share no room.',
      rooms: 'Rooms', partialPublish: 'Published in {rooms}. Could not finish: {error}' },
    ja: { pickRoom: 'どのルームを使いますか？', publishRooms: 'どのルームにサービスを公開しますか？', noCommonRoom: 'このノード同士に共通するルームがありません。',
      rooms: 'ルーム', partialPublish: '{rooms} に公開しました。残りのルームに公開できませんでした: {error}' },
    zh: { pickRoom: '要使用哪个房间？', publishRooms: '要在哪些房间发布此服务？', noCommonRoom: '这些节点没有共同的房间。',
      rooms: '房间', partialPublish: '已在 {rooms} 发布。未能完成：{error}' },
    'zh-TW': { pickRoom: '要使用哪個房間？', publishRooms: '要在哪些房間發布此服務？', noCommonRoom: '這些節點沒有共同的房間。',
      rooms: '房間', partialPublish: '已在 {rooms} 發布。未能完成：{error}' }
  };
  const ADDR = /^\S+:\d{1,5}$/;
  // A bare port ("22" or ":22") is shorthand for loopback.
  const fullAddr = value => { value=String(value||'').trim(); return /^:?\d{1,5}$/.test(value)?'127.0.0.1:'+value.replace(/^:/,''):value; };
  let instances = 0;

  function create(options) {
    const doc = options.document, host = options.host, win = options.window || doc.defaultView;
    const panel = root.MistlTunnelPanel;
    let noticeSeen = null, subscribed = false;
    let snapshot = null, models = [], source = null, drag = null, busy = false, signature = '', language = '';
    let rooms = [], roomModels = new Map(), roomZones = [], roomFrame = null;
    const statsEls = new Map(), shapes = new Map();
    let layout, nodeDetail = null, detailSignature = '', traffic = new Map(), graphSnapshot = {nodes:[],edges:[]};
    function statKey(f) { return JSON.stringify([f.room, f.target || f.addr]); }
    function formatBytes(n) {
      n = Number(n) || 0; const units = ['B','KB','MB','GB','TB']; let i = 0;
      while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
      return (i === 0 ? String(n) : n.toFixed(1)) + ' ' + units[i];
    }
    function statsText(f) { return (f.state || '') + ' · ' + (f.active_conns || 0) + ' ' + t('conns') + ' · ↑' + formatBytes(f.bytes_out) + ' ↓' + formatBytes(f.bytes_in); }
    function updateStats(forwards) { (forwards || []).forEach(f => { const e = statsEls.get(statKey(f)); if (e) e.textContent = statsText(f); }); }
    const lang = () => doc.documentElement.lang || 'en';
    const t = key => roomWords[lang()]?.[key] || words[lang().slice(0, 2)]?.[key] || words.en[key] || key;
    const fmt = (key, vars) => t(key).replace(/\{(\w+)\}/g, (m, name) => (vars && vars[name] != null ? String(vars[name]) : m));
    // Peer names are self-claimed display text; ids stay visible next to them.
    const peersApi = () => root.MistlPeers && typeof root.MistlPeers.label === 'function' ? root.MistlPeers : null;
    const peerName = id => { const p = peersApi(); const peer = p && p.byNode && p.byNode(id); return peer && peer.name ? p.label(id) : ''; };
    const peerLabel = id => peerName(id) || id;
    const shortLabel = id => id === snapshot?.self_id ? selfLabel() : (peerName(id) || String(id).slice(0, 8));
    const selfLabel = () => options.translate ? options.translate('tunnel.ui.you') : t('self');
    const peerText = id => { const name = peerName(id); return name && name !== id ? name + ' (' + id + ')' : id; };
    const el = (tag, cls, text) => { const e = doc.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e; };
    const button = (text, cls, action) => { const e = el('button', cls, text); e.type = 'button'; e.addEventListener('click', action); return e; };
    const message = el('div', 'tg-message'); message.setAttribute('role', 'status'); message.setAttribute('aria-live', 'polite');
    const viewport = el('div', 'tg-viewport');
    const svg = doc.createElementNS('http://www.w3.org/2000/svg', 'svg');
    svg.classList.add('tg-graph'); svg.setAttribute('aria-label', 'Tunnel'); svg.setAttribute('tabindex','0');
    const fit = button('', 'tg-fit', () => layout.fit());
    fit.append(panel.icon('fit'));
    const maximizeButton = el('button','graph-maximize tg-maximize'); maximizeButton.type='button';
    const peerList = el('ul', 'tg-peer-list');
    viewport.append(svg,fit,maximizeButton); host.append(message,viewport,peerList);
    const ns = (tag, attrs, parent) => {
      const e=doc.createElementNS(svg.namespaceURI,tag);
      Object.entries(attrs||{}).forEach(([key,value])=>e.setAttribute(key,value));
      if(parent)parent.append(e); return e;
    };

    // Every editor (forward wizard, node settings, link details) opens in one
    // modal. It hangs off <body> so a transformed dashboard panel can never
    // become the containing block of the fixed overlay.
    const overlay = el('div', 'modal-overlay tg-modal'); overlay.hidden = true;
    const dialog = el('div', 'modal-panel tg-dialog'); dialog.setAttribute('role', 'dialog'); dialog.setAttribute('aria-modal', 'true');
    const dialogTitle = el('h3'); dialogTitle.id = 'tg-dialog-title-' + (++instances); dialog.setAttribute('aria-labelledby', dialogTitle.id);
    const dialogHead = el('div', 'modal-header'), dialogClose = button('×', 'modal-close', () => closeModal());
    const dialogBody = el('div', 'tg-dialog-body'), dialogStatus = el('p', 'tg-dialog-status'); dialogStatus.setAttribute('role', 'status');
    dialogHead.append(dialogTitle, dialogClose); dialog.append(dialogHead, dialogBody, dialogStatus); overlay.append(dialog);
    (doc.body || host).append(overlay);
    let opener = null, wizard = null, roomSelector = null;
    overlay.addEventListener('pointerdown', e => { if (e.target === overlay) closeModal(); });
    overlay.addEventListener('keydown', e => {
      if (e.key !== 'Tab') return;
      const items = focusables(); if (!items.length) return;
      const first = items[0], last = items[items.length - 1];
      if (e.shiftKey && doc.activeElement === first) { e.preventDefault(); last.focus(); }
      else if (!e.shiftKey && doc.activeElement === last) { e.preventDefault(); first.focus(); }
    });
    function focusables() { return [...dialog.querySelectorAll('button,input,select,[tabindex]')].filter(e => !e.disabled && !e.closest('[hidden]')); }
    function modal(titleText) {
      if (overlay.hidden) { opener = doc.activeElement; overlay.hidden = false; }
      dialogTitle.textContent = titleText; dialogClose.setAttribute('aria-label', t('close')); dialogClose.title = t('close');
      nodeDetail=null; detailSignature=''; statsEls.clear();
      roomSelector=null;
      delete dialogBody.dataset.nodeId; delete dialogBody.dataset.step; delete dialogBody.dataset.room;
      dialogBody.replaceChildren(); dialogStatus.textContent = ''; dialogStatus.classList.remove('tg-error');
      return dialogBody;
    }
    function focusFirst(preferred) { (preferred || dialogBody.querySelector('input,.tg-chosen') || focusables().find(e => e !== dialogClose) || dialogClose).focus(); }
    function closeModal() {
      if (overlay.hidden) return;
      overlay.hidden = true; wizard = null; roomSelector=null; nodeDetail=null; detailSignature=''; statsEls.clear(); dialogBody.replaceChildren();
      if (opener && opener.isConnected && opener.focus) opener.focus({preventScroll:true});
      opener = null;
      if(layout) markSource();
    }

    function can(model, permission) { return model.self || !!(model.node && !model.node.locked && model.node.permissions?.[permission]); }
    function notice(text, error) {
      message.textContent = text; message.classList.toggle('tg-error', !!error);
      if (!overlay.hidden) { dialogStatus.textContent = text; dialogStatus.classList.toggle('tg-error', !!error); }
    }
    async function perform(work) {
      if (busy) return;
      busy = true; host.setAttribute('aria-busy', 'true'); overlay.setAttribute('aria-busy', 'true'); notice(t('waiting'));
      try { const message = await work(); notice(message || t('applied')); }
      catch (error) { notice(t('failed') + ': ' + (error.message || error), true); }
      finally { busy = false; host.setAttribute('aria-busy', 'false'); overlay.setAttribute('aria-busy', 'false'); await options.refresh(); }
    }
    function command(model, action) { return options.api('tunnel.graph.command', {node_id:model.id, room:model.room, action}); }
    function modelById(id) { return models.find(m => m.id === id); }
    const inRoom = (id, room) => roomModels.get(room)?.get(id);
    const selfIn = room => inRoom(rooms.find(entry => entry.room === room)?.self_id, room);
    const chooseModel = (id, room) => inRoom(id, room || modelById(id)?.memberships[0]);
    function selectRooms(pane, id, selected, change) {
      const group = el('div', 'tg-room-select');
      group.setAttribute('role', 'group');
      pane.append(group);
      roomSelector = {id,group,selected,change,buttons:new Map()};
      updateRoomSelector();
    }
    function updateRoomSelector() {
      if (!roomSelector) return;
      const {id, group, selected, change, buttons} = roomSelector;
      const ids = modelById(id)?.memberships || [];
      group.hidden = ids.length < 2;
      group.setAttribute('aria-label', t('rooms'));
      for (const [room, chip] of buttons) {
        if (ids.includes(room)) continue;
        chip.remove();
        buttons.delete(room);
      }
      ids.forEach((room,index) => {
        if (!buttons.has(room)) {
          const chip = button('', '', () => change(room));
          chip.dataset.room = room;
          chip.append(panel.roomChip(room));
          chip.setAttribute('aria-pressed', String(room === selected));
          buttons.set(room,chip);
        }
        const chip = buttons.get(room);
        if (group.children[index] !== chip) group.insertBefore(chip,group.children[index] || null);
      });
    }
    function linkNodes(a, b) {
      if (!a || !b || a.id === b.id) return;
      const common = a.memberships.filter(room => b.memberships.includes(room));
      if (!common.length) { notice(t('noCommonRoom'), true); return; }
      const connect = room => link(inRoom(a.id, room), inRoom(b.id, room), true);
      if (common.length === 1) { connect(common[0]); return; }
      const pane = modal(t('pickRoom'));
      const choices = el('div', 'tg-wizard');
      common.forEach(room => choices.append(choice(room, '', room, false, () => { closeModal(); connect(room); })));
      pane.append(choices);
      focusFirst();
    }
    async function link(a, b, connected) {
      if (!a || !b || a.id === b.id) return;
      if (!a.node || !b.node) { notice(t('unavailable'), true); return; }
      const changing = [a,b].filter((m,i) => !!m.node?.links.includes([b,a][i].id) !== connected);
      if (changing.some(m => !m.node || !can(m,'edit_links'))) { notice(t('denied'), true); return; }
      await perform(async () => {
        let applied = 0;
        try {
          for (const m of changing) { await command(m, {type:'link', peer_id:m.id === a.id ? b.id : a.id, connected}); applied++; }
        } catch (e) { throw new Error((applied ? t('partial') + ' ' : '') + e.message); }
      });
      if (!connected && (a.node.broadcast || b.node.broadcast)) notice(t('broadcastDisconnect'));
    }
    function markSource() {
      shapes.forEach((shape,id)=>{
        shape.el.classList.add('tg-node');
        shape.el.classList.toggle('tg-connecting',id===source);
        shape.el.classList.toggle('is-selected',id===nodeDetail);
      });
      layout.highlight(source||nodeDetail);
    }
    function choose(id) {
      if(!modelById(id)?.node && !source)return;
      if (!source) { source=id; notice(t('choose')); markSource(); return; }
      const from=source; source=null; markSource();
      if(from!==id) linkNodes(modelById(from),modelById(id));
    }
    function activate(id) {
      if(layout.suppressClick())return;
      if(source)choose(id); else showNode(chooseModel(id));
    }
    function makeNode(parent,model,radius) {
      const group=ns('g',{'data-topology-key':model.key,'data-node-id':model.key,tabindex:0,role:'button','aria-haspopup':'dialog'},parent);
      ns('circle',{class:'tg-wait-ring',r:radius+6},group);
      ns('circle',{class:'topology-node-hit',r:radius+10},group);
      ns('circle',{class:'topology-node-dot',r:radius},group);
      const label=ns('text',{class:'topology-node-label','text-anchor':'middle'},group);
      const services=ns('g',{class:'tg-services'},group);
      const bubbles=ns('g',{class:'tg-bubbles','aria-hidden':'true'},group);
      const title=ns('title',{},group);
      const handle=ns('circle',{class:'tg-link-handle',cx:radius+15,cy:0,r:5,'data-link-handle':model.key},group);
      handle.addEventListener('pointerdown',e=>{
        if(e.button!==0)return;
        e.preventDefault();e.stopPropagation();
        drag={id:model.key,x:e.clientX,y:e.clientY,moved:false};
        handle.setPointerCapture(e.pointerId);
      });
      handle.addEventListener('click',e=>{e.stopPropagation();if(!layout.suppressClick())choose(model.key);});
      group.addEventListener('click',()=>activate(model.key));
      group.addEventListener('keydown',e=>{
        if(e.key==='Enter'||e.key===' '){e.preventDefault();activate(model.key);}
        else if(e.key.toLowerCase()==='l'){e.preventDefault();choose(model.key);}
      });
      group.addEventListener('mouseenter',()=>layout.highlight(source||model.key));
      group.addEventListener('mouseleave',markSource);
      group.addEventListener('focus',()=>layout.highlight(source||model.key));
      group.addEventListener('blur',markSource);
      shapes.set(model.key,{el:group,label,services,bubbles,radius,title});
      return {el:group,cx:0,cy:0};
    }
    layout=root.MistlTopology.createGraph({document:doc,window:win,graph:svg,card:viewport,pinDragged:true,fitMax:2.2,linkDistance:165,makeNode,makeEdgeLabel,
      fitBounds: () => roomFrame,
      decorateEdge: (edge, model) => panel.colorRoom(edge,model.room),
      nodeRadius:model=>model.kind==='self'?42:23,
      initialPosition:(model,index,count)=>{
        if(model.kind==='self')return {x:0,y:0};
        const angle=-Math.PI/2+2*Math.PI*(index-1)/Math.max(1,count-1);
        return {x:150*Math.cos(angle),y:120*Math.sin(angle)};
      },
      onLayout:positionDecorations,
      onEdgeActivate:activateEdge
    },{unbindNode:(node,key)=>{
      shapes.delete(key);
      if(doc.activeElement===node)svg.focus({preventScroll:true});
    }},()=>{});
    const decoration = ns('g',{'aria-hidden':'true','pointer-events':'none'});
    svg.querySelector('.topology-viewport').prepend(decoration);
    const roomLayer = ns('g',{},decoration);
    const wireLayer = ns('g',{},decoration);
    let decorations = [];
    const bubbleShapes = new Map();

    function showNode(model) {
      if(!model)return;
      const pane=modal(nodeLabel(model)); nodeDetail=model.id;
      pane.dataset.room=model.room;
      pane.dataset.nodeId=model.id;
      selectRooms(pane, model.id, model.room, room => showNode(inRoom(model.id,room)));
      pane.append(el('p','tg-full-id',model.id));
      detailSignature=nodeSignature(model);
      // A peer opens on what this node can do with it: its published
      // services and "use a port on this peer". Editing the peer's own
      // forwards stays below and needs the peer's permission.
      if(!model.self) showPeerUse(pane,model);
      if(model.node) {
        const list = el('div','tg-forwards');
        const outgoing = model.node.outgoing || [];
        if (model.self && !model.node.forwards.length && !outgoing.length) list.append(el('p','tg-empty',t('empty')));
        // Proposals this node sent that the peer has not answered yet.
        outgoing.forEach(o => list.append(outgoingRow(o)));
        model.node.forwards.forEach(f => list.append(forwardRow(model,f)));
        if (!model.self && model.node.forwards.length) pane.append(el('h4','tg-section',t('peerForwards')));
        if (list.childNodes.length) pane.append(list);
        const foot=el('div','tg-dialog-foot');
        if(can(model,'add_forwards'))foot.append(button(t(model.self?'add':'addRemote'),'tg-add',()=>showForward(inRoom(model.id,model.room)||model)));
        foot.append(button(t('connect'),'tg-link',()=>{closeModal();choose(model.id);}));
        if(model.self)foot.append(button(t('settings'),'tg-gear',()=>showSettings(inRoom(model.id,model.room)||model)));
        pane.append(foot);
      } else pane.append(el('p','tg-empty',t('legacy')));
      markSource();focusFirst();
    }
    // What this node can do with a peer: forwards already between the two,
    // one-click entries for the peer's published services, and a proposal
    // for any port on the peer (works with legacy peers too).
    function showPeerUse(pane,peer) {
      const self=selfIn(peer.room);
      if(!self?.node)return;
      const ours=el('div','tg-forwards');
      (self.node.outgoing||[]).filter(o=>o.peer_id===peer.id).forEach(o=>ours.append(outgoingRow(o)));
      self.node.forwards.filter(f=>f.direction==='connect'&&f.target.endsWith('@'+peer.id)).forEach(f=>ours.append(forwardRow(self,f)));
      if(ours.childNodes.length)pane.append(el('h4','tg-section',t('ourForwards')),ours);
      pane.append(el('h4','tg-section',t('useTitle')));
      const uses=el('div','tg-uses');
      servicesFor(self).filter(sv=>sv.node===peer.id).forEach(sv=>{
        const b=choice(fmt('useService',{proto:String(sv.proto||'').toUpperCase(),addr:sv.addr}),t('useServiceHelp'),sv.target,false,
          ()=>showForward(self,{type:'connect',service:sv,proto:sv.proto,local:suggestLocal(sv.addr),fixed:peer.id}),true);
        b.classList.add('tg-use-service');uses.append(b);
      });
      const b=choice(t('usePort'),t('usePortHelp'),'propose',false,()=>showForward(self,{type:'propose',peer:peer.id,fixed:peer.id}));
      b.classList.add('tg-use-port');uses.append(b);
      pane.append(uses);
    }
    // Default local listener: the remote port on loopback (privileged ports
    // shifted by 10000); the port check offers a free one when it is taken.
    function suggestLocal(addr) { const m=String(addr||'').match(/:(\d{1,5})$/),port=m?Number(m[1]):8080; return '127.0.0.1:'+(port&&port<1024?port+10000:port); }
    function forwardRow(model,f) {
      const row = el('div','tg-forward'), text = el('div','tg-forward-text');
      text.append(el('span','tg-proto',String(f.proto || '').toUpperCase()),el('span','',f.direction === 'serve' ? ' ↑ ' : ' ↓ '),el('span','',f.addr));
      if (f.direction === 'connect') { const dest = el('small','',f.target); dest.title=f.target; text.append(dest); }
      if (f.awaiting_approval) text.append(pill('tg-wait',fmt('waitApprove',{peer:peerLabel(f.approval_peer_id||'')}),f.approval_peer_id));
      else if (f.denied_at_ms) text.append(pill('tg-denied','✕ '+fmt('deniedBy',{peer:peerLabel(f.approval_peer_id||'')}),f.approval_peer_id));
      if (f.state === 'error') text.append(el('small','tg-error', t('error') + ': ' + f.error));
      if (model.self) { const stats = el('small','tg-stats'); stats.textContent = statsText(f); text.append(stats); statsEls.set(statKey({...f,room:model.room}), stats); }
      row.append(text);
      if (model.self || f.graph_managed) {
        const remove = button('×','tg-remove',()=>removeForward(model,f));
        remove.title=t('remove'); remove.setAttribute('aria-label',t('remove')+' '+f.addr);
        if (!model.self) remove.disabled=!can(model,'remove_forwards');
        row.append(remove);
      } else row.title=t('legacyForward');
      return row;
    }
    function removeForward(model,f) {
      if (!model?.node || !can(model,'remove_forwards') || !(model.self || f.graph_managed)) return;
      if (!(options.confirm || root.confirm)(t('removeConfirm').replace('{target}', () => f.target))) return;
      return perform(() => f.graph_managed ? command(model,{type:'remove_forward',target:f.target})
        : options.api('tunnel.forward.remove',{target:f.target,room:model.room}));
    }
    function cancelProposal(reqId, room) {
      if (!reqId) return;
      return perform(async () => {
        await options.api('tunnel.forward.propose.cancel',{req_id:reqId,room});
        return t('cancelled');
      });
    }
    function nodeSignature(model) {
      return JSON.stringify([model.id,model.room,model.node?{...model.node,forwards:model.node.forwards.map(({active_conns,bytes_in,bytes_out,peers,...f})=>f)}:null,peerName(model.id),lang()]);
    }
    // A status pill; the full peer id stays reachable next to a claimed name.
    function pill(cls, text, peerId) {
      const wrap = el('span','tg-pill-wrap'), p = el('span','tg-pill '+cls,text); p.setAttribute('role','status'); wrap.append(p);
      if(cls==='tg-wait')p.prepend(panel.icon('clock'));
      if (peerId && peerLabel(peerId) !== peerId) wrap.append(el('small','tg-peer-id',peerId));
      return wrap;
    }
    function outgoingRow(o) {
      const row = el('div','tg-forward tg-outgoing'), text = el('div','tg-forward-text');
      text.append(el('span','tg-proto',String(o.proto || '').toUpperCase()),el('span','',' ↓ '),el('span','',o.local_addr || String(o.listen_port || '')));
      const dest = el('small','',fmt('toPeer',{peer:peerLabel(o.peer_id),addr:o.remote_addr || ''})); dest.title = o.target || ''; text.append(dest);
      text.append(pill('tg-wait',fmt('waitAccept',{peer:peerLabel(o.peer_id)}),o.peer_id));
      row.append(text);
      if (o.req_id) {
        const cancel = button('×','tg-remove',() => cancelProposal(o.req_id,o.room));
        cancel.title = t('cancel'); cancel.setAttribute('aria-label',t('cancel')+' '+(o.local_addr || '')); row.append(cancel);
      }
      return row;
    }
    // Peers this node is waiting on: an unanswered proposal, or a connection the owner parked for approval.
    function waitingPeers(room) {
      const self = selfIn(room), set = new Set();
      if (!self || !self.node) return set;
      (self.node.outgoing || []).forEach(o => o.peer_id && set.add(o.peer_id));
      self.node.forwards.forEach(f => { if (f.awaiting_approval && f.approval_peer_id) set.add(f.approval_peer_id); });
      return set;
    }
    function compactAddr(addr) {
      addr=String(addr||'');
      if (/^\d{1,5}$/.test(addr)) return ':'+addr;
      const match=addr.match(/^(.*):(\d{1,5})$/);
      if (!match) return null;
      const host=match[1].replace(/^\[|\]$/g,'').toLowerCase();
      return !host||['localhost','loopback','::1','0.0.0.0'].includes(host)||/^127\.\d+\.\d+\.\d+$/.test(host)?':'+match[2]:addr;
    }
    const edgeKey=(room,a,b)=>JSON.stringify([room,...[a,b].sort()]);
    function portMappings() {
      const pairs=new Map();
      function add(room,from,to,proto,local,remote,pending=false,serving=false) {
        if(from===to||!inRoom(from,room)||!inRoom(to,room)||!remote)return;
        const key=edgeKey(room,from,to),list=pairs.get(key)||[];
        const mapping={room,from,to,proto:String(proto||'tcp').toUpperCase(),local,remote,pending,serving};
        if(!list.some(m=>JSON.stringify(m)===JSON.stringify(mapping)))list.push(mapping);
        pairs.set(key,list);
      }
      for (const [room, members] of roomModels) {
        const graph = {nodes:[...members.values()]};
        for (const model of members.values()) {
          (model.node?.forwards||[]).forEach(f=>{
            if(f.direction!=='connect')return;
            const {peer,address}=panel.connectDestination(f,graph);
            const local=compactAddr(f.addr),remote=compactAddr(address);
            if(local)add(room,model.id,peer,f.proto,local,remote,!!f.awaiting_approval);
          });
          (model.node?.outgoing||[]).forEach(o=>{
            const local=compactAddr(o.local_addr||o.listen_port);
            if(local)add(room,model.id,o.peer_id,o.proto,local,compactAddr(o.remote_addr),true);
          });
        }
        const self=selfIn(room);
        (self?.node?.forwards||[]).filter(f=>f.direction==='serve').forEach(f=>{
          const remote=compactAddr(f.addr),proto=String(f.proto||'tcp').toUpperCase();
          (f.peers||[]).filter(p=>p.active_conns>0).forEach(p=>{
            const known=pairs.get(edgeKey(room,p.peer_id,self.id))||[];
            if(!known.some(m=>m.from===p.peer_id&&m.to===self.id&&m.proto===proto&&m.remote===remote))add(room,p.peer_id,self.id,proto,'',remote,false,true);
          });
        });
      }
      pairs.forEach(list=>list.sort((a,b)=>JSON.stringify(a).localeCompare(JSON.stringify(b))));
      return pairs;
    }
    function mappingText(m) {
      return m.proto+' '+shortLabel(m.from)+(m.local?' '+m.local:'')+' → '+shortLabel(m.to)+' '+m.remote;
    }
    // Keep text nodes stable across polls and unrelated graph changes.
    function portLines(parent,lines,startY=0,center=false) {
      const key=JSON.stringify(lines);
      if(parent.dataset.ports===key)return;
      parent.dataset.ports=key;parent.replaceChildren();
      const visible=lines.slice(0,3);
      if(lines.length>3)visible.push({text:'+'+(lines.length-3)});
      visible.forEach((line,i)=>{
        const text=ns('text',{x:0,y:startY+(i-(center?(visible.length-1)/2:0))*14,'text-anchor':'middle',class:line.pending?'tg-port-wait':''},parent);
        text.textContent=line.text;
      });
      if(lines.length)ns('title',{},parent).textContent=lines.map(l=>l.text).join('\n');
    }
    function makeEdgeLabel(parent,edge,label) {
      if(!label)label=ns('g',{class:'tg-port-label'},parent);
      portLines(label,edge.mappings.map(m=>({text:mappingText(m),pending:m.pending})), -4, true);
      return label;
    }
    function activateEdge(edge) {
      const a=inRoom(edge.source,edge.room),b=inRoom(edge.target,edge.room);
      if(a?.node&&b?.node)showEdge(a,b,edge.explicit,edge.allowed);
    }

    function buildDecorations(mappings, edges) {
      wireLayer.replaceChildren();
      bubbleShapes.clear();
      decorations = [];
      for (const model of models) {
        shapes.get(model.id).bubbles.replaceChildren();
        bubbleShapes.set(model.id, []);
      }
      function addBubble(id, address, kind, other, room) {
        const port = panel.portNumber(address);
        if (!port) return null;
        const list = bubbleShapes.get(id);
        if (!other) {
          const attached = list.find(b => b.port === port && (b.room === room || kind === 'neutral' && b.kind === 'neutral' && !b.other));
          if (attached) return attached;
        }
        const bubble = {id, port, kind, other, room};
        list.push(bubble);
        return bubble;
      }
      const edgeByPair=new Map(edges.map(edge=>[edge.key,edge]));
      for (const [key,list] of mappings) {
        list.forEach(mapping => {
          const style = mapping.pending ? 'warm' : mapping.serving ? 'neutral' : 'active';
          const from = addBubble(mapping.from,mapping.local,style,mapping.to,mapping.room);
          const to = addBubble(mapping.to,mapping.remote,style,mapping.from,mapping.room);
          const wire = panel.colorRoom(ns('line',{class:'tg-port-wire tg-port-'+style},wireLayer),mapping.room);
          const edge=edgeByPair.get(key);
          if(inRoom(edge.source,edge.room)?.node&&inRoom(edge.target,edge.room)?.node){
            wire.classList.add('tg-port-hit');
            wire.addEventListener('click',()=>{ if(!layout.suppressClick())activateEdge(edge); });
            wire.addEventListener('mouseenter',()=>layout.highlight(source||mapping.from));
            wire.addEventListener('mouseleave',markSource);
          }
          decorations.push({from,to,wire,mapping});
        });
      }
      models.forEach(model => {
        for (const room of model.memberships) {
          for (const f of inRoom(model.id,room).node?.forwards || []) {
            addBubble(model.id,f.addr,f.direction==='serve'?'neutral':f.awaiting_approval?'warm':'active',null,room);
          }
        }
        const shape=shapes.get(model.id), all=bubbleShapes.get(model.id);
        const cap=model.self?6:4;
        const visible=all.slice(0,cap);
        if(all.length>cap){
          const overflow={id:model.id,port:'+'+(all.length-cap+1),kind:'neutral'};
          all.slice(cap-1).forEach(b=>{b.overflow=overflow;});
          visible[cap-1]=overflow;
        }
        visible.forEach(bubble=>{
          const group=panel.colorRoom(ns('g',{class:'tg-port-bubble tg-port-'+bubble.kind},shape.bubbles),bubble.room);
          ns('circle',{r:13},group);
          ns('text',{'text-anchor':'middle',dy:'.34em'},group).textContent=bubble.port;
          bubble.element=group;
        });
      });
      positionDecorations();
    }

    function positionDecorations() {
      const positions=new Map();
      for(const model of models){
        const p=layout.position(model.id);
        if(p && shapes.has(model.id)) positions.set(model.id,p);
      }
      if(!positions.size)return;
      if (roomZones.length === 1) {
        let left=Infinity,right=-Infinity,top=Infinity,bottom=-Infinity;
        positions.forEach((p,id)=>{
          const padding=shapes.get(id).radius+18;
          left=Math.min(left,p.x-padding); right=Math.max(right,p.x+padding);
          top=Math.min(top,p.y-padding); bottom=Math.max(bottom,p.y+padding);
        });
        const cx=(left+right)/2,cy=(top+bottom)/2,rx=(right-left)/2,ry=(bottom-top)/2;
        let expansion=1;
        positions.forEach((p,id)=>{
          const r=shapes.get(id).radius+8;
          expansion=Math.max(expansion,Math.hypot((Math.abs(p.x-cx)+r)/rx,(Math.abs(p.y-cy)+r)/ry));
        });
        drawZone(roomZones[0],cx,cy,rx*expansion,ry*expansion,cx,cy-ry*expansion-8);
        if (positions.size > 1) roomFrame = {minX:cx-rx*expansion,minY:cy-ry*expansion-21,maxX:cx+rx*expansion,maxY:cy+ry*expansion};
      }

      // Lines run toward this node, so names go on the far side of each peer.
      const self=models.find(m=>m.self),center=self&&positions.get(self.id);
      positions.forEach((p,id)=>{
        if(!center||id===self.id)return;
        const {label,radius}=shapes.get(id);
        // The shared layout owns `y`, so move the label with a transform.
        if (roomZones.length > 1 && Math.abs(p.x-center.x)<52 && p.y<center.y-54) {
          label.setAttribute('text-anchor','start');
          label.setAttribute('transform','translate('+(radius+8)+','+(-radius-11)+')');
        } else {
          label.setAttribute('text-anchor','middle');
          label.setAttribute('transform','translate(0,'+(p.y<center.y-radius?-2*radius-24:0)+')');
        }
      });

      bubbleShapes.forEach((all,id)=>{
        const p=positions.get(id), radius=shapes.get(id)?.radius;
        if(!p||!radius)return;
        const visible=[...new Set(all.map(b=>b.overflow||b))];
        const placed=[];
        const gap=2*Math.asin(Math.min(.95,13/radius));
        visible.forEach(b=>{
          const neighbour=positions.get(b.other);
          const aim=neighbour?Math.atan2(neighbour.y-p.y,neighbour.x-p.x):Math.PI/2;
          const distance=(a,c)=>Math.abs(Math.atan2(Math.sin(a-c),Math.cos(a-c)));
          const angles=[aim];
          for(let i=1;i<=3;i++)angles.push(aim+i*gap,aim-i*gap);
          const angle=angles.find(a=>placed.every(c=>distance(a,c)>=gap-.01)) ?? aim;
          placed.push(angle);
          const x=radius*Math.cos(angle), y=radius*Math.sin(angle);
          b.x=p.x+x; b.y=p.y+y;
          b.element.setAttribute('transform','translate('+x+','+y+')');
        });
      });
      decorations.forEach(({from,to,wire,mapping})=>{
        const a=from?.overflow||from||positions.get(mapping.from),b=to?.overflow||to||positions.get(mapping.to);
        if(!a||!b)return;
        wire.setAttribute('x1',a.x);wire.setAttribute('y1',a.y);
        wire.setAttribute('x2',b.x);wire.setAttribute('y2',b.y);
      });
    }

    const peerEntries = new Map();
    function renderPeers(data, unresolved) {
      if (!options.translate) return;
      const ui = options.translate, connected = new Set(data?.peers || []);
      const peers = models.filter(model => !model.self).sort((a,b)=>Number(unresolved.has(a.id))-Number(unresolved.has(b.id)));
      const counts = new Map(peers.map(model => [model.id, 0]));
      for (const f of data?.forwards || []) {
        const ids = f.direction === 'connect' ? [panel.connectDestination(f).peer]
          : (f.peers || []).filter(p => p.active_conns > 0).map(p => p.peer_id);
        new Set(ids).forEach(id => { if (counts.has(id)) counts.set(id, counts.get(id) + 1); });
      }
      for (const {peer_id} of data?.pending_outgoing || []) {
        if (counts.has(peer_id)) counts.set(peer_id, counts.get(peer_id) + 1);
      }
      for (const [id, entry] of peerEntries) {
        if (counts.has(id)) continue;
        entry.li.remove();
        peerEntries.delete(id);
      }
      peerList.setAttribute('aria-label', ui('tunnel.ui.peers'));
      peers.forEach(({id, memberships}, index) => {
        if (!peerEntries.has(id)) {
          const li = el('li'), entry = button('', 'tg-peer-entry', () => showNode(chooseModel(id)));
          entry.dataset.tunnelPeer = id;
          entry.setAttribute('aria-haspopup','dialog');
          li.append(entry);
          peerEntries.set(id, {li, entry});
        }
        const row = peerEntries.get(id), pending = unresolved.has(id), name = peerLabel(id);
        const fact = ui(pending ? 'tunnel.ui.unapproved' : 'tunnel.ui.peerRoomCount', {rooms:memberships.length,count:counts.get(id)});
        const colors = memberships.map(room => panel.roomColor(room));
        const next = JSON.stringify([name, connected.has(id), pending, memberships, colors, fact]);
        if (next !== row.signature) {
          row.signature = next;
          row.entry.title = peerText(id);
          const squares = el('span', 'tn-peer-rooms');
          for (const room of memberships) {
            const square = panel.colorRoom(el('span', 'tn-peer-room'), room);
            square.title = room;
            squares.append(square);
          }
          row.entry.replaceChildren(el('span','tn-peer-dot'+(connected.has(id)&&!pending?' is-connected':'')),
            el('span','tn-peer-name',name), squares, el('span','tn-peer-fact',fact));
        }
        if (peerList.children[index] !== row.li) peerList.insertBefore(row.li, peerList.children[index] || null);
      });
    }

    function drawZone(zone,cx,cy,rx,ry,lx,ly) {
      for (const [key,value] of Object.entries({cx,cy,rx,ry})) zone.outline.setAttribute(key,value);
      zone.label.setAttribute('x',lx);
      zone.label.setAttribute('y',ly);
    }

    function layoutRooms() {
      roomLayer.replaceChildren();
      roomFrame = null;
      roomZones = rooms.map((entry,index) => {
        const count = rooms.length;
        const angle = Math.PI + index * 2 * Math.PI / count;
        const x = count <= 3 ? [-57,57,0][index] : 68 * Math.cos(angle);
        const y = count === 2 ? 0 : count === 3 ? [-16,-16,43][index] : 64 * Math.sin(angle);
        const rx = count <= 3 ? 132 : 114, ry = count <= 3 ? 145 : 120;
        const outline = panel.colorRoom(ns('ellipse',{class:'tg-room-outline','data-room':entry.room},roomLayer),entry.room);
        const label = panel.colorRoom(ns('text',{class:'tg-room-label','text-anchor':'middle'},roomLayer),entry.room);
        const name = Array.from(entry.room);
        const maxName = count > 3 ? 12 : count > 1 ? 18 : 32;
        label.textContent = name.slice(0,maxName).join('') + (name.length > maxName ? '…' : '');
        ns('title',{},outline).textContent = entry.room;
        const zone = {room:entry.room,x,y,rx,ry,outline,label};
        if (count > 1) {
          const lx = x * 2.27, ly = count <= 3 && y < 22 ? y - ry + 24 : y * 2.1 + 13;
          drawZone(zone,x,y,rx,ry,lx,ly);
          const bounds = {minX:Math.min(x-rx,lx-56),maxX:Math.max(x+rx,lx+56),minY:Math.min(y-ry,ly-16),maxY:Math.max(y+ry,ly+8)};
          if (!roomFrame) roomFrame = bounds;
          else for (const key of Object.keys(bounds)) roomFrame[key] = key.startsWith('min') ? Math.min(roomFrame[key],bounds[key]) : Math.max(roomFrame[key],bounds[key]);
        }
        return zone;
      });
      if (roomZones.length < 2) return new Map();

      // Score grid seats by room membership and clearance from nearby nodes.
      // Place shared peers first because the overlap has fewer usable seats.
      const seats = new Map(), occupied = [];
      const ordered = [...models].sort((a,b) => Number(b.self)-Number(a.self) ||
        b.memberships.length-a.memberships.length || a.id.localeCompare(b.id));
      for (const model of ordered) {
        const member = zone => model.memberships.includes(zone.room);
        let best = null, score = -Infinity;
        for (let y=-144; y<=156; y+=12) for (let x=-168; x<=168; x+=12) {
          const radius = model.self ? 46 : 28;
          let value = 0;
          for (const zone of roomZones) {
            const distance = Math.hypot((x-zone.x)/zone.rx,(y-zone.y)/zone.ry);
            value -= member(zone) ? 185*Math.max(0,distance-(1-radius/zone.rx)) : 111*Math.max(0,1-distance);
          }
          for (const seat of occupied) {
            value -= 3*Math.max(0,seat.radius+radius+18-Math.hypot(seat.x-x,seat.y-y));
          }
          const aimY = model.self ? 12 : model.memberships.length > 1 ? -88 : 55;
          value -= Math.hypot(x,y-aimY) * (model.self ? .5 : .16);
          if (value > score) { score = value; best = {x,y,radius}; }
        }
        seats.set(model.id,best);
        occupied.push(best);
      }
      return seats;
    }

    function drawGraph(mappings, unresolved, connected, pendingByRoom) {
      const waiting = new Set(), edges = [];
      for (const [room, members] of roomModels) {
        const roomWaiting = waitingPeers(room), roomPending = pendingByRoom.get(room) || new Set();
        roomWaiting.forEach(id => waiting.add(id));
        const nodes = [...members.values()];
        nodes.forEach((a,i)=>nodes.slice(i+1).forEach(b=>{
          const awaiting=(a.self&&roomWaiting.has(b.id))||(b.self&&roomWaiting.has(a.id));
          const ab=!!a.node?.links.includes(b.id),ba=!!b.node?.links.includes(a.id),explicit=ab||ba;
          const allowed=!!a.node&&!!b.node&&(a.node.broadcast||ab)&&(b.node.broadcast||ba);
          const key=edgeKey(room,a.id,b.id),ports=mappings.get(key)||[];
          const approval=(a.self&&roomPending.has(b.id))||(b.self&&roomPending.has(a.id));
          if(!approval&&!explicit&&!allowed&&!awaiting&&!ports.length)return;
          edges.push({key,room,source:a.id,target:b.id,explicit,allowed,mappings:ports,
            className:'tg-wire '+(explicit?(allowed?'tg-direct':'tg-pending'):'tg-broadcast')+(awaiting?' tg-awaiting':'')+(ports.length?' tg-mapped':'')+(approval?' tg-unresolved-wire':''),
            label:(rooms.length>1?room+' · ':'')+nodeLabel(a)+' ↔ '+nodeLabel(b)+' · '+(approval&&options.translate?options.translate('tunnel.ui.unapproved'):awaiting?t('proposalWire'):t(explicit?(allowed?'direct':'pending'):(allowed?'room':'connect')))+(ports.length?' · '+ports.map(mappingText).join('; '):'')});
        }));
      }
      const seats = layoutRooms();
      graphSnapshot={nodes:models.map(m=>({key:m.id,kind:m.self?'self':'peer',labelY:m.self?4:undefined,
        seat:seats.get(m.id),rawState:m.self||connected.has(m.id)?'connected':'idle'})),edges};
      layout.update(graphSnapshot);
      models.forEach(model=>{
        const shape=shapes.get(model.id), node=model.node;
        const label=model.self?selfLabel():peerLabel(model.id);
        const letters=Array.from(label);
        shape.label.textContent=letters.slice(0,18).join('')+(letters.length>18?'…':'');
        shape.services.setAttribute('transform','translate(0,'+(shape.radius+29)+')');
        portLines(shape.services,model.memberships.flatMap(room=>
          (inRoom(model.id,room).node?.forwards||[]).filter(f=>f.direction==='serve').map(f=>({
            text:(rooms.length>1 ? room+' ' : '')+'↑ '+String(f.proto||'tcp').toUpperCase()+' '+(compactAddr(f.addr)||f.addr)
          }))));
        shape.el.setAttribute('aria-label',label);
        shape.title.textContent=peerText(model.id);
        shape.el.classList.toggle('tg-self',model.self);
        shape.el.classList.toggle('tg-unresolved',unresolved.has(model.id));
        shape.el.classList.toggle('tg-legacy',!node);
        shape.el.classList.toggle('tg-waiting',waiting.has(model.id));
        shape.el.classList.toggle('tg-has-error',model.memberships.some(room => inRoom(model.id,room).node?.forwards.some(f=>f.state==='error'||f.denied_at_ms)));
        shape.el.querySelector('.tg-link-handle').setAttribute('visibility',node?'visible':'hidden');
      });
      buildDecorations(mappings, edges);
      markSource();
    }
    function showEdge(a,b,explicit,allowed) {
      const pane=modal(t(explicit?(allowed?'direct':'pending'):(allowed?'room':'connect')));
      pane.dataset.room=a.room;
      if (rooms.length > 1) pane.append(panel.roomChip(a.room));
      pane.append(flow([nodeLabel(a),''],[nodeLabel(b),''],'↔'));
      if (a.node.broadcast||b.node.broadcast) pane.append(el('p','tg-help',t('broadcastDisconnect')));
      const foot=el('div','tg-dialog-foot');
      // The editor closes first so the outcome lands in the panel status line.
      if (explicit) { const remove=button(t('disconnect'),'danger',()=>{closeModal();link(a,b,false);});remove.disabled=![a,b].every(m=>can(m,'edit_links'));foot.append(remove); }
      if (!allowed || !explicit) { const connect=button(t('direct'),'primary',()=>{closeModal();link(a,b,true);});connect.disabled=![a,b].every(m=>can(m,'edit_links'));foot.append(connect); }
      pane.append(foot);focusFirst();
    }
    function nodeLabel(model) { return model.self ? selfLabel() : peerText(model.id); }
    // A two-box "from → to" picture used by the link editor and the wizard summary.
    function flow(from,to,arrow) {
      const wrap=el('div','tg-flow');
      [from,to].forEach((side,i)=>{
        if (i) wrap.append(el('span','tg-flow-arrow',arrow||'→'));
        const box=el('div','tg-flow-box');box.append(el('span','tg-flow-label',side[0]));if (side[1]) box.append(el('span','tg-flow-value',side[1]));wrap.append(box);
      });
      return wrap;
    }

    // ---- port-forward wizard: one question per step ----
    function wizardSteps(w) {
      // A preset from a peer's dialog already answers "what" and "with whom".
      const steps=w.fixed?[]:w.roomChoices.length>1?['room','type']:['type'];
      if (w.type==='propose') { if (!w.fixed&&peersFor(w.model).length!==1) steps.push('peer'); steps.push('remote','local'); }
      if (w.type==='connect') { if (!w.fixed) steps.push('service'); steps.push('local'); }
      if (w.type==='serve') { if (w.roomChoices.length>1) steps.push('publishRooms'); steps.push('serve'); }
      if (w.type) steps.push('confirm');
      return steps;
    }
    function peersFor(model) { return [...(roomModels.get(model.room)?.values() || [])].filter(m=>m.id!==model.id); }
    function servicesFor(model) {
      const out=[];
      peersFor(model).filter(m=>m.node).forEach(m=>m.node.forwards.filter(f=>f.direction==='serve').forEach(f=>{
        out.push({node:m.id,proto:f.proto,addr:f.addr,target:f.target.includes('@')?f.target:f.target+'@'+m.id});
      }));
      return out;
    }
    function showForward(model,preset) {
      wizard={model,roomChoices:[],publishRooms:[model.room],completedRooms:new Set(),type:'',peer:'',service:null,proto:'tcp',remote:'',local:'127.0.0.1:8080',addr:'127.0.0.1:8080',index:0,fixed:'',...preset};
      renderStep();
    }
    function go(delta) { wizard.index=Math.max(0,wizard.index+delta); renderStep(); }
    function choice(titleText,helpText,value,selected,action,mono) {
      const b=button('','tg-choice'+(selected?' tg-chosen':''),action);b.dataset.value=value;b.setAttribute('aria-pressed',selected?'true':'false');
      b.append(el('strong',mono?'tg-mono':'',titleText));if (helpText) b.append(el('small','',helpText));return b;
    }
    function addrInput(value,placeholder) {
      const input=el('input');input.type='text';input.value=value;input.placeholder=placeholder;input.required=true;input.autocomplete='off';input.spellcheck=false;
      return input;
    }
    function protoSwitch(w) {
      const group=el('div','tg-seg');group.setAttribute('role','radiogroup');group.setAttribute('aria-label',t('proto'));
      [['tcp','TCP'],['udp','UDP']].forEach(([value,text])=>{
        const label=el('label'),input=el('input');input.type='radio';input.name='tg-proto-'+dialogTitle.id;input.value=value;input.checked=w.proto===value;
        input.addEventListener('change',()=>{if(input.checked)w.proto=value;});label.append(input,el('span','',text));group.append(label);
      });
      return group;
    }
    function renderStep() {
      const w=wizard,model=w.model,steps=wizardSteps(w),step=steps[w.index];
      const pane=modal(t('addTitle'));pane.dataset.step=step;
      if (!model.self) pane.append(el('p','tg-dialog-node',peerText(model.id)));
      else if (w.fixed) pane.append(el('p','tg-dialog-node',fmt('toNode',{peer:peerText(w.fixed)})));
      if (w.type) pane.append(el('p','tg-step',t('step').replace('{n}',w.index+1).replace('{total}',steps.length)));
      const form=el('form','tg-wizard');form.noValidate=true;pane.append(form);
      const ask=key=>form.append(el('h4','tg-question',t(key)));
      const foot=el('div','tg-dialog-foot');
      let input=null,submitText=t('next'),onNext=null,nextButton=null;
      if (step==='room') {
        ask('pickRoom');
        w.roomChoices.forEach(room=>form.append(choice(room,'',room,model.room===room,()=>{
          const selected = selfIn(room);
          if (!selected?.node) { notice(t('unavailable'),true); return; }
          if (w.model.room!==room) Object.assign(w,{model:selected,peer:'',service:null,publishRooms:[room]});
          go(1);
        })));
      } else if (step==='publishRooms') {
        ask('publishRooms');
        const choices=el('div','tg-publish-rooms');
        for (const room of w.roomChoices) {
          const label=el('label'), input=el('input');
          input.type='checkbox'; input.value=room; input.checked=w.publishRooms.includes(room);
          input.addEventListener('change',()=>{
            w.publishRooms=[...choices.querySelectorAll('input:checked')].map(item=>item.value);
            nextButton.disabled=!w.publishRooms.length;
          });
          label.append(input,panel.roomChip(room)); choices.append(label);
        }
        form.append(choices);
        onNext=()=>{if(w.publishRooms.length)go(1);};
      } else if (step==='type') {
        ask('askType');
        const types=model.self?['propose','connect','serve']:['serve','connect'];
        const keys={propose:'typePropose',connect:'typeConnect',serve:'typeServe'};
        types.forEach(type=>form.append(choice(t(keys[type]),t(keys[type]+'Help'),type,w.type===type,()=>{
          if (w.type!==type) Object.assign(w,{type,peer:'',service:null,proto:'tcp'});
          go(1);
        })));
      } else if (step==='peer') {
        ask('askPeer');
        const peers=peersFor(model);
        if (!peers.length) form.append(el('p','tg-empty',t('noPeers')));
        peers.forEach(p=>{const name=peerName(p.id);form.append(choice(name||p.id,name?p.id:'',p.id,w.peer===p.id,()=>{w.peer=p.id;go(1);},true));});
      } else if (step==='service') {
        ask('askService');
        const services=servicesFor(model);
        if (!services.length) form.append(el('p','tg-empty',t('noService')));
        services.forEach(s=>form.append(choice(String(s.proto||'').toUpperCase()+'  '+s.addr,peerText(s.node),s.target,w.service?.target===s.target,()=>{w.service=s;w.proto=s.proto;go(1);},true)));
      } else if (step==='remote'||step==='local'||step==='serve') {
        const key={remote:'remote',local:'local',serve:'addr'}[step];
        ask({remote:'askRemote',local:'askLocal',serve:'askServe'}[step]);
        input=addrInput(w[key],step==='remote'?'127.0.0.1:22':'127.0.0.1:8080');input.setAttribute('aria-label',t({remote:'askRemote',local:'askLocal',serve:'askServe'}[step]));
        input.addEventListener('input',()=>{w[key]=input.value;if(step==='local')w.localEdited=true;});
        form.append(input);
        if (step!=='local') form.append(protoSwitch(w));
        form.append(el('p','tg-help',t({remote:'remoteHint',local:'localHint',serve:'serveHint'}[step])));
        // The local listener must be free on this machine: ask the daemon
        // while typing and keep Next disabled for a busy address.
        const portCheck=step==='local'?checkLocalPort(w,input,form,()=>nextButton):null;
        onNext=async()=>{
          const value=fullAddr(input.value);input.value=value;
          if (!ADDR.test(value)) { dialogStatus.textContent=t('badAddr');dialogStatus.classList.add('tg-error');input.setAttribute('aria-invalid','true');input.focus();return; }
          if (portCheck&&!(await portCheck())) { input.focus();return; }
          if (step==='remote'&&!w.localEdited) w.local=suggestLocal(value);
          w[key]=value;go(1);
        };
      } else if (step==='confirm') {
        ask('askConfirm');
        const proto=String(w.proto).toUpperCase(),self=nodeLabel(model);
        if (w.type==='propose') { const peer=w.peer||peersFor(model)[0]?.id||'';w.peer=peer;form.append(flow([self,w.local],[peerText(peer),w.remote])); }
        else if (w.type==='connect') form.append(flow([self,w.local],[peerText(w.service.node),w.service.addr]));
        else form.append(flow([self,w.addr],[t('published'),rooms.length>1?w.publishRooms.join(', '):'']));
        form.append(el('p','tg-summary-proto',t('proto')+': '+proto));
        if (w.type==='propose') form.append(el('p','tg-help',t('proposeNote')));
        submitText=t(w.type==='propose'?'sendProposal':'save');
        onNext=()=>submitForward(w);
      }
      if (w.index>0 && !w.completedRooms.size) foot.append(button(t('back'),'tg-back',()=>go(-1)));
      else if (w.fixed) foot.append(button(t('back'),'tg-back',()=>showNode(inRoom(w.fixed,model.room))));
      if (onNext) { nextButton=el('button','primary',submitText);nextButton.type='submit';nextButton.disabled=step==='publishRooms'&&!w.publishRooms.length;foot.append(nextButton); }
      form.append(foot);
      form.addEventListener('submit',e=>{e.preventDefault();if(onNext&&!busy)onNext();});
      focusFirst(input||(step==='confirm'?foot.querySelector('.primary'):null));
    }
    // Returns a re-check function resolving to false only when the daemon
    // reports the address unusable; a failed check never blocks the wizard
    // because the daemon refuses a busy port again on submit.
    function checkLocalPort(w,input,form,getNext) {
      const note=el('div','tg-port-note');note.setAttribute('role','status');form.append(note);
      let seq=0,timer=null,lastOk=true;
      const check=async()=>{
        const value=fullAddr(input.value),mine=++seq;
        if (!ADDR.test(value)) { note.replaceChildren();input.removeAttribute('aria-invalid');if(getNext())getNext().disabled=false;return true; }
        let result;
        try { result=await options.api('tunnel.port.check',{proto:w.proto,addr:value}); } catch (_) { return true; }
        if (mine!==seq||wizard!==w) return lastOk;
        lastOk=!(result&&result.available===false);
        note.replaceChildren();input.toggleAttribute('aria-invalid',!lastOk);
        if (getNext()) getNext().disabled=!lastOk;
        if (!lastOk) {
          const busy=String(result.error||'').includes('already in use');
          note.append(el('p','tg-error',busy?t('portBusy'):t('portUnusable')+': '+(result.error||'')));
          if (result.suggestion) note.append(button(t('useSuggestion').replace('{addr}',()=>result.suggestion),'tg-suggest',()=>{
            input.value=result.suggestion;w.local=result.suggestion;check();input.focus();
          }));
        }
        return lastOk;
      };
      input.addEventListener('input',()=>{clearTimeout(timer);timer=setTimeout(check,250);});
      check();
      return check;
    }
    function submitForward(w) {
      if (w.type==='propose') {
        perform(async()=>{
          const result=await options.api('tunnel.forward.propose',{proto:w.proto,local:w.local,remote:w.remote,peer_id:w.peer,room:w.model.room});
          closeModal();
          return (result&&result.message)||t('proposeSent');
        });
        return;
      }
      const addr=w.type==='serve'?w.addr:w.local,target=w.type==='connect'?w.service.target:'';
      perform(async()=>{
        const destinations = w.type==='serve' ? w.publishRooms : [w.model.room];
        try {
          for (const room of destinations) {
            if (w.completedRooms.has(room)) continue;
            const model = inRoom(w.model.id,room);
            if (!model?.node) throw new Error(t('unavailable'));
            await command(model,{type:'add_forward',direction:w.type,proto:w.proto,addr,target});
            w.completedRooms.add(room);
          }
        } catch (error) {
          if (w.completedRooms.size) {
            dialogBody.querySelector('.tg-back')?.remove();
            throw new Error(fmt('partialPublish',{rooms:[...w.completedRooms].join(', '),error:error.message||error}));
          }
          throw error;
        }
        closeModal();
      });
    }

    // ---- node settings: switches first, permissions one level deeper ----
    function showSettings(model) {
      const pane=modal(t('settings')); pane.dataset.room=model.room;
      selectRooms(pane,model.id,model.room,room=>{const self=selfIn(room);if(self?.node)showSettings(self);});
      pane.append(setting(model,'broadcast',t('broadcast'),t('broadcastHelp')),setting(model,'locked',t('lock'),t('lockHelp')));
      pane.append(choice(t('permissions'),t('permissionHelp'),'permissions',false,()=>showPermissions(model)));
      focusFirst(pane.querySelector('input'));
    }
    function setting(model,key,label,help) {
      const wrap=el('label','tg-setting'),text=el('span','tg-setting-text'),input=el('input');
      input.type='checkbox';input.checked=!!model.node[key];input.setAttribute('role','switch');
      const control=el('span','toggle-switch');control.append(input,el('span','slider'));
      text.append(el('strong','',label),el('small','',help));wrap.append(text,control);
      input.addEventListener('change',async()=>{
        const value=input.checked;input.checked=!!model.node[key];
        await perform(()=>command(model,key==='broadcast'?{type:'broadcast',enabled:value}:{type:'lock',locked:value}));
        const now=inRoom(model.id,model.room);if(now?.node){model=now;input.checked=!!now.node[key];}
      });
      return wrap;
    }
    function showPermissions(model) {
      const pane=modal(t('permissions')); pane.dataset.room=model.room;
      selectRooms(pane,model.id,model.room,room=>{const self=selfIn(room);if(self?.node)showPermissions(self);});
      pane.append(el('p','tg-help',t('permissionHelp')));
      const ids=[...new Set([...peersFor(model).map(m=>m.id),...Object.keys(model.node.permissions || {})])];
      const rows=el('div','tg-grant-list');pane.append(rows);
      ids.forEach(id=>permissionRow(rows,model,id));
      const form=el('form','tg-grant-add'),input=el('input');input.type='text';input.required=true;input.placeholder=t('peerId');input.setAttribute('aria-label',t('peerId'));
      const add=el('button','',t('grant'));add.type='submit';form.append(input,add);pane.append(form);
      form.addEventListener('submit',e=>{e.preventDefault();const id=input.value.trim();if(id&&id!==model.id&&!ids.includes(id)){ids.push(id);permissionRow(rows,model,id);input.value='';}});
      const foot=el('div','tg-dialog-foot');foot.append(button(t('back'),'tg-back',()=>showSettings(inRoom(model.id,model.room)||model)));pane.append(foot);
      focusFirst(pane.querySelector('input'));
    }
    function permissionRow(pane,model,id) {
      const row=el('fieldset','tg-grants');row.append(el('legend','tg-full-id',id));
      const grants={...(model.node.permissions?.[id]||{})};
      [['edit_links','links'],['add_forwards','addGrant'],['remove_forwards','removeGrant']].forEach(([key,label])=>{
        const wrap=el('label','switch-control'),input=el('input');input.type='checkbox';input.setAttribute('role','switch');input.checked=!!grants[key];
        const control=el('span','toggle-switch');control.append(input,el('span','slider'));wrap.append(el('span','',t(label)),control);row.append(wrap);
        input.addEventListener('change',()=>{const next={edit_links:!!grants.edit_links,add_forwards:!!grants.add_forwards,remove_forwards:!!grants.remove_forwards,[key]:input.checked};input.checked=!!grants[key];perform(async()=>{await command(model,{type:'permission',peer_id:id,permissions:next});Object.assign(grants,next);input.checked=!!next[key];});});
      });pane.append(row);
    }
    let rubber=null, suppressLinkUntil=0;
    function cancelLink() {
      drag=null;source=null;if(rubber)rubber.remove();rubber=null;markSource();
    }
    doc.addEventListener('pointermove',e=>{
      if(!drag)return;
      drag.moved ||= Math.hypot(e.clientX-drag.x,e.clientY-drag.y)>6;
      if(!drag.moved)return;
      source=drag.id;markSource();
      const from=layout.position(drag.id),to=layout.worldPoint(e);
      if(!from)return;
      if(!rubber)rubber=ns('line',{class:'tg-rubber'},svg.querySelector('.topology-viewport'));
      rubber.setAttribute('x1',from.x);rubber.setAttribute('y1',from.y);rubber.setAttribute('x2',to.x);rubber.setAttribute('y2',to.y);
    });
    doc.addEventListener('pointerup',e=>{
      if(!drag)return;const ended=drag;
      if(ended.moved){
        const target=doc.elementFromPoint(e.clientX,e.clientY)?.closest('[data-node-id]');
        cancelLink();suppressLinkUntil=win.performance.now()+400;
        if(target&&host.contains(target))linkNodes(modelById(ended.id),modelById(target.dataset.nodeId));
      } else drag=null;
    });
    svg.addEventListener('click',e=>{if(win.performance.now()<suppressLinkUntil){e.stopImmediatePropagation();e.preventDefault();}},true);
    doc.addEventListener('pointercancel',()=>{if(drag)cancelLink();});
    doc.addEventListener('keydown',e=>{
      if(e.key!=='Escape'||e.defaultPrevented)return;
      if(!overlay.hidden){e.preventDefault();e.stopImmediatePropagation();closeModal();}
      else if(source||drag){e.preventDefault();e.stopImmediatePropagation();cancelLink();notice('');}
    },true);
    const maximize=root.MistlTopology.createMaximize({document:doc,card:host,graph:svg,
      toggle:maximizeButton,layout,fitMax:2.2,renderIcon:expanded=>maximizeButton.replaceChildren(panel.icon(expanded?'restore':'maximize')),label:expanded=>t(expanded?'restore':'maximize')});

    // Localized text for a session notice that carries a machine-readable code
    // (the outcome of a proposal); anything else keeps the daemon's text.
    function noticeText(n) {
      const codes={proposal_denied:'nDenied',proposal_timeout:'nTimeout',proposal_peer_left:'nPeerLeft',proposal_failed:'nFailed',proposal_accepted:'nAccepted',proposal_add_failed:'nAddFailed'};
      if (!codes[n.code]) return String(n.text||'');
      return fmt(codes[n.code],{peer:peerText(n.peer_id||''),target:String(n.target||'').replace(/@[^@]*$/,''),local:n.detail||'',detail:n.detail||''});
    }
    // Shows each notice once as it appears (the first snapshot only sets the
    // baseline, so old notices are not replayed on page load). The answer to a
    // proposal -- denied, timed out, accepted -- thus never goes unnoticed.
    function announce(list) {
      list=Array.isArray(list)?list.filter(n=>n&&typeof n==='object'):[];
      const noticeKey=n=>JSON.stringify([n.room,n.timestamp_ms,n.text]);
      const keys=new Set(list.map(noticeKey));
      if (noticeSeen===null) { noticeSeen=keys; return; }
      list.forEach(n=>{
        if (noticeSeen.has(noticeKey(n))) return;
        const text=noticeText(n),bad=n.kind==='error';
        notice(text,bad);
        if (options.toast) options.toast(text,bad?'error':'success');
      });
      noticeSeen=keys;
    }
    // PeerMetrics in tunnel.status identifies individual serve/connect paths.
    // Unknown destinations and counter rollbacks only seed a new baseline.
    function animateTraffic(data) {
      const next=new Map();
      (data.forwards||[]).forEach(f=>{
        const metrics=f.peers?.length?f.peers:[{...f,peer_id:f.approval_peer_id||(f.direction==='connect'&&f.target?.includes('@')?f.target.slice(f.target.lastIndexOf('@')+1):'')}];
        metrics.forEach(p=>{
          const self=selfIn(f.room);
          if(!self||!p.peer_id||p.peer_id===self.id||!inRoom(p.peer_id,f.room))return;
          const key=JSON.stringify([statKey(f),p.peer_id]),last=traffic.get(key);
          const current={in:Number(p.bytes_in)||0,out:Number(p.bytes_out)||0,conns:Number(p.active_conns)||0};next.set(key,current);
          if(!last||current.in<last.in||current.out<last.out)return;
          const count=Math.max(1,current.conns-last.conns);
          if(current.out>last.out)layout.activity([self.id,p.peer_id],count,current.out-last.out);
          if(current.in>last.in)layout.activity([p.peer_id,self.id],count,current.in-last.in);
        });
      });
      traffic=next;
    }
    function render(data) {
      data = panel.normalize(data);
      if (snapshot?.rooms.length===1 && data.rooms.length===1 && snapshot.rooms[0].room!==data.rooms[0].room) {
        cancelLink(); closeModal(); signature=''; traffic.clear(); noticeSeen=null; layout.reset();
      }
      announce(data.notices); snapshot=data;
      fit.setAttribute('aria-label',t('fit'));fit.title=t('fit');
      maximize.refresh();
      if(!data.running)maximize.restore();
      viewport.hidden=!data.running;
      rooms = data.running ? data.rooms.filter(entry=>entry.running) : [];
      if (!rooms.length) {
        models=[];roomModels.clear();signature='';roomFrame=null;
        cancelLink();closeModal();traffic.clear();layout.reset();layout.isVisible();
        roomLayer.replaceChildren();wireLayer.replaceChildren();
        renderPeers(null,new Set());
        return;
      }
      if(!subscribed&&peersApi()&&typeof peersApi().subscribe==='function'){subscribed=true;peersApi().subscribe(()=>{signature='';if(snapshot)render(snapshot);});}

      const all=new Map(), pendingByRoom=new Map(), connected=new Set(), unresolved=new Set();
      roomModels=new Map();
      for (const {room,self_id,graph,peers} of rooms) {
        const pending=new Set([...data.pending_auth,...data.pending_forwards].filter(item=>item.room===room).map(item=>item.peer_id).filter(Boolean));
        pendingByRoom.set(room,pending);
        const members = new Map();
        roomModels.set(room,members);
        const add = (id,self,node) => {
          if (!id) return;
          const model={id,room,self,node:node ? {...node,links:node.links || [],
            forwards:(node.forwards || []).filter(f=>f&&typeof f.addr==='string'&&typeof f.target==='string')} : null};
          members.set(id,model);
          if (!all.has(id)) all.set(id,{id,self,node:null,memberships:[]});
          const aggregate = all.get(id);
          aggregate.node ||= model.node;
          aggregate.memberships.push(room);
        };
        add(self_id,true,graph?.policy ? {...graph.policy,forwards:data.forwards.filter(f=>f.room===room),
          outgoing:data.pending_outgoing.filter(f=>f.room===room)} : null);
        for (const m of graph?.nodes || []) if (!members.has(m.id)) add(m.id,false,m.node);
        for (const id of new Set([...(peers||[]),...pending])) if (!members.has(id)) add(id,false,null);
        for (const id of peers || []) connected.add(id);
        for (const id of pending) unresolved.add(id);
      }
      models=[...all.values()];
      if(source&&!modelById(source))cancelLink();
      if(dialogBody.dataset.room&&!roomModels.has(dialogBody.dataset.room))closeModal();
      if(wizard&&!roomModels.has(wizard.model.room))closeModal();
      const mappings=portMappings(),next=JSON.stringify([
        rooms.map(({room})=>[room,panel.roomColor(room)]),
        [...roomModels.values()].map(members=>[...members.values()].map(nodeSignature)),
        [...mappings],[...pendingByRoom].map(([room,ids])=>[room,[...ids]]),[...connected]
      ]),languageNow=doc.documentElement.lang;
      renderPeers({...data,peers:[...connected]},unresolved);
      updateRoomSelector();
      updateStats(data.forwards);
      if(next!==signature||languageNow!==language){
        signature=next;language=languageNow;drawGraph(mappings,unresolved,connected,pendingByRoom);
        if(nodeDetail){
          const model=inRoom(nodeDetail,dialogBody.dataset.room);
          if(!model)closeModal();
          else if(nodeSignature(model)!==detailSignature)showNode(model);
        }
      } else layout.update(graphSnapshot);
      layout.isVisible();animateTraffic(data);
    }
    return {render, cancelProposal, removeLocalForward: f => removeForward(selfIn(f.room || rooms[0]?.room),f),
      openAddForward: selected => {
        const eligible=rooms.map(entry=>entry.room).filter(room=>selfIn(room)?.node);
        const self=selfIn(eligible.includes(selected)?selected:eligible[0]);
        if (self?.node) showForward(self,{roomChoices:eligible});
        else notice(t('unavailable'),true);
      } };
  }
  root.MistlTunnelGraph={create};
})(window);
