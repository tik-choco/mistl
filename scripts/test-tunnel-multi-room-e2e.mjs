// Three isolated daemons. B also hosts the only signaling relay on loopback.
// No public relay list, STUN or TURN. Run with --bin to test another build.
import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { connect, createServer } from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { Node, freePort, need, tcpOpen } from './relay-lab.mjs';

const { values } = parseArgs({ options: { bin: { type: 'string', default: 'target/debug/mistl' } } });
const bin = path.resolve(values.bin);
assert(existsSync(bin), `build mistl first or use --bin (${bin})`);
const root = mkdtempSync(path.join(tmpdir(), 'mistl-multi-'));
const relay = await freePort();
const [r1, r2] = [1, 2].map(i => `r${i}-${randomBytes(5).toString('hex')}`);
const a = new Node(bin, root, 'multi-a', relay, r1);
const b = new Node(bin, root, 'multi-b', relay);
const c = new Node(bin, root, 'multi-c', relay, r2);
const nodes = [a, b, c];
const status = node => node.call('tunnel.status');
const sockets = new Set();
const servers = [];
function track(socket) {
  sockets.add(socket);
  socket.on('error', () => {}).on('close', () => sockets.delete(socket));
  return socket;
}

// Tag replies to catch a forward connected to the wrong service.
async function service(tag) {
  const server = createServer(socket => {
    let buffer = '';
    track(socket).on('data', chunk => {
      buffer += chunk;
      while (buffer.includes('\n')) {
        const end = buffer.indexOf('\n') + 1;
        socket.write(tag + buffer.slice(0, end));
        buffer = buffer.slice(end);
      }
    });
  });
  servers.push(server);
  const port = await freePort();
  await new Promise((resolve, reject) => server.once('error', reject).listen(port, '127.0.0.1', resolve));
  return String(port);
}

function ping(socket, tag) {
  const text = randomBytes(12).toString('hex') + '\n';
  return new Promise((resolve, reject) => {
    let data = '';
    const timer = setTimeout(() => finish(new Error(`no reply from ${tag}`)), 8000);
    const closed = () => finish(new Error(`${tag} connection closed`));
    function received(chunk) {
      data += chunk;
      if (data.includes('\n')) finish(data === tag + text ? null : new Error('wrong echo reply'));
    }
    function finish(error) {
      clearTimeout(timer);
      socket.off('data', received).off('close', closed);
      if (error) reject(error);
      else resolve(true);
    }
    socket.on('data', received).once('close', closed).write(text);
  });
}

const open = port => track(connect(port, '127.0.0.1'));
const working = (port, tag) => need(`echo from ${tag}`, async () => {
  const socket = open(port);
  try { await ping(socket, tag); return socket; }
  catch (e) { socket.destroy(); throw e; }
});

async function joined() {
  const [bs, cs] = await Promise.all([status(b), status(c)]);
  assert.deepEqual(bs.rooms.map(r => r.room), [r1]);
  assert.deepEqual(cs.rooms.map(r => r.room), [r2]);
  const s = await need('two joined rooms with the expected peers', async () => {
    const s = await status(a);
    return s.rooms.length === 2 && s.rooms.every((r, i) =>
      r.running && r.primary === !i && r.join_state === 'joined' && r.room === [r1, r2][i]
      && r.peers.length === 1 && r.peers[0] === [bs, cs][i].self_id) && s;
  }, 90000);
  assert.equal(s.room, r1);
  assert.deepEqual(new Set(s.peers), new Set([bs.self_id, cs.self_id]));
  return s;
}

