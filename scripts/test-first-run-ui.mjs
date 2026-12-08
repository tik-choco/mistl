// First-run guide in AI -> Tasks, assembled with the whole dashboard: when the
// guide appears, choosing a model, external connections OFF, model list
// failures, summary failures and re-running the sample. The model is a fake
// OpenAI-compatible endpoint behind the mocked daemon API; no real model runs.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
import { Window } from 'happy-dom';

const html = fs.readFileSync(new URL('../src/web/assets/index.html', import.meta.url), 'utf8');
const scripts = [...html.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/g)];
const catalogStart = html.indexOf('  var T = {');
const catalogs = vm.runInNewContext(html.slice(catalogStart, html.indexOf('  function detectBrowserLang()', catalogStart)) + '\nT;', {}, {timeout:1000});
const tr = (lang, key, vars = {}) => Object.entries(vars).reduce((s, [k, v]) => s.split('{' + k + '}').join(String(v)), catalogs[lang][key]);
const NOTES = ['desk-garden.md', 'reading-corner.md', 'weekend-plan.md'];
const MARK = '<!-- MISTL sample note (fictional) -->\n';
const note = name => fs.readFileSync(new URL('../examples/first-run/' + name, import.meta.url), 'utf8');
const OFFLINE = 'external connections are OFF or switching; use mistl network on';
const build = {channel:'dev', version:'0.1.0', instance:'first-run-test', instance_id:'mistl-first-run-test', build_id:'first-run-build', mistlib_version:'0.6.2'};

// Fake model endpoint: what the daemon relays from an OpenAI-compatible server.
const endpoint = {reachable:false, models:[], failure:null, chats:[], version:1};
function endpointModels() {
  if (!endpoint.reachable) return {models:[], live:false, error:'error sending request for url (http://127.0.0.1:11434/v1/models): connection refused'};
  return {models:endpoint.models.slice(), live:true};
}
function endpointChat(prompt) {
  endpoint.chats.push(prompt);
  if (!endpoint.reachable) throw new Error('ai: error sending request for url (http://127.0.0.1:11434/v1/chat/completions): connection refused');
  if (endpoint.failure) throw new Error(endpoint.failure);
  if (prompt.includes('What is the first Saturday task?')) return {content:'Make new labels for the desk garden first.', via:'http', provider:'local'};
  return {content:'- v' + endpoint.version + ': make new garden labels first on Saturday\n- move the heavy books and check the shelf\n- the bookmark can wait until Sunday', via:'http', provider:'local'};
}

// Storage keyed by content, like the daemon's index (re-storing identical bytes updates in place).
const store = [{cid:'bmine', name:'my-notes.md', size:5, stored_at:'2026-12-01T00:00:00.000Z'}];
const blobs = new Map([['bmine', 'mine\n']]);
let clock = Date.parse('2026-12-07T00:00:00Z');
const cidOf = text => { let h = 7; for (const ch of text) h = (h * 31 + ch.codePointAt(0)) >>> 0; return 'b' + h.toString(16) + 'x' + text.length; };
function storePut(name, text) {
  const cid = cidOf(text), size = Buffer.byteLength(text);
  blobs.set(cid, text);
  const entry = {cid, name, size, stored_at:new Date(clock += 1000).toISOString()};
  const index = store.findIndex(existing => existing.cid === cid);
  if (index >= 0) store[index] = entry; else store.push(entry);
  return {cid, name, size};
}
const storeLs = () => store.slice().sort((a, b) => b.stored_at.localeCompare(a.stored_at));

const daemon = {pid:100, version:'0.1.0', uptime_secs:5, build, network:{enabled:false, state:'off', saved:true}};
const config = {identity:{display_name:'Tester'}, storage:{room_ids:[]}, stream:{}, chat_relay:{enabled:false, rooms:[]},
  ai:{request_timeout_secs:120, api_listen:'127.0.0.1:6478', default_ref:null, tts:null, stt:null, providers:[]},
  scheduler:{enabled:false}, bot:{enabled:false, pipelines:[]}, update:{}, ui:{enabled:true, listen:'127.0.0.1:6480'}};
