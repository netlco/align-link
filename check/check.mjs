// Align Helper check on GitHub's Mac (23 Nov 2026).
// Proves the Rust helper (Align Link) end to end on a loopback device copy (the 48-channel WING copy that
// align-mac-device.yml builds): tone-play.py plays channel k at 300 + 40*k Hz on the device's outputs, the helper
// opens all of the device's inputs in its own process, and in each Chrome for Testing version a page connects to
// ws://127.0.0.1:<port>, opens the device and must receive every channel carrying its own tone, with no lost block.
//
// Three origins per Chrome version:
//   local    a page served from 127.0.0.1 here, passed to the helper with --allow-origin
//   live     https://align.netlco.com itself, the real origin, so Chrome's Local Network Access rule (Chrome 142+,
//            developer.chrome.com/docs/modern-web-guidance/guides/security/local-network-access) is met as a user
//            would meet it, with the permission granted as the user's one "Allow" would. CSP is bypassed for the
//            test only, since the live site does not list the helper in connect-src until the helper ships.
//   stranger https://example.com: the helper must refuse it (403), so no other website can open the inputs.
// PASS per row: local and live carry N of N tones, no first-frame jump, frames within 10 percent of the time
// elapsed; stranger never opens. Usage:
//   node check.mjs --helper <align-helper binary> --chrome <dir> --versions "158.0.8127.36" --device WING
//     --channels 48 --out <dir>

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readdirSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright-core';

const arg = (name, dflt) => {
  const i = process.argv.indexOf(`--${name}`);
  return i > -1 ? process.argv[i + 1] : dflt;
};
const here = dirname(fileURLToPath(import.meta.url));
const helperBin = resolve(arg('helper', 'align-helper'));
const chromeRoot = resolve(arg('chrome', 'chrome'));
const versions = arg('versions', '').split(/\s+/).filter(Boolean);
const device = arg('device', 'WING');
const channels = Number(arg('channels', '48'));
const outDir = resolve(arg('out', 'out'));
const port = Number(arg('port', '47800'));
const checkMs = 6000;
mkdirSync(outDir, { recursive: true });
const profileRoot = join(process.env.RUNNER_TEMP || tmpdir(), 'align-helper-profiles');

const findExe = (dir) => {
  if (!existsSync(dir)) return null;
  for (const e of readdirSync(dir, { withFileTypes: true })) {
    if (!e.isDirectory()) continue;
    const p = join(dir, e.name);
    if (e.name === 'Google Chrome for Testing.app')
      return join(p, 'Contents', 'MacOS', 'Google Chrome for Testing');
    const found = findExe(p);
    if (found) return found;
  }
  return null;
};

