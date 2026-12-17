// Acceptance check of `mistl lm search` on the machine it runs on: can a user
// tell, before downloading a model, whether it runs here, how fast, and which
// one to pick? It runs no model and downloads nothing.
//   node scripts/test-lm-search-acceptance.mjs [--bin PATH] [--cache DIR] [--simulate] [--out FILE]
// Runs on Linux, macOS and Windows. Every requirement is reported as PASS,
// FAIL or SKIP; the exit code is 1 while any requirement fails.
// --cache    a filled cache, to check installed models and recorded speeds
//            (`mistl lm benchmark MODEL --record`). Never changed.
// --simulate also repeat the checks for a CPU-only PC, two NVIDIA GPUs and low
//            RAM. Linux with bwrap. Only detection and judgement are simulated:
//            this says nothing about inference on such a machine.
// --busy     with --cache: search again while other threads load this machine, to
//            check that saved speeds, their order and wording stay the same.
//            Takes all CPU threads for up to two minutes.
// --out      write the results as JSON (hardware names, no paths or host name).
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import os, { tmpdir } from 'node:os';
import path from 'node:path';

const opt = name => { const i = process.argv.indexOf(name); return i < 0 ? null : process.argv[i + 1]; };
const bin = path.resolve(opt('--bin') || `target/debug/mistl${process.platform === 'win32' ? '.exe' : ''}`);
const filled = opt('--cache') && path.resolve(opt('--cache'));
const root = mkdtempSync(path.join(tmpdir(), 'mistl-lm-search-'));
const missing = path.join(root, 'missing-cache');
const home = path.join(root, 'home');
mkdirSync(home);
const linux = process.platform === 'linux';
const hasBwrap = linux && spawnSync('bwrap', ['--dev-bind', '/', '/', '--unshare-net', '/bin/true']).status === 0;
const dead = 'http://127.0.0.1:9';
const env = { ...process.env, HOME: home, USERPROFILE: home, HTTPS_PROXY: dead, https_proxy: dead, HTTP_PROXY: dead, http_proxy: dead };
delete env.MISTLM_CACHE_DIR;

const results = [];
let scene = 'this machine';
let wrap = hasBwrap ? ['bwrap', '--dev-bind', '/', '/', '--unshare-net'] : [];
class Skip extends Error {}
const skip = why => { throw new Skip(why); };
function check(name, run) {
  let result = 'PASS', detail = '';
  try { detail = run() || ''; } catch (error) {
    result = error instanceof Skip ? 'SKIP' : 'FAIL';
    detail = error.message.split('\n')[0];
  }
  results.push({ scene, name, result, detail });
  console.log(`${result}  ${name}${detail ? ` (${detail})` : ''}`);
}

function search(args = [], { cache = missing, json = true } = {}) {
  const command = [...wrap, bin, 'lm', '--cache-dir', cache, 'search', ...args, ...(json ? ['--json'] : [])];
  const r = spawnSync(command[0], command.slice(1), { env, encoding: 'utf8', timeout: 60000 });
  assert.equal(r.status, 0, `search ${args.join(' ')} failed: ${r.stderr || r.error}`);
  return json ? JSON.parse(r.stdout) : r.stdout;
}
const rows = report => report.recommendation.candidates;
const names = report => rows(report).map(r => r.model);
const speed = r => r.measured_tokens_per_second ?? r.estimated_tokens_per_second;
const fits = r => r.status === 'fits_estimate';
const subset = (a, b) => a.every(x => b.includes(x));
function tree(dir) {
  if (!existsSync(dir)) return null;
  return readdirSync(dir, { recursive: true }).sort().map(name => {
    const s = statSync(path.join(dir, name));
    return [name, s.size, s.mtimeMs, s.ino];
  });
}