const fixtures = {
  'stream.status': {running:false}, 'ai.external.get': {registrations:[]}, 'ai.media.list': {jobs:[]},
  'mcp.pair.status': [], 'mcp.providers': [], 'mcp.audit': [],
  'ai.status': {providing:false, serving:false, rooms:[]},
  'topology.status': {self:{node_id:'did:key:self', did:'did:key:self', display_name:'Tester'}, rooms:[], peers:[], room_peers:[], modules:{}, stream:{running:false}},
  'profile.show': {did:'did:key:self', display_name:'Tester'}, 'chat.rooms': {enabled:false, rooms:[]},
  'store.sandbox.ls': {entries:[]}, 'store.folder-sync.ls': {syncs:[]}, 'store.browse-dirs': {default_export_dir:'/tmp', entries:[]},
  'sched.ls': {jobs:[]}, 'sched.logs': {runs:[]}, 'bot.list': {pipelines:[]}, 'bot.logs': {runs:[]}, 'bot.items': {items:[]},
  'bot.options': {rooms:[]}, 'update.status': {current:'0.1.0'}, 'tunnel.status': {running:false, peers:[], forwards:[]},
  'tunnel.room.list': {rooms:[]}, 'vm.list': {vms:[]}, 'vm.pool.status': {}, 'vm.doctor': {ready:true}, 'web.ls': {sites:[]},
};
const calls = [], uploads = [], downloads = [], intervals = [], errors = [];
let restarts = 0;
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
  if (cmd === 'daemon.restart') { restarts++; daemon.pid++; return {restarting:true}; }
  if (cmd === 'store.ls') return storeLs();
  if (cmd === 'ai.upstream_models' || cmd === 'ai.chat') {
    if (!online) throw new Error(OFFLINE);
    return cmd === 'ai.chat' ? endpointChat(args.prompt) : endpointModels();
  }
  if (!Object.hasOwn(fixtures, cmd)) throw new Error('no fixture for ' + cmd);
  return fixtures[cmd];
}
const jsonResponse = body => ({ok:true, status:200, json:async () => body, text:async () => JSON.stringify(body)});
const textResponse = (status, body) => ({ok:status < 300, status, text:async () => body, json:async () => JSON.parse(body)});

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
  if (url === '/api/store/upload') {
    assert.equal(options.method, 'POST');
    assert.equal(headers['x-mistl-ui'], '1');
    assert.equal(headers['x-mistl-instance'], build.instance_id + '/' + build.build_id, 'uploads identify their page');
    const name = decodeURIComponent(headers['x-file-name']);
    uploads.push({name, body:options.body});
    return jsonResponse({ok:true, data:storePut(name, options.body)});
  }
  if (url.startsWith('/api/store/download?cid=')) {
    const cid = decodeURIComponent(url.slice('/api/store/download?cid='.length));
    downloads.push(cid);
    return blobs.has(cid) ? textResponse(200, blobs.get(cid)) : textResponse(404, JSON.stringify({ok:false, error:'not found'}));
  }
  const sample = /^\/assets\/samples\/first-run\/([a-z-]+\.md)$/.exec(url);
  if (sample) return textResponse(200, note(sample[1]));
  assert.fail('unexpected request ' + url);
};
const flush = async () => {
  for (let round = 0; round < 4; round++) {
    await new Promise(resolve => setTimeout(resolve, 5));
    for (let i = 0; i < 25; i++) await new Promise(resolve => setImmediate(resolve));
  }
};
const $ = selector => document.querySelector(selector);
const setup = () => $('#ai-setup-state [data-first-run="setup"]');
const sample = () => $('#ai-setup-state [data-first-run="sample"]');
const sampleStep = id => sample().querySelector('[data-first-run-step="' + id + '"]');
const action = id => sample().querySelector('[data-first-run-action="' + id + '"]');
const waitKey = id => sampleStep(id).querySelector('[data-first-run-wait]')?.getAttribute('data-first-run-wait') || '';
const poll = async () => { window.__mistlViewSwitchUntil = 0; intervals.find(timer => timer.ms === 5000).callback(); await flush(); };
const reloadConfig = async () => { $('[data-target="settings"]').click(); await flush(); };
const input = (node, value) => { node.value = value; node.dispatchEvent(new window.Event('input', {bubbles:true})); };
const enter = node => node.dispatchEvent(new window.KeyboardEvent('keydown', {key:'Enter', bubbles:true}));
const count = cmd => calls.filter(call => call.cmd === cmd).length;
const sampleEntries = () => store.filter(entry => entry.name.startsWith('mistl-sample-'));

