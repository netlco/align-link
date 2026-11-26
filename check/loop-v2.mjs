// Align Link outputs loop test (protocol v2, Align Link 0.3.0): plays a distinct signal on every output of a device
// whose outputs come back on its inputs (output k on input k: a JACK loopback, BlackHole, or a cable per channel),
// records every input, and reports for each input which output it carries, how cleanly, at what level, with frames
// lost and the reference lane checked against its loop. 24 Nov 2026.
//
//   node loop-v2.mjs --match <device id or name part> [--out-match <part>] [--channels K] [--seconds 10]
//                    [--port 47800] [--origin http://localhost:5400] [--json <path>] [--rows all|fail]
//
// The signals. A play has 64 loop slots and up to 512 outputs, so each output cannot have a slot of its own. Each slot
// holds a multitone on its own comb of FFT bins (a seeded shuffle gives each slot 1 in 64 of the bins from about
// 375 Hz to 19 kHz at 48 kHz, so no slot repeats inside the loop; random phase,
// -26 dBFS RMS) over a loop of 32,768 frames, and output k plays slot k % 64 from start frame (k / 64) x shift, the
// shift being 32,768 / groups (4,096 at 512 outputs). One FFT of an input over one loop period says which slot it
// carries (the comb holding its power) and how much of any other slot leaks in; the circular correlation with that
// slot gives its lag, and the lag less the one loop delay every input shares gives the group. So input i is proved to
// carry output i, and only output i.
//
// PASS when every input carries only its own output (slot and group right, correlation >= 0.999, the loudest other
// comb >= 60 dB down, level within 0.5 dB of the loop's), inputs past the outputs are silent, the reference lane
// carries slot 0 as played (correlation >= 0.999), no block jumps, and status shows 0 dropped, 0 bad loops, 0 bad routes.
// Prints a table and writes it all to --json. Node 24 (its global WebSocket); no package needed.
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';

const argv = process.argv.slice(2);
const opt = (name, dflt) => {
  const i = argv.indexOf(`--${name}`);
  return i >= 0 && i + 1 < argv.length ? argv[i + 1] : dflt;
};
const PORT = opt('port', '47800');
const ORIGIN = opt('origin', 'http://localhost:5400');
const MATCH = opt('match', '');
const OUT_MATCH = opt('out-match', '');
const LIMIT = opt('channels', '') ? Number(opt('channels')) : Infinity;
const SECONDS = Math.max(8, Number(opt('seconds', 10)));
const JSON_PATH = opt('json', '');
const ROWS = opt('rows', 'auto');
// Seconds from play to the analysis window: ramps, the loop delay and queues (and on the Linux box, loopwire.sh
// patching up to 512 JACK cables after the open).
const SETTLE = Number(opt('settle', 2));
// --late: the route added mid-play check. Outputs 1 and 2 play (indexes 0 and 1), then --late-after
// seconds later a play names outputs 1, 2 and 3; output 3's delay against the reference lane must match outputs 1
// and 2 within one sample, and outputs 1 and 2 must not move across the add.
const LATE = argv.includes('--late');
const LATE_AFTER = Number(opt('late-after', 5));
const LATE_TOL = 1;
// The ramp both late plays carry; Align's page ramps (20 ms), and a ramp of 0 takes another branch in play.rs.
const LATE_RAMP = Number(opt('ramp-ms', 20));

const N = 32768; // loop frames, a power of two so one loop period is one FFT
const SLOTS = 64;
const TARGET_RMS = 0.05; // -26 dBFS
const GAIN = 1;
const LEVEL = 1;
const PASS_CORR = 0.999;
const PASS_LEAK_DB = -60;
const PASS_LEVEL_DB = 0.5;
const SILENT_RMS = 1e-5;

const t0 = Date.now();
const log = (...a) => console.log(`[${((Date.now() - t0) / 1000).toFixed(2)}s]`, ...a);
const db = (x) => (x > 0 ? 20 * Math.log10(x) : -Infinity);
const r2 = (x, d = 2) => (Number.isFinite(x) ? +x.toFixed(d) : null);

