#!/usr/bin/env node
// Smoke test of the Linux files of a release, as a user gets them: the raw
// binary and the binary unpacked from the .tar.gz, each in a stock container
// of every supported distribution. Nothing is installed there, so a binary
// that needs a newer glibc or a missing library fails here, not at a user.
//
//   node scripts/test-linux-dist.mjs DIR --version V [--commit SHA]
//        [--target TRIPLE] [--image IMG]...
//
// DIR holds mistl-vV-TRIPLE, mistl-vV-TRIPLE.tar.gz and SHA256SUMS.txt, for
// example from `gh release download`. Checked per image and form: both
// SHA-256 sums, the files in the archive, the unpacked binary against the raw
// one, version, channel, commit and target, and a daemon start, store
// put/get and stop. Needs Docker and a host of the target's architecture.
// Containers have no network, no capabilities and a read-only root; DIR is
// mounted read-only. Only pulling a missing image uses the network.
import { spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import path from 'node:path';
import { parseArgs } from 'node:util';

const { values: opt, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    version: { type: 'string' },
    commit: { type: 'string' },
    target: { type: 'string', default: 'x86_64-unknown-linux-gnu' },
    image: { type: 'string', multiple: true, default: ['ubuntu:24.04', 'debian:13'] },
  },
});
if (positionals.length !== 1 || !opt.version) {
  console.error('usage: test-linux-dist.mjs DIR --version V [--commit SHA] [--target TRIPLE] [--image IMG]...');
  process.exit(2);
}
const dir = path.resolve(positionals[0]);
const name = `mistl-v${opt.version}-${opt.target}`;
for (const file of [name, `${name}.tar.gz`, 'SHA256SUMS.txt']) {
  if (!existsSync(path.join(dir, file))) {
    console.error(`FAIL: ${file} is missing in ${positionals[0]}`);
    process.exit(1);
  }
}

// $1: raw | archive, $2: file name without .tar.gz. Output before the marker
// is for people, after it is `mistl build-info`.
const MARK = '@@build-info';
const inside = `
set -eu
fail() { echo "FAIL: $*" >&2; exit 1; }
sum() { awk -v f="$1" '$2 == f { print $1 }' /dist/SHA256SUMS.txt; }
mkdir /tmp/home /tmp/run
cd /tmp/run
case "$1" in
  raw) file=$2; cp "/dist/$file" mistl ;;
  archive)
    file=$2.tar.gz
    cp "/dist/$file" /tmp/archive
    [ "$(tar tzf /tmp/archive | sort | tr '\\n' ' ')" = "README.md mistl " ] ||
      fail "unexpected files in the archive: $(tar tzf /tmp/archive | tr '\\n' ' ')"
    tar xzf /tmp/archive
    [ -s README.md ] || fail "README.md is empty"
    [ -x mistl ] || fail "mistl in the archive is not executable" ;;
esac
want=$(sum "$file")
[ -n "$want" ] || fail "$file is not in SHA256SUMS.txt"
[ "$(sha256sum < "/dist/$file")" = "$want  -" ] || fail "SHA-256 of $file differs from SHA256SUMS.txt"
# The updater checks the unpacked binary against the line of the raw one.
[ "$(sha256sum < mistl)" = "$(sum "$2")  -" ] || fail "the binary differs from the raw one in SHA256SUMS.txt"
# A download has no executable bit.
[ "$1" = archive ] || chmod +x mistl

./mistl --version || fail "mistl --version exits with $?"
m() { ./mistl --state-dir /tmp/state --no-tray "$@"; }
m daemon start > /tmp/log 2>&1 || { cat /tmp/log >&2; fail "daemon start"; }
m daemon status > /tmp/status || fail "daemon status"
grep -qF "\\"version\\": \\"$3\\"" /tmp/status || fail "the daemon reports another version"
echo "smoke test" > /tmp/in
cid=$(m store put /tmp/in) || fail "store put"
m store get "$cid" --output /tmp/out > /dev/null || fail "store get"
cmp /tmp/in /tmp/out || fail "stored file differs"
m daemon stop > /dev/null || fail "daemon stop"
i=0
while m daemon status > /dev/null 2>&1; do
  i=$((i + 1)); [ $i -lt 50 ] || fail "the daemon does not stop"
  sleep 0.2
done
echo '${MARK}'
./mistl build-info
`;

const docker = (args, options = {}) => spawnSync('docker', args, { encoding: 'utf8', ...options });

function pull(image) {
  if (docker(['image', 'inspect', image]).status === 0) return;
  for (let attempt = 1; ; attempt++) {
    const result = docker(['pull', '--quiet', image]);
    if (result.status === 0) return;
    if (attempt === 3) throw new Error(`cannot pull ${image}: ${result.error?.message ?? result.stderr.trim()}`);
    spawnSync('sleep', ['10']);
  }
}

function check(image, form) {
  const container = `mistl-dist-${process.pid}-${form}`;
  const result = docker([
    'run', '--rm', '--init', '--name', container, '--pull', 'never',
    '--network', 'none', '--read-only', '--cap-drop', 'ALL', '--security-opt', 'no-new-privileges',
    '--user', `${process.getuid() || 65534}:${process.getgid() || 65534}`,
    '--tmpfs', '/tmp:mode=1777,exec', '--env', 'HOME=/tmp/home',
    '--mount', `type=bind,source=${dir},target=/dist,readonly`,
    image, 'sh', '-c', inside, 'sh', form, name, opt.version,
  ], { timeout: 120_000 });
  if (result.error) {
    docker(['rm', '--force', container]);
    throw new Error(`docker run: ${result.error.message}`);
  }
  if (result.status !== 0) throw new Error(`${result.stdout}${result.stderr}`.trim() || `exit ${result.status}`);
  const [shown, json] = result.stdout.split(`${MARK}\n`);
  const info = JSON.parse(json);
  const want = { version: opt.version, channel: 'stable', profile: 'release', dirty: false, target: opt.target };
  if (opt.commit) want.commit = opt.commit;
  for (const [key, value] of Object.entries(want)) {
    if (info[key] !== value) throw new Error(`${key} is ${JSON.stringify(info[key])}, not ${JSON.stringify(value)}`);
  }
  return `${shown.split('\n')[0]}, commit ${info.commit}`;
}

let failed = 0;
for (const image of opt.image) {
  for (const form of ['raw', 'archive']) {
    try {
      pull(image);
      console.log(`ok    ${image} ${form}: ${check(image, form)}`);
    } catch (error) {
      failed++;
      console.log(`FAIL  ${image} ${form}: ${error.message}`);
    }
  }
}
process.exit(failed ? 1 : 0);