function output(args) { // a system tool's output, or null
  const r = spawnSync(args[0], args.slice(1), { encoding: 'utf8' });
  return r.status === 0 ? r.stdout : null;
}
/** GPUs as the OS reports them, without asking mistl. */
function systemGpus() {
  if (process.platform === 'win32') {
    const text = output(['powershell.exe', '-NoProfile', '-Command', '(Get-CimInstance Win32_VideoController | Where-Object PNPDeviceID -like "PCI*").Name']);
    return text?.split(/\r?\n/).filter(Boolean).length ?? null;
  }
  if (process.platform === 'darwin') {
    const text = output(['/usr/sbin/system_profiler', 'SPDisplaysDataType', '-json']);
    return text && JSON.parse(text).SPDisplaysDataType.length;
  }
  return readdirSync('/sys/class/drm').filter(n => n.startsWith('renderD')).length;
}

function judge({ gpus, gpuMemory }) {
  const report = search();
  const all = rows(report);
  const human = search([], { json: false });
  const line = model => human.split('\n').filter(l => l.includes(model)).join('\n');

  check('CPU and current/total RAM are shown', () => {
    const h = report.hardware;
    assert(h.cpu_model && h.logical_cpus > 0, 'CPU is missing');
    assert(h.ram_available_bytes > 0 && h.ram_available_bytes <= h.ram_total_bytes, 'RAM is missing or inconsistent');
    assert(h.ram_total_bytes <= os.totalmem() * 1.01, 'more RAM than the OS reports');
    assert(human.includes(h.cpu_model), 'the CPU is not in the text output');
    return `${h.cpu_model}, ${(h.ram_available_bytes / 2 ** 30).toFixed(1)}/${(h.ram_total_bytes / 2 ** 30).toFixed(1)} GiB RAM`;
  });
  check('every GPU is shown', () => {
    if (gpus === null) skip('the OS did not list its GPUs');
    assert.equal(report.hardware.gpus.length, gpus, `the OS has ${gpus} GPU(s), search shows ${report.hardware.gpus.length}`);
    return report.hardware.gpus.map(g => g.name).join('; ') || 'no GPU';
  });
  check('GPU memory: current and total, or shared with the RAM', () => {
    const list = report.hardware.gpus;
    if (!list.length) skip('no GPU');
    for (const g of list) {
      assert(['dedicated', 'shared'].includes(g.memory), `${g.name}: memory kind is ${g.memory}`);
      if (g.memory === 'dedicated') assert(g.total > 0 && g.free >= 0 && g.free <= g.total, `${g.name}: VRAM is missing`);
    }
    if (gpuMemory) assert(list.every(g => g.memory === gpuMemory), `expected ${gpuMemory} memory`);
  });
  check('a GPU nobody can use is not counted as usable', () => {
    if (!report.hardware.gpus.length) skip('no GPU');
    if (report.hardware.gpus.some(g => !g.blocked)) skip('a GPU is accessible');
    assert(all.every(r => r.dedicated_gpu_fit_estimate !== true), 'a blocked GPU counts as fitting');
    assert(report.hardware.gpus.every(g => human.includes(g.blocked)), 'the reason is not shown');
  });
  check('each model shows name, parameters, quantization and download size', () => {
    assert(all.length > 0);
    for (const r of all) {
      assert(r.model && r.parameters && r.quantization && r.model_bytes > 0, `${r.model}: incomplete`);
      assert(line(r.model).includes(r.quantization), `${r.model}: not in the text output`);
    }
  });
  check('speed is measured, estimated with "~", or Unknown', () => {
    for (const r of all) {
      const text = line(r.model);
      if (speed(r) == null) assert.match(text, /Unknown/, r.model);
      else if (r.measured_tokens_per_second == null) assert.match(text, /~\s*\d/, `${r.model}: estimate without ~`);
      else assert.doesNotMatch(text, /~\s*\d[\d.]* tok/, `${r.model}: measurement marked as an estimate`);
    }
    return all.map(r => `${r.model} ${speed(r) == null ? 'Unknown' : speed(r).toFixed(1)}`).join(', ');
  });
  check('fitting models come first and the recommended one fits', () => {
    const order = all.map(fits);
    assert.deepEqual(order, [...order].sort((a, b) => b - a), 'a non-fitting model is above a fitting one');
    const picked = all.filter(r => r.recommended);
    assert.equal(picked.length, order.includes(true) ? 1 : 0, `${picked.length} models recommended`);
    assert(picked.every(fits), 'the recommended model does not fit');
    return `recommended: ${report.recommendation.selected}`;
  });
  check('a model that does not fit stays listed, with the limit it misses', () => {
    const huge = search(['--ctx', '4000000']);
    assert.deepEqual(names(huge).sort(), names(report).sort(), 'models disappeared');
    assert(rows(huge).every(r => !fits(r)) && huge.recommendation.selected === null, 'an impossible context fits');
    assert.match(search(['--ctx', '4000000'], { json: false }), /insufficient/i);
  });
  return report;
}

