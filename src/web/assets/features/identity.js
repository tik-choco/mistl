/* Linked browser identities. The shell supplies transport; secrets stay in the wizard. */
(function (global) {
  'use strict';
  const words = {
    en: {
      title: 'Linked apps', help: 'Browser apps paired here are recognised as the same person.',
      pair: 'Pair a browser app', delegations: 'Delegations', empty: 'No apps linked yet.',
      more: 'More', manual: 'Delegate manually', backup: 'Back up identity', import: 'Import identity',
      copy: 'Copy', copied: 'Copied', refresh: 'Refresh', close: 'Close', next: 'Next', back: 'Back', done: 'Done',
      lifetime: 'How long should each renewal last?',
      lifetimeHelp: 'The link renews automatically while the app keeps connecting. To end it, revoke the device in the list of linked apps.',
      days: '{n} days', automatic: 'Automatic',
      codeTitle: 'Enter this code in the app', codeHelp: 'Enter this code in the app’s “Pair with mistl” screen.',
      countdown: 'Code expires in {time}', paired: 'App linked', app: 'App', leaf: 'Browser DID',
      expired: 'Expired', cancelled: 'Pairing cancelled', expiredHelp: 'This code has expired.', again: 'Try again',
      legacy: 'Old delegation: no longer accepted, link again', revoked: 'Revoked', restored: 'Reconnected', expires: 'Expires', leafTitle: 'Which browser DID do you want to link?',
      invalidLeaf: 'Enter a did:key browser identity.', result: 'Delegation ready',
      backupWarning: 'This file and its passphrase are your identity. Keep both safe and store them separately.',
      passTitle: 'Choose a backup passphrase', passHint: 'Use at least 8 characters.',
      passLabel: 'Passphrase', confirmTitle: 'Confirm your passphrase', confirmLabel: 'Repeat passphrase',
      passShort: 'Use at least 8 characters.', passMismatch: 'The passphrases do not match.',
      download: 'Download backup', downloaded: 'Encrypted backup downloaded',
      importTitle: 'Choose an identity file', json: 'Paste identity JSON', file: 'Or choose a JSON file',
      invalidJson: 'Choose or paste a valid identity JSON object.', tooLarge: 'Identity files must be smaller than 1 MiB.',
      unlockTitle: 'Unlock this identity file', validate: 'Check identity',
      confirmImport: 'Replace this identity?', current: 'Current DID', newDid: 'New DID', none: 'None',
      importWarning: 'Your node ID will change. The old key will be backed up. Restart mistl to use the imported identity.',
      replace: 'Import this identity', same: 'This is already your identity. No changes were made.',
      imported: 'Identity imported', backupDir: 'Old identity backup', restart: 'Restart now',
      restartHelp: 'Restart mistl to use this identity.', restarting: 'Restarting mistl… Reload this page once it is ready.',
      error: 'The request failed. Try again.', secretError: 'Could not process the identity. Check the file or passphrase and try again.',
      copyError: 'Could not copy. Select and copy the text manually.',
      noSpare: 'No spare key', plainKey: 'Key not protected', create: 'Create', later: 'Later',
      spareTitle: 'Choose a spare key passphrase', spareWhy: 'A spare key lets you take over if this key is lost.',
      spareSave: 'Save the file, then pick it here. Keep it off this computer.', spareFile: 'Saved spare key file',
      spareCheck: 'Check file', spareDone: 'Spare key set', spareDid: 'Spare DID', rootDid: 'Root DID (write it down)',
      takeover: 'Take over with a spare key', takeoverFile: 'Spare key file', previous: 'Previous root DID',
      preview: 'Preview', stops: 'The previous root stops for good. This cannot be undone.', takeNow: 'Take over',
      takenOver: 'Taken over', takenRestart: 'Restart mistl, then create a new spare key and restore your devices.',
      oldDevices: 'Devices of the previous root', restoreSelected: 'Restore selected', noRecord: 'No record of the previous root is here. Check its DID carefully.',
      reopenTitle: 'Waiting to reopen tunnel access', kind: 'Kind', lastValid: 'Last usable', comesBack: 'Comes back',
      approve: 'Approve', deny: 'Deny', revoke: 'Revoke', revokeTitle: 'Revoke this device?',
      revokeWarning: 'This cannot be undone. The device is never trusted again.',
      join: 'Join another mistl', joinCode: 'Pairing code shown by the root mistl', joinUses: 'What may this mistl do as you?',
      tunnelHint: 'tunnel: this machine can open tunnels as you (the root must allow it too).',
      joining: 'Waiting for the root mistl…', joined: 'Joined', root: 'Root DID', memberOf: 'This mistl is a device of',
      useRoot: 'Pair and delegate on the root mistl.', joinFailed: 'Could not join. Check the code and try again.',
      joinConfirm: 'Join anyway?', joinDevices: 'These devices of this mistl are not revoked. They stay tied to its own DID and need pairing with the root.',
      joinReplace: 'This mistl already belongs to', joinAnyway: 'Join'
    },
    ja: {
      title: '連携アプリ', help: 'ここで連携したブラウザーアプリは、同じユーザーとして認識されます。',
      pair: 'ブラウザーアプリと連携', delegations: '委任一覧', empty: '連携したアプリはまだありません。',
      more: 'その他', manual: '手動で委任', backup: 'ID をバックアップ', import: 'ID をインポート',
      copy: 'コピー', copied: 'コピーしました', refresh: '更新', close: '閉じる', next: '次へ', back: '戻る', done: '完了',
      lifetime: '更新 1 回分の有効期間は？',
      lifetimeHelp: 'アプリがつながる間は自動で更新され、連携は続きます。終えるには、連携アプリの一覧で端末を失効してください。',
      days: '{n} 日', automatic: '自動',
      codeTitle: 'アプリにこのコードを入力', codeHelp: 'アプリの「mistl と連携」画面にこのコードを入力してください。',
      countdown: 'コードの有効期限まで {time}', paired: 'アプリを連携しました', app: 'アプリ', leaf: 'ブラウザーの DID',
      expired: '期限切れ', cancelled: '連携をキャンセルしました', expiredHelp: 'このコードは期限切れです。', again: 'やり直す',
      legacy: '旧形式の委任：受け付けられません。もう一度連携してください', revoked: '失効', restored: '復帰', expires: '有効期限', leafTitle: '連携するブラウザーの DID は？',
      invalidLeaf: 'did:key 形式のブラウザー ID を入力してください。', result: '委任を発行しました',
      backupWarning: 'このファイルとパスフレーズは、あなたの ID そのものです。別々の安全な場所に保管してください。',
      passTitle: 'バックアップ用のパスフレーズは？', passHint: '8 文字以上で入力してください。',
      passLabel: 'パスフレーズ', confirmTitle: 'パスフレーズを確認', confirmLabel: 'もう一度入力',
      passShort: '8 文字以上で入力してください。', passMismatch: 'パスフレーズが一致しません。',
      download: 'バックアップをダウンロード', downloaded: '暗号化したバックアップをダウンロードしました',
      importTitle: 'ID ファイルを選択', json: 'ID の JSON を貼り付け', file: 'または JSON ファイルを選択',
      invalidJson: '有効な ID の JSON オブジェクトを選択または貼り付けてください。', tooLarge: 'ID ファイルは 1 MiB 未満にしてください。',
      unlockTitle: 'ID ファイルのパスフレーズは？', validate: 'ID を確認',
      confirmImport: 'この ID に切り替えますか？', current: '現在の DID', newDid: '新しい DID', none: 'なし',
      importWarning: 'ノード ID が変わります。古い鍵はバックアップされます。インポートした ID を使うには mistl の再起動が必要です。',
      replace: 'この ID をインポート', same: 'すでにこの ID を使用しています。変更はありません。',
      imported: 'ID をインポートしました', backupDir: '古い ID のバックアップ先', restart: '今すぐ再起動',
      restartHelp: 'この ID を使うには mistl を再起動してください。', restarting: 'mistl を再起動しています。準備ができたらページを再読み込みしてください。',
      error: '処理に失敗しました。再試行してください。', secretError: 'ID を処理できませんでした。ファイルやパスフレーズを確認して再試行してください。',
      copyError: 'コピーできませんでした。テキストを選択して手動でコピーしてください。',
      noSpare: '予備鍵がありません', plainKey: '鍵は保護なし', create: '作成', later: 'あとで',
      spareTitle: '予備鍵のパスフレーズは？', spareWhy: '予備鍵があれば、この鍵を失っても引き継げます。',
      spareSave: 'ファイルを保存してから、ここで選んでください。この PC 以外に保管してください。', spareFile: '保存した予備鍵ファイル',
      spareCheck: 'ファイルを確認', spareDone: '予備鍵を設定しました', spareDid: '予備鍵の DID', rootDid: 'root の DID（控えてください）',
      takeover: '予備鍵で引き継ぐ', takeoverFile: '予備鍵ファイル', previous: '前の root の DID',
      preview: '内容を確認', stops: '前の root は完全に停止します。元に戻せません。', takeNow: '引き継ぐ',
      takenOver: '引き継ぎました', takenRestart: 'mistl を再起動してから、新しい予備鍵を作り、端末を復帰させてください。',
      oldDevices: '前の root の端末', restoreSelected: '選んだ端末を復帰', noRecord: '前の root の記録がありません。DID をよく確認してください。',
      reopenTitle: 'tunnel の再開を待っている端末', kind: '種類', lastValid: '最後に使えた日時', comesBack: '戻る範囲',
      approve: '承認', deny: '拒否', revoke: '端末を失効', revokeTitle: 'この端末を失効しますか？',
      revokeWarning: 'この操作は取り消せません。この端末は二度と信頼されません。',
      join: '別の mistl に参加', joinCode: 'root の mistl に表示されたコード', joinUses: 'この mistl に任せる操作は？',
      tunnelHint: 'tunnel: この端末があなたとして tunnel を開けます（root 側の許可も必要）。',
      joining: 'root の mistl を待っています…', joined: '参加しました', root: 'root の DID', memberOf: 'この mistl の参加先',
      useRoot: '連携と委任は root の mistl で行ってください。', joinFailed: '参加できませんでした。コードを確認して再試行してください。',
      joinConfirm: 'このまま参加しますか？', joinDevices: '次の端末は失効されません。この mistl の DID に結び付いたままなので、root とのペアリングが必要です。',
      joinReplace: '現在の参加先', joinAnyway: '参加する'
    }
  };

  function mount(host, options) {
    const doc = host.ownerDocument;
    const call = options.call;
    let did = '', delegations = [], wizard = null, destroyed = false, refreshing = false, pairingBusy = false;
    function lang() { return options.lang ? options.lang() : doc.documentElement.lang; }
    function t(key, vars) {
      let text = (words[lang()] || words.en)[key] || words.en[key] || key;
      Object.keys(vars || {}).forEach(function (key) { text = text.split('{' + key + '}').join(String(vars[key])); });
      return text;
    }
    function el(tag, cls, text) {
      const node = doc.createElement(tag);
      if (cls) node.className = cls;
      if (text != null) node.textContent = text;
      return node;
    }
    function label(node, key, vars) {
      node.dataset.identityText = key; node.identityVars = vars; node.textContent = t(key, vars); return node;
    }
    function button(key, fn, cls) {
      const node = label(el('button', cls), key); node.type = 'button';
      node.addEventListener('click', fn); return node;
    }
    function paragraph(parent, key, cls) { const node = label(el('p', cls), key); parent.append(node); return node; }
    function message(target, text) { target.textContent = text; target.hidden = !text; }
    function shortDid(value) { return value.length > 30 ? value.slice(0, 18) + '…' + value.slice(-8) : value; }
    async function copy(value, node, error) {
      try { await global.navigator.clipboard.writeText(value); label(node, 'copied'); }
      catch (_) { message(error, t('copyError')); }
    }
    function date(value) {
      const parsed = new Date(value);
      return Number.isNaN(parsed.getTime()) ? '—' : parsed.toLocaleString(lang() || 'en');
    }
    const card = el('div', 'identity-card');
    const heading = el('div', 'identity-heading');
    heading.append(label(el('h3'), 'title'));
    const refreshButton = label(button('refresh', refresh), 'refresh'); heading.append(refreshButton);
    card.append(heading, label(el('p', 'identity-muted'), 'help'));
    const didRow = el('div', 'identity-did-row'), didText = el('code', 'identity-did');
    const notice = el('p', 'identity-error'); notice.hidden = true; notice.setAttribute('role', 'status');
    const copyDid = label(button('copy', function () { copy(did, copyDid, notice); }), 'copy'); copyDid.disabled = true;
    didRow.append(didText, copyDid); card.append(didRow);
    const spareMark = el('div', 'identity-spare'); spareMark.hidden = true;
    spareMark.append(label(el('span', 'identity-muted'), 'noSpare'), button('create', function () { open('spare'); }));
    card.append(spareMark);
    const plainMark = el('div', 'identity-spare'); plainMark.hidden = true;
    plainMark.append(label(el('span', 'identity-muted'), 'plainKey'), el('code', null, 'mistl key protect'));
    card.append(plainMark);
    const pairButton = label(button('pair', function () { open('pair'); }, 'primary'), 'pair'); card.append(pairButton);
    const reopen = el('div', 'identity-delegations'); card.append(reopen);
    const listHeading = el('div', 'identity-heading identity-list-heading');
    listHeading.append(label(el('h4'), 'delegations')); card.append(listHeading);
    const list = el('div', 'identity-delegations'); card.append(list);
    const more = el('details', 'identity-more'), actions = el('div', 'identity-actions');
    more.append(label(el('summary'), 'more'));
    ['manual', 'backup', 'import', 'takeover', 'join'].forEach(function (kind) {
      actions.append(label(button(kind, function () { open(kind); }), kind));
    });
    const oldDevices = el('fieldset', 'identity-fields'); oldDevices.hidden = true;
    more.append(actions, oldDevices); card.append(more, notice); host.append(card);

    // Remote sessions may not read the state: the spare key parts stay hidden then.
    async function optional(cmd) {
      try { return await call(cmd, {}); } catch (_) { return null; }
    }
    async function refreshSpare() {
      const state = await optional('key.state');
      const own = state && !state.blocked ? state.own : null;
      const listed = own && own.predecessor ? await optional('key.succeed.devices') : null;
      const protection = await optional('key.protection');
      if (destroyed) return;
      plainMark.hidden = !protection || !protection.did || protection.protected === true;
      spareMark.hidden = !own || own.spare !== 'missing' || !!memberOf;
      renderOldDevices((listed && listed.devices) || []);
    }
    function renderOldDevices(devices) {
      oldDevices.replaceChildren(); oldDevices.hidden = !devices.length;
      if (!devices.length) return;
      oldDevices.append(label(el('legend'), 'oldDevices'));
      const boxes = devices.map(function (device) {
        const choice = el('label', 'identity-choice'), box = el('input'); box.type = 'checkbox'; box.value = device.did;
        const name = el('code', 'identity-leaf', shortDid(device.did)); name.title = device.did;
        choice.append(box, name, el('small', 'identity-muted', device.kind + ' · ' + date(device.added)));
        oldDevices.append(choice); return box;
      });
      const restore = button('restoreSelected', async function () {
        const chosen = boxes.filter(function (box) { return box.checked; }).map(function (box) { return box.value; });
        if (!chosen.length) return;
        restore.disabled = true; message(notice, '');
        try { await call('key.succeed.restore', { devices: chosen }); await refresh(); }
        catch (_) { message(notice, t('error')); }
        finally { restore.disabled = false; }
      });
      oldDevices.append(restore);
    }
    const manualButton = actions.firstChild;
    const member = el('div', 'identity-detail'), memberRoot = el('code'); member.hidden = true;
    member.append(label(el('span', 'identity-muted'), 'memberOf'), memberRoot, label(el('small', 'identity-muted'), 'useRoot'));
    card.insertBefore(member, pairButton);
    let memberOf = '';
    function showMember(value) {
      memberOf = value || ''; memberRoot.textContent = memberOf; member.hidden = !memberOf;
      pairButton.disabled = !!memberOf || pairingBusy; manualButton.disabled = !!memberOf;
    }

    function renderList() {
      list.replaceChildren();
      if (!delegations.length) { paragraph(list, 'empty', 'identity-muted'); return; }
      const offered = new Set();
      delegations.forEach(function (item) {
        const row = el('div', 'identity-delegation'), leaf = String(item.aud || '');
        const name = el('code', 'identity-leaf', shortDid(leaf)); name.title = leaf; name.tabIndex = 0; row.append(name);
        if (item.legacy) row.append(label(el('span', 'identity-expired'), 'legacy'));
        else if (item.revoked_at) row.append(label(el('span', 'identity-expired'), 'revoked'));
        else if (item.expired || item.exp <= Date.now()) row.append(label(el('span', 'identity-expired'), 'expired'));
        row.append(el('small', 'identity-muted', (item.use ? item.use + ' · ' : '') + t('expires') + ': ' + date(item.exp)
          + (item.restored_at ? ' · ' + t('restored') + ': ' + date(item.restored_at) : '')));
        // Once per device, not once per grant.
        if (!item.legacy && !item.revoked_at && !offered.has(leaf)) {
          offered.add(leaf); row.append(button('revoke', function () { open('revoke', leaf); }));
        }
        list.append(row);
      });
    }
    let requests = [], shown = '', deciding = false;
    function renderRequests() {
      reopen.replaceChildren();
      if (!requests.length) return;
      reopen.append(label(el('h4'), 'reopenTitle'));
      requests.forEach(function (item) {
        const row = el('div', 'identity-delegation'), device = String(item.did || '');
        row.append(el('code', 'identity-leaf', device));
        row.append(el('small', 'identity-muted', t('kind') + ': ' + item.kind + ' · ' + t('lastValid') + ': ' + date(item.last_valid_at)));
        row.append(el('small', 'identity-muted', t('comesBack') + ': ' + item.use + ' ' + (item.actions || []).join(', ')
          + ' · ' + item.resource + ' · ' + Math.round(item.lifetime_ms / 360000) / 10 + ' h'));
        ['approve', 'deny'].forEach(function (verb) {
          row.append(button(verb, async function () {
            if (deciding) return;
            deciding = true; message(notice, '');
            try { await call('key.reopen.' + verb, { id: item.id }); }
            catch (error) { message(notice, String(error && error.message || t('error'))); }
            finally { deciding = false; }
            await pollRequests();
            if (verb === 'approve') await loadDelegations();
          }));
        });
        reopen.append(row);
      });
    }
    async function pollRequests() {
      let next = [];
      // Refused for remote dashboard sessions: show nothing there.
      try { next = (await call('key.reopen.list', {})).requests || []; } catch (_) {}
      if (destroyed) return;
      const key = JSON.stringify(next);
      // Redraw only on change, so that buttons keep their focus.
      if (key !== shown) { shown = key; requests = next; renderRequests(); }
    }
    async function loadDelegations() {
      try {
        const rows = await call('key.delegations', {});
        if (!destroyed && Array.isArray(rows)) { delegations = rows; renderList(); }
      } catch (_) { message(notice, t('error')); }
    }
    function revokeStep(w, device) {
      step(w, 'revokeTitle'); detail(w, 'leaf', device); paragraph(w.body, 'revokeWarning', 'identity-warning');
      form(w, 'revoke', async function () {
        await call('key.revoke-device', { did: device });
        close(); await loadDelegations(); await pollRequests();
      }, null);
      focus(w);
    }
    async function refresh() {
      if (refreshing || destroyed) return;
      refreshing = true; refreshButton.disabled = true; message(notice, '');
      try {
        const result = await Promise.all([call('key.did', {}), call('key.delegations', {})]);
        if (destroyed) return;
        did = String(result[0].did || ''); didText.textContent = did; copyDid.disabled = !did;
        showMember(result[0].member_of);
        delegations = Array.isArray(result[1]) ? result[1] : []; renderList();
        await refreshSpare();
        await pollRequests();
      } catch (_) { message(notice, t('error')); }
      finally { refreshing = false; refreshButton.disabled = false; }
    }

    function stopTimers(w) { clearTimeout(w.poll); clearInterval(w.tick); }
    async function cancelPair(w) {
      try { await call('key.pair.cancel', {}); }
      catch (_) { if (!destroyed) message(notice, t('error')); }
      finally { pairingBusy = false; pairButton.disabled = !!memberOf; }
    }
    function close() {
      const w = wizard; if (!w) return;
      wizard = null; stopTimers(w); w.closed = true;
      w.data = null; w.passphrase = ''; w.dialog.querySelectorAll('input, textarea').forEach(function (input) { input.value = ''; });
      if (w.waiting && w.kind === 'join') { w.waiting = false; call('key.join.cancel', {}).catch(function () {}); }
      if (w.waiting) { w.waiting = false; pairingBusy = true; pairButton.disabled = true; cancelPair(w); }
      w.dialog.close(); w.dialog.remove();
      if (w.opener && w.opener.isConnected) w.opener.focus();
    }
    function open(kind, device) {
      if (wizard || (kind === 'pair' && pairingBusy)) return;
      const dialog = el('dialog', 'identity-dialog'); dialog.setAttribute('aria-labelledby', 'identity-wizard-title');
      const header = el('div', 'identity-heading'), title = el('h3'); title.id = 'identity-wizard-title';
      const dismiss = button('close', close, 'identity-dismiss'); dismiss.removeAttribute('data-identity-text');
      dismiss.textContent = '×'; dismiss.setAttribute('aria-label', t('close'));
      header.append(title, dismiss);
      const body = el('div', 'identity-body'), error = el('p', 'identity-error'); error.hidden = true; error.setAttribute('role', 'alert');
      dialog.append(header, body, error); doc.body.append(dialog);
      wizard = { kind: kind, dialog: dialog, title: title, body: body, error: error, ttl: '', leaf: '',
        passphrase: '', data: null, waiting: false, closed: false, busy: false, opener: doc.activeElement };
      dialog.addEventListener('cancel', function (event) { event.preventDefault(); close(); });
      dialog.addEventListener('click', function (event) {
        if (event.target !== dialog) return;
        const r = dialog.getBoundingClientRect();
        if (event.clientX < r.left || event.clientX > r.right || event.clientY < r.top || event.clientY > r.bottom) close();
      });
      dialog.showModal();
      if (kind === 'pair') lifetime(wizard);
      if (kind === 'manual') leafStep(wizard);
      if (kind === 'backup') backupPass(wizard);
      if (kind === 'import') importSource(wizard);
      if (kind === 'spare') sparePass(wizard);
      if (kind === 'takeover') takeoverSource(wizard);
      if (kind === 'revoke') revokeStep(wizard, device);
      if (kind === 'join') joinStep(wizard);
    }
    function step(w, key) {
      label(w.title, key); w.body.replaceChildren(); message(w.error, '');
      w.body.setAttribute('aria-busy', 'false');
    }
    function focus(w) { const input = w.body.querySelector('input, textarea, select, button'); if (input) input.focus(); }
    function form(w, submitKey, action, back) {
      const node = el('form', 'identity-form'), fields = el('div', 'identity-fields'), footer = el('div', 'identity-actions');
      if (back) footer.append(button('back', back));
      const submit = label(el('button', 'primary'), submitKey); submit.type = 'submit'; footer.append(submit);
      node.append(fields, footer); w.body.append(node);
      node.addEventListener('submit', function (event) { event.preventDefault(); run(w, action); });
      return fields;
    }
    async function run(w, action) {
      if (w.busy || w.closed) return;
      w.busy = true; message(w.error, ''); w.body.setAttribute('aria-busy', 'true');
      const buttons = Array.from(w.body.querySelectorAll('button')); buttons.forEach(function (b) { b.disabled = true; });
      try { await action(); }
      catch (_) { if (!w.closed) message(w.error, t(['backup', 'import', 'spare', 'takeover'].includes(w.kind) ? 'secretError' : 'error')); }
      finally {
        w.busy = false; w.body.setAttribute('aria-busy', 'false'); buttons.forEach(function (b) { b.disabled = false; });
      }
    }
    function inputField(parent, key, type, value) {
      const wrap = el('label', 'identity-field'), input = el(type === 'textarea' ? 'textarea' : 'input');
      wrap.append(label(el('span'), key)); if (type !== 'textarea') input.type = type;
      input.value = value || ''; input.autocomplete = 'off'; input.spellcheck = false;
      wrap.append(input); parent.append(wrap); return input;
    }
    // The validity of one grant, not the end of the link: the daemon renews it
    // while the app keeps connecting. Only a period the user picked is sent;
    // such a grant does not come back by itself once it has expired.
    function lifetimeArg(w) { return w.ttl ? { ttl: w.ttl } : {}; }
    function lifetime(w) {
      step(w, 'lifetime'); paragraph(w.body, 'lifetimeHelp', 'identity-muted');
      w.firstPairing = !delegations.length;
      const fields = form(w, 'next', async function () {
        w.ttl = fields.querySelector('input:checked').value;
        if (w.kind === 'pair') await startPair(w);
        else {
          const result = await call('key.delegate', Object.assign({ leaf: w.leaf }, lifetimeArg(w)));
          if (w.closed) return;
          step(w, 'result'); const json = JSON.stringify(result, null, 2);
          w.body.append(el('pre', 'identity-json', json));
          const copyResult = button('copy', function () { copy(json, copyResult, w.error); });
          w.body.append(copyResult, button('done', close)); refresh(); focus(w);
        }
      }, w.kind === 'manual' ? function () { leafStep(w); } : null);
      [0, 1, 7, 14].forEach(function (days) {
        const choice = el('label', 'identity-choice'), radio = el('input'); radio.type = 'radio';
        radio.name = 'identity-ttl'; radio.value = days ? days + 'd' : ''; radio.checked = radio.value === w.ttl;
        choice.append(radio, label(el('span'), days ? 'days' : 'automatic', { n: days })); fields.append(choice);
      }); focus(w);
    }
    async function startPair(w) {
      pairingBusy = true; pairButton.disabled = true;
      let result;
      try {
        result = await call('key.pair.start', lifetimeArg(w));
        if (w.closed) { await cancelPair(w); return; }
      } finally { pairingBusy = false; pairButton.disabled = false; }
      w.waiting = true; w.expires = result.expires_at;
      step(w, 'codeTitle');
      const code = String(result.formatted_code || result.code || '');
      w.body.append(el('div', 'identity-pair-code', code));
      const copyCode = button('copy', function () { copy(code, copyCode, w.error); }); w.body.append(copyCode);
      paragraph(w.body, 'codeHelp', 'identity-muted');
      const countdown = el('p', 'identity-countdown'); w.body.append(countdown);
      function tick() {
        const seconds = Math.max(0, Math.ceil((Date.parse(w.expires) - Date.now()) / 1000));
        countdown.textContent = Number.isFinite(seconds) ? t('countdown', { time: Math.floor(seconds / 60) + ':' + String(seconds % 60).padStart(2, '0') }) : '';
      }
      tick(); w.tick = setInterval(tick, 1000);
      async function poll() {
        if (w.closed || !w.waiting) return;
        try {
          const status = await call('key.pair.status', {});
          if (w.closed || !w.waiting) return;
          message(w.error, '');
          if (status.status === 'issued') {
            w.waiting = false; stopTimers(w); step(w, 'paired');
            detail(w, 'app', status.app || '—'); detail(w, 'leaf', status.leaf || '—');
            w.body.append(button('done', close, 'primary')); refresh(); focus(w);
            if (w.firstPairing) offerSpare(w);
            return;
          }
          if (status.status === 'expired' || status.status === 'cancelled' || status.status === 'none') {
            w.waiting = false; stopTimers(w); step(w, status.status === 'cancelled' ? 'cancelled' : 'expired');
            if (status.status !== 'cancelled') paragraph(w.body, 'expiredHelp');
            w.body.append(button('again', function () { lifetime(w); }, 'primary')); focus(w); return;
          }
        } catch (_) { if (!w.closed) message(w.error, t('error')); }
        if (!w.closed && w.waiting) w.poll = setTimeout(poll, 1500);
      }
      w.poll = setTimeout(poll, 1500); focus(w);
    }
    function detail(w, key, value) {
      const field = el('div', 'identity-detail'); field.append(label(el('span', 'identity-muted'), key), el('code', null, String(value)));
      w.body.append(field);
    }
    function leafStep(w) {
      step(w, 'leafTitle');
      const fields = form(w, 'next', function () {
        w.leaf = input.value.trim();
        if (!/^did:key:z[1-9A-HJ-NP-Za-km-z]+$/.test(w.leaf)) { message(w.error, t('invalidLeaf')); input.focus(); return; }
        lifetime(w);
      });
      const input = inputField(fields, 'leaf', 'text', w.leaf); input.required = true; focus(w);
    }
    function joinStep(w) {
      step(w, 'join');
      const fields = form(w, 'next', async function () {
        const uses = Array.from(fields.querySelectorAll('input[type=checkbox]:checked')).map(function (box) { return box.value; });
        if (!uses.length) return;
        w.join = { code: code.value.trim(), uses: uses }; await startJoin(w, false);
      });
      const code = inputField(fields, 'joinCode', 'text'); code.required = true;
      paragraph(fields, 'joinUses');
      ['chat', 'profile', 'ai', 'escrow', 'tunnel'].forEach(function (use) {
        const choice = el('label', 'identity-choice'), box = el('input'); box.type = 'checkbox';
        box.value = use; box.checked = use !== 'tunnel'; choice.append(box, el('span', null, use)); fields.append(choice);
      });
      paragraph(fields, 'tunnelHint', 'identity-muted'); focus(w);
    }
    async function startJoin(w, confirm) {
      const result = await call('key.join.start', Object.assign({ confirm: confirm }, w.join));
      if (w.closed) { if (result.status === 'waiting') await call('key.join.cancel', {}); return; }
      if (result.status === 'confirm') {
        step(w, 'joinConfirm');
        if (result.member_of) detail(w, 'joinReplace', result.member_of);
        if (result.devices.length) {
          paragraph(w.body, 'joinDevices', 'identity-warning');
          result.devices.forEach(function (device) { w.body.append(el('code', 'identity-leaf', device)); });
        }
        form(w, 'joinAnyway', function () { return startJoin(w, true); }, function () { joinStep(w); });
        focus(w); return;
      }
      w.waiting = true; w.join = null; step(w, 'joining');
      async function poll() {
        if (w.closed || !w.waiting) return;
        try {
          const status = await call('key.join.status', {});
          if (w.closed || !w.waiting) return;
          if (status.status !== 'waiting') {
            w.waiting = false; stopTimers(w);
            if (status.status === 'joined') {
              step(w, 'joined'); detail(w, 'root', status.root); w.body.append(button('done', close, 'primary')); refresh();
            } else {
              step(w, 'join'); paragraph(w.body, 'joinFailed', 'identity-error');
              w.body.append(button('again', function () { joinStep(w); }, 'primary'));
            }
            focus(w); return;
          }
        } catch (_) { if (!w.closed) message(w.error, t('error')); }
        if (!w.closed && w.waiting) w.poll = setTimeout(poll, 1500);
      }
      w.poll = setTimeout(poll, 1500);
    }
    function backupPass(w) {
      w.passphrase = ''; step(w, 'passTitle'); paragraph(w.body, 'backupWarning', 'identity-warning');
      const fields = form(w, 'next', function () {
        if (Array.from(input.value).length < 8) { message(w.error, t('passShort')); input.focus(); return; }
        w.passphrase = input.value; input.value = ''; backupConfirm(w);
      });
      const input = inputField(fields, 'passLabel', 'password'); input.required = true; input.autocomplete = 'new-password';
      paragraph(fields, 'passHint', 'identity-muted'); focus(w);
    }
    function backupConfirm(w) {
      step(w, 'confirmTitle');
      const fields = form(w, 'download', async function () {
        if (input.value !== w.passphrase) { message(w.error, t('passMismatch')); input.focus(); return; }
        const result = await call('key.export', { passphrase: w.passphrase });
        input.value = ''; w.passphrase = '';
        if (w.closed) return;
        const blob = new Blob([JSON.stringify(result.envelope, null, 2) + '\n'], { type: 'application/json' });
        const url = URL.createObjectURL(blob), link = el('a'); link.href = url;
        link.download = 'mistl-identity-' + String(result.did).replace(/^did:key:z/, '').slice(0, 8) + '.json';
        doc.body.append(link); link.click(); link.remove(); setTimeout(function () { URL.revokeObjectURL(url); }, 1000);
        step(w, 'downloaded'); paragraph(w.body, 'backupWarning', 'identity-warning'); w.body.append(button('done', close, 'primary')); focus(w);
      }, function () { backupPass(w); });
      const input = inputField(fields, 'confirmLabel', 'password'); input.required = true; input.autocomplete = 'new-password'; focus(w);
    }
    function importSource(w) {
      w.data = null; w.passphrase = ''; step(w, 'importTitle');
      const fields = form(w, 'next', async function () {
        if (input.value.length >= 1024 * 1024) { message(w.error, t('tooLarge')); return; }
        let data;
        try { data = JSON.parse(input.value); } catch (_) { message(w.error, t('invalidJson')); return; }
        if (!data || typeof data !== 'object' || Array.isArray(data)) { message(w.error, t('invalidJson')); return; }
        w.data = data;
        if (Object.prototype.hasOwnProperty.call(data, 'cipherText')) { input.value = ''; file.value = ''; importPass(w); }
        else await checkImport(w);
      });
      const input = inputField(fields, 'json', 'textarea'); input.rows = 7;
      const file = inputField(fields, 'file', 'file'); file.accept = '.json,application/json';
      file.addEventListener('change', function () {
        const selected = file.files[0];
        if (!selected) return;
        run(w, async function () {
          if (selected.size >= 1024 * 1024) { message(w.error, t('tooLarge')); return; }
          const text = await selected.text(); if (!w.closed) input.value = text;
        });
      }); focus(w);
    }
    function importPass(w) {
      step(w, 'unlockTitle');
      const fields = form(w, 'validate', async function () { w.passphrase = input.value; await checkImport(w); }, function () { importSource(w); });
      const input = inputField(fields, 'passLabel', 'password'); input.required = true; focus(w);
    }
    function importArgs(w) {
      const args = { data: w.data }; if (w.passphrase) args.passphrase = w.passphrase; return args;
    }
    async function checkImport(w) {
      const result = await call('key.import', Object.assign(importArgs(w), { dry_run: true }));
      if (w.closed) return;
      if (!result.changed) {
        w.data = null; w.passphrase = ''; step(w, 'import'); paragraph(w.body, 'same'); w.body.append(button('done', close, 'primary')); focus(w); return;
      }
      step(w, 'confirmImport'); detail(w, 'current', result.previous_did || t('none')); detail(w, 'newDid', result.did);
      paragraph(w.body, 'importWarning', 'identity-warning');
      form(w, 'replace', async function () {
        const imported = await call('key.import', Object.assign(importArgs(w), { force: true }));
        w.data = null; w.passphrase = '';
        if (w.closed) return;
        step(w, 'imported'); detail(w, 'newDid', imported.did);
        if (imported.backup_dir) detail(w, 'backupDir', imported.backup_dir);
        if (imported.restart_required) {
          paragraph(w.body, 'restartHelp', 'identity-warning');
          const restart = button('restart', function () {
            run(w, async function () {
              await call('daemon.restart', {}); if (w.closed) return;
              step(w, 'imported'); paragraph(w.body, 'restarting'); w.body.append(button('done', close)); focus(w);
            });
          }, 'primary'); w.body.append(restart);
        }
        w.body.append(button('done', close)); focus(w);
      }, function () { importSource(w); }); focus(w);
    }
    async function offerSpare(w) {
      const state = await optional('key.state');
      if (w.closed || !state || state.blocked || !state.own || state.own.spare !== 'missing') return;
      paragraph(w.body, 'spareWhy', 'identity-muted');
      w.body.append(button('create', function () { w.kind = 'spare'; sparePass(w); }));
    }
    function laterButton(w) { w.body.append(button('later', close)); }
    function sparePass(w) {
      w.passphrase = ''; step(w, 'spareTitle'); paragraph(w.body, 'spareWhy', 'identity-muted');
      const fields = form(w, 'next', function () {
        if (Array.from(input.value).length < 8) { message(w.error, t('passShort')); input.focus(); return; }
        w.passphrase = input.value; input.value = ''; spareConfirm(w);
      });
      const input = inputField(fields, 'passLabel', 'password'); input.required = true; input.autocomplete = 'new-password';
      paragraph(fields, 'passHint', 'identity-muted'); laterButton(w); focus(w);
    }
    function download(name, did, envelope) {
      const blob = new Blob([JSON.stringify(envelope, null, 2) + '\n'], { type: 'application/json' });
      const url = URL.createObjectURL(blob), link = el('a'); link.href = url;
      link.download = name + String(did).replace(/^did:key:z/, '').slice(0, 8) + '.json';
      doc.body.append(link); link.click(); link.remove(); setTimeout(function () { URL.revokeObjectURL(url); }, 1000);
    }
    function spareConfirm(w) {
      step(w, 'confirmTitle');
      const fields = form(w, 'download', async function () {
        if (input.value !== w.passphrase) { message(w.error, t('passMismatch')); input.focus(); return; }
        const result = await call('key.next.create', { passphrase: w.passphrase });
        input.value = '';
        if (w.closed) return;
        download('mistl-spare-', result.did, result.envelope); spareCheck(w);
      }, function () { sparePass(w); });
      const input = inputField(fields, 'confirmLabel', 'password'); input.required = true; input.autocomplete = 'new-password';
      laterButton(w); focus(w);
    }
    async function readFile(input) {
      const file = input.files[0];
      if (!file || file.size >= 1024 * 1024) return null;
      return file.text();
    }
    function spareCheck(w) {
      step(w, 'spareFile'); paragraph(w.body, 'spareSave', 'identity-warning');
      const fields = form(w, 'spareCheck', async function () {
        const data = await readFile(input);
        if (!data) { message(w.error, t('secretError')); return; }
        const result = await call('key.next.confirm', { data: data, passphrase: w.passphrase });
        w.passphrase = ''; input.value = '';
        if (w.closed) return;
        step(w, 'spareDone'); detail(w, 'spareDid', result.did); detail(w, 'rootDid', result.root);
        w.body.append(button('done', close, 'primary')); refresh(); focus(w);
      });
      const input = inputField(fields, 'spareFile', 'file'); input.accept = '.json,application/json'; input.required = true;
      laterButton(w); focus(w);
    }
    function takeoverSource(w) {
      w.data = null; w.passphrase = ''; step(w, 'takeover');
      const fields = form(w, 'preview', async function () {
        const data = await readFile(file);
        if (!data) { message(w.error, t('secretError')); return; }
        const args = { data: data, passphrase: pass.value, previous: previous.value.trim() };
        const plan = await call('key.succeed', Object.assign({ dry_run: true }, args));
        if (w.closed) return;
        w.data = data; w.passphrase = pass.value; pass.value = ''; file.value = '';
        takeoverConfirm(w, args.previous, plan);
      });
      const file = inputField(fields, 'takeoverFile', 'file'); file.accept = '.json,application/json'; file.required = true;
      const pass = inputField(fields, 'passLabel', 'password'); pass.required = true;
      const previous = inputField(fields, 'previous', 'text'); previous.required = true;
      focus(w);
    }
    function takeoverConfirm(w, previous, plan) {
      step(w, 'takeover'); detail(w, 'previous', previous); detail(w, 'newDid', plan.did);
      (plan.devices || []).forEach(function (device) {
        w.body.append(el('p', 'identity-muted', shortDid(device.did) + (device.kind ? ' · ' + device.kind : '')
          + (device.revoked != null ? ' · ' + t('revoked') : '')));
      });
      if ((plan.warnings || []).length) paragraph(w.body, 'noRecord', 'identity-warning');
      paragraph(w.body, 'stops', 'identity-warning');
      form(w, 'takeNow', async function () {
        const result = await call('key.succeed', { data: w.data, passphrase: w.passphrase, previous: previous, confirm: true });
        w.data = null; w.passphrase = '';
        if (w.closed) return;
        step(w, 'takenOver'); detail(w, 'newDid', result.did);
        if (result.restart_required) {
          paragraph(w.body, 'takenRestart', 'identity-warning');
          w.body.append(button('restart', function () {
            run(w, async function () {
              await call('daemon.restart', {}); if (w.closed) return;
              step(w, 'takenOver'); paragraph(w.body, 'restarting'); w.body.append(button('done', close)); focus(w);
            });
          }, 'primary'));
        }
        w.body.append(button('done', close)); focus(w);
      }, function () { takeoverSource(w); }); focus(w);
    }
    const observer = new MutationObserver(function () {
      [card, wizard && wizard.dialog].filter(Boolean).forEach(function (root) {
        root.querySelectorAll('[data-identity-text]').forEach(function (node) { node.textContent = t(node.dataset.identityText, node.identityVars); });
      });
      if (wizard) wizard.dialog.querySelector('.identity-dismiss').setAttribute('aria-label', t('close'));
      renderList(); renderRequests();
    });
    observer.observe(doc.documentElement, { attributes: true, attributeFilter: ['lang'] });
    renderList();
    const requestTimer = setInterval(function () {
      if (panel && panel.classList.contains('active') && doc.visibilityState === 'visible') pollRequests();
    }, 5000);
    // Load only on entry to Profile; opening another panel never creates an identity.
    const panel = host.closest('.panel');
    const panelObserver = new MutationObserver(function () { if (panel.classList.contains('active')) refresh(); });
    if (panel) { panelObserver.observe(panel, { attributes: true, attributeFilter: ['class'] }); if (panel.classList.contains('active')) refresh(); }
    return { refresh: refresh, destroy: function () { destroyed = true; clearInterval(requestTimer); close(); observer.disconnect(); panelObserver.disconnect(); host.replaceChildren(); } };
  }
  global.MistlIdentity = { mount: mount };
})(window);
