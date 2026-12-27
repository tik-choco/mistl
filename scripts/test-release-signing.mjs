#!/usr/bin/env node
// Sign and check made-up releases with throwaway keys: a wrong key setting must
// stop a normal release, and a declared transitional release must pass.
// Offline. Needs sh, minisign and OpenSSL 3.5. See docs/release-signing.md.
import { execFileSync, spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const scripts = path.dirname(fileURLToPath(import.meta.url));
const root = mkdtempSync(path.join(tmpdir(), 'mistl-release-signing-'));
const PASSWORD = 'dummy';
const VERSION = '2.0.0';
const base = { PATH: process.env.PATH, HOME: root, TMPDIR: root, PW: PASSWORD };

function makeKeys(name) {
  const file = (suffix) => path.join(root, `${name}${suffix}`);
  execFileSync('minisign', ['-G', '-p', file('.pub'), '-s', file('.key')], {
    env: base, input: `${PASSWORD}\n${PASSWORD}\n`, stdio: ['pipe', 'ignore', 'inherit'],
  });
  execFileSync('openssl', ['genpkey', '-algorithm', 'SLH-DSA-SHA2-192s', '-aes256',
    '-pass', 'env:PW', '-out', file('-slhdsa.key')], { env: base });
  const der = execFileSync('openssl', ['pkey', '-in', file('-slhdsa.key'), '-passin', 'env:PW',
    '-pubout', '-outform', 'DER'], { env: base });
  return {
    minisignFile: readFileSync(file('.pub'), 'utf8'),
    minisign: readFileSync(file('.pub'), 'utf8').trim().split('\n').at(-1),
    slhdsa: der.subarray(-48).toString('base64'),
    secrets: {
      MINISIGN_SECRET_KEY: readFileSync(file('.key'), 'utf8'), MINISIGN_PASSWORD: PASSWORD,
      SLHDSA_SECRET_KEY: readFileSync(file('-slhdsa.key'), 'utf8'), SLHDSA_PASSWORD: PASSWORD,
    },
  };
}

const sh = (script, dir, version, env) => {
  const run = spawnSync('sh', [path.join(scripts, script), dir, version], {
    env: { ...base, ...env }, encoding: 'utf8',
  });
  return { ok: run.status === 0, text: run.stdout + run.stderr };
};

let failures = 0;
let count = 0;
try {
  const a = makeKeys('a');
  const b = makeKeys('b');
  const sums = `${'0'.repeat(64)}  mistl-v${VERSION}-dummy\n`;

  // sign-release.sh accepts either key set: it cannot tell which is right.
  const signed = {};
  for (const [name, keys] of Object.entries({ a, b })) {
    const dir = path.join(root, `signed-${name}`);
    mkdirSync(dir);
    writeFileSync(path.join(dir, 'SHA256SUMS.txt'), sums);
    const run = sh('sign-release.sh', dir, VERSION, {
      ...keys.secrets, MISTL_RELEASE_SLHDSA_PUBKEY: a.slhdsa,
    });
    if (!run.ok) throw new Error(`signing with ${name} failed: ${run.text}`);
    signed[name] = dir;
  }

  const pin = (minisign, slhdsa) => ({
    ...(minisign && { MISTL_RELEASE_PUBKEY: minisign }),
    ...(slhdsa && { MISTL_RELEASE_SLHDSA_PUBKEY: slhdsa }),
  });
  const moving = (old, version = VERSION) => ({
    MISTL_RELEASE_TRANSITION_VERSION: version,
    ...(old.minisign && { MISTL_RELEASE_OLD_PUBKEY: old.minisign }),
    ...(old.slhdsa && { MISTL_RELEASE_OLD_SLHDSA_PUBKEY: old.slhdsa }),
  });
  /**
   * `by`: who made the minisign and the SLH-DSA signature ('-' for none).
   * `want`: null when the release may go out, else part of the error.
   * `built`: the keys in the binaries when they are not those in `env`.
   */
  const check = (title, by, env, want, { version = VERSION, built = env, files } = {}) => {
    const dir = path.join(root, `case-${++count}`);
    mkdirSync(dir);
    writeFileSync(path.join(dir, 'SHA256SUMS.txt'), sums);
    for (const [index, suffix] of ['minisig', 'slhdsa'].entries()) {
      if (by[index] === '-') continue;
      copyFileSync(path.join(signed[by[index]], `SHA256SUMS.txt.${suffix}`),
        path.join(dir, `SHA256SUMS.txt.${suffix}`));
    }
    const embedded = `\0dummy\0${built.MISTL_RELEASE_PUBKEY ?? ''}${built.MISTL_RELEASE_SLHDSA_PUBKEY ?? ''}\0`;
    for (const [name, body] of Object.entries(files ?? {
      [`mistl-v${version}-x86_64-unknown-linux-gnu`]: embedded,
      [`mistl-v${version}-x86_64-pc-windows-msvc.exe`]: embedded,
      [`mistl-v${version}-x86_64-unknown-linux-gnu.tar.gz`]: 'packed',
    })) writeFileSync(path.join(dir, name), body);
    const run = sh('verify-release.sh', dir, version, env);
    const good = want === null ? run.ok : !run.ok && run.text.includes(want);
    if (!good) failures += 1;
    console.log(`${good ? 'ok  ' : 'FAIL'} ${want === null ? 'publish' : 'refuse '} ${title}`);
    if (!good) console.log(run.text);
  };

  const A = pin(a.minisign, a.slhdsa);
  const B = pin(b.minisign, b.slhdsa);
  const wrong = (scheme) => `${scheme} signature is not from the key embedded`;
  const notOld = (scheme) => `${scheme} signature is not from the OLD key`;

  check('normal: both keys match', 'aa', A, null);
  check('normal: whole minisign.pub file as the setting', 'aa', { ...A, MISTL_RELEASE_PUBKEY: a.minisignFile }, null);
  check('normal: no keys at all, as today', '--', {}, null);
  check('normal: minisign only', 'a-', pin(a.minisign), null);
  check('normal: SLH-DSA signed before its key is embedded', 'aa', pin(a.minisign), null);
  check('normal: signed before any key is embedded', 'aa', {}, null);
  check('normal: another minisign key', 'ba', A, wrong('minisign'));
  check('normal: another minisign key, minisign only', 'b-', pin(a.minisign), wrong('minisign'));
  check('normal: another SLH-DSA key', 'ab', A, wrong('SLH-DSA'));
  check('normal: both keys differ', 'bb', A, wrong('minisign'));
  check('normal: no minisign signature', '-a', A, 'no SHA256SUMS.txt.minisig');
  check('normal: no SLH-DSA signature', 'a-', A, 'no SHA256SUMS.txt.slhdsa');
  check('normal: embedded minisign key but nothing signed', '--', pin(a.minisign), 'no SHA256SUMS.txt.minisig');
  check('normal: SLH-DSA key alone', 'aa', pin(null, a.slhdsa), 'needs MISTL_RELEASE_PUBKEY');
  check('normal: broken SLH-DSA key', 'aa', pin(a.minisign, 'dummy'), 'not 64 base64');
  check('normal: one binary built with another key', 'aa', A, 'does not embed', { built: pin(a.minisign, b.slhdsa) });
  check('normal: built before the keys were set', 'aa', A, 'does not embed', { built: {} });
  check('normal: no binary', 'aa', A, 'no mistl-v2.0.0 binary', { files: {} });

  // a is the old key set, b the new one.
  check('rotation of both, declared', 'aa', { ...B, ...moving(a) }, null);
  check('rotation of both, declared with v', 'aa', { ...B, ...moving(a, `v${VERSION}`) }, null);
  check('rotation of minisign only, declared', 'aa', { ...pin(b.minisign, a.slhdsa), ...moving({ minisign: a.minisign }) }, null);
  check('rotation of SLH-DSA only, declared', 'aa', { ...pin(a.minisign, b.slhdsa), ...moving({ slhdsa: a.slhdsa }) }, null);
  check('rotation of both, not declared', 'aa', B, wrong('minisign'));
  check('rotation of SLH-DSA, not declared', 'aa', pin(a.minisign, b.slhdsa), wrong('SLH-DSA'));
  check('rotation of both, only minisign declared', 'aa', { ...B, ...moving({ minisign: a.minisign }) }, wrong('SLH-DSA'));
  check('rotation declared, already signed with the new keys', 'bb', { ...B, ...moving(a) }, notOld('minisign'));
  check('rotation declared, SLH-DSA already signed with the new key', 'ab', { ...B, ...moving(a) }, notOld('SLH-DSA'));
  check('rotation declared without an old key', 'aa', { ...B, ...moving({}) }, 'set MISTL_RELEASE_OLD_PUBKEY');
  check('rotation declared, old key still embedded', 'aa', { ...A, ...moving(a) }, 'must be the new minisign key');
  check('rotation declared for a prerelease', 'aa', { ...B, ...moving(a, '2.0.0-beta.1') }, 'is a prerelease', { version: '2.0.0-beta.1' });
  check('rotation declared, old binaries', 'aa', { ...B, ...moving(a) }, 'does not embed', { built: A });
  check('after the rotation, new keys, declaration left over', 'bb', { ...B, ...moving(a, '1.9.0') }, null);
  check('after the rotation, still signed with the old keys', 'aa', { ...B, ...moving(a, '1.9.0') }, wrong('minisign'));
  check('leaked key: both switched at once, no transition', 'bb', B, null);
} finally {
  rmSync(root, { recursive: true, force: true });
}
if (existsSync(root)) throw new Error('scratch directory left behind');
console.log(`${count - failures} of ${count} cases as expected`);
process.exit(failures === 0 ? 0 : 1);
