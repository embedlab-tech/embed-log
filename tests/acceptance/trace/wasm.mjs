// node wasm.mjs TRACE.WASM  reads one JSON job from stdin: {"metadata", "ticks", "clocks": [[ns, ms]], "pushes": [{"bytes": base64, "gaps"}],
// "questions": [text]} and prints {"pushed": [0 or 1], "answers": [text], "memory": bytes, "exports", "imports"}.
import fs from 'node:fs';

const module = new WebAssembly.Module(fs.readFileSync(process.argv[2]));
const w = new WebAssembly.Instance(module, {}).exports;
const job = JSON.parse(fs.readFileSync(0, 'utf8'));
const text = value => new TextEncoder().encode(value);

export function lend(bytes, use) {
  const p = w.trace_alloc(bytes.length);
  new Uint8Array(w.memory.buffer, p, bytes.length).set(bytes);
  try { return use(p, bytes.length); } finally { w.trace_free(p, bytes.length); }
}
function ask(handle, question) {
  const p = lend(text(question), (q, n) => w.trace_query(handle, q, n)) >>> 0;
  const n = new DataView(w.memory.buffer).getUint32(p, true);
  return new TextDecoder('utf-8', { fatal: true }).decode(new Uint8Array(w.memory.buffer, p + 4, n));
}
function open() {
  const h = lend(text(job.metadata), w.trace_open);
  if (job.ticks) w.trace_ticks_per_sec(h, job.ticks);
  for (const [ns, ms] of job.clocks || []) w.trace_clock(h, BigInt(ns), ms);
  return h;
}
const fill = h => (job.pushes || []).map(p => lend(new Uint8Array(Buffer.from(p.bytes, 'base64')), (b, n) =>
  p.gaps?.length ? lend(text(JSON.stringify(p.gaps)), (g, m) => w.trace_push(h, b, n, g, m)) : w.trace_push(h, b, n, 0, 0)));

const out = { exports: WebAssembly.Module.exports(module).map(e => e.name), imports: WebAssembly.Module.imports(module).length };
if (job.round) {              // open, use and close again and again: the memory must level off
  out.memory = [];
  for (let n = 0; n < job.round; n++) {
    const h = open(); fill(h); for (const q of job.questions) ask(h, q); w.trace_close(h);
    out.memory.push(w.memory.buffer.byteLength);
  }
} else {
  const h = open();
  out.handle = h;
  out.pushed = fill(h);
  out.answers = job.questions.map(q => ask(h, q));
  const other = open();       // a second trace beside it stays empty and does not disturb the first
  out.other = [ask(other, '{"get": "lanes"}'), job.questions.length ? ask(h, job.questions[0]) : null];
  w.trace_close(h);
  out.closed = [ask(h, '{"get": "lanes"}'), w.trace_push(h, 0, 0, 0, 0), ask(12345, '{"get": "lanes"}')];
}
console.log(JSON.stringify(out));
