// Two made-up instances and a relay on this machine. Nothing leaves loopback.
//   bun crates/mtw-mesh/trial/trial.ts <dir with the binaries>
import { randomBytes, createPrivateKey, createPublicKey } from "node:crypto";
import { copyFileSync, mkdtempSync, writeFileSync, realpathSync } from "node:fs";
import { tmpdir, networkInterfaces } from "node:os";
import { join, resolve } from "node:path";

const bins = resolve(process.argv[2] ?? "target/release");
const dir = realpathSync(mkdtempSync(join(tmpdir(), "mesh-")));
const NODE = join(dir, "mtw-mesh");
copyFileSync(join(bins, "mtw-mesh"), NODE);
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
let failed = 0;
const check = (name: string, ok: boolean, more: unknown = "") => { if (!ok) failed++; console.log(`${ok ? "ok  " : "FAIL"} ${name} ${more === "" ? "" : JSON.stringify(more)}`); };

/** An Ed25519 seed and the public id iroh derives from it. */
function person() {
  const seed = randomBytes(32);
  const k = createPrivateKey({ key: Buffer.concat([Buffer.from("302e020100300506032b657004220420", "hex"), seed]), format: "der", type: "pkcs8" });
  return { key: seed.toString("hex"), id: createPublicKey(k).export({ format: "der", type: "spki" }).subarray(-32).toString("hex") };
}

async function lines(stream: ReadableStream<Uint8Array>, on: (l: string) => void) {
  let rest = ""; const d = new TextDecoder();
  for await (const c of stream) { rest += d.decode(c, { stream: true }); const p = rest.split("\n"); rest = p.pop()!; p.forEach(on); }
  if (rest) on(rest);
}

/** Sits in front of the relay: sees all the relay sees, and can add distance. */
function tap(to: number, oneWay = 0) {
  const seen: Buffer[] = [];
  const later = (f: () => void) => (oneWay ? setTimeout(f, oneWay) : f());
  const server = Bun.listen<{ up?: any; wait: Buffer[] }>({ hostname: "127.0.0.1", port: 0, socket: {
    open(s) { s.data = { wait: [] };
      Bun.connect({ hostname: "127.0.0.1", port: to, socket: {
        open(u) { s.data.up = u; s.data.wait.forEach((b) => u.write(b)); s.data.wait = []; },
        data(_u, b) { const c = Buffer.from(b); seen.push(c); later(() => s.write(c)); },
        close() { s.end(); }, error() {} } }); },
    data(s, b) { const c = Buffer.from(b); later(() => (s.data.up ? s.data.up.write(c) : s.data.wait.push(c))); },
    close(s) { s.data.up?.end(); }, error() {} } });
  return { url: `http://127.0.0.1:${server.port}`, port: server.port, bytes: () => Buffer.concat(seen) };
}

type Ev = { ev: string; link?: string; msg?: any; why?: string; id?: string; at: number };
function node(opts: { trace?: boolean; jail?: number } = {}) {
  let cmd = [NODE];
  if (opts.jail) {
    const profile = join(dir, `jail-${opts.jail}.sb`);
    writeFileSync(profile, `(version 1)(allow default)
(deny file-read* (subpath "/Users"))(deny file-write*)
(deny process-exec)(allow process-exec (literal "${NODE}"))
(deny network-outbound)(allow network-outbound (remote ip "localhost:${opts.jail}"))(deny network-inbound)`);
    cmd = ["/usr/bin/sandbox-exec", "-f", profile, NODE];
  }
  const p = Bun.spawn(cmd, { stdin: "pipe", stdout: "pipe", stderr: "pipe", cwd: dir, env: { RUST_LOG: opts.trace ? "trace" : "warn" } });
  const evs: Ev[] = []; const log: string[] = []; const subs = new Set<(e: Ev) => void>();
  lines(p.stdout, (l) => { const e = { ...JSON.parse(l), at: performance.now() }; evs.push(e); subs.forEach((f) => f(e)); });
  lines(p.stderr, (l) => log.push(l));
  const send = (o: unknown) => { p.stdin.write(JSON.stringify(o) + "\n"); p.stdin.flush(); };
  const wait = (f: (e: Ev) => boolean, ms = 15000, from = 0) => new Promise<Ev | null>((ok) => {
    const had = evs.slice(from).find(f); if (had) return ok(had);
    const t = setTimeout(() => { subs.delete(on); ok(null); }, ms);
    const on = (e: Ev) => { if (f(e)) { clearTimeout(t); subs.delete(on); ok(e); } }; subs.add(on); });
  return { p, evs, log, send, wait, subs, end: () => { p.stdin.end(); return p.exited; } };
}
const link = (key: string, peer: string, relay: string, name = "x") => ({ cmd: "link", link: name, key, peer, relay });
const say = (text: string, name = "x") => ({ cmd: "send", link: name, msg: { t: "say", text } });