// ---- FFT (radix 2, in place) -----------------------------------------------------------------------------------
function fft(re, im, inverse = false) {
  const n = re.length;
  for (let i = 1, j = 0; i < n; i++) {
    let bit = n >> 1;
    for (; j & bit; bit >>= 1) j ^= bit;
    j ^= bit;
    if (i < j) {
      [re[i], re[j]] = [re[j], re[i]];
      [im[i], im[j]] = [im[j], im[i]];
    }
  }
  for (let len = 2; len <= n; len <<= 1) {
    const half = len >> 1;
    const ang = ((inverse ? 2 : -2) * Math.PI) / len;
    for (let k = 0; k < half; k++) {
      const wr = Math.cos(ang * k);
      const wi = Math.sin(ang * k);
      for (let i = k; i < n; i += len) {
        const b = i + half;
        const xr = re[b] * wr - im[b] * wi;
        const xi = re[b] * wi + im[b] * wr;
        re[b] = re[i] - xr;
        im[b] = im[i] - xi;
        re[i] += xr;
        im[i] += xi;
      }
    }
  }
  if (inverse) {
    for (let i = 0; i < n; i++) {
      re[i] /= n;
      im[i] /= n;
    }
  }
}

// ---- the 64 slot signals ---------------------------------------------------------------------------------------
const mulberry = (seed) => () => {
  seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
};
const BIN_LO = 256;
const BIN_HI = Math.floor(N * 0.4);
// Bins go to slots by a seeded shuffle, not b % 64: a comb of every 64th bin repeats (up to a phase) every
// N / 64 = 512 frames, so its lag was known only modulo 512 and a group shift of 4,096 could not be seen
// (measured 24 Nov 2:23 PM: the 8 inputs of one run read lags 320, 32064, 15680 and 7488).
const BIN_SLOT = new Int16Array(N / 2 + 1).fill(-1);
{
  const bins = [];
  for (let b = BIN_LO; b <= BIN_HI; b++) bins.push(b);
  const rnd = mulberry(77);
  for (let i = bins.length - 1; i > 0; i--) {
    const j = Math.floor(rnd() * (i + 1));
    [bins[i], bins[j]] = [bins[j], bins[i]];
  }
  bins.forEach((b, p) => {
    BIN_SLOT[b] = p % SLOTS;
  });
}
const combOf = (b) => BIN_SLOT[b];
const slotSig = [];
const slotSpec = [];
const slotEnergy = [];
for (let s = 0; s < SLOTS; s++) {
  const re = new Float64Array(N);
  const im = new Float64Array(N);
  const rnd = mulberry(1000 + s);
  for (let b = BIN_LO; b <= BIN_HI; b++) {
    if (BIN_SLOT[b] !== s) continue;
    const ph = rnd() * 2 * Math.PI;
    re[b] = Math.cos(ph);
    im[b] = Math.sin(ph);
    re[N - b] = Math.cos(ph);
    im[N - b] = -Math.sin(ph);
  }
  fft(re, im, true);
  let e = 0;
  for (let i = 0; i < N; i++) e += re[i] * re[i];
  const k = TARGET_RMS / Math.sqrt(e / N);
  const f32 = new Float32Array(N);
  for (let i = 0; i < N; i++) f32[i] = re[i] * k;
  slotSig.push(f32);
  // The spectrum and energy of the samples as sent (after float32 rounding).
  const sr = Float64Array.from(f32);
  const si = new Float64Array(N);
  let es = 0;
  for (let i = 0; i < N; i++) es += sr[i] * sr[i];
  fft(sr, si);
  slotSpec.push([sr, si]);
  slotEnergy.push(es);
}

// ---- the session ---------------------------------------------------------------------------------------------
const ws = new WebSocket(`ws://127.0.0.1:${PORT}`, { headers: { Origin: ORIGIN } });
ws.binaryType = 'arraybuffer';
const next = (pred, ms = 10000) =>
  new Promise((res, rej) => {
    const t = setTimeout(() => rej(new Error(`timeout waiting ${ms} ms`)), ms);
    waiters.push((m) => {
      if (!pred(m)) return false;
      clearTimeout(t);
      res(m);
      return true;
    });
  });
const waiters = [];
const statuses = [];
let opened = null;
let CH = 0; // channels in a block: inputs + the reference lane
let blocks = 0;
let jumps = 0;
let lostFrames = 0;
let badBlocks = 0;
let expectNext = -1;
let lastFrame = 0;
let winStart = -1; // absolute input frame where the analysis window starts
let win = null; // Float32Array per channel
let winFilled = 0;
let lastBlock = null;
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
// How many of the first k inputs have any sample above -100 dBFS in the newest block.
function liveInputs(k) {
  if (!lastBlock) return 0;
  const { f, n, ch } = lastBlock;
  let live = 0;
  for (let c = 0; c < k; c++) {
    for (let i = 0; i < n; i++) {
      if (Math.abs(f[i * ch + c]) > 1e-5) {
        live++;
        break;
      }
    }
  }
  return live;
}