try {
  document.write(html.replace(/<script\b[^>]*>[\s\S]*?<\/script>/g, ''));
  for (const [, attrs, source] of scripts) {
    const src = attrs.match(/src="([^"]+)"/);
    window.eval(src ? fs.readFileSync(new URL('../src/web' + src[1], import.meta.url), 'utf8') : source);
  }
  await flush();
  assert.deepEqual(errors, [], 'page boots without runtime errors');
  const bootWrites = count('config.set');

  // Shown while no default model resolves; external connections are OFF.
  assert.ok(setup(), 'the setup guide is shown without a default model');
  assert.equal(setup().querySelector('h3').textContent, tr('en', 'firstRun.setup.title'));
  const netNotice = setup().querySelector('[data-first-run-notice="network"]');
  assert.ok(netNotice.textContent.includes(tr('en', 'firstRun.net.why')), 'explains why AI needs external connections');
  assert.ok(netNotice.textContent.includes(tr('en', 'firstRun.net.effect')), 'explains what turning them ON does');
  assert.ok(setup().querySelector('[data-first-run-add]'), 'the connection step offers Add connection');
  assert.ok(setup().textContent.includes(tr('en', 'firstRun.setup.modelWait')));
  assert.equal(action('save').disabled, false, 'saving the notes works before a model is chosen');
  assert.equal(action('summary').disabled, true);
  assert.equal(waitKey('summary'), 'firstRun.wait.model');
  netNotice.querySelector('[data-first-run-focus="net"]').click();
  assert.equal(document.activeElement, $('#network-toggle'), 'Show the switch focuses the existing switch');
  assert.equal(count('network.set'), 0, 'the guide never switches external connections itself');

  // Step 1 offline: three sample files, re-runnable, user files untouched.
  action('save').click(); await flush();
  assert.deepEqual(uploads.map(upload => upload.name), NOTES.map(name => 'mistl-sample-' + name));
  uploads.forEach((upload, i) => assert.equal(upload.body, MARK + note(NOTES[i]), 'uploads the example note with the sample marker'));
  assert.equal(sampleStep('save').dataset.done, 'true');
  assert.equal(sampleStep('save').querySelectorAll('[data-first-run-file]').length, 3);
  action('save').click(); await flush();
  assert.equal(uploads.length, 6);
  assert.equal(sampleEntries().length, 3, 're-saving the notes does not duplicate them');
  assert.deepEqual(store.find(entry => entry.cid === 'bmine'), {cid:'bmine', name:'my-notes.md', size:5, stored_at:'2026-12-01T00:00:00.000Z'});
  assert.equal(blobs.get('bmine'), 'mine\n', 'existing data is untouched');
  assert.equal(count('config.set'), bootWrites, 'the sample does not write settings');
  assert.equal(waitKey('summary'), 'firstRun.wait.model');

  // Add a connection from the guide with the existing popup, still OFF.
  setup().querySelector('[data-first-run-add]').click(); await flush();
  const popup = $('.ai-connection-overlay:not([hidden]) .ai-connection-popup:not(.ai-add-room)');
  assert.ok(popup, 'Add connection opens the existing connection popup');
  input(popup.querySelector('[data-connection-name]'), 'Local Ollama');
  input(popup.querySelector('[data-connection-url]'), 'http://127.0.0.1:11434/v1');
  enter(popup.querySelector('[data-connection-url]')); await flush();
  assert.equal(popup.hidden, true);
  assert.equal(config.ai.providers.length, 1);
  const local = config.ai.providers[0];
  assert.equal(local.base_url, 'http://127.0.0.1:11434/v1');
  assert.equal(setup().querySelector('[data-first-run-step="connection"]').dataset.done, 'true');
  const localBlock = () => setup().querySelector('[data-first-run-provider="' + local.id + '"]');
  assert.ok(localBlock().textContent.includes(tr('en', 'firstRun.setup.modelOffline')), 'OFF explains the list needs external connections');
  assert.equal(localBlock().querySelector('[data-first-run-error]'), null, 'OFF is not reported as an unreachable server');
  assert.equal(config.ai.default_ref, null);

  // The user turns external connections ON; the server is not running yet.
  daemon.network = {enabled:true, state:'on', saved:true};
  await poll();
  assert.equal(setup().querySelector('[data-first-run-notice="network"]'), null);
  let failure = localBlock().querySelector('[data-first-run-error="unreachable"]');
  assert.ok(failure, 'a failed list fetch says the server is unreachable');
  assert.ok(failure.textContent.includes(tr('en', 'firstRun.error.unreachable', {provider:'Local Ollama'})));
  assert.ok(failure.textContent.includes(tr('en', 'firstRun.error.unreachableNext')), 'and gives the next step');
  assert.ok(failure.textContent.includes('connection refused'), 'with the underlying error');
  assert.ok(localBlock().querySelector('#first-run-manual-0'), 'typing a model ID is offered as the fallback');
  assert.equal(localBlock().querySelector('select'), null);

  // Reachable, but nothing installed.
  endpoint.reachable = true;
  localBlock().querySelector('[data-first-run-focus="retry:' + local.id + '"]').click(); await flush();
  failure = localBlock().querySelector('[data-first-run-error="empty"]');
  assert.ok(failure, 'an empty list is reported separately');
  assert.ok(failure.textContent.includes(tr('en', 'firstRun.error.empty', {provider:'Local Ollama'})));
  assert.ok(failure.textContent.includes(tr('en', 'firstRun.error.emptyNext')));
  const manual = localBlock().querySelector('#first-run-manual-0');
  input(manual, '  typed-model  ');
  enter(manual); await flush();
  assert.deepEqual(config.ai.default_ref, {provider_id:local.id, model:'typed-model'}, 'manual model ID sets the default model');
  assert.equal(setup(), null, 'the setup guide leaves once a default model resolves');

  // Back to no default model: the list now loads, and the manual field goes away.
  config.ai.default_ref = null;
  await reloadConfig();
  assert.ok(setup());
  endpoint.models = ['tiny-chat', 'tiny-chat-large'];
  localBlock().querySelector('[data-first-run-focus="retry:' + local.id + '"]').click(); await flush();
  assert.equal(localBlock().querySelector('[data-first-run-error]'), null);
  assert.equal(localBlock().querySelector('#first-run-manual-0'), null, 'manual entry is only a fallback');
  const select = localBlock().querySelector('#first-run-model-0');
  assert.deepEqual([...select.options].map(option => option.value), ['tiny-chat', 'tiny-chat-large']);
  select.value = 'tiny-chat-large'; select.dispatchEvent(new window.Event('change', {bubbles:true}));
  const writes = count('config.set');
  localBlock().querySelector('[data-first-run-focus="use:' + local.id + '"]').click(); await flush();
  assert.equal(count('config.set'), writes + 1, 'choosing writes only the default model');
  assert.deepEqual(config.ai.default_ref, {provider_id:local.id, model:'tiny-chat-large'});
  assert.equal(setup(), null);
  assert.ok($('#settings-ai-default_ref .ai-model-trigger').textContent.includes('tiny-chat-large'), 'the Tasks picker shows the choice');
  assert.equal(sample().querySelector('[data-first-run-notice="hosted"]'), null, 'a loopback server needs no sending notice');
  const aiSettings = structuredClone(config.ai);

  // Step 2: the model fails, then the server is down, then it works.
  assert.equal(action('summary').disabled, false);
  endpoint.failure = 'upstream returned 404 Not Found: model "tiny-chat-large" not found';
  action('summary').click(); await flush();
  failure = sampleStep('summary').querySelector('[data-first-run-error="model"]');
  assert.ok(failure, 'a failed reply is reported as a model failure');
  assert.ok(failure.textContent.includes(tr('en', 'firstRun.error.model', {provider:'Local Ollama'})));
  assert.ok(failure.textContent.includes(tr('en', 'firstRun.error.modelNext')));
  assert.ok(failure.querySelector('[data-first-run-open="model"]') && failure.querySelector('[data-first-run-open="connections"]'));
  assert.equal(uploads.filter(upload => upload.name === 'mistl-sample-summary.md').length, 0, 'nothing is stored on failure');
  endpoint.failure = null; endpoint.reachable = false;
  failure.querySelector('[data-first-run-focus="retry-step"]').click(); await flush();
  assert.ok(sampleStep('summary').querySelector('[data-first-run-error="unreachable"]'), 'an unreachable server is reported as such');
  endpoint.reachable = true;
  action('summary').click(); await flush();
  assert.equal(sampleStep('summary').querySelector('[data-first-run-error]'), null);
  const summaryPrompt = endpoint.chats.at(-1);
  NOTES.forEach(name => assert.ok(summaryPrompt.includes(note(name).trim()), 'the prompt carries ' + name));
  assert.ok(!summaryPrompt.includes(MARK.trim()), 'the sample marker is not sent to the model');
  const summaryText = endpointChat(summaryPrompt).content; endpoint.chats.pop();
  assert.equal(sampleStep('summary').querySelector('[data-first-run-output="summary"]').textContent, summaryText);
  assert.deepEqual(uploads.at(-1), {name:'mistl-sample-summary.md', body:summaryText + '\n'});
  assert.equal(sampleStep('summary').dataset.done, 'true');

  // Step 3: restart with the existing restart flow.
  action('restart').click(); await flush();
  assert.equal(restarts, 1);
  await new Promise(resolve => setTimeout(resolve, 700)); await flush();
  assert.equal(sampleStep('restart').dataset.done, 'true', 'a new PID marks the restart done');

  // Step 4: restore all four files and ask again.
  action('restore').click(); await flush();
  assert.equal(downloads.length, 4);
  assert.equal(sampleStep('restore').querySelectorAll('.first-run-ok').length, 4, 'every restored file matches');
  assert.equal(sampleStep('restore').querySelector('[data-first-run-output="restored"]').textContent, summaryText);
  const followUp = endpoint.chats.at(-1);
  assert.ok(followUp.includes(summaryText) && followUp.includes(note('weekend-plan.md').trim()), 'asks again from the restored files');
  assert.equal(sampleStep('restore').querySelector('[data-first-run-output="answer"]').textContent, 'Make new labels for the desk garden first.');
  assert.equal(sampleStep('restore').dataset.done, 'true');

  // Re-running: a second summary is newer and is the one restored.
  endpoint.version = 2;
  action('summary').click(); await flush();
  action('restore').click(); await flush();
  const summaries = store.filter(entry => entry.name === 'mistl-sample-summary.md');
  assert.equal(summaries.length, 2);
  const newest = summaries.sort((a, b) => b.stored_at.localeCompare(a.stored_at))[0];
  assert.equal(downloads.at(-1), newest.cid, 'restore reads the newest summary');
  assert.ok(sampleStep('restore').querySelector('[data-first-run-output="restored"]').textContent.includes('v2:'));
  assert.equal(sampleStep('restore').querySelectorAll('.first-run-ok').length, 4);
  assert.equal(sampleEntries().length, 5, 'three notes and two summaries, all with sample names');
  assert.equal(blobs.get('bmine'), 'mine\n');
  assert.deepEqual(config.ai, aiSettings, 'the sample never changes AI settings');

  // A restored file that differs is reported as a storage problem.
  const weekend = store.find(entry => entry.name === 'mistl-sample-weekend-plan.md');
  blobs.set(weekend.cid, 'tampered');
  const chatsBefore = endpoint.chats.length;
  action('restore').click(); await flush();
  failure = sampleStep('restore').querySelector('[data-first-run-error="storage"]');
  assert.ok(failure && failure.textContent.includes(tr('en', 'firstRun.error.mismatch')));
  assert.equal(endpoint.chats.length, chatsBefore, 'nothing is asked from mismatched files');
  blobs.set(weekend.cid, MARK + note('weekend-plan.md'));

  // A hosted default model: say what is sent where, and wait for consent.
  config.ai.providers.push({id:'hosted', label:'Hosted AI', base_url:'https://api.example.com/v1', api_key:'***', enabled:true, models:['big']});
  config.ai.default_ref = {provider_id:'hosted', model:'big'};
  await reloadConfig();
  const hosted = sample().querySelector('[data-first-run-notice="hosted"]');
  assert.ok(hosted, 'a hosted connection shows a sending notice');
  assert.ok(hosted.textContent.includes(tr('en', 'firstRun.hosted.desc', {provider:'Hosted AI', address:'https://api.example.com/v1'})));
  assert.equal(action('summary').disabled, true);
  assert.equal(action('restore').disabled, true);
  assert.equal(waitKey('summary'), 'firstRun.wait.ack');
  const ack = hosted.querySelector('[data-first-run-ack]');
  ack.checked = true; ack.dispatchEvent(new window.Event('change', {bubbles:true})); await flush();
  assert.equal(action('summary').disabled, false, 'consent enables the AI steps');
  assert.equal(sample().querySelector('[data-first-run-ack]').checked, true);

  // External connections OFF again: explained, AI steps wait, never switched.
  daemon.network = {enabled:false, state:'off', saved:true};
  await poll();
  assert.ok(sample().querySelector('[data-first-run-notice="network"]'));
  assert.equal(action('summary').disabled, true);
  assert.equal(waitKey('summary'), 'firstRun.wait.network');
  assert.equal(action('save').disabled, false);
  assert.equal(count('network.set'), 0);

  // The same screen names in every language.
  for (const [lang, button] of [['ja', 'lang-ja-btn'], ['zh', 'lang-zh-btn'], ['en', 'lang-en-btn']]) {
    document.getElementById(button).click(); await flush();
    assert.equal(sample().querySelector('summary').textContent, tr(lang, 'firstRun.sample.title'));
    assert.equal(action('save').textContent, tr(lang, 'firstRun.action.save'));
    assert.equal(sampleStep('restore').querySelector('strong').textContent, tr(lang, 'firstRun.step.restore'));
  }
  assert.deepEqual(errors, [], 'no runtime errors');
  console.log('PASS: first-run guide; setup conditions, model choice, external connections OFF, list and reply failures, restore, re-runs, hosted notice, languages');
} finally {
  process.removeListener('unhandledRejection', onUnhandled);
  await window.happyDOM.close();
}
