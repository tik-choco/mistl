// Live check of the mistl <-> mistsign CLI file signature flow
// (docs/identity.md#signing-files-mistsign) with isolated state: link a fresh
// mistsign key to a fresh mistl identity, sign and verify as that identity,
// revoke the delegation with `mistl key revoke` and verify again, and
// check that `mistl sign` warns when the mistsign key signs for another DID.
//
// Needs the mistsign CLI (`--mistsign`, $MISTL_MISTSIGN, or `mistsign` on
// PATH). No network access: the daemons stay OFF. Nothing outside a temp
// directory is written, and only daemons this script started are stopped.
// Keys and passphrases are throwaway values made for this run.
//
// Usage: node scripts/test-mistsign-e2e.mjs [--bin target/debug/mistl] [--mistsign PATH]
// Prints a JSON report on stdout (progress on stderr). Exits 0 only on a pass.
import { execFile } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';

const exe = process.platform === 'win32' ? '.exe' : '';
const { values: opts } = parseArgs({
  options: {
    bin: { type: 'string', default: `target/debug/mistl${exe}` },
    mistsign: { type: 'string' },
  },
});
const bin = path.resolve(opts.bin);
if (!existsSync(bin)) throw new Error(`mistl binary not found: ${bin} (build it, or pass --bin)`);

function onPath(name) {
  for (const dir of (process.env.PATH ?? '').split(path.delimiter)) {
    const candidate = path.join(dir, `${name}${exe}`);
    if (dir && existsSync(candidate)) return candidate;
  }
  return undefined;
}
const mistsign = opts.mistsign ? path.resolve(opts.mistsign) : process.env.MISTL_MISTSIGN || onPath('mistsign') || onPath('tc-sign');
if (!mistsign || !existsSync(mistsign)) {
  throw new Error('mistsign not found: pass --mistsign, set MISTL_MISTSIGN, or install it (docs/identity.md#signing-files-mistsign)');
}

const root = mkdtempSync(path.join(tmpdir(), 'mistl-mistsign-e2e-'));
const work = path.join(root, 'work');
const at = name => path.join(root, name);
const t0 = Date.now();
const log = message => process.stderr.write(`[${((Date.now() - t0) / 1000).toFixed(1)}s] ${message.split(root).join('<tmp>')}\n`);
const env = {
  ...process.env,
  MISTSIGN_HOME: at('mistsign-home'),
  MISTL_MISTSIGN: mistsign,
};

/** Runs a program; resolves to {code, stdout, stderr} whatever the exit code. */
function run(file, args, { stdin } = {}) {
  return new Promise(resolve => {
    const child = execFile(file, args, { encoding: 'utf8', env, cwd: work, windowsHide: true, timeout: 60_000 }, (error, stdout, stderr) => {
      resolve({ code: error ? (typeof error.code === 'number' ? error.code : -1) : 0, stdout: stdout.trim(), stderr: stderr.trim() });
    });
    child.stdin.on('error', () => {});
    if (stdin !== undefined) child.stdin.end(stdin);
    else child.stdin.end();
  });
}
const started = new Set();
const mistl = (instance, args, options) => {
  started.add(instance);
  return run(bin, ['--state-dir', at(instance), '--instance', `mistsign-${instance}`, '--no-tray', ...args], options);
};
const sign = (args, options) => run(mistsign, args, options);

const steps = [];
async function step(name, body) {
  log(name);
  try {
    const detail = await body();
    steps.push({ name, ok: true, ...(detail ? { detail } : {}) });
  } catch (error) {
    steps.push({ name, ok: false, error: error.message.split(root).join('<tmp>') });
    throw error;
  }
}
function expectCode(result, code, what) {
  if (result.code !== code) throw new Error(`${what}: exit ${result.code}, want ${code}: ${result.stderr.split('\n').slice(-2).join(' ')}`);
}

