// Which GGUF a running engine actually loaded, read from /proc: the `-m` /
// `--model` argument of each llama-server process whose command line
// mentions `marker` (the benchmark's work directory), plus any GGUF or Ollama
// blob it has mapped. Used by scripts/run-lm-ollama-cpu.mjs so both sides of
// a comparison are checked against the same SHA-256, not just the file the
// script meant to pass.
import { createHash } from 'node:crypto';
import { createReadStream, readdirSync, readFileSync, readlinkSync, realpathSync, statSync } from 'node:fs';
import path from 'node:path';

export function engineProcesses(marker, procRoot = '/proc') {
  return readdirSync(procRoot).filter(p => /^\d+$/.test(p)).flatMap(pid => {
    try {
      const argv = readFileSync(path.join(procRoot, pid, 'cmdline'), 'utf8').split('\0').filter(Boolean);
      const cmd = argv.join(' ');
      return cmd.includes('llama-server') && cmd.includes(marker) ? [{ pid, argv }] : [];
    } catch { return []; }
  });
}

const isModel = file => file.endsWith('.gguf') || /\/blobs\/sha256-[0-9a-f]{64}$/.test(file);

// Absolute, symlink-resolved paths of the model files one process loaded.
export function modelPaths({ pid, argv }, procRoot = '/proc') {
  const found = new Set();
  let cwd = null;
  try { cwd = readlinkSync(path.join(procRoot, pid, 'cwd')); } catch {}
  const add = file => {
    const abs = path.isAbsolute(file) ? file : cwd ? path.resolve(cwd, file) : null;
    if (!abs) return;
    try { found.add(realpathSync(abs)); } catch { found.add(abs); }
  };
  argv.forEach((a, i) => {
    if ((a === '-m' || a === '--model') && argv[i + 1]) add(argv[i + 1]);
    else if (a.startsWith('--model=')) add(a.slice('--model='.length));
  });
  try {
    for (const line of readFileSync(path.join(procRoot, pid, 'maps'), 'utf8').split('\n')) {
      const file = /^\S+\s+\S+\s+\S+\s+\S+\s+\d+\s+(\/.*)$/.exec(line)?.[1];
      if (file && isModel(file.replace(/ \(deleted\)$/, ''))) add(file);
    }
  } catch {}
  return [...found];
}

// SHA-256 of a file, remembered by path, size and mtime: GGUFs are gigabytes.
const hashes = new Map();
export async function fileSha256(file) {
  const s = statSync(file);
  const key = `${file}\0${s.size}\0${s.mtimeMs}`;
  if (!hashes.has(key)) {
    const h = createHash('sha256');
    for await (const block of createReadStream(file)) h.update(block);
    hashes.set(key, h.digest('hex'));
  }
  return hashes.get(key);
}

// Throws unless every running engine under `marker` loaded files whose
// SHA-256 is `expected`. Returns the paths and the hash for the record.
export async function checkLoaded(marker, expected, label, procRoot = '/proc') {
  const procs = engineProcesses(marker, procRoot);
  if (!procs.length) throw new Error(`${label}: no running llama-server under ${marker}, so the loaded model cannot be checked.`);
  const loaded = [];
  for (const proc of procs) {
    const files = modelPaths(proc, procRoot);
    if (!files.length) throw new Error(`${label}: llama-server ${proc.pid} shows no model file.`);
    for (const file of files) loaded.push({ pid: proc.pid, file, sha256: await fileSha256(file) });
  }
  const wrong = loaded.filter(x => x.sha256 !== expected);
  if (wrong.length) {
    throw new Error(`${label}: the engine loaded ${wrong.map(x => `${x.file} (sha256 ${x.sha256})`).join(', ')}, ` +
      `not the benchmark GGUF (sha256 ${expected}). Refusing to compare different models.`);
  }
  return { paths: [...new Set(loaded.map(x => x.file))], sha256: expected };
}
