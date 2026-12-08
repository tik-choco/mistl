// AI setup card (AI -> Tasks) and the Diagnostics panel, assembled with the
// whole dashboard: when the card appears, choosing a model, external
// connections OFF and model list failures; then each check on its own. The
// model is a fake endpoint behind the mocked daemon API; no real model runs.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
import { Window } from 'happy-dom';

const html = fs.readFileSync(new URL('../src/web/assets/index.html', import.meta.url), 'utf8');
const scripts = [...html.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/g)];
const catalogStart = html.indexOf('  var T = {');
const catalogs = vm.runInNewContext(html.slice(catalogStart, html.indexOf('  function detectBrowserLang()', catalogStart)) + '\nT;', {}, {timeout:1000});
const tr = (lang, key, vars = {}) => Object.entries(vars).reduce((s, [k, v]) => s.split('{' + k + '}').join(String(v)), catalogs[lang][key]);
const OFFLINE = 'external connections are OFF or switching; use mistl network on';
const build = {channel:'dev', version:'0.1.0', instance:'ai-setup-test', instance_id:'mistl-ai-setup-test', build_id:'ai-setup-build', mistlib_version:'0.6.2'};

// Fake model endpoint: what the daemon relays from an OpenAI-compatible server.
const endpoint = {reachable:false, models:[]};
function endpointModels() {
  if (!endpoint.reachable) return {models:[], live:false, error:'error sending request for url (http://127.0.0.1:11434/v1/models): connection refused'};
  return {models:endpoint.models.slice(), live:true};
}
const daemon = {pid:100, version:'0.1.0', uptime_secs:5, build, network:{enabled:false, state:'off', saved:true}};
const config = {identity:{display_name:'Tester'}, storage:{room_ids:[]}, stream:{}, chat_relay:{enabled:false, rooms:[]},
  ai:{request_timeout_secs:120, api_listen:'127.0.0.1:6478', default_ref:null, tts:null, stt:null, providers:[]},
  scheduler:{enabled:false}, bot:{enabled:false, pipelines:[]}, update:{}, ui:{enabled:true, listen:'127.0.0.1:6480'}};
const fixtures = {
  'store.ls': [], 'stream.status': {running:false}, 'ai.external.get': {registrations:[]}, 'ai.media.list': {jobs:[]},
  'mcp.pair.status': [], 'mcp.providers': [], 'mcp.audit': [],
  'ai.status': {providing:false, serving:false, rooms:[]},
  'topology.status': {self:{node_id:'did:key:self', did:'did:key:self', display_name:'Tester'}, rooms:[], peers:[], room_peers:[], modules:{}, stream:{running:false}},
  'profile.show': {did:'did:key:self', display_name:'Tester'}, 'chat.rooms': {enabled:false, rooms:[]},
  'store.sandbox.ls': {entries:[]}, 'store.folder-sync.ls': {syncs:[]}, 'store.browse-dirs': {default_export_dir:'/tmp', entries:[]},
  'sched.ls': {jobs:[]}, 'sched.logs': {runs:[]}, 'bot.list': {pipelines:[]}, 'bot.logs': {runs:[]}, 'bot.items': {items:[]},
  'bot.options': {rooms:[]}, 'update.status': {current:'0.1.0'}, 'tunnel.status': {running:false, peers:[], forwards:[]},
  'tunnel.room.list': {rooms:[]}, 'vm.list': {vms:[]}, 'vm.pool.status': {}, 'vm.doctor': {ready:true}, 'web.ls': {sites:[]},
};
const calls = [], intervals = [], errors = [];
// Replies for the next diag.* calls; a function may throw like a failed command.
const checks = {'diag.storage':[], 'diag.ai':[]};
async function handle(cmd, args) {
  const online = daemon.network.state === 'on';
  if (cmd === 'daemon.status') return daemon;
  if (cmd === 'config.show') return config;
  if (cmd === 'config.set') {
    const [section, ...keys] = args.path.split('.');
    let target = config[section];
    for (const key of keys.slice(0, -1)) target = target[key] ??= {};
    target[keys.at(-1)] = structuredClone(args.value);
    return {applies:section === 'ai' ? 'applied immediately' : 'daemon restart'};
  }
  if (checks[cmd]) return checks[cmd].shift()();
  if (cmd === 'ai.upstream_models') {
    if (!online) throw new Error(OFFLINE);
    return endpointModels();
  }
  if (!Object.hasOwn(fixtures, cmd)) throw new Error('no fixture for ' + cmd);
  return fixtures[cmd];
}
const jsonResponse = body => ({ok:true, status:200, json:async () => body, text:async () => JSON.stringify(body)});