let pass = false;
try {
  mkdirSync(work, { recursive: true });
  writeFileSync(at('password.txt'), 'dummy-password-not-secret\n');
  writeFileSync(path.join(work, 'sample.txt'), 'signed by the e2e test\n');
  writeFileSync(path.join(work, 'other.txt'), 'second file\n');
  let did, leaf;

  await step('mistsign key generate', async () => {
    expectCode(await sign(['key', 'generate', '--storage', 'password', '--password-file', at('password.txt')]), 0, 'key generate');
    leaf = (await sign(['key', 'did'])).stdout;
    if (!leaf.startsWith('did:key:')) throw new Error(`unexpected mistsign key did: ${leaf}`);
  });
  await step('mistl key link-mistsign', async () => {
    expectCode(await mistl('a', ['key', 'link-mistsign', '--ttl', '7d']), 0, 'link-mistsign');
    did = ((await mistl('a', ['key', 'did'])).stdout.match(/did:key:[1-9A-HJ-NP-Za-km-z]+/) ?? [])[0];
    const shown = JSON.parse((await sign(['key', 'show', '--json'])).stdout);
    if (shown.delegation?.root !== did) throw new Error(`mistsign delegation root ${shown.delegation?.root}, want ${did}`);
  });
  await step('mistl sign, then verify as the mistl DID', async () => {
    const signed = await mistl('a', ['sign', '--password-file', at('password.txt'), 'sample.txt']);
    expectCode(signed, 0, 'sign');
    if (/warning|hint/i.test(signed.stderr)) throw new Error(`unexpected hint: ${signed.stderr}`);
    expectCode(await mistl('a', ['verify', '--expect', did, 'sample.txt']), 0, 'verify --expect <mistl DID>');
    // A public test DID from mistsign's shared vectors: someone else.
    expectCode(await mistl('a', ['verify', '--expect', 'did:key:z6MkomQfNpdiDe4CJNDKZ5aHqbexP4rqtb2TzohYkxkAzsXT', 'sample.txt']), 2, 'verify --expect <other DID>');
  });
  await step('mistl key revoke, then verify with the document', async () => {
    const revoked = await mistl('a', ['key', 'revoke', '--leaf', leaf, '--reason', 'e2e', '-o', 'revocations.json']);
    expectCode(revoked, 0, 'key revoke');
    expectCode(await mistl('a', ['key', 'revoke', '--leaf', leaf, '-o', 'revocations.json']), 1, 'key revoke onto an existing file');
    expectCode(await mistl('a', ['verify', '--expect', did, '--revocations', 'revocations.json', 'sample.txt']), 2, 'verify --revocations');
    const listed = (await mistl('a', ['key', 'delegations'])).stdout;
    if (!listed.split('\n').some(line => line.startsWith(leaf) && line.includes('revoked from'))) throw new Error(`key delegations: ${listed}`);
  });
  await step('revocation documents are cumulative', async () => {
    // A public test DID from the mistsign CLI's shared vectors.
    const other = 'did:key:z6MkomQfNpdiDe4CJNDKZ5aHqbexP4rqtb2TzohYkxkAzsXT';
    expectCode(await mistl('a', ['key', 'revoke', '--leaf', other, '-o', 'revocations-2.json']), 0, 'second key revoke');
    const doc = JSON.parse(readFileSync(path.join(work, 'revocations-2.json'), 'utf8'));
    const leaves = doc.revoked.map(entry => entry.leaf);
    if (leaves.length !== 2 || !leaves.includes(leaf) || !leaves.includes(other)) throw new Error(`revoked: ${leaves}`);
    expectCode(await mistl('a', ['verify', '--expect', did, '--revocations', 'revocations-2.json', 'sample.txt']), 2, 'verify with the newer document');
    // Another identity cannot carry this one's revocations over.
    expectCode(await mistl('b', ['key', 'revoke', '--leaf', other, '--from', 'revocations-2.json']), 1, 'key revoke --from a foreign document');
  });
  await step('mistl sign warns when the key signs for another DID', async () => {
    expectCode(await mistl('b', ['key', 'link-mistsign', '--ttl', '7d']), 0, 'link-mistsign from a second identity');
    const signed = await mistl('a', ['sign', '--password-file', at('password.txt'), 'other.txt']);
    expectCode(signed, 0, 'sign');
    if (!signed.stderr.includes(`not for this mistl identity (${did})`)) throw new Error(`no warning: ${signed.stderr}`);
  });
  pass = true;
} catch (error) {
  log(`FAIL: ${error.message}`);
} finally {
  for (const instance of started) await mistl(instance, ['daemon', 'stop']);
  rmSync(root, { recursive: true, force: true, maxRetries: 5 });
}
process.stdout.write(`${JSON.stringify({ pass, mistsign: path.basename(mistsign), seconds: (Date.now() - t0) / 1000, steps }, null, 2)}\n`);
process.exitCode = pass ? 0 : 1;