ws.onmessage = (ev) => {
  if (typeof ev.data === 'string') {
    const m = JSON.parse(ev.data);
    if (m.t === 'status') statuses.push({ at_s: r2((Date.now() - t0) / 1000), ...m });
    else if (m.t !== 'hello') log(m.t, JSON.stringify(m).slice(0, 300));
    for (let i = 0; i < waiters.length; i++) if (waiters[i](m)) waiters.splice(i--, 1);
    return;
  }
  const b = new DataView(ev.data);
  if (b.getUint8(0) !== 0x41 || b.getUint8(1) !== 0x4c || b.getUint8(2) !== 0x4e || b.getUint8(3) !== 0x42) {
    badBlocks++;
    return;
  }
  const ch = b.getUint32(4, true);
  const first = Number(b.getBigUint64(12, true));
  const n = b.getUint32(20, true);
  if (!opened || ch !== CH) {
    badBlocks++;
    return;
  }
  blocks++;
  if (expectNext >= 0 && first !== expectNext) {
    jumps++;
    if (first > expectNext) lostFrames += first - expectNext;
  }
  expectNext = first + n;
  lastFrame = first + n;
  lastBlock = { f: new Float32Array(ev.data, 40, n * ch), n, ch };
  if (winStart < 0 || !win || winFilled >= N) return;
  const a = Math.max(first, winStart);
  const z = Math.min(first + n, winStart + N);
  if (z <= a) return;
  const f = new Float32Array(ev.data, 40, n * ch);
  for (let t = a; t < z; t++) {
    const src = (t - first) * ch;
    const dst = t - winStart;
    for (let c = 0; c < ch; c++) win[c][dst] = f[src + c];
  }
  winFilled += z - a;
};
let closing = false;
ws.onerror = (e) => {
  if (!closing) log('socket error', String(e.message ?? e));
};

function analyse(x, want) {
  // want: { slot, start } or null (should be silent). Returns the row.
  let e = 0;
  for (let i = 0; i < N; i++) e += x[i] * x[i];
  const rms = Math.sqrt(e / N);
  const row = { rms_db: rms > 0 ? r2(db(rms)) : '-inf' };
  if (rms < SILENT_RMS) return { ...row, silent: true };
  const re = Float64Array.from(x);
  const im = new Float64Array(N);
  fft(re, im);
  const comb = new Float64Array(SLOTS);
  let outside = 0;
  for (let b = 1; b < N / 2; b++) {
    const p = re[b] * re[b] + im[b] * im[b];
    const c = combOf(b);
    if (c >= 0) comb[c] += p;
    else outside += p;
  }
  let slot = 0;
  for (let s = 1; s < SLOTS; s++) if (comb[s] > comb[slot]) slot = s;
  let other = 0;
  for (let s = 0; s < SLOTS; s++) if (s !== slot && comb[s] > other) other = comb[s];
  const [sr, si] = slotSpec[slot];
  const yr = new Float64Array(N);
  const yi = new Float64Array(N);
  for (let k = 0; k < N; k++) {
    yr[k] = re[k] * sr[k] + im[k] * si[k];
    yi[k] = im[k] * sr[k] - re[k] * si[k];
  }
  fft(yr, yi, true);
  let lag = 0;
  for (let i = 1; i < N; i++) if (yr[i] > yr[lag]) lag = i;
  const corr = yr[lag] / Math.sqrt(e * slotEnergy[slot]);
  return {
    ...row,
    silent: false,
    slot,
    lag,
    corr: r2(corr, 5),
    // A comb with no power at all is '-inf' (JSON has no -Infinity, and null would compare as 0).
    leak_db: other > 0 ? r2(db(Math.sqrt(other / comb[slot]))) : '-inf',
    outside_db: outside > 0 ? r2(db(Math.sqrt(outside / comb[slot]))) : '-inf',
    want,
  };
}