function options(report) {
  const base = names(report);
  check('search QUERY', () => {
    assert.deepEqual(names(search(['qwen'])).sort(), base.filter(n => /qwen/i.test(n)).sort());
    assert.deepEqual(names(search(['no-such-model'])), []);
  });
  check('a search without matches does not blame the hardware', () => {
    const r = search(['no-such-model']).recommendation;
    assert.doesNotMatch(r.reason, /fit check/i, 'says that no model passed the fit checks');
    assert.equal(r.no_selection, 'no_name_match');
    assert.match(search(['no-such-model'], { json: false }), /no-such-model/);
  });
  check('--fit', () => assert.deepEqual(names(search(['--fit'])).sort(), rows(report).filter(fits).map(r => r.model).sort()));
  check('--installed', () => assert.deepEqual(names(search(['--installed'])), [], 'an empty cache has installed models'));
  check('--all', () => assert(subset(base, names(search(['--all']))), 'models disappeared'));
  check('search --best, recommend and run auto:quality choose the same model for the same reason', () => {
    const lm = (args, cache = missing) => {
      const command = [...wrap, bin, 'lm', '--cache-dir', cache, ...args];
      return spawnSync(command[0], command.slice(1), { env, encoding: 'utf8', timeout: 60000 });
    };
    const best = search(['--best']).recommendation;
    const also = JSON.parse(lm(['recommend', '--mode', 'best', '--json']).stdout);
    assert.deepEqual(also.candidates.map(r => r.model), best.candidates.map(r => r.model));
    for (const key of ['selected', 'selected_by', 'quality', 'reason']) assert.deepEqual(also[key], best[key], key);
    assert.equal(best.quality, 'not_evaluated');
    if (best.selected === null) skip('no model fits');
    assert.equal(best.selected_by, 'largest_fitting');
    const largest = best.candidates.filter(fits).reduce((a, b) => b.model_bytes > a.model_bytes ? b : a);
    assert.equal(best.selected, largest.model);
    const why = `${best.reason} Answer quality: not evaluated.`;
    for (const args of [['search', '--best'], ['recommend', '--mode', 'best']]) {
      assert(lm(args).stdout.includes(`Recommended: ${best.selected}. ${why}`), args.join(' '));
    }
    if (!hasBwrap) return `${best.selected}; run was not tried, it could download`;
    for (const args of [['auto:quality'], ['--best']]) { // stops at the first download
      const r = lm(['run', ...args, ...(args[0] === '--best' ? ['auto'] : []), 'hi'], path.join(root, 'run-cache'));
      assert(r.stderr.includes(`Selected ${best.selected} (estimated fit). ${why}`), `run ${args}: ${r.stderr}`);
    }
    return best.selected;
  });
  check('--fastest only claims speed it knows', () => {
    const r = search(['--fastest']);
    const known = rows(r).filter(x => fits(x) && speed(x) != null);
    if (!known.length) assert.match(r.recommendation.reason, /not measured speed/i);
    else assert.equal(speed(rows(r)[0]), Math.max(...known.map(speed)));
  });
  check('--latest knows which models are new, from a date it shows', () => {
    const list = rows(search(['--latest']));
    const text = search(['--latest'], { json: false });
    assert(list.some(r => r.latest !== null), 'recency is unknown for every model');
    for (const r of list.filter(r => r.latest !== null)) {
      const age = (Date.now() - Date.parse(r.published)) / 86400e3;
      assert.equal(r.latest, age < 91, `${r.model}: published ${r.published}, latest ${r.latest}`);
      assert(text.includes(r.published), 'the date is not in the text output');
    }
    const dates = list.filter(fits).map(r => r.published);
    assert.deepEqual(dates, [...dates].sort().reverse(), 'not sorted by date');
    return list.map(r => `${r.model} ${r.published}${r.latest ? ' new' : ''}`).join(', ');
  });
  check('--task coding changes or explains the choice', () => {
    const r = search(['--task', 'coding']);
    const text = search(['--task', 'coding'], { json: false });
    assert(/task/i.test(text), 'the output does not mention the task');
    assert(r.recommendation.selected !== null || !rows(report).some(fits));
    assert.equal(r.task.ranked, false, 'claims a task ranking without evidence');
  });
  check('--task with an unknown name is refused or said to be unknown', () => {
    const r = spawnSync(bin, ['lm', '--cache-dir', missing, 'search', '--task', 'no-such-task'], { env, encoding: 'utf8' });
    assert(r.status !== 0 || /no-such-task/.test(r.stdout), 'accepted without a word');
  });
  check('a device that cannot be used says why', () => {
    const args = ['--device', 'cuda'];
    if (rows(search(args)).some(r => r.status !== 'engine_unavailable')) skip('CUDA can be used');
    assert.match(search(args, { json: false }), /NVIDIA|only on|driver|glibc/i, 'only says "engine unavailable"');
  });
  check('--device cpu ignores the VRAM of every GPU', () => {
    const r = search(['--device', 'cpu']);
    assert.equal(r.recommendation.device.status, 'confirmed');
    assert(rows(r).every(x => x.dedicated_gpu_fit_estimate === null), 'VRAM is part of the judgement');
  });
  check('uncensored models: only on request, never recommended', () => {
    const tagged = r => r.uncensored === true || /uncensored|abliterated/i.test(r.model);
    assert(!rows(report).some(r => tagged(r) && r.recommended), 'recommended by default');
    const asked = search(['--uncensored']);
    assert(rows(asked).every(tagged), 'lists models that are not uncensored');
    assert.equal(asked.recommendation.selected, null, 'recommended automatically');
  });
}