const window = new Window({url:'http://127.0.0.1:6480/#panel-ai', settings:{disableJavaScriptEvaluation:true, disableJavaScriptFileLoading:true, disableCSSFileLoading:true}});
const {document} = window;
const reducedMotion = Object.assign(new window.EventTarget(), {matches:true});
const matchMedia = window.matchMedia.bind(window);
window.matchMedia = query => query === '(prefers-reduced-motion: reduce)' ? reducedMotion : matchMedia(query);
const onUnhandled = error => errors.push(error);
process.on('unhandledRejection', onUnhandled);
window.addEventListener('error', event => errors.push(event.error || event.message));
window.localStorage.setItem('mistl-lang', 'en');
window.localStorage.setItem('mistl-subtab-panel-ai', 'tasks');
window.mistlRuntime = build;
window.setInterval = (callback, ms) => { intervals.push({callback, ms}); return intervals.length; };
window.clearInterval = () => {};
window.confirm = () => true;
window.fetch = async (url, options = {}) => {
  const headers = options.headers || {};
  if (url === '/api/call') {
    assert.equal(headers['x-mistl-ui'], '1');
    const request = JSON.parse(options.body);
    calls.push(request);
    try { return jsonResponse({ok:true, data:structuredClone(await handle(request.cmd, request.args || {}))}); }
    catch (error) { return jsonResponse({ok:false, error:error.message}); }
  }
  assert.fail('unexpected request ' + url);
};
const flush = async () => {
  for (let round = 0; round < 4; round++) {
    await new Promise(resolve => setTimeout(resolve, 5));
    for (let i = 0; i < 25; i++) await new Promise(resolve => setImmediate(resolve));
  }
};
const $ = selector => document.querySelector(selector);
const setup = () => $('#ai-setup-state [data-ai-setup]');
const check = id => $('#panel-diagnostics [data-diag-check="' + id + '"]');
const runCheck = async id => { check(id).querySelector('[data-diag-run]').click(); await flush(); };
const checkState = id => check(id).querySelector('.diag-result').dataset.state;
const poll = async () => { window.__mistlViewSwitchUntil = 0; intervals.find(timer => timer.ms === 5000).callback(); await flush(); };
const reloadConfig = async () => { $('[data-target="settings"]').click(); await flush(); };
const input = (node, value) => { node.value = value; node.dispatchEvent(new window.Event('input', {bubbles:true})); };
const enter = node => node.dispatchEvent(new window.KeyboardEvent('keydown', {key:'Enter', bubbles:true}));
const count = cmd => calls.filter(call => call.cmd === cmd).length;