// The route added mid-play check. Outputs 0, 1 and 2 carry slots 0, 1 and 2, all from start 0, and the reference is
// slot 0 from start 0, so on one timeline every input's lag against its own slot equals the reference lane's lag
// plus the one loop delay. Delay = (input lag - lane lag) mod N; output 2's must be within LATE_TOL of outputs 0 and 1.
async function lateRoute({ hello, input, rate, grab }) {
  const ref = { slot: 0, gain: GAIN, start: 0 };
  const route = (k) => ({ out: k, slot: k, gain: GAIN, start: 0 });
  const circ = (a, b) => {
    const d = (((a - b) % N) + N) % N;
    return d > N / 2 ? d - N : d;
  };
  const delays = (w, outs) => {
    const lane = analyse(w[CH - 1], null);
    const rows = outs.map((k) => ({ out: k, ...analyse(w[k], null) }));
    for (const r of rows) {
      r.slot_ok = !r.silent && r.slot === r.out && r.corr >= PASS_CORR;
      r.delay = r.slot_ok && !lane.silent ? (((r.lag - lane.lag) % N) + N) % N : null;
    }
    return { lane: { slot: lane.slot, corr: lane.corr, lag: lane.lag, silent: lane.silent }, rows };
  };
  ws.send(JSON.stringify({ t: 'level', gain: LEVEL, ramp_ms: 20 }));
  ws.send(JSON.stringify({ t: 'play', routes: [route(0), route(1)], ramp_ms: LATE_RAMP, reference: ref }));
  const playAt = Date.now();
  log('late: playing outputs 1 and 2 and the reference');
  await wait(SETTLE * 1000);
  const tLive = Date.now();
  while (liveInputs(2) < 2 && Date.now() - tLive < 60000) await wait(100);
  const before = delays(await grab(), [0, 1, 2]);
  const leftBefore = LATE_AFTER * 1000 - (Date.now() - playAt);
  if (leftBefore > 0) await wait(leftBefore);
  ws.send(JSON.stringify({ t: 'play', routes: [route(0), route(1), route(2)], ramp_ms: LATE_RAMP, reference: ref }));
  const addAt = Date.now();
  log(`late: added output 3 at ${r2((addAt - playAt) / 1000, 1)} s`);
  await wait(500);
  const tLive2 = Date.now();
  while (liveInputs(3) < 3 && Date.now() - tLive2 < 60000) await wait(100);
  await wait(SETTLE * 1000);
  const after = delays(await grab(), [0, 1, 2]);
  const finalStatus = await next((m) => m.t === 'status', 7000).catch(() => statuses.at(-1) ?? null);
  ws.send(JSON.stringify({ t: 'silence', ramp_ms: 20 }));
  await wait(150);
  ws.send(JSON.stringify({ t: 'close' }));
  await next((m) => m.t === 'closed', 5000).catch(() => null);

  const why = [];
  const [b0, b1, b2] = before.rows;
  const [a0, a1, a2] = after.rows;
  if (!b0.slot_ok || !b1.slot_ok) why.push('outputs 1 and 2 not clean before the add');
  if (!b2.silent) why.push('output 3 sounded before it was added');
  if (!a0.slot_ok || !a1.slot_ok || !a2.slot_ok) why.push('an output not clean after the add');
  const d = (x, y) => (x.delay === null || y.delay === null ? null : circ(x.delay, y.delay));
  const late0 = d(a2, a0);
  const late1 = d(a2, a1);
  const pair = d(a1, a0);
  const move0 = d(a0, b0);
  const move1 = d(a1, b1);
  if (late0 === null || Math.abs(late0) > LATE_TOL) why.push(`output 3 minus output 1: ${late0} frames`);
  if (late1 === null || Math.abs(late1) > LATE_TOL) why.push(`output 3 minus output 2: ${late1} frames`);
  if (pair === null || Math.abs(pair) > LATE_TOL) why.push(`output 2 minus output 1: ${pair} frames`);
  if (move0 === null || move0 !== 0) why.push(`output 1 moved ${move0} frames across the add`);
  if (move1 === null || move1 !== 0) why.push(`output 2 moved ${move1} frames across the add`);
  const st = finalStatus ?? {};
  if (st.dropped || st.bad_loops || st.bad_routes) why.push('status shows dropped, bad loops or bad routes');
  if (jumps || badBlocks) why.push(`${jumps} jumps, ${badBlocks} bad blocks`);
  const pass = why.length === 0;
  const summary = {
    t: 'loop-v2-late',
    pass,
    at: new Date().toISOString(),
    align_link: hello.version,
    host: hello.host,
    device: input.id,
    rate,
    added_after_s: r2((addAt - playAt) / 1000, 2),
    tolerance_frames: LATE_TOL,
    before,
    after,
    output3_minus_output1_frames: late0,
    output3_minus_output2_frames: late1,
    output2_minus_output1_frames: pair,
    output1_moved_frames: move0,
    output2_moved_frames: move1,
    jumps,
    frames_lost: lostFrames,
    bad_blocks: badBlocks,
    status: st,
    why: why.join('; ') || null,
  };
  console.log('');
  console.log(`Align Link ${hello.version} late-route check on ${input.id}: ${pass ? 'PASS' : 'FAIL'}`);
  console.log(`  output 3 added ${summary.added_after_s} s after outputs 1 and 2; delay against the reference lane, frames:`);
  console.log(`  before  out1 ${b0.delay}  out2 ${b1.delay}  out3 ${b2.silent ? 'silent' : b2.delay}`);
  console.log(`  after   out1 ${a0.delay}  out2 ${a1.delay}  out3 ${a2.delay}`);
  console.log(`  out3 - out1 ${late0}, out3 - out2 ${late1}, out2 - out1 ${pair}; out1 moved ${move0}, out2 moved ${move1}`);
  console.log(`  corr after: ${a0.corr}, ${a1.corr}, ${a2.corr}; lane slot ${after.lane.slot} corr ${after.lane.corr}`);
  console.log(`  status: dropped ${st.dropped}, bad_loops ${st.bad_loops}, bad_routes ${st.bad_routes}; jumps ${jumps}, frames lost ${lostFrames}`);
  if (!pass) console.log(`  FAIL ${summary.why}`);
  if (JSON_PATH) {
    mkdirSync(dirname(JSON_PATH), { recursive: true });
    writeFileSync(JSON_PATH, `${JSON.stringify(summary, null, 1)}\n`);
    console.log(`  wrote ${JSON_PATH}`);
  }
  return pass ? 0 : 1;
}