const relayP = Bun.spawn([join(bins, "examples/relay")], { stdin: "pipe", stdout: "pipe" });
let port = 0; lines(relayP.stdout, (l) => { port ||= +l; }); while (!port) await sleep(20);

async function pair(t: { url: string }, o: any = {}) {
  const [A, B] = [person(), person()]; const [a, b] = [node(o), node(o)];
  a.send(link(A.key, B.id, t.url)); b.send(link(B.key, A.id, t.url));
  const ups = await Promise.all([a.wait((e) => e.ev === "up"), b.wait((e) => e.ev === "up")]);
  return { a, b, A, B, up: ups.every(Boolean) };
}
async function times(a: any, b: any, n: number) {
  b.subs.add((e: Ev) => { if (e.ev === "msg") b.send(say(e.msg.text)); });
  const out: number[] = [];
  for (let i = 0; i < n; i++) { const t = performance.now(); const from = a.evs.length; a.send(say(`m${i}`)); const e = await a.wait((e: Ev) => e.ev === "msg", 5000, from); if (e) out.push(e.at - t); await sleep(70); }
  out.sort((x, y) => x - y);
  return { n: out.length, half: +out[out.length >> 1].toFixed(1), p95: +out[Math.floor(out.length * 0.95)].toFixed(1), worst: +out.at(-1)!.toFixed(1) };
}
async function rude(mode: string, t: { url: string }, friend = true, trace = false) {
  // Only the lower id may call: the rude one gets that place, or nobody would pick up.
  const [[A, B], S] = [[person(), person()].sort((x, y) => (x.id < y.id ? -1 : 1)), person()]; const b = node({ trace });
  b.send(link(B.key, A.id, t.url)); await b.wait((e) => e.ev === "ready"); await sleep(400);
  const p = Bun.spawn([join(bins, "examples/rude")], { env: { KEY: friend ? A.key : S.key, PEER: B.id, RELAY: t.url, MODE: mode }, stdout: "pipe", stderr: "ignore" });
  const said = (await new Response(p.stdout).text()).trim(); await sleep(100);
  const r = { said, got: b.evs.filter((e) => e.ev === "msg").length, refused: [...new Set(b.evs.filter((e) => e.ev === "refused").map((e) => e.why))], log: b.log, alive: b.p.exitCode === null };
  await b.end(); return r;
}
const told = (log: string[]) => log.filter((l) => /got frame .*(ADD_?ADDR|ADD_IPV|REACH_?OUT|OBSERVED)/i.test(l));

