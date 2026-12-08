// HTTP API from Node (no packages): a write, then the due event over a
// WebSocket opened with a one-time ticket, as a browser would.
//
//   KIVY_TIME_HTTP=http://127.0.0.1:7170 KIVY_TIME_TOKEN=... node http_ws.mjs
const BASE = process.env.KIVY_TIME_HTTP ?? "http://127.0.0.1:7170";
const auth = process.env.KIVY_TIME_TOKEN ? { authorization: `Bearer ${process.env.KIVY_TIME_TOKEN}` } : {};
const KEY = "examples/node/report";

async function call(method, path, body) {
  const r = await fetch(BASE + path, {
    method,
    headers: { "content-type": "application/json", ...auth },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  if (!r.ok) throw new Error(`${method} ${path}: ${r.status} ${await r.text()}`);
  return r.status === 204 ? null : r.json();
}

// Browsers can't put a token on a WebSocket or EventSource: trade it for a
// ticket (one use, short-lived) and pass that in the URL.
const { ticket } = await call("POST", "/v1/tickets");
const ws = new WebSocket(`${BASE.replace(/^http/, "ws")}/v1/ws?filter=examples/node/*&ticket=${ticket}`);
await new Promise((ok, fail) => {
  ws.onopen = ok;
  ws.onerror = fail;
});

const due = new Promise((ok, fail) => {
  const t = setTimeout(() => fail(new Error("no event within 10 s")), 10_000);
  ws.onmessage = (m) => {
    const msg = JSON.parse(m.data); // {type: "due", cursor, event} | lagged | reset
    if (msg.type === "due") {
      clearTimeout(t);
      ok(msg);
    }
  };
});

const w = await call("PUT", `/v1/keys/${encodeURIComponent(KEY)}`, { time: "+300ms", value: 42, fire: true });
console.log("written:", w);
const msg = await due;
console.log("due:", msg.event.key, msg.event.value, "resume cursor:", msg.cursor);
if (msg.event.key !== KEY) throw new Error(`unexpected key ${msg.event.key}`);
ws.close();
