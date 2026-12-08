// A webhook receiver checking Standard Webhooks signatures (what the
// `standardwebhooks` package does, inlined). It schedules an event for
// itself and exits once it has received and verified it.
import { createHmac, timingSafeEqual } from "node:crypto";
import http from "node:http";

const secret = Buffer.from(process.env.KIVY_TIME_WEBHOOK_SECRET.replace(/^whsec_/, ""), "base64");
const PORT = Number(process.env.KIVY_TIME_NODE_HOOK_PORT ?? 8002);
const BASE = process.env.KIVY_TIME_HTTP ?? "http://127.0.0.1:7170";
const KEY = "examples/webhook/node";
const seen = new Set();

function verify(h, body) {
  const id = h["webhook-id"];
  const ts = h["webhook-timestamp"];
  if (Math.abs(Date.now() / 1000 - Number(ts)) > 300) throw new Error("timestamp too old or in the future");
  const want = createHmac("sha256", secret).update(`${id}.${ts}.`).update(body).digest();
  // One "v1,<sig>" per configured secret (rotation), space-separated.
  const ok = h["webhook-signature"].split(" ").some((s) => {
    const got = Buffer.from(s.replace(/^v1,/, ""), "base64");
    return got.length === want.length && timingSafeEqual(got, want);
  });
  if (!ok) throw new Error("bad signature");
  return JSON.parse(body);
}

let done;
const received = new Promise((ok) => {
  done = ok;
});
const server = http.createServer((req, res) => {
  const chunks = [];
  req.on("data", (c) => chunks.push(c));
  req.on("end", () => {
    let event;
    try {
      event = verify(req.headers, Buffer.concat(chunks));
    } catch (e) {
      console.log("rejected:", e.message);
      res.writeHead(401).end();
      return;
    }
    res.writeHead(204).end(); // any 2xx acks; anything else is retried
    if (seen.has(req.headers["webhook-id"])) return; // at least once: drop duplicates
    seen.add(req.headers["webhook-id"]);
    console.log("verified:", event.type, event.data.key, event.data.value);
    if (event.data.key === KEY) done();
  });
});
await new Promise((ok) => server.listen(PORT, "127.0.0.1", ok));

const auth = process.env.KIVY_TIME_TOKEN ? { authorization: `Bearer ${process.env.KIVY_TIME_TOKEN}` } : {};
const r = await fetch(`${BASE}/v1/keys/${encodeURIComponent(KEY)}`, {
  method: "PUT",
  headers: { "content-type": "application/json", ...auth },
  body: JSON.stringify({ time: "+200ms", value: "invoice 8", fire: true }),
});
if (!r.ok) throw new Error(`write: ${r.status}`);
const timeout = new Promise((_, fail) => setTimeout(() => fail(new Error("no verified webhook within 15 s")), 15_000));
await Promise.race([received, timeout]);
server.close();
process.exit(0);