// A child's output, kept and searchable while it runs.
const start = (cmd, args, readyWord) => {
  const child = spawn(cmd, args, { stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
  const kid = { child, log: '' };
  kid.ready = new Promise((res) => {
    const onData = (d) => {
      kid.log += String(d);
      if (kid.log.includes(readyWord)) res(true);
    };
    child.stdout.on('data', onData);
    child.stderr.on('data', onData);
    child.on('exit', () => res(false));
    child.on('error', (e) => {
      kid.log += `spawn failed: ${e.message}\n`;
      res(false);
    });
    setTimeout(() => res(false), 20000);
  });
  return kid;
};

const server = createServer((_req, res) => {
  res
    .writeHead(200, { 'Content-Type': 'text/html' })
    .end('<!doctype html><title>Align Helper check</title>');
});
await new Promise((res) => server.listen(0, '127.0.0.1', res));
const localOrigin = `http://127.0.0.1:${server.address().port}`;

// Plays until this script kills it at the end; the hour is only a ceiling for a script that died.
const seconds = 3600;
const tones = start(
  'python3',
  [
    join(here, 'tone-play.py'),
    '--device',
    device,
    '--channels',
    String(channels),
    '--seconds',
    String(seconds),
  ],
  'tone-play: playing',
);
const helper = start(
  helperBin,
  ['--port', String(port), '--allow-origin', localOrigin],
  'listening on',
);
// However this script ends, neither child outlives it (a helper left over would hold the port for the next run).
process.on('exit', () => {
  helper.child.kill();
  tones.child.kill();
});
const tonesUp = await tones.ready;
const helperUp = await helper.ready;

// Runs in the page. Connects, picks the device by name, opens it, collects blocks, then names each channel's tone.
async function pageCheck([wsPort, match, ms, want]) {
  const r = {
    connected: false,
    devices: [],
    blocks: 0,
    frames: 0,
    jumps: 0,
    gaps: 0,
    maxGapMs: 0,
    status: null,
  };
  const chunks = [];
  let first = 0;
  let last = 0;
  let nextFrame = 0;
  const ws = new WebSocket(`ws://127.0.0.1:${wsPort}`);
  ws.binaryType = 'arraybuffer';
  const ended = new Promise((res) => {
    const give = setTimeout(res, ms + 8000);
    ws.onerror = () => {
      r.error = r.error || 'socket error';
    };
    ws.onclose = (e) => {
      r.closeCode = e.code;
      clearTimeout(give);
      res();
    };
    ws.onmessage = (e) => {
      if (typeof e.data === 'string') {
        const m = JSON.parse(e.data);
        if (m.t === 'hello') {
          r.connected = true;
          r.helperVersion = m.version;
          r.host = m.host;
          r.devices = m.devices.map((d) => `${d.name} ${d.inputs}in`);
          // The same pick as tone-play.py: the name, any case, with at least the channels asked for.
          const d = m.devices.find(
            (x) => x.name.toLowerCase().includes(match.toLowerCase()) && x.inputs >= want,
          );
          if (!d) {
            r.error = `no ${match} in hello`;
            ws.close();
            return;
          }
          ws.send(JSON.stringify({ t: 'open', device: d.id }));
        } else if (m.t === 'opened') {
          r.opened = `${m.name} ${m.channels} at ${m.rate}`;
          setTimeout(() => ws.close(), ms);
        } else if (m.t === 'status') r.status = m;
        else if (m.t === 'error') r.error = m.message;
        return;
      }
      const now = performance.now();
      if (!first) first = now;
      if (last && now - last > 50) r.gaps += 1;
      if (last) r.maxGapMs = Math.max(r.maxGapMs, Math.round(now - last));
      last = now;
      const v = new DataView(e.data);
      const magic = String.fromCharCode(v.getUint8(0), v.getUint8(1), v.getUint8(2), v.getUint8(3));
      if (magic !== 'ALNB') {
        r.error = `bad magic ${magic}`;
        return;
      }
      r.channels = v.getUint32(4, true);
      r.rate = v.getUint32(8, true);
      const firstFrame = Number(v.getBigUint64(12, true));
      const frames = v.getUint32(20, true);
      // The helper counts frames from 0 at open, so a first block past 0 means the opening blocks were lost.
      if (firstFrame !== (r.blocks ? nextFrame : 0)) r.jumps += 1;
      nextFrame = firstFrame + frames;
      r.blocks += 1;
      r.frames += frames;
      chunks.push({ frames, samples: new Float32Array(e.data, 40, frames * r.channels) });
    };
  });
  await ended;
  r.elapsedMs = Math.round(last - first);
  r.expectedFrames = r.rate ? Math.round((r.elapsedMs / 1000) * r.rate) : 0;
  const n = r.channels;
  if (!n || !r.frames) {
    r.error = r.error || 'no audio arrived';
    return r;
  }
  // Skip the first second, then name the strongest tone in 0.4 s of each channel.
  const need = Math.round(r.rate * 0.4);
  let seen = 0;
  const data = [];
  for (const c of chunks) {
    if (seen + c.frames <= r.rate) {
      seen += c.frames;
      continue;
    }
    data.push(c);
    if (data.reduce((s, x) => s + x.frames, 0) >= need) break;
  }
  const frames = Math.min(
    need,
    data.reduce((s, x) => s + x.frames, 0),
  );
  const ch = Array.from({ length: n }, () => new Float32Array(frames));
  let f = 0;
  for (const c of data)
    for (let i = 0; i < c.frames && f < frames; i += 1, f += 1)
      for (let k = 0; k < n; k += 1) ch[k][f] = c.samples[i * n + k];
  const bad = [];
  for (let k = 0; k < n; k += 1) {
    let best = -1;
    let bestP = 0;
    let secondP = 0;
    for (let j = 0; j < n; j += 1) {
      const w = (2 * Math.PI * (300 + 40 * j)) / r.rate;
      let re = 0;
      let im = 0;
      for (let t = 0; t < frames; t += 1) {
        re += ch[k][t] * Math.cos(w * t);
        im -= ch[k][t] * Math.sin(w * t);
      }
      const p = re * re + im * im;
      if (p > bestP) {
        secondP = bestP;
        bestP = p;
        best = j;
      } else if (p > secondP) secondP = p;
    }
    // A 0.1 tone over 0.4 s at 48 kHz gives a power near 9e5; a silent or mixed channel must not count as its own.
    if (best !== k || bestP < 1000 || bestP < 10 * secondP) bad.push(k + 1);
  }
  r.channelsOk = n - bad.length;
  r.badChannels = bad.slice(0, 12);
  return r;
}

const origins = [
  ['local', localOrigin],
  ['live', 'https://align.netlco.com'],
  ['stranger', 'https://example.com'],
];
const results = [];
for (const version of versions) {
  const exe = findExe(join(chromeRoot, version));
  for (const [kind, origin] of origins) {
    const row = { version, kind, origin };
    // The helper's log from this row on, so one row's refusal is never evidence for another.
    const logMark = helper.log.length;
    if (!tonesUp) row.error = 'tone player did not start';
    else if (!helperUp) row.error = 'helper did not start';
    else if (!exe) row.error = 'not downloaded';
    else {
      let ctx;
      row.tried = true;
      try {
        // Profiles outside out/, so the uploaded results never carry a browser profile.
        ctx = await chromium.launchPersistentContext(join(profileRoot, `${version}-${kind}`), {
          executablePath: exe,
          headless: false,
          bypassCSP: true,
        });
        // Playwright's one name; it grants Chrome's localNetworkAccess, localNetwork and loopbackNetwork together.
        row.granted = await ctx
          .grantPermissions(['local-network-access'], { origin })
          .then(() => true)
          .catch((e) => String(e.message).slice(0, 120));
        const page = ctx.pages()[0] ?? (await ctx.newPage());
        // 'load', so the live app's own start-up has settled before the check runs inside it.
        await page.goto(`${origin}/`, { waitUntil: 'load', timeout: 30000 });
        Object.assign(row, await page.evaluate(pageCheck, [port, device, checkMs, channels]));
        if (row.granted !== true && !row.connected)
          row.error = `permission not granted: ${row.granted}; ${row.error ?? ''}`;
      } catch (e) {
        row.error = String(e.message).replace(/\s+/g, ' ').slice(0, 300);
      } finally {
        await ctx?.close().catch(() => {});
      }
    }
    if (kind === 'stranger') {
      // Proven only by the helper's own refusal of this origin, never by a page that simply failed to connect.
      row.refusedByHelper = helper.log.slice(logMark).includes(`refused a page from "${origin}"`);
      row.pass = row.tried && !row.connected && !row.opened && row.refusedByHelper;
    } else {
      const timely =
        row.expectedFrames > 0 &&
        Math.abs(row.frames - row.expectedFrames) <= row.expectedFrames * 0.1;
      row.timely = timely;
      row.dropped = row.status?.dropped ?? null;
      row.xruns = row.status?.xruns ?? null;
      row.pass =
        !row.error &&
        row.channels === channels &&
        row.channelsOk === channels &&
        row.jumps === 0 &&
        row.dropped === 0 &&
        timely;
    }
    results.push(row);
    console.log(JSON.stringify(row));
  }
}
server.close();
helper.child.kill();
tones.child.kill();

writeFileSync(
  join(outDir, 'align-helper-results.json'),
  JSON.stringify(
    { results, helperLog: helper.log.slice(-4000), toneLog: tones.log.slice(-2000) },
    null,
    2,
  ),
);
const lines = [
  `Align Helper ${results.find((r) => r.helperVersion)?.helperVersion ?? '?'} on ${results.find((r) => r.host)?.host ?? '?'}, device ${device}, ${channels} channels.`,
  '',
  '| Chrome | Origin | PASS | Opened | Channels with their own tone | Blocks | Lost-block jumps | Dropped | Xruns | Frames / expected | Max gap ms | Refused by helper | Error |',
  '|---|---|---|---|---|---|---|---|---|---|---|---|---|',
  ...results.map((r) => {
    const ok = r.channelsOk === undefined ? '' : `${r.channelsOk} of ${channels}`;
    const cells = [
      r.version,
      r.kind,
      r.pass ? 'PASS' : 'FAIL',
      r.opened ?? '',
      ok,
      r.blocks ?? '',
      r.jumps ?? '',
      r.dropped ?? '',
      r.xruns ?? '',
      `${r.frames ?? ''} / ${r.expectedFrames ?? ''}`,
      r.maxGapMs ?? '',
      r.refusedByHelper === undefined ? '' : r.refusedByHelper ? 'yes' : 'no',
      (r.error ?? '').replace(/\|/g, '/'),
    ];
    return `| ${cells.join(' | ')} |`;
  }),
  '',
  `${results.filter((r) => r.pass).length} of ${results.length} rows PASS.`,
];
writeFileSync(join(outDir, 'align-helper-results.md'), `${lines.join('\n')}\n`);
console.log(lines.join('\n'));
process.exit(results.length && results.every((r) => r.pass) ? 0 : 1);
