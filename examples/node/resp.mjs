// Redis protocol from Node with a minimal RESP client (ioredis works the
// same: `redis.call("KT.SUB.READ", "node-jobs", "BLOCK", 5000)`).
//
//   KIVY_TIME_RESP=127.0.0.1:6380 KIVY_TIME_TOKEN=... node resp.mjs
import net from "node:net";

const [host, port] = (process.env.KIVY_TIME_RESP ?? "127.0.0.1:6380").split(":");
const sock = net.connect(Number(port), host);
let buf = Buffer.alloc(0);
const waiting = [];
sock.on("data", (d) => {
  buf = Buffer.concat([buf, d]);
  drain();
});

// Parses one reply at `at`; returns [value, next] or null when incomplete.
function parse(at) {
  const end = buf.indexOf("\r\n", at);
  if (end < 0) return null;
  const kind = String.fromCharCode(buf[at]);
  const line = buf.toString("utf8", at + 1, end);
  if (kind === "+") return [line, end + 2];
  if (kind === ":") return [Number(line), end + 2];
  if (kind === "-") return [new Error(line), end + 2];
  if (kind === "$") {
    const n = Number(line);
    if (n < 0) return [null, end + 2];
    if (buf.length < end + 2 + n + 2) return null;
    return [buf.toString("utf8", end + 2, end + 2 + n), end + 4 + n];
  }
  if (kind === "*") {
    const out = [];
    let next = end + 2;
    for (let i = 0; i < Number(line); i++) {
      const r = parse(next);
      if (!r) return null;
      out.push(r[0]);
      next = r[1];
    }
    return [out, next];
  }
  throw new Error(`bad reply ${line}`);
}

function drain() {
  for (let r; waiting.length && (r = parse(0)); ) {
    buf = buf.subarray(r[1]);
    const { ok, fail } = waiting.shift();
    if (r[0] instanceof Error) fail(r[0]);
    else ok(r[0]);
  }
}

function cmd(...args) {
  const parts = args.map((a) => `$${Buffer.byteLength(String(a))}\r\n${a}\r\n`);
  sock.write(`*${args.length}\r\n${parts.join("")}`);
  return new Promise((ok, fail) => waiting.push({ ok, fail }));
}

// RESP2 maps are flat [k1, v1, k2, v2, ...] arrays.
const map = (flat) => Object.fromEntries(flat.flatMap((v, i) => (i % 2 ? [] : [[v, flat[i + 1]]])));

if (process.env.KIVY_TIME_TOKEN) await cmd("AUTH", process.env.KIVY_TIME_TOKEN);
await cmd("KT.SUB.DEL", "node-jobs").catch(() => {});
await cmd("KT.SUB.CREATE", "node-jobs", "FILTER", "examples/resp/node/*");
console.log("set:", map(await cmd("KT.SET", "examples/resp/node/job", "+200ms", "VALUE", "hello", "FIRE")));
const { items } = map(await cmd("KT.SUB.READ", "node-jobs", "CONSUMER", "c1", "COUNT", 1, "BLOCK", 5000));
if (!items?.length) throw new Error("no event within 5 s");
const ev = map(items[0]);
console.log("due:", ev.key, ev.value, "id", ev.id);
console.log("acked:", await cmd("KT.ACK", "node-jobs", ev.id));
sock.end();