async function dashboard(report) {
  let Window;
  try { ({ Window } = await import('happy-dom')); } catch { /* npm ci was not run */ }
  const text = async data => {
    const window = new Window({ settings: { disableJavaScriptEvaluation: true } });
    const source = readFileSync(new URL('../src/web/assets/features/local-models.js', import.meta.url), 'utf8');
    new Function('window', 'document', source)(window, window.document);
    const host = window.document.createElement('div');
    window.document.body.append(host);
    window.MistlLocalModels.create(host, { lang: () => 'en', search: async () => data });
    host.querySelector('form').dispatchEvent(new window.Event('submit', { cancelable: true }));
    await new Promise(r => setTimeout(r, 20));
    const shown = host.textContent;
    await window.happyDOM.close();
    return shown;
  };
  const shown = Window && await text(report);
  const best = search(['--best']);
  const bestShown = Window && await text(best);
  check('Dashboard gives the same choice, reason and missing quality rating as the CLI', () => {
    if (!Window) skip('happy-dom is missing; run npm ci');
    for (const [{ recommendation: r }, html] of [[report, shown], [best, bestShown]]) {
      if (r.selected === null) skip('no model fits');
      assert(html.includes(`Recommended: ${r.selected}. ${r.reason} Answer quality: not evaluated.`), r.reason);
    }
  });
  check('Dashboard shows the same models and GPUs from the same JSON', () => {
    if (!Window) skip('happy-dom is missing; run npm ci');
    for (const r of rows(report)) assert(shown.includes(r.model), `${r.model} is missing`);
    for (const g of report.hardware.gpus) assert(shown.includes(g.name), `${g.name} is missing`);
  });
  return Window && text;
}

