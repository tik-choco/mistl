// Driven by the ignored Rust MCP interop test. This endpoint uses the built
// provider SDK and substitutes only the room transport and browser storage.
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";
import assert from "node:assert/strict";

const sdkUrl = pathToFileURL(process.env.MISTLIB_MCP_DIST);
const { createProvider, webCryptoBindingSigner } = await import(sdkUrl);
const { ed25519DidKey } = await import(new URL("provider/identity.js", sdkUrl));
Object.defineProperty(globalThis, "location", { value: { origin: "https://notes.example" } });
const keys = await crypto.subtle.generateKey({ name: "Ed25519" }, false, ["sign", "verify"]);
const signer = webCryptoBindingSigner(ed25519DidKey(new Uint8Array(await crypto.subtle.exportKey("raw", keys.publicKey))), keys.privateKey);
const messages = new Set(), peers = new Set(), storage = new Map();
const send = value => process.stdout.write(JSON.stringify(value) + "\n");
const transport = {
  selfNodeId: "provider-test",
  join(room) { send({ op: "join", room }); },
  leave(room) { send({ op: "leave", room }); },
  send(room, to, bytes) {
    assert.equal(to, "gateway-test");
    send({ op: "send", room, data: Buffer.from(bytes).toString("base64url") });
  },
  onMessage(cb) { messages.add(cb); return () => messages.delete(cb); },
  onPeer(cb) { peers.add(cb); return () => peers.delete(cb); },
};
const provider = createProvider({ namespace: "interop", title: "Interop test", signer, transport,
  storage: { getItem: k => storage.get(k) ?? null, setItem: (k,v) => storage.set(k,v), removeItem: k => storage.delete(k) } });
provider.registerTool("echo", { inputSchema: { type: "object", properties: { text: { type: "string" } }, required: ["text"], additionalProperties: false }, annotations: { readOnlyHint: true, destructiveHint: false } }, ({ text }) => ({ text }));
const input = createInterface({ input: process.stdin });
input.on("line", line => {
  const value = JSON.parse(line);
  if (value.op === "code") {
    provider.pair(value.code).then(() => send({ op: "paired" })).catch(e => { console.error(e); process.exitCode = 1; input.close(); });
  } else if (value.op === "message") {
    for (const cb of messages) cb(value.room, "gateway-test", new Uint8Array(Buffer.from(value.data, "base64url")));
  } else if (value.op === "done") {
    provider.dispose().then(() => { send({ op: "done" }); input.close(); process.stdin.destroy(); });
  }
});
input.on("close", () => { void provider.dispose(); });