ws.onopen = async () => {
  try {
    const hello = await next((m) => m.t === 'hello');
    log('hello', JSON.stringify({ version: hello.version, protocol: hello.protocol, host: hello.host }));
    const pick = (list, part) =>
      list.find((d) => String(d.id).includes(part) || String(d.name).includes(part));
    const input = MATCH ? pick(hello.devices, MATCH) : hello.devices[0];
    if (!input) throw new Error(`no input device matches "${MATCH}": ${hello.devices.map((d) => d.id).join(', ')}`);
    const outDev = OUT_MATCH ? pick(hello.output_devices ?? [], OUT_MATCH) : null;
    if (OUT_MATCH && !outDev) throw new Error(`no output device matches "${OUT_MATCH}"`);
    log('input', JSON.stringify(input), 'output', JSON.stringify(outDev ?? 'same device'));
    const listedOut = (hello.output_devices ?? []).find((d) => d.id === (outDev?.id ?? input.id));
    ws.send(JSON.stringify(outDev ? { t: 'open', device: input.id, out_device: outDev.id } : { t: 'open', device: input.id, play: true }));
    opened = await next((m) => m.t === 'opened' || m.t === 'error', 20000);
    if (opened.t !== 'opened') throw new Error(`open failed: ${JSON.stringify(opened)}`);
    log('opened', JSON.stringify(opened));
    if (!opened.reference_lane || !opened.outputs) throw new Error('outputs did not open (no reference lane)');
    CH = opened.channels + 1;
    const rate = opened.rate;
    const inputs = Math.min(opened.channels, LIMIT);
    const outputs = Math.min(opened.outputs, LIMIT);
    const groups = Math.max(1, Math.ceil(outputs / SLOTS));
    const shift = Math.floor(N / groups);
    // Upload the 64 loops.
    for (let s = 0; s < SLOTS; s++) {
      const buf = new ArrayBuffer(16 + N * 4);
      const dv = new DataView(buf);
      [0x41, 0x4c, 0x4e, 0x4c].forEach((c, i) => dv.setUint8(i, c));
      dv.setUint32(4, s, true);
      dv.setUint32(8, N, true);
      dv.setUint32(12, 0, true);
      new Float32Array(buf, 16, N).set(slotSig[s]);
      ws.send(buf);
    }
    // One loop period of every channel, from just past the newest block.
    const grab = async () => {
      win = Array.from({ length: CH }, () => new Float32Array(N));
      winFilled = 0;
      winStart = lastFrame + Math.round(rate * 0.1);
      const tw = Date.now();
      while (winFilled < N && Date.now() - tw < 15000) await wait(50);
      if (winFilled < N) throw new Error(`window filled ${winFilled} of ${N} frames in 15 s`);
      return win;
    };
    if (LATE) {
      process.exitCode = await lateRoute({ hello, input, rate, grab });
      return;
    }
    const routes = [];
    for (let k = 0; k < outputs; k++) routes.push({ out: k, slot: k % SLOTS, gain: GAIN, start: Math.floor(k / SLOTS) * shift });
    ws.send(JSON.stringify({ t: 'level', gain: LEVEL, ramp_ms: 20 }));
    ws.send(JSON.stringify({ t: 'play', routes, ramp_ms: 20, reference: { slot: 0, gain: GAIN, start: 0 } }));
    const playAt = Date.now();
    log(`playing ${outputs} outputs (${groups} group(s), shift ${shift}) and the reference; recording ${inputs} inputs`);
    // Settle (ramps, the loop delay, the queues), then wait until every checked input carries signal in the newest
    // block (up to 60 s; a cable that never comes stays silent and fails), then take one loop period of every channel.
    await wait(SETTLE * 1000);
    const tLive = Date.now();
    while (liveInputs(inputs) < inputs && Date.now() - tLive < 60000) await wait(100);
    log(`inputs with signal: ${liveInputs(inputs)} of ${inputs} after ${r2((Date.now() - playAt) / 1000, 1)} s`);
    await grab();
    // Keep playing to the full run, so frames lost and the status cover --seconds.
    const left = SECONDS * 1000 - (Date.now() - playAt);
    if (left > 0) await wait(left);
    const finalStatus = await next((m) => m.t === 'status', 7000).catch(() => statuses.at(-1) ?? null);
    ws.send(JSON.stringify({ t: 'silence', ramp_ms: 20 }));
    await wait(150);
    ws.send(JSON.stringify({ t: 'close' }));
    await next((m) => m.t === 'closed', 5000).catch(() => null);
    const runSeconds = (Date.now() - playAt) / 1000;

    // ---- analysis --------------------------------------------------------------------------------------------
    const ta = Date.now();
    const rows = [];
    for (let i = 0; i < inputs; i++) {
      const want = i < outputs ? { out: i, slot: i % SLOTS, start: Math.floor(i / SLOTS) * shift } : null;
      // want is set after analyse, so a silent input keeps it and fails (analyse returns early on silence).
      rows.push({ input: i, ...analyse(win[i], want), want });
    }
    // The loop delay all inputs share: lag + start, the most common value among inputs whose slot is right.
    const votes = new Map();
    for (const r of rows) if (r.want && !r.silent && r.slot === r.want.slot) {
      const d = (r.lag + r.want.start) % N;
      votes.set(d, (votes.get(d) ?? 0) + 1);
    }
    const loopDelay = [...votes.entries()].sort((a, b) => b[1] - a[1])[0]?.[0] ?? null;
    const expectDb = db(TARGET_RMS * GAIN * LEVEL);
    for (const r of rows) {
      const why = [];
      if (!r.want) {
        r.carries = r.silent ? 'none' : 'signal';
        if (!r.silent) why.push('signal on an input with no output');
      } else if (r.silent) {
        r.carries = 'none';
        why.push('silent');
      } else {
        const start = loopDelay === null ? null : (((loopDelay - r.lag) % N) + N) % N;
        const g = start === null ? null : Math.round(start / shift);
        const exact = start !== null && Math.abs(start - g * shift) <= 1 && g < groups;
        r.carries = exact && g * SLOTS + r.slot < outputs ? g * SLOTS + r.slot : 'unknown';
        if (r.carries !== r.want.out) why.push(`carries output ${r.carries}`);
        if (r.corr < PASS_CORR) why.push(`correlation ${r.corr}`);
        if (r.leak_db !== '-inf' && !(r.leak_db <= PASS_LEAK_DB)) why.push(`other comb ${r.leak_db} dB`);
        if (Math.abs(r.rms_db - expectDb) > PASS_LEVEL_DB) why.push(`level ${r.rms_db} dB`);
        r.expect_db = r2(expectDb);
      }
      r.pass = why.length === 0;
      if (why.length) r.why = why.join('; ');
      delete r.want;
    }
    const ref = analyse(win[CH - 1], { slot: 0, start: 0 });
    delete ref.want;
    const refPass = !ref.silent && ref.slot === 0 && ref.corr >= PASS_CORR;
    // Where the lane's loop sits against the inputs' loop: input 0 carries slot 0 from start 0 as well.
    const in0 = rows[0];
    ref.lane_minus_input0_frames = !ref.silent && in0 && !in0.silent ? ((in0.lag - ref.lag) % N + N) % N : null;
    ref.pass = refPass;
    const st = finalStatus ?? {};
    const statusOk = !st.dropped && !st.bad_loops && !st.bad_routes;
    const failed = rows.filter((r) => !r.pass);
    const pass = failed.length === 0 && refPass && jumps === 0 && badBlocks === 0 && statusOk;
    const summary = {
      t: 'loop-v2',
      pass,
      at: new Date().toISOString(),
      align_link: hello.version,
      protocol: hello.protocol,
      host: hello.host,
      device: input.id,
      out_device: opened.out_device ?? null,
      listed_outputs: listedOut?.outputs ?? null,
      rate,
      inputs_opened: opened.channels,
      outputs_opened: opened.outputs,
      inputs_checked: inputs,
      outputs_played: outputs,
      groups,
      shift_frames: shift,
      loop_frames: N,
      loop_delay_frames: loopDelay,
      run_seconds: r2(runSeconds),
      blocks,
      frames_received: lastFrame,
      jumps,
      frames_lost: lostFrames,
      bad_blocks: badBlocks,
      inputs_pass: rows.length - failed.length,
      inputs_fail: failed.length,
      reference_lane: ref,
      status: st,
      analysis_ms: Date.now() - ta,
    };
    // ---- the table --------------------------------------------------------------------------------------------
    const show = ROWS === 'all' || (ROWS === 'auto' && rows.length <= 64) ? rows : failed;
    console.log('');
    console.log(`Align Link ${hello.version} loop test on ${input.id}: ${pass ? 'PASS' : 'FAIL'}`);
    console.log(`  ${outputs} outputs played, ${inputs} inputs checked at ${rate} Hz for ${r2(runSeconds, 1)} s; loop delay ${loopDelay} frames`);
    console.log(`  inputs passing ${summary.inputs_pass} of ${rows.length}; blocks ${blocks}, jumps ${jumps}, frames lost ${lostFrames}, bad blocks ${badBlocks}`);
    console.log(`  status: callbacks ${st.callbacks}, xruns ${st.xruns}, dropped ${st.dropped}, out_callbacks ${st.out_callbacks}, out_xruns ${st.out_xruns}, ref_misses ${st.ref_misses}, bad_loops ${st.bad_loops}, bad_routes ${st.bad_routes}`);
    console.log(`  reference lane: slot ${ref.slot}, correlation ${ref.corr}, level ${ref.rms_db} dB, lane minus input 0 ${ref.lane_minus_input0_frames} frames: ${refPass ? 'PASS' : 'FAIL'}`);
    console.log('');
    console.log('input  carries  slot  corr      level dB  expect dB  other comb dB  result');
    for (const r of show)
      console.log(
        `${String(r.input).padStart(5)}  ${String(r.carries).padStart(7)}  ${String(r.slot ?? '-').padStart(4)}  ${String(r.corr ?? '-').padEnd(8)}  ${String(r.rms_db).padStart(8)}  ${String(r.expect_db ?? '-').padStart(9)}  ${String(r.leak_db ?? '-').padStart(13)}  ${r.pass ? 'pass' : `FAIL ${r.why}`}`,
      );
    if (show !== rows) console.log(`  (${rows.length - show.length} passing rows not printed; all ${rows.length} are in the JSON)`);
    if (JSON_PATH) {
      mkdirSync(dirname(JSON_PATH), { recursive: true });
      writeFileSync(JSON_PATH, `${JSON.stringify({ summary, rows }, null, 1)}\n`);
      console.log(`  wrote ${JSON_PATH}`);
    }
    process.exitCode = pass ? 0 : 1;
  } catch (e) {
    log('FAILED', e.message);
    process.exitCode = 2;
  } finally {
    closing = true;
    try {
      ws.close();
    } catch {}
    setTimeout(() => process.exit(), 300);
  }
};