try {
  console.log(`${process.platform}-${process.arch}${hasBwrap ? ', network blocked' : ', network not blocked (dead proxy only)'}`);
  console.log(`\n== ${scene}`);
  const appleSilicon = process.platform === 'darwin' && process.arch === 'arm64';
  const report = judge({ gpus: systemGpus(), gpuMemory: appleSilicon ? 'shared' : null });
  options(report);
  const shownBy = await dashboard(report);
  check('without a measurement here, every speed is Unknown', () => {
    for (const r of rows(report)) assert(speed(r) == null && r.speed_source === 'unknown', r.model);
  });
  check('searching creates no cache', () => {
    assert.equal(tree(missing), null);
    assert.deepEqual(readdirSync(home), [], 'files appeared in the home directory');
  });

  if (filled) {
    scene = 'filled cache';
    console.log(`\n== ${scene}`);
    const before = tree(filled);
    const installed = search(['--installed'], { cache: filled });
    const plain = search([], { cache: filled });
    const cpu = search(['--device', 'cpu', '--fastest'], { cache: filled });
    const measured = rows(cpu).filter(r => r.measured_tokens_per_second != null);
    const cpuShown = shownBy && await shownBy(cpu);
    check('installed models are marked', () => {
      assert(rows(installed).length > 0, 'nothing is installed in --cache');
      const marked = rows(plain).filter(r => r.cached_hint).map(r => r.model).sort();
      assert.deepEqual(marked, names(installed).sort());
      return marked.join(', ');
    });
    const needRecord = () => { if (!measured.length) skip('no recorded speed; see the header'); };
    check('--device cpu --fastest puts the fastest known model first', () => {
      needRecord();
      const reason = cpu.recommendation.reason;
      const known = rows(cpu).filter(r => fits(r) && speed(r) != null);
      assert.equal(speed(rows(cpu)[0]), Math.max(...known.map(speed)));
      assert.match(reason, /not by the speed right now/);
      for (const r of known) {
        const uncertain = r.speed_conditions.low_load !== true;
        assert.equal(reason.split('than shown:')[1]?.includes(r.model) ?? false, uncertain, `${r.model}: load of its measurement`);
      }
      return measured.map(r => `${r.model} ${speed(r).toFixed(1)} tok/s`).join(', ');
    });
    check('recommend --mode fast agrees with --fastest if every fitting model is measured, else takes the smallest', () => {
      needRecord();
      const recommend = args => {
        const command = [...wrap, bin, 'lm', '--cache-dir', filled, 'recommend', '--mode', 'fast', '--device', 'cpu', ...args, '--json'];
        const r = spawnSync(command[0], command.slice(1), { env, encoding: 'utf8', timeout: 60000 });
        assert.equal(r.status, 0, r.stderr);
        return JSON.parse(r.stdout);
      };
      const smallest = r => {
        assert.equal(r.selected_by, 'smallest_fitting');
        assert.equal(r.selected, r.candidates.filter(fits).reduce((a, b) => b.model_bytes < a.model_bytes ? b : a).model);
      };
      smallest(recommend(['--ctx', '4096'])); // no record for this context
      const fast = recommend([]);
      const complete = rows(cpu).filter(fits).every(r => r.measured_tokens_per_second != null);
      if (complete) {
        for (const key of ['selected', 'selected_by', 'reason']) assert.equal(fast[key], cpu.recommendation[key], key);
        assert.deepEqual(fast.candidates.map(r => r.model), names(cpu));
      } else smallest(fast);
      return `${complete ? 'all' : 'not all'} measured: ${fast.selected}, ${fast.selected_by}`;
    });
    check('a recorded speed also appears in the search without options', () => {
      needRecord();
      const { backend, status } = plain.recommendation.device;
      if (backend !== 'cpu' || status !== 'confirmed') {
        assert(rows(plain).every(r => speed(r) == null), 'a CPU measurement is shown for a possible GPU run');
        skip('the default device may be a GPU; the CPU speed is not shown');
      }
      for (const m of measured) assert.equal(speed(rows(plain).find(r => r.model === m.model)), speed(m));
    });
    check('a recorded speed is not shown for other conditions', () => {
      needRecord();
      for (const args of [['--ctx', '4096'], ['--threads', '1']]) {
        assert(rows(search(['--device', 'cpu', ...args], { cache: filled })).every(r => speed(r) == null), args.join(' '));
      }
    });
    check('an estimate says so, names its basis and looks the same everywhere', () => {
      needRecord();
      const estimated = rows(cpu).filter(r => r.speed_source === 'estimated');
      const unknown = rows(cpu).filter(r => speed(r) == null);
      assert(unknown.every(r => r.speed_source === 'unknown'));
      assert(rows(cpu).every(r => r.measured_tokens_per_second == null || r.estimated_tokens_per_second == null), 'measured and estimated at once');
      if (!estimated.length) skip('nothing to estimate: all models are measured, or the conditions were not checked');
      const text = search(['--device', 'cpu'], { cache: filled, json: false });
      for (const r of estimated) {
        assert(measured.some(m => m.model === r.estimate_from), `${r.model}: its basis is not measured`);
        assert(r.estimate_error_percent > 0);
        const value = speed(r).toFixed(1);
        assert(text.includes(`~${value} tok/s at low load (estimated from ${r.estimate_from}`), `${r.model}: text output`);
        if (cpuShown) assert(cpuShown.includes(`~${value} tokens/s · Low-load guide estimated from ${r.estimate_from}`), `${r.model}: Dashboard`);
      }
      return estimated.map(r => `${r.model} ~${speed(r).toFixed(1)} from ${r.estimate_from}`).join(', ');
    });
    check('every speed names the saved measurement and its conditions', () => {
      needRecord();
      for (const r of rows(cpu)) {
        const on = r.speed_conditions;
        if (speed(r) == null) { assert.equal(on, null, r.model); continue; }
        assert.equal(on.measured_model, r.estimate_from ?? r.model);
        assert.equal(on.reflects_current_load, false);
        assert(on.measured_at_unix > 0 && on.threads > 0 && on.context_tokens === 8192 && on.backend === 'cpu' && on.workload, r.model);
        if (r.speed_source === 'estimated') assert.equal(on.low_load, true, 'estimated from a busy measurement');
      }
      for (const shown of [search([], { cache: filled, json: false }), cpuShown].filter(Boolean)) {
        if (/tok(ens)?\/s/.test(shown)) assert.match(shown, /not from this moment/);
      }
    });
    if (process.argv.includes('--busy')) {
      const orders = [['--device', 'cpu'], ['--device', 'cpu', '--fastest'], ['--device', 'cpu', '--best']];
      // Free RAM changes by itself; everything said about speed must not.
      const said = () => orders.map(args => {
        const r = search(args, { cache: filled });
        return { order: names(r), selected: r.recommendation.selected, reason: r.recommendation.reason, note: r.note,
          speeds: rows(r).map(x => [x.model, x.speed_source, speed(x), x.speed_conditions]) };
      });
      const quiet = said(), from = os.loadavg()[0];
      const burners = os.cpus().map(() => spawn(process.execPath, ['-e', 'for(;;);'], { stdio: 'ignore' }));
      let load = from;
      try {
        const limit = os.cpus().length * 10 / 32 + 2;
        for (let i = 0; i < 120 && (load = os.loadavg()[0]) < limit; i++) await new Promise(r => setTimeout(r, 1000));
        check('a busy machine changes neither the saved speeds nor their order and wording', () => {
          needRecord();
          if (load < limit) skip(`the load only reached ${load.toFixed(1)}`);
          assert.deepEqual(said(), quiet);
          return `load ${from.toFixed(1)} -> ${load.toFixed(1)}`;
        });
      } finally { for (const child of burners) child.kill(); }
    }
    check('Dashboard shows a recorded speed', () => {
      needRecord();
      if (!cpuShown) skip('happy-dom is missing; run npm ci');
      for (const m of measured) assert(cpuShown.includes(`${speed(m).toFixed(1)} tokens/s · Measured earlier`), `${m.model}: speed_source "${m.speed_source}" is shown as Unknown`);
    });
    check('searching changes nothing in the cache', () => assert.deepEqual(tree(filled), before));
  }

  if (process.argv.includes('--simulate')) {
    assert(hasBwrap, '--simulate needs Linux and bwrap');
    const base = wrap;
    const noGpu = ['--tmpfs', '/sys/class/drm', '--tmpfs', '/sys/class/kfd'];
    const bins = path.join(root, 'bin');
    mkdirSync(bins);
    writeFileSync(path.join(bins, 'nvidia-smi'), '#!/bin/sh\nprintf "Dummy GPU A, 24564, 20000, 580.10\\nDummy GPU B, 8192, 1000, 580.10\\n"\n');
    chmodSync(path.join(bins, 'nvidia-smi'), 0o755);
    const nvidia = ['--overlay-src', '/usr/bin', '--overlay-src', bins, '--ro-overlay', '/usr/bin'];
    const lowRam = path.join(root, 'meminfo');
    writeFileSync(lowRam, readFileSync('/proc/meminfo', 'utf8').replace(/^MemAvailable:.*/m, 'MemAvailable:    2900000 kB'));
    const low = ['--bind', lowRam, '/proc/meminfo'];
    const simulate = (name, args, expected, more) => {
      scene = `simulated: ${name}`;
      wrap = [...base, ...args];
      console.log(`\n== ${scene}`);
      more?.(judge(expected));
    };
    simulate('CPU only', noGpu, { gpus: 0 }, r => check('no GPU claim without a GPU', () =>
      assert(rows(r).every(x => x.dedicated_gpu_fit_estimate == null))));
    simulate('two NVIDIA GPUs', [...noGpu, ...nvidia], { gpus: 2, gpuMemory: 'dedicated' }, r => check('VRAM of two GPUs is not added up, nor used for another device', () => {
      // A context for which the largest model needs more than GPU A has free
      // (20000 MiB), but less than both GPUs together (21000 MiB).
      const need = ctx => Math.max(...rows(search(['--ctx', String(ctx)])).map(x => x.gpu_memory_estimate_bytes));
      const perToken = (need(16384) - need(8192)) / 8192;
      const ctx = Math.round(8192 + (20500 * 2 ** 20 - need(8192)) / perToken);
      const big = rows(search(['--ctx', String(ctx)])).reduce((m, x) => x.gpu_memory_estimate_bytes > m.gpu_memory_estimate_bytes ? x : m);
      assert.equal(big.dedicated_gpu_fit_estimate, false);
      assert(rows(r).every(x => x.dedicated_gpu_fit_estimate === true));
      for (const device of ['cpu', 'rocm']) {
        assert(rows(search(['--device', device])).every(x => x.dedicated_gpu_fit_estimate === null), `NVIDIA memory counts for --device ${device}`);
      }
      if (filled) {
        const usable = search([], { cache: filled });
        assert.equal(usable.recommendation.device.status, 'expected');
        assert(rows(usable).every(x => speed(x) == null), 'a CPU measurement is shown for a possible GPU run');
      }
      return `${big.model} at --ctx ${ctx}`;
    }));
    simulate('low RAM', [...noGpu, ...low], { gpus: 0 }, r => check('smaller models are still offered', () => {
      assert(rows(r).some(fits) && rows(r).some(x => !fits(x)));
    }));
    simulate('low RAM, NVIDIA GPU with free VRAM', [...noGpu, ...nvidia, ...low], { gpus: 2 }, r => check('a model that fits the VRAM but not the RAM is explained', () => {
      const odd = rows(r).filter(x => x.status === 'insufficient_ram_estimate' && x.dedicated_gpu_fit_estimate);
      if (!odd.length) skip('no such model');
      assert.match(search([], { json: false }), /CPU fallback must fit RAM/, 'the conflict is not explained');
    }));
  }

  const count = kind => results.filter(r => r.result === kind).length;
  console.log(`\n${count('PASS')} passed, ${count('FAIL')} failed, ${count('SKIP')} skipped`);
  if (opt('--out')) writeFileSync(opt('--out'), `${JSON.stringify({ platform: `${process.platform}-${process.arch}`, network_blocked: hasBwrap, results }, null, 2)}\n`);
  process.exitCode = count('FAIL') ? 1 : 0;
} finally {
  rmSync(root, { recursive: true, force: true });
}
