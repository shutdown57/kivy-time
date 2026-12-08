// ioredis (RESP2; sends CLIENT SETNAME/INFO-style probes on connect).
import Redis from "ioredis";
const [host, port] = process.env.KIVY_TIME_RESP.split(":");
const r = new Redis({ host, port: Number(port), lazyConnect: true, maxRetriesPerRequest: 1 });
await r.connect();
if ((await r.ping()) !== "PONG") throw new Error("ping");
await r.call("KT.SET", "clients/ioredis", "+1h", "VALUE", "node");
const t = await r.get("clients/ioredis");
if (!t?.startsWith("20")) throw new Error(`get: ${t}`);
console.log("ioredis ok", t);
r.disconnect();