try {
  document.write(html.replace(/<script\b[^>]*>[\s\S]*?<\/script>/g, ''));
  for (const [, attrs, source] of scripts) {
    const src = attrs.match(/src="([^"]+)"/);
    window.eval(src ? fs.readFileSync(new URL('../src/web' + src[1], import.meta.url), 'utf8') : source);
  }
  await flush();
  assert.deepEqual(errors, [], 'page boots without runtime errors');

  // Shown while no default model resolves; external connections are OFF.
  assert.ok(setup(), 'the setup card is shown without a default model');
  assert.equal(setup().querySelector('h3').textContent, tr('en', 'aiSetup.title'));
  const netNotice = setup().querySelector('[data-ai-setup-notice="network"]');
  assert.ok(netNotice.textContent.includes(tr('en', 'aiSetup.net.why')), 'explains why AI needs external connections');
  assert.ok(netNotice.textContent.includes(tr('en', 'aiSetup.net.effect')), 'explains what turning them ON does');
  assert.ok(setup().querySelector('[data-ai-setup-add]'), 'the connection step offers Add connection');
  assert.ok(setup().textContent.includes(tr('en', 'aiSetup.modelWait')));
  netNotice.querySelector('[data-ai-setup-focus="net"]').click();
  assert.equal(document.activeElement, $('#network-toggle'), 'Show the switch focuses the existing switch');
  assert.equal(count('network.set'), 0, 'the card never switches external connections itself');

  // Add a connection from the guide with the existing popup, still OFF.
  setup().querySelector('[data-ai-setup-add]').click(); await flush();
  const popup = $('.ai-connection-overlay:not([hidden]) .ai-connection-popup:not(.ai-add-room)');
  assert.ok(popup, 'Add connection opens the existing connection popup');
  input(popup.querySelector('[data-connection-name]'), 'Local Ollama');
  input(popup.querySelector('[data-connection-url]'), 'http://127.0.0.1:11434/v1');
  enter(popup.querySelector('[data-connection-url]')); await flush();
  assert.equal(popup.hidden, true);
  assert.equal(config.ai.providers.length, 1);
  const local = config.ai.providers[0];
  assert.equal(local.base_url, 'http://127.0.0.1:11434/v1');
  assert.equal(setup().querySelector('[data-ai-setup-step="connection"]').dataset.done, 'true');
  const localBlock = () => setup().querySelector('[data-ai-setup-provider="' + local.id + '"]');
  assert.ok(localBlock().textContent.includes(tr('en', 'aiSetup.modelOffline')), 'OFF explains the list needs external connections');
  assert.equal(localBlock().querySelector('[data-ai-setup-error]'), null, 'OFF is not reported as an unreachable server');
  assert.equal(config.ai.default_ref, null);

  // The user turns external connections ON; the server is not running yet.
  daemon.network = {enabled:true, state:'on', saved:true};
  await poll();
  assert.equal(setup().querySelector('[data-ai-setup-notice="network"]'), null);
  let failure = localBlock().querySelector('[data-ai-setup-error="unreachable"]');
  assert.ok(failure, 'a failed list fetch says the server is unreachable');
  assert.ok(failure.textContent.includes(tr('en', 'aiSetup.error.unreachable', {provider:'Local Ollama'})));
  assert.ok(failure.textContent.includes(tr('en', 'aiSetup.error.unreachableNext')), 'and gives the next step');
  assert.ok(failure.textContent.includes('connection refused'), 'with the underlying error');
  assert.ok(localBlock().querySelector('#ai-setup-manual-0'), 'typing a model ID is offered as the fallback');
  assert.equal(localBlock().querySelector('select'), null);

  // Reachable, but nothing installed.
  endpoint.reachable = true;
  localBlock().querySelector('[data-ai-setup-focus="retry:' + local.id + '"]').click(); await flush();
  failure = localBlock().querySelector('[data-ai-setup-error="empty"]');
  assert.ok(failure, 'an empty list is reported separately');
  assert.ok(failure.textContent.includes(tr('en', 'aiSetup.error.empty', {provider:'Local Ollama'})));
  assert.ok(failure.textContent.includes(tr('en', 'aiSetup.error.emptyNext')));
  const manual = localBlock().querySelector('#ai-setup-manual-0');
  input(manual, '  typed-model  ');
  enter(manual); await flush();
  assert.deepEqual(config.ai.default_ref, {provider_id:local.id, model:'typed-model'}, 'manual model ID sets the default model');
  assert.equal(setup(), null, 'the setup card leaves once a default model resolves');
  assert.equal($('#ai-setup-state').hidden, true, 'nothing else takes its place');
  assert.equal(document.activeElement.id, 'settings-ai-default_ref-trigger', 'focus continues at the default model');

  // Back to no default model: the list now loads, and the manual field goes away.
  config.ai.default_ref = null;
  await reloadConfig();
  assert.ok(setup());
  endpoint.models = ['tiny-chat', 'tiny-chat-large'];
  localBlock().querySelector('[data-ai-setup-focus="retry:' + local.id + '"]').click(); await flush();
  assert.equal(localBlock().querySelector('[data-ai-setup-error]'), null);
  assert.equal(localBlock().querySelector('#ai-setup-manual-0'), null, 'manual entry is only a fallback');
  const select = localBlock().querySelector('#ai-setup-model-0');
  assert.deepEqual([...select.options].map(option => option.value), ['tiny-chat', 'tiny-chat-large']);
  select.value = 'tiny-chat-large'; select.dispatchEvent(new window.Event('change', {bubbles:true}));
  const writes = count('config.set');
  localBlock().querySelector('[data-ai-setup-focus="use:' + local.id + '"]').click(); await flush();
  assert.equal(count('config.set'), writes + 1, 'choosing writes only the default model');
  assert.deepEqual(config.ai.default_ref, {provider_id:local.id, model:'tiny-chat-large'});
  assert.equal(setup(), null);
  assert.ok($('#settings-ai-default_ref .ai-model-trigger').textContent.includes('tiny-chat-large'), 'the Tasks picker shows the choice');

  // Diagnostics: nothing runs by itself, and each check calls only its own command.
  $('a[href="#panel-diagnostics"]').click(); await flush();
  assert.ok($('#panel-diagnostics').classList.contains('active'));
  assert.equal(count('diag.storage') + count('diag.ai'), 0, 'checks wait for the user');
  assert.ok($('#panel-diagnostics #chk-dev-mode'), 'debug logs are next to the checks');
  const before = calls.length;
  checks['diag.storage'].push(() => ({check:'storage', ok:true, duration_ms:3, bytes:4096}));
  await runCheck('storage');
  assert.deepEqual(calls.slice(before).filter(call => /^(diag|store|ai\.chat)/.test(call.cmd)).map(call => call.cmd), ['diag.storage']);
  assert.equal(checkState('storage'), 'ok');
  assert.ok(check('storage').textContent.includes(tr('en', 'diag.ok', {ms:3})));
  assert.equal(checkState('ai'), '', 'another check keeps its own state');

  // One pending check cannot be started twice, and it does not block others.
  let finish;
  checks['diag.ai'].push(() => new Promise(resolve => { finish = resolve; }));
  await runCheck('ai'); await runCheck('ai');
  assert.equal(count('diag.ai'), 1);
  assert.equal(check('ai').querySelector('[data-diag-run]').textContent, tr('en', 'diag.running'));
  checks['diag.storage'].push(() => ({check:'storage', ok:false, duration_ms:1, reason:'failed', error:'writing <b>disk</b> full'}));
  await runCheck('storage');
  assert.equal(checkState('storage'), 'failed');
  assert.ok(check('storage').textContent.includes(tr('en', 'diag.storage.failed')));
  assert.ok(check('storage').textContent.includes('writing <b>disk</b> full'), 'errors are shown as text');
  finish({check:'ai', ok:true, duration_ms:20, reply_chars:2}); await flush();
  assert.equal(checkState('ai'), 'ok');

  // Every reason has its own next step; unknown reasons and failed commands still explain themselves.
  for (const reason of ['offline', 'not_configured', 'timeout', 'empty_reply', 'failed']) {
    checks['diag.ai'].push(() => ({check:'ai', ok:false, duration_ms:1, reason, error:'detail'}));
    await runCheck('ai');
    assert.ok(check('ai').textContent.includes(tr('en', 'diag.ai.' + reason)), reason);
  }
  checks['diag.ai'].push(() => ({check:'ai', ok:false, duration_ms:1, reason:'from_the_future', error:'detail'}));
  await runCheck('ai');
  assert.ok(check('ai').textContent.includes(tr('en', 'diag.ai.failed')));
  checks['diag.ai'].push(() => { throw new Error('unknown command: diag.ai'); });
  await runCheck('ai');
  assert.ok(check('ai').textContent.includes(tr('en', 'diag.unavailable')));
  assert.ok(check('ai').textContent.includes('unknown command: diag.ai'));

  for (const [lang, button] of [['ja', 'lang-ja-btn'], ['zh', 'lang-zh-btn'], ['en', 'lang-en-btn']]) {
    document.getElementById(button).click(); await flush();
    assert.equal(check('storage').querySelector('h3').textContent, tr(lang, 'diag.storage.title'));
    assert.ok(check('storage').textContent.includes(tr(lang, 'diag.failed')), 'results follow the language');
  }
  assert.equal(count('network.set'), 0);
  check('ai').querySelector('.row button:not([data-diag-run])').click(); await flush();
  assert.ok($('#panel-ai').classList.contains('active'));
  assert.deepEqual(errors, [], 'no runtime errors');
  console.log('PASS: AI setup card (conditions, model choice, external connections OFF, list failures) and independent diagnostics (success, failures, busy, languages)');
} finally {
  process.removeListener('unhandledRejection', onUnhandled);
  await window.happyDOM.close();
}