try {
  for (const node of nodes) {
    await node.prepare();
    for (const channel of ['dev', 'beta', 'stable']) {
      const file = path.join(root, channel, node.name, 'config/config.toml');
      let cfg = readFileSync(file, 'utf8').split('[chat_relay]')[0];
      if (node === b) cfg += `\n[tunnel]\nenabled = true\nauto_accept = true\nroom_id = "${r1}"\n`;
      if (node === a) cfg = cfg.replace('auto_accept = true', 'auto_accept = false');
      writeFileSync(file, cfg + '\n[chat_relay]\nenabled = false\nrooms = []\n');
    }
  }
  console.error('Starting local relay and three daemons');
  await b.start();
  await need('loopback relay', () => tcpOpen(relay));
  await Promise.all([a.start(), c.start()]);
  const [pa, pb, pc] = await Promise.all(['A', 'B', 'C'].map(service));
  const [ab, ac] = [await freePort(), await freePort()];
  await b.cli('tunnel', 'serve', pb);
  await c.cli('tunnel', 'serve', pc);
  await a.cli('tunnel', 'serve', pa);
  await a.cli('tunnel', 'connect', r1, `${ab}:${pb}`);
  await a.cli('tunnel', 'connect', r2, `${ac}:${pc}`);
  await a.cli('tunnel', 'serve', '--room', r2, pa);
  const first = await joined();
  const forwards = s => s.forwards.map(f => [f.room, f.direction, f.target, f.listen_port]).sort();
  assert.equal(first.forwards.length, 4);
  await assert.rejects(a.call('tunnel.forward.remove', {target: `tcp:${pa}`}), /multiple rooms/);
  await assert.rejects(a.call('tunnel.forward.add', {
    room: r2, direction: 'connect', target: 'tcp:123', proto: 'tcp', listen_port: ab,
  }), /already in use/);
  console.error('Checking simultaneous streams, duplicate targets and room-specific approvals');
  const [toB, toC] = await Promise.all([working(ab, 'B'), working(ac, 'C')]);
  const guestPorts = [await freePort(), await freePort()];
  const guests = await Promise.all([b, c].map(async (guest, i) => {
    const room = [r1, r2][i];
    const { link } = await a.json('tunnel', 'invite', '--room', room, pa, '--json');
    const parsed = await guest.call('tunnel.invite.parse', {link});
    assert(parsed.already_joined && !parsed.switches_room);
    const result = await guest.call('tunnel.invite.join', {link, listen_port: guestPorts[i]});
    assert.equal(result.previous_room, null);
    assert.equal(result.room, room);
    return open(Number(result.services[0].local.split(':').at(-1)));
  }));
  const pending = await need('two simultaneous approvals', async () => {
    const { pending_auth: rows } = await status(a);
    return rows.length === 2 && rows;
  });
  assert.notEqual(pending[0].id, pending[1].id);
  for (const room of first.rooms) {
    const row = pending.find(p => p.room === room.room);
    assert.equal(row.peer_id, room.peers[0]);
    await assert.rejects(a.call('tunnel.auth.approve', {id: row.id, room: room.primary ? r2 : r1}), /not found/);
    await a.cli('tunnel', 'approve', String(row.id));
  }
  await Promise.all([ping(toB, 'B'), ping(toC, 'C'), ...guests.map(s => ping(s, 'A'))]);
  console.error('Leaving and rejoining R2 while the original R1 sockets stay open');
  await a.cli('tunnel', 'room', '--leave', r2);
  await need('R2 socket closed', () => toC.destroyed);
  assert.deepEqual((await status(a)).rooms.map(r => r.room), [r1]);
  await Promise.all([ping(toB, 'B'), ping(guests[0], 'A')]);
  await a.cli('tunnel', 'room', '--join', r2);
  assert.deepEqual(forwards(await joined()), forwards(first));
  await Promise.all([ping(toB, 'B'), working(ac, 'C')]);
  console.error('Restarting A and checking both restored rooms and listeners');
  await a.stop();
  await a.start();
  assert.deepEqual(forwards(await joined()), forwards(first));
  await Promise.all([working(ab, 'B'), working(ac, 'C')]);
  const promoted = await a.call('tunnel.room.leave', {room:r1});
  assert.deepEqual(promoted.rooms, [r2]);
  assert.equal((await status(a)).room, r2);
  assert.equal((await a.call('tunnel.room.leave', {room:r2})).running, false);
  assert.deepEqual((await status(a)).rooms.map(r => [r.room, r.running]), [[r2,false]]);
  console.log(JSON.stringify({ok:true, daemons:3, rooms:2, restoredForwards:4}));
} finally {
  for (const socket of sockets) socket.destroy();
  for (const server of servers) server.close();
  await Promise.all(nodes.map(n => n.stop()));
  rmSync(root, {recursive:true, force:true});
}
