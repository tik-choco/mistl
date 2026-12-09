// Live check of tunnel invite links (docs/tunnel-invite.md) with two isolated
// daemons on ONE machine: the host shares a local echo server with one
// `tunnel invite <port>`, the guest joins with it, the host approves once, and the guest
// reconnects after each side was restarted without a second approval.
//
// Nothing outside a temp directory is written, and only daemons this script
// started are stopped. The daemons find each other through the normal
// signaling path, so the machine needs network access. A pass says nothing
// about two separate networks: run the guide's steps on two PCs for that.
//
// Usage: node scripts/test-tunnel-invite-e2e.mjs [--bin target/debug/mistl]
// Prints a JSON report on stdout (progress on stderr). Exits 0 only on a pass.
import { execFile } from 'node:child_process';
import { existsSync, mkdtempSync, rmSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { redact } from './web-host-e2e-report.mjs';

const START_TIMEOUT = 60_000;
const CONNECT_TIMEOUT = 180_000; // peers first meet through signaling

const { values: opts } = parseArgs({
  options: { bin: { type: 'string', default: `target/debug/mistl${process.platform === 'win32' ? '.exe' : ''}` } },
});
const bin = path.resolve(opts.bin);
if (!existsSync(bin)) throw new Error(`mistl binary not found: ${bin} (build it, or pass --bin)`);

const root = mkdtempSync(path.join(tmpdir(), 'mistl-tunnel-invite-e2e-'));
const secrets = new Set(); // room and node ids seen during the run
const clean = text => {
  let out = redact(text, { tempRoot: root }).replace(/mistl:\/\/tunnel\/[\w-]+/g, '<invite>');
  for (const secret of secrets) out = out.split(secret).join('<id>');
  return out;
};
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const t0 = Date.now();
const log = message => process.stderr.write(`[${((Date.now() - t0) / 1000).toFixed(1)}s] ${clean(message)}\n`);
function check(condition, message) {
  if (!condition) throw new Error(message);
}

async function waitFor(what, probe, ms) {
  const deadline = Date.now() + ms;
  let last;
  while (Date.now() < deadline) {
    try {
      const value = await probe();
      if (value) return value;
    } catch (error) {
      last = error;
    }
    await sleep(300);
  }
  throw new Error(`timed out after ${ms / 1000}s waiting for ${what}${last ? ` (last: ${last.message})` : ''}`);
}

class Pc {
  constructor(name) {
    this.name = name;
    this.started = false;
  }

  run(args, { timeout = 30_000, stdin = '' } = {}) {
    const argv = ['--state-dir', root, '--instance', `invite-${this.name}`, '--no-tray', ...args];
    return new Promise((resolve, reject) => {
      const child = execFile(bin, argv, { encoding: 'utf8', windowsHide: true, timeout }, (error, stdout, stderr) => {
        if (!error) return resolve(stdout.trim());
        const why = stderr.split('\n').filter(line => line.startsWith('error:')).join(' ') || `exit ${error.code ?? error.signal}`;
        reject(new Error(`${this.name}: mistl ${args.slice(0, 2).join(' ')}: ${why}`));
      });
      child.stdin.on('error', () => {});
      child.stdin.end(stdin);
    });
  }

  async json(args, options) {
    return JSON.parse(await this.run(args, options));
  }

  status() {
    return this.json(['tunnel', 'status']);
  }

  async restart() {
    await this.run(['daemon', 'stop']);
    await waitFor(`${this.name} to stop`, () => this.run(['daemon', 'status']).then(() => false, () => true), START_TIMEOUT);
    await this.run(['daemon', 'start'], { timeout: START_TIMEOUT });
    await waitFor(`${this.name} to resume its tunnel`, async () => (await this.status()).running, START_TIMEOUT);
  }
}

// The served application.
const echo = { server: null, port: 0, sockets: new Set() };
async function startEcho() {
  echo.server = net.createServer(socket => {
    echo.sockets.add(socket);
    socket.on('close', () => echo.sockets.delete(socket)).on('error', () => {});
    socket.pipe(socket);
  });
  await new Promise((resolve, reject) => echo.server.once('error', reject).listen(echo.port, '127.0.0.1', resolve));
  echo.port = echo.server.address().port;
}
async function stopEcho() {
  if (!echo.server) return;
  const closed = new Promise(resolve => echo.server.close(resolve));
  for (const socket of echo.sockets) socket.destroy();
  await closed;
  echo.server = null;
}

// One application connection: send a unique message and expect it back.
function roundTrip(port, ms) {
  return new Promise((resolve, reject) => {
    const message = `ping ${Math.random()}\n`;
    let received = '';
    const socket = net.connect(port, '127.0.0.1', () => socket.write(message));
    const finish = error => {
      clearTimeout(timer);
      socket.destroy();
      if (error) reject(error);
      else resolve(true);
    };
    const timer = setTimeout(() => finish(new Error('no reply')), ms);
    socket.on('data', data => {
      received += data;
      if (received === message) finish();
    });
    socket.on('error', finish).on('close', () => finish(new Error('closed without a reply')));
  });
}

const host = new Pc('host');
const guest = new Pc('guest');
const pcs = [host, guest];
const report = {
  tool: 'test-tunnel-invite-e2e',
  scope: 'one machine, two isolated instances, an echo server; not a result for separate PCs, networks or a real application',
  environment: { os: process.platform, arch: process.arch, node: process.version },
  ok: false,
  failed_stage: null,
  error: null,
  stages_ms: {},
};
const stage = async (name, work) => {
  const start = Date.now();
  report.failed_stage = name;
  await work();
  report.stages_ms[name] = Date.now() - start;
  report.failed_stage = null;
  log(`${name} ok (${report.stages_ms[name]} ms)`);
};

async function cleanup() {
  let stopped = true;
  for (const pc of pcs.filter(pc => pc.started)) {
    try {
      // `daemon status` never starts a daemon. Ask again if one was restarting.
      await waitFor(`${pc.name} to stop`, async () => {
        const gone = () => pc.run(['daemon', 'status']).then(() => false, () => true);
        if (await gone()) {
          await sleep(1000);
          return gone();
        }
        await pc.run(['daemon', 'stop']).catch(() => {});
        return false;
      }, 30_000);
    } catch (error) {
      stopped = false;
      log(`warning: ${error.message}; its state is kept in the temp directory`);
    }
  }
  await stopEcho();
  if (stopped) rmSync(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
}
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.once(signal, () => cleanup().finally(() => process.exit(130)));
}

try {
  await startEcho();
  let link;
  let localPort;
  const join = async () => {
    const joined = await guest.json(['tunnel', 'join', '-', '--json'], { stdin: `${link}\n`, timeout: 90_000 });
    return { ...joined.services[0], port: Number(joined.services[0].local.split(':').at(-1)) };
  };
  // Retries like a user pressing "connect" again, and never approves.
  const reconnect = async () => {
    await waitFor('a reconnection', () => roundTrip(localPort, 5_000), CONNECT_TIMEOUT);
    check((await host.status()).pending_auth.length === 0, 'the reconnection asked for another approval');
  };

  await stage('start', async () => {
    for (const pc of pcs) {
      // A release build registers itself to start at login on its first run.
      await pc.run(['autostart', 'disable']);
      pc.started = true;
      await pc.run(['daemon', 'start'], { timeout: START_TIMEOUT });
      await pc.run(['network', 'on']);
    }
    for (const pc of pcs) {
      await waitFor(`${pc.name} to turn connections on`, async () => (await pc.json(['network', 'status'])).state === 'on', START_TIMEOUT);
    }
  });
  await stage('invite', async () => {
    // One command serves the port and makes the link.
    const invite = await host.json(['tunnel', 'invite', String(echo.port), '--name', 'Demo', '--json']);
    ({ link } = invite);
    secrets.add(invite.room).add(invite.peer);
  });
  await stage('join', async () => {
    const service = await join();
    localPort = service.port;
    // The echo server holds the same port on this machine.
    check(localPort !== echo.port && !service.already_connected, 'join did not open a new local port');
    secrets.add((await guest.status()).self_id);
  });
  await stage('first_connection', async () => {
    let done = false;
    const connection = waitFor('the first connection', () => roundTrip(localPort, 60_000), CONNECT_TIMEOUT).finally(() => { done = true; });
    connection.catch(() => {});
    const request = await waitFor('the host to see the request', async () => (await host.status()).pending_auth[0], CONNECT_TIMEOUT);
    check(!done, 'the connection did not wait for approval');
    await waitFor('the guest to show that it waits', async () =>
      (await guest.status()).forwards.some(forward => forward.awaiting_approval), 30_000);
    const listed = await host.run(['tunnel', 'approve']);
    check(listed.split('\n').some(line => line.startsWith(`${request.id}\t`)), '`tunnel approve` did not list the request');
    await waitFor('the guest to show that it waits in `tunnel ls`', async () =>
      (await guest.run(['tunnel', 'ls'])).includes('waiting for the host to approve'), 30_000);
    await host.run(['tunnel', 'approve', String(request.id), '--remember']);
    await connection;
  });
  await stage('reconnect', reconnect);
  await stage('reconnect_after_app_restart', async () => {
    await stopEcho();
    await startEcho();
    await reconnect();
  });
  await stage('reconnect_after_guest_restart', async () => {
    await guest.restart();
    await reconnect();
  });
  await stage('reconnect_after_host_restart', async () => {
    await host.restart();
    await reconnect();
  });
  await stage('join_again', async () => {
    const service = await join();
    check(service.already_connected && service.port === localPort, 'joining again changed the local address');
    await reconnect();
  });
  report.ok = true;
} catch (error) {
  report.error = clean(error.message);
  log(`stopped at ${report.failed_stage}: ${error.message}`);
} finally {
  await cleanup();
}
process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
process.exitCode = report.ok ? 0 : 1;