await Promise.all([
  (async () => { // what the other side and the relay get to see
    const t = tap(port); const { a, b, A, B, up } = await pair(t, { trace: true });
    check("two instances meet through the relay", up);
    const secret = "frase-que-el-relay-no-debe-leer"; a.send(say(secret)); const m = await b.wait((e) => e.ev === "msg"); check("the message arrives", m?.msg.text === secret);
    await sleep(3000);
    const sockets = (pid: number) => Bun.spawnSync(["/usr/sbin/lsof", "-nP", "-a", "-i", "-p", String(pid)]).stdout.toString().split("\n").slice(1).filter(Boolean).map((l) => l.split(/\s+/).slice(7).join(" "));
    const s = [...sockets(a.p.pid), ...sockets(b.p.pid)];
    check("only TCP to the relay, no UDP socket", s.length > 0 && s.every((l) => l.startsWith("TCP") && l.includes(`->127.0.0.1:${t.port}`)), s.map((l) => l.replace(/:\d{5}/g, ":*")));
    check("no address told to the other side", told(a.log).length + told(b.log).length === 0, { traceLines: a.log.length + b.log.length });
    const raw = t.bytes();
    check("recording works: the relay sees who talks (ids in it)", raw.includes(Buffer.from(A.id, "hex")) && raw.includes(Buffer.from(B.id, "hex")), { bytes: raw.length });
    check("the relay cannot read the message", !raw.includes(secret));
    await Promise.all([a.end(), b.end()]);
  })(),
  (async () => { // the detector must fire when iroh runs with its defaults
    const r = await rude("leaky", tap(port), true, true); const mark = told(r.log).some((l) => l.includes("203.0.113.77"));
    check("control: a default iroh peer DOES give its address away, and we notice", mark, { frames: told(r.log).length });
    const mine = Object.values(networkInterfaces()).flat().filter((i) => i && !i.internal && i.family === "IPv4").map((i) => i!.address);
    check("control: its real local address too", mine.some((ip) => told(r.log).some((l) => l.includes(ip))));
    if (!mark) console.log(r.log.filter((l) => l.includes("203.0.113.77") || /got frame/.test(l)).slice(0, 8).join("\n"));
    check("we still do not go direct", /relay=true/.test(r.said) && !/ip=true/.test(r.said), r.said);
  })(),
  (async () => { const r = await rude("hello", tap(port), false); check("stranger: no answer", r.said === "no_answer" && r.got === 0 && r.refused.includes("stranger"), { said: r.said, refused: r.refused }); })(),
  ...([["file", "not_in_the_list"], ["extra", "not_in_the_list"], ["hidden", "bad_text"], ["big", "too_big"]] as const).map(async ([mode, why]) => { const r = await rude(mode, tap(port)); check(`friend gone bad, ${mode}: cut off`, r.got === 0 && r.refused.includes(why) && r.said.startsWith("closed") && r.alive, { refused: r.refused }); }),
  (async () => { const r = await rude("flood", tap(port)); check("flood of 500: cut off", r.got <= 45 && r.refused.includes("too_fast") && r.alive, { got: r.got }); })(),
  (async () => { const r = await rude("streams", tap(port)); check("no second channel", r.said === "second_stream=false two_way_stream=false" && r.got === 1, r.said); })(),
  (async () => { // least privilege
    const t = tap(port); const { a, b, up } = await pair(t, { jail: t.port });
    const read = Bun.spawnSync(["/usr/bin/sandbox-exec", "-p", '(version 1)(allow default)(deny file-read* (subpath "/Users"))', "/bin/ls", process.env.HOME!]);
    check("works locked up: no home folder, no writing, no other programs, only the relay", up && read.exitCode !== 0);
    await Promise.all([a.end(), b.end()]);
  })(),
  (async () => { // one key per relationship
    const t = tap(port); const [A1, A2, B, C] = [person(), person(), person(), person()]; const [a, b, c] = [node(), node(), node()];
    a.send(link(A1.key, B.id, t.url, "b")); a.send(link(A2.key, C.id, t.url, "c")); b.send(link(B.key, A1.id, t.url)); c.send(link(C.key, A2.id, t.url));
    await Promise.all([a.wait((e) => e.ev === "up" && e.link === "b"), a.wait((e) => e.ev === "up" && e.link === "c")]);
    a.send(say("solo para B", "b")); const got = await b.wait((e) => e.ev === "msg"); await sleep(300);
    check("two friends, two keys, nothing crosses", !!got && A1.id !== A2.id && !c.evs.some((e) => e.ev === "msg"));
    a.send({ cmd: "read", path: "/etc/passwd" }); check("the local pipe is a closed list too", !!(await a.wait((e) => e.why === "not_a_command")));
    await b.end(); check("friend leaves: noticed", !!(await a.wait((e) => e.ev === "down" && e.link === "b", 25000)));
    const from = a.evs.length; const b2 = node(); b2.send(link(B.key, A1.id, t.url)); const back = await a.wait((e) => e.ev === "up" && e.link === "b", 25000, from); check("friend returns: reconnected", !!back);
    await Promise.all([a.end(), b2.end(), c.end()]);
  })(),
]);
// Alone, so the rest does not distort it.
for (const [name, d] of [["same machine", 0], ["each 20 ms from the relay", 20], ["each 60 ms from the relay", 60]] as const) {
  const { a, b, up } = await pair(tap(port, d)); const r = await times(a, b, 60); check(`there and back, ${name}`, up && r.n === 60, r);
  const mem = Bun.spawnSync(["/bin/ps", "-o", "rss=", "-p", String(a.p.pid)]).stdout.toString().trim(); if (!d) console.log("     memory MB", Math.round(+mem / 1024));
  await Promise.all([a.end(), b.end()]);
}
relayP.stdin.end(); console.log(failed ? `${failed} FAILED` : "all passed"); process.exit(failed ? 1 : 0);
