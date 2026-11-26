//! THE PLAYBACK HALF OF ALIGN LINK (protocol v2: Align plays its test signals on
//! every output of an interface, up to 512, not Chrome's 32 at most).
//!
//! ```kv
//! loops       the page uploads mono f32 loops into 64 slots (ALNL, `parse_loop`); a new upload replaces its slot
//! routes      a play names, per output, a slot, a gain and a start frame (`parse_play`); outputs not named go silent
//! ramps       every gain change is linear over ramp frames, exact to the frame; a change of slot or start ramps the
//!             old source down to 0, then the new one up, so nothing clicks
//! timeline    every voice and the reference play at (start + frames since the timeline began) mod their loop, however
//!             late each begins, so a route added or crossfaded mid-plan lines up with the reference; a play that
//!             finds everything silent begins the timeline again (`Engine::t0`)
//! reference   its own source, a slot at a gain from a start frame (the signal before any
//!             output's trim), played on the outputs' frame counter into `RefRing`; the input callback reads it back at its
//!             own frames anchored to the outputs (main.rs `lane_offset`) as the last channel of every block
//! level       a master gain over every route and the reference, 0 at open, ramped like the routes ({"t":"level"});
//!             a silence leaves it as it is
//! ```
//!
//! The output callback never allocates, locks or frees: loops and plans come to it through an rtrb queue (lock-free,
//! single producer, single consumer) already allocated, and every buffer it lets go of goes back to the socket thread
//! through a second queue, to be freed there (`service`). It takes a command only while the way back has room, so it
//! never has to drop one itself.

use std::sync::atomic::{fence, AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cpal::{FromSample, Sample};
use serde_json::Value;

pub const SLOTS: usize = 64;
pub const LOOP_MAGIC: &[u8; 4] = b"ALNL";
pub const LOOP_HEAD: usize = 16;
pub const LOOP_MAX_SECONDS: u32 = 120;
pub const RAMP_MS_DEFAULT: u32 = 20;
pub const RAMP_MS_MAX: u32 = 2000;
pub const GAIN_MAX: f32 = 4.0;
pub const NO_OUT: u32 = u32::MAX;

#[derive(Default)]
pub struct PlayCounters {
    pub out_callbacks: AtomicU64,
    pub out_xruns: AtomicU64,
    pub ref_misses: AtomicU64,
    pub bad_loops: AtomicU64,
    pub bad_routes: AtomicU64,
    /// Times the lane's offset was taken from scratch (main.rs `LaneAnchor`): once at open, then only where the lane
    /// could no longer be read at the offset it had. Sent in status as `anchors`.
    pub anchors: AtomicU64,
    /// The lane's offset in frames now (output frame = input frame + this), valid while `anchored`; status `lane_offset`.
    lane_offset: AtomicI64,
    anchored: AtomicBool,
    /// The output stream's first error that is not an xrun, held for the socket thread to send the page once.
    out_failed: AtomicBool,
    out_error: Mutex<Option<String>>,
}

impl PlayCounters {
    /// From the input callback: the lane's offset now, None while it is not anchored.
    pub fn set_lane_offset(&self, offset: Option<i64>) {
        if let Some(o) = offset {
            self.lane_offset.store(o, Ordering::Relaxed);
        }
        self.anchored.store(offset.is_some(), Ordering::Relaxed);
    }

    /// The lane's offset for status, None while it is not anchored.
    pub fn lane_offset(&self) -> Option<i64> {
        self.anchored.load(Ordering::Relaxed).then(|| self.lane_offset.load(Ordering::Relaxed))
    }

    /// From the output stream's error callback: only the first error is kept, and it never waits on the lock.
    pub fn note_out_error(&self, reason: String) {
        if !self.out_failed.swap(true, Ordering::AcqRel) {
            if let Ok(mut slot) = self.out_error.try_lock() {
                *slot = Some(reason);
            }
        }
    }

    /// The error to send the page, once.
    pub fn take_out_error(&self) -> Option<String> {
        self.out_error.try_lock().ok().and_then(|mut slot| slot.take())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoopError {
    Short,
    Magic,
    Slot(u32),
    Frames(u32),
    Size { want: usize, got: usize },
}

fn le_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// One loop upload: "ALNL", u32 slot (0..=63), u32 frames (1..=rate x 120), u32 reserved, then frames f32 LE mono.
/// Read on the socket thread; any other head is refused and the caller counts it (`bad_loops`).
pub fn parse_loop(msg: &[u8], rate: u32) -> Result<(usize, Box<[f32]>), LoopError> {
    if msg.len() < LOOP_HEAD {
        return Err(LoopError::Short);
    }
    if &msg[0..4] != LOOP_MAGIC {
        return Err(LoopError::Magic);
    }
    let slot = le_u32(msg, 4);
    if slot as usize >= SLOTS {
        return Err(LoopError::Slot(slot));
    }
    let frames = le_u32(msg, 8);
    if frames == 0 || frames as u64 > rate as u64 * LOOP_MAX_SECONDS as u64 {
        return Err(LoopError::Frames(frames));
    }
    let want = LOOP_HEAD + frames as usize * 4;
    if msg.len() != want {
        return Err(LoopError::Size { want, got: msg.len() });
    }
    let data = msg[LOOP_HEAD..].chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
    Ok((slot as usize, data))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Route {
    pub out: u32,
    pub slot: u32,
    pub gain: f32,
    pub start: u64,
}

/// The reference lane's own source (the signal before any output's trim, as
/// Align's browser path has it): a slot at a gain from a start frame, on the outputs' frame counter, times the master level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Source {
    pub slot: u32,
    pub gain: f32,
    pub start: u64,
}

#[derive(Debug, PartialEq)]
pub struct Plan {
    pub routes: Box<[Route]>,
    pub ramp: u32,
    pub reference: Option<Source>,
}

/// A message's "ramp_ms" (default 20, clamped 0..=2000) in frames at the rate.
pub fn ramp_frames(v: &Value, rate: u32) -> u32 {
    let ms = match &v["ramp_ms"] {
        Value::Number(n) => n.as_f64().unwrap_or(RAMP_MS_DEFAULT as f64).clamp(0.0, RAMP_MS_MAX as f64),
        _ => RAMP_MS_DEFAULT as f64,
    };
    (ms * rate as f64 / 1000.0).round() as u32
}

/// A non-negative integer field, or `bad` where it is missing, negative or not a whole number.
fn index(v: &Value, bad: u32) -> u32 {
    v.as_u64().map(|n| n.min(bad as u64 - 1) as u32).unwrap_or(bad)
}

/// A linear gain field: default 1, clamped to 0..=4.
fn gain_of(v: &Value) -> f32 {
    v.as_f64().map(|g| g.clamp(0.0, GAIN_MAX as f64) as f32).unwrap_or(1.0)
}

/// {"t":"play","routes":[{"out","slot","gain","start"}],"ramp_ms","reference":{"slot","gain","start"} or null}. A
/// route whose output or slot is missing or negative is kept as one that cannot play (NO_OUT, u32::MAX), so the engine
/// counts it. Gain defaults to 1 and is clamped to 0..=4; start defaults to 0. "reference" null, absent or not an
/// object: the lane carries silence.
pub fn parse_play(v: &Value, rate: u32) -> Plan {
    let routes: Box<[Route]> = v["routes"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|r| Route {
                    out: index(&r["out"], NO_OUT),
                    slot: index(&r["slot"], u32::MAX),
                    gain: gain_of(&r["gain"]),
                    start: r["start"].as_u64().unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default();
    let r = &v["reference"];
    let reference = r.is_object().then(|| Source { slot: index(&r["slot"], u32::MAX), gain: gain_of(&r["gain"]), start: r["start"].as_u64().unwrap_or(0) });
    Plan { routes, ramp: ramp_frames(v, rate), reference }
}

/// {"t":"level","gain","ramp_ms"}: the master level, its gain (default 1, clamped 0..=4) and its ramp in frames.
pub fn parse_level(v: &Value, rate: u32) -> (f32, u32) {
    (gain_of(&v["gain"]), ramp_frames(v, rate))
}

pub enum Cmd {
    Loop { slot: usize, data: Box<[f32]> },
    Play(Plan),
    Silence(u32),
    /// The master level: a gain over every route and the reference, ramped over the frames given.
    Level { gain: f32, ramp: u32 },
}

/// What the output callback lets go of, held only to be dropped (freed) on the socket thread.
#[allow(dead_code)]
pub enum Retired {
    Loop(Box<[f32]>),
    Routes(Box<[Route]>),
}

/// The reference output's samples by output frame (0 at open), one writer (the output callback) and one reader (the
/// input callback), with no lock: a power of two of at least 2 s at the rate. The writer moves `head` on before it
/// writes a block and `written` after it, so a reader knows which frames it read whole (seqlock order: the reader
/// reads, fences, then reads `head`): a frame at or past `written` is not written yet, one more than a ring behind
/// `head` may have been written over; both read 0 and are counted.
pub struct RefRing {
    data: Box<[AtomicU32]>,
    mask: u64,
    head: AtomicU64,
    written: AtomicU64,
    /// The frames of the last block begun, so the input side can anchor one output block back (main.rs `lane_offset`).
    block: AtomicU64,
    /// Output frames counted lost so far (main.rs `LossClock`: the gap in the outputs' playback times after an output
    /// xrun), added before the next block is begun, so a reader that sees that block's frames in `written` sees the
    /// loss too (main.rs `LaneAnchor` moves the lane's offset back by exactly it).
    lost: AtomicU64,
}

impl RefRing {
    pub fn new(rate: u32) -> Self {
        let cap = (rate as u64 * 2).max(1).next_power_of_two();
        RefRing {
            data: (0..cap).map(|_| AtomicU32::new(0)).collect(),
            mask: cap - 1,
            head: AtomicU64::new(0),
            written: AtomicU64::new(0),
            block: AtomicU64::new(0),
            lost: AtomicU64::new(0),
        }
    }

    /// From the output callback, before its block: `frames` output frames were lost before it.
    pub fn add_lost(&self, frames: u64) {
        self.lost.fetch_add(frames, Ordering::Relaxed);
    }

    /// The output frames counted lost so far. Read after `written`, it counts every loss before the frames written.
    pub fn lost(&self) -> u64 {
        self.lost.load(Ordering::Relaxed)
    }

    pub fn capacity(&self) -> u64 {
        self.mask + 1
    }

    /// Every output frame before this one is written.
    pub fn written(&self) -> u64 {
        self.written.load(Ordering::Acquire)
    }

    /// The frames of the output's last block (0 before the first).
    pub fn block(&self) -> u64 {
        self.block.load(Ordering::Relaxed)
    }

    /// Before a block that ends at output frame `end`.
    pub fn begin(&self, end: u64) {
        self.block.store(end.saturating_sub(self.written.load(Ordering::Relaxed)), Ordering::Relaxed);
        self.head.store(end, Ordering::Relaxed);
        fence(Ordering::Release);
    }

    pub fn put(&self, frame: u64, v: f32) {
        self.data[(frame & self.mask) as usize].store(v.to_bits(), Ordering::Relaxed);
    }

    /// After the block: every frame before `end` is readable.
    pub fn commit(&self, end: u64) {
        self.written.store(end, Ordering::Release);
    }

    /// One whole block at once, as the output callback writes one (`Engine::render`); for the tests.
    #[cfg(test)]
    pub fn write_block(&self, first: u64, samples: &[f32]) {
        let end = first + samples.len() as u64;
        self.begin(end);
        for (i, s) in samples.iter().enumerate() {
            self.put(first + i as u64, *s);
        }
        self.commit(end);
    }

    /// Whether frames `first..first + n` (output frames; below 0 is before the first) are all written and none written
    /// over yet, so a read of them now misses none (`read`).
    pub fn holds(&self, first: i64, n: u64) -> bool {
        if first < 0 {
            return false;
        }
        let (first, written) = (first as u64, self.written.load(Ordering::Acquire));
        let oldest = self.head.load(Ordering::Relaxed).saturating_sub(self.capacity());
        first >= oldest && first + n <= written
    }

    /// Hands `put` frames `first..first + n` (as 0..n) and says how many read 0 for not being there.
    pub fn read(&self, first: u64, n: usize, mut put: impl FnMut(usize, f32)) -> u64 {
        let written = self.written.load(Ordering::Acquire);
        for i in 0..n {
            let f = first + i as u64;
            let v = if f < written { f32::from_bits(self.data[(f & self.mask) as usize].load(Ordering::Relaxed)) } else { 0.0 };
            put(i, v);
        }
        fence(Ordering::Acquire);
        let oldest = self.head.load(Ordering::Relaxed).saturating_sub(self.capacity());
        let mut misses = 0;
        for i in 0..n {
            let f = first + i as u64;
            if f >= written {
                misses += 1;
            } else if f < oldest {
                put(i, 0.0);
                misses += 1;
            }
        }
        misses
    }
}

/// A source waiting for its output's old one to ramp down.
#[derive(Clone, Copy)]
struct Next {
    slot: usize,
    start: u64,
    gain: f32,
    ramp: u32,
}

/// One output: its source (slot and start frame), where it is in the loop, and its gain ramp. Frame i of a ramp from
/// `from` to `to` over `len` frames plays at from + (to - from) x (i + 1) / len, so the last frame is `to` exactly.
#[derive(Clone, Copy)]
struct Voice {
    slot: usize,
    start: u64,
    pos: usize,
    from: f32,
    to: f32,
    len: u32,
    done: u32,
    next: Option<Next>,
    seen: u32,
}

impl Default for Voice {
    fn default() -> Self {
        Voice { slot: SLOTS, start: 0, pos: 0, from: 0.0, to: 0.0, len: 0, done: 0, next: None, seen: 0 }
    }
}

impl Voice {
    fn gain(&self) -> f32 {
        if self.done >= self.len {
            self.to
        } else {
            self.from + (self.to - self.from) * (self.done as f32 / self.len as f32)
        }
    }

    fn ramp_to(&mut self, to: f32, len: u32) {
        self.from = self.gain();
        self.to = to;
        self.len = len;
        self.done = 0;
    }

    /// Silent and staying so: its ramp is down, or it was never routed (NGF's late-route check, 24 Nov 2026).
    fn quiet(&self) -> bool {
        self.next.is_none() && (self.slot >= SLOTS || (self.to == 0.0 && self.done >= self.len))
    }

    /// `at` is the plan's timeline frame the source's first sample plays at (`Engine::t0`), so a voice that begins late
    /// lands where it would have been had it begun with the plan (code review finding 1, 24 Nov 2026).
    fn begin_source(&mut self, slot: usize, start: u64, gain: f32, ramp: u32, loop_len: usize, at: u64) {
        self.slot = slot;
        self.start = start;
        self.pos = (start.wrapping_add(at) % loop_len.max(1) as u64) as usize;
        self.from = 0.0;
        self.to = gain;
        self.len = ramp;
        self.done = 0;
        self.next = None;
    }
}

/// Points a voice at a source: the same source playing on only ramps its gain (the loop runs on); a silent voice, or
/// a ramp of 0, starts the new source at once (from silence it ramps up); otherwise the old source ramps down to 0
/// and the new one then ramps up from its own start frame (`next_sample`).
fn set_source(v: &mut Voice, slot: usize, start: u64, gain: f32, ramp: u32, loop_len: usize, at: u64) {
    if v.next.is_some_and(|n| n.slot == slot && n.start == start) {
        v.next = Some(Next { slot, start, gain, ramp });
    } else if v.slot == slot && v.start == start && !v.quiet() {
        v.next = None;
        v.ramp_to(gain, ramp);
    } else if v.quiet() || ramp == 0 {
        v.begin_source(slot, start, gain, ramp, loop_len, at);
    } else {
        v.next = Some(Next { slot, start, gain, ramp });
        v.ramp_to(0.0, ramp);
    }
}

/// The master level's ramp, with the voices' rule: frame i of a ramp plays from + (to - from) x (i + 1) / len.
#[derive(Clone, Copy, Default)]
struct Level {
    from: f32,
    to: f32,
    len: u32,
    done: u32,
}

impl Level {
    fn gain(&self) -> f32 {
        if self.done >= self.len {
            self.to
        } else {
            self.from + (self.to - self.from) * (self.done as f32 / self.len as f32)
        }
    }

    fn ramp_to(&mut self, to: f32, len: u32) {
        *self = Level { from: self.gain(), to, len, done: 0 };
    }

    fn step(&mut self) -> f32 {
        if self.done < self.len {
            self.done += 1;
        }
        self.gain()
    }
}

pub struct Engine {
    channels: usize,
    voices: Vec<Voice>,
    /// The reference lane's own source (`Source`), on the outputs' frame counter.
    reference: Voice,
    /// Over every route and the reference; 0 at open, so nothing sounds until the page sets it.
    master: Level,
    slots: [Option<Box<[f32]>>; SLOTS],
    frame: u64,
    /// The output frame the plans' one timeline began at: every voice and the reference sit at (start + frame - t0)
    /// mod their loop, however late each begins. Reset only by a play that finds everything silent.
    t0: u64,
    generation: u32,
    counters: Arc<PlayCounters>,
}

impl Engine {
    /// Made on the socket thread, every voice allocated here, then moved into the output callback.
    pub fn new(channels: u16, counters: Arc<PlayCounters>) -> Self {
        Engine {
            channels: channels as usize,
            voices: vec![Voice::default(); channels as usize],
            reference: Voice::default(),
            master: Level::default(),
            slots: std::array::from_fn(|_| None),
            frame: 0,
            t0: 0,
            generation: 0,
            counters,
        }
    }

    fn loop_len(&self, slot: usize) -> Option<usize> {
        self.slots.get(slot).and_then(|s| s.as_ref()).map(|l| l.len())
    }

    /// One command, taken on the audio thread. What it lets go of comes back for the socket thread to free.
    pub fn apply(&mut self, cmd: Cmd) -> Option<Retired> {
        match cmd {
            Cmd::Loop { slot, data } => {
                let slot = slot.min(SLOTS - 1);
                self.slots[slot].replace(data).map(Retired::Loop)
            }
            // Every route and the reference down to 0; the master level stays as it is.
            Cmd::Silence(ramp) => {
                for v in self.voices.iter_mut().chain(std::iter::once(&mut self.reference)) {
                    v.next = None;
                    v.ramp_to(0.0, ramp);
                }
                None
            }
            Cmd::Level { gain, ramp } => {
                self.master.ramp_to(gain.clamp(0.0, GAIN_MAX), ramp);
                None
            }
            Cmd::Play(plan) => {
                self.generation = self.generation.wrapping_add(1).max(1);
                let generation = self.generation;
                let ramp = plan.ramp;
                // From silence the timeline starts again here; otherwise every voice joins the one running.
                if self.voices.iter().chain(std::iter::once(&self.reference)).all(|v| v.quiet()) {
                    self.t0 = self.frame;
                }
                let at = self.frame - self.t0;
                for r in plan.routes.iter() {
                    let out = r.out as usize;
                    let slot = r.slot as usize;
                    let Some(len) = self.loop_len(slot).filter(|_| out < self.channels) else {
                        self.counters.bad_routes.fetch_add(1, Ordering::Relaxed);
                        continue;
                    };
                    let v = &mut self.voices[out];
                    v.seen = generation;
                    set_source(v, slot, r.start, r.gain.clamp(0.0, GAIN_MAX), ramp, len, at);
                }
                for v in &mut self.voices {
                    if v.seen != generation {
                        v.next = None;
                        v.ramp_to(0.0, ramp);
                    }
                }
                // The reference's own source; none, or a slot never uploaded (counted), is silence.
                let source = plan.reference.and_then(|s| match self.loop_len(s.slot as usize) {
                    Some(len) => Some((s, len)),
                    None => {
                        self.counters.bad_routes.fetch_add(1, Ordering::Relaxed);
                        None
                    }
                });
                match source {
                    Some((s, len)) => set_source(&mut self.reference, s.slot as usize, s.start, s.gain.clamp(0.0, GAIN_MAX), ramp, len, at),
                    None => {
                        self.reference.next = None;
                        self.reference.ramp_to(0.0, ramp);
                    }
                }
                Some(Retired::Routes(plan.routes))
            }
        }
    }

    /// Fills one interleaved output buffer, every channel, and the reference into `ring` by output frame.
    pub fn render<T: Sample + FromSample<f32>>(&mut self, out: &mut [T], ring: Option<&RefRing>) {
        let ch = self.channels.max(1);
        let frames = out.len() / ch;
        let first = self.frame;
        if let Some(r) = ring {
            r.begin(first + frames as u64);
        }
        let slots = &self.slots;
        for (f, frame) in out.chunks_exact_mut(ch).enumerate() {
            let master = self.master.step();
            // The timeline frame after this one, where a source waiting on a ramp down begins.
            let after = first + f as u64 + 1 - self.t0;
            for (o, v) in frame.iter_mut().zip(self.voices.iter_mut()) {
                *o = T::from_sample(next_sample(v, slots, after) * master);
            }
            // Moved on every frame, lane or none, so it stays on the outputs' frame counter.
            let reference = next_sample(&mut self.reference, slots, after) * master;
            if let Some(r) = ring {
                r.put(first + f as u64, reference);
            }
        }
        self.frame = first + frames as u64;
        if let Some(r) = ring {
            r.commit(self.frame);
        }
    }

    /// The output frames rendered since open.
    #[cfg(test)]
    pub fn frame(&self) -> u64 {
        self.frame
    }
}

/// One output's sample for this frame, its ramp and loop moved on by one; `after` is the next frame's timeline frame.
fn next_sample(v: &mut Voice, slots: &[Option<Box<[f32]>>; SLOTS], after: u64) -> f32 {
    if v.quiet() {
        return 0.0;
    }
    let Some(l) = slots.get(v.slot).and_then(|s| s.as_deref()).filter(|l| !l.is_empty()) else {
        // No loop in its slot: silent, but its ramp still runs out, so a source waiting behind it starts on time
        // (NGF's late-route check, 24 Nov 2026: the ramp stood still here and the waiting source never began).
        if v.done < v.len {
            v.done += 1;
        }
        if v.done >= v.len && v.to == 0.0 {
            if let Some(n) = v.next.take() {
                let len = slots.get(n.slot).and_then(|s| s.as_deref()).map(|l| l.len()).unwrap_or(1);
                v.begin_source(n.slot, n.start, n.gain, n.ramp, len, after);
            }
        }
        return 0.0;
    };
    if v.pos >= l.len() {
        v.pos %= l.len();
    }
    if v.done < v.len {
        v.done += 1;
    }
    let s = l[v.pos] * v.gain();
    v.pos += 1;
    if v.pos == l.len() {
        v.pos = 0;
    }
    // The old source is down: the waiting one starts where its start frame is on the timeline, ramping up.
    if v.done >= v.len && v.to == 0.0 {
        if let Some(n) = v.next.take() {
            let len = slots.get(n.slot).and_then(|s| s.as_deref()).map(|l| l.len()).unwrap_or(1);
            v.begin_source(n.slot, n.start, n.gain, n.ramp, len, after);
        }
    }
    s
}

/// The output callback's turn at the queues: takes commands while the way back has room, and sends back what each
/// lets go of. Never allocates or frees (a full way back leaves the command for the next callback).
pub fn service(engine: &mut Engine, cmds: &mut rtrb::Consumer<Cmd>, back: &mut rtrb::Producer<Retired>) {
    while back.slots() > 0 {
        let Ok(cmd) = cmds.pop() else { break };
        if let Some(r) = engine.apply(cmd) {
            if let Err(rtrb::PushError::Full(r)) = back.push(r) {
                // Cannot happen (room was checked); leaked rather than freed on the audio thread.
                std::mem::forget(r);
            }
        }
    }
}

/// The play queue full: the command was not taken.
#[derive(Debug, PartialEq, Eq)]
pub struct QueueFull;

/// The socket thread's end of the queues to the output callback and back. It never waits (code review finding 6, 24
/// Nov 2026: a stalled callback, an unplugged endpoint, held the socket thread 2 s a command): a level that finds the
/// queue full waits here as the one pending level, the newest replacing it, and goes at the next `flush` with room;
/// any other command is tried once and refused.
pub struct CmdQueue {
    cmds: rtrb::Producer<Cmd>,
    back: rtrb::Consumer<Retired>,
    level: Option<(f32, u32)>,
}

impl CmdQueue {
    pub fn new(cmds: rtrb::Producer<Cmd>, back: rtrb::Consumer<Retired>) -> Self {
        CmdQueue { cmds, back, level: None }
    }

    pub fn send(&mut self, cmd: Cmd) -> Result<(), QueueFull> {
        if let Cmd::Level { gain, ramp } = cmd {
            self.level = Some((gain, ramp));
            self.flush();
            return Ok(());
        }
        // A level still pending is older than this command, so it goes first.
        self.flush();
        if self.level.is_some() {
            return Err(QueueFull);
        }
        self.cmds.push(cmd).map_err(|_| QueueFull)
    }

    /// Frees what came back and sends the pending level where there is room; called on every turn of the socket loop.
    pub fn flush(&mut self) {
        self.free_retired();
        if let Some((gain, ramp)) = self.level {
            if self.cmds.push(Cmd::Level { gain, ramp }).is_ok() {
                self.level = None;
            }
        }
    }

    /// Frees, here on the socket thread, the loops and plans the output callback let go of.
    pub fn free_retired(&mut self) {
        while self.back.pop().is_ok() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::Ordering;

    const RATE: u32 = 48_000;

    /// An engine with its master level at 1 at once (it opens at 0).
    fn engine(channels: u16) -> (Engine, Arc<PlayCounters>) {
        let c = Arc::new(PlayCounters::default());
        let mut e = Engine::new(channels, c.clone());
        assert!(e.apply(Cmd::Level { gain: 1.0, ramp: 0 }).is_none());
        (e, c)
    }

    fn src(slot: u32, gain: f32, start: u64) -> Option<Source> {
        Some(Source { slot, gain, start })
    }

    /// A loop of `n` frames whose sample at frame i is `base + i`, so a read names the frame it came from.
    fn ramp_loop(base: f32, n: usize) -> Box<[f32]> {
        (0..n).map(|i| base + i as f32).collect()
    }

    fn load(e: &mut Engine, slot: usize, data: Box<[f32]>) {
        assert!(e.apply(Cmd::Loop { slot, data }).is_none(), "an empty slot retires nothing");
    }

    fn play(e: &mut Engine, routes: &[Route], ramp: u32, reference: Option<Source>) {
        let r = e.apply(Cmd::Play(Plan { routes: routes.to_vec().into_boxed_slice(), ramp, reference }));
        assert!(matches!(r, Some(Retired::Routes(_))), "the plan's routes go back to be freed");
    }

    fn route(out: u32, slot: u32, gain: f32, start: u64) -> Route {
        Route { out, slot, gain, start }
    }

    /// Renders `frames` frames of `channels` and returns them, interleaved.
    fn render(e: &mut Engine, channels: usize, frames: usize) -> Vec<f32> {
        let mut out = vec![9.0f32; channels * frames];
        e.render(&mut out, None);
        out
    }

    fn channel(out: &[f32], channels: usize, k: usize) -> Vec<f32> {
        out.iter().skip(k).step_by(channels).copied().collect()
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() <= 1e-5 * (1.0 + a.abs().max(b.abs()))
    }

    #[test]
    fn each_output_plays_its_own_slot_at_its_gain_and_the_rest_are_silent() {
        let (mut e, _) = engine(4);
        load(&mut e, 0, vec![1.0; 8].into());
        load(&mut e, 5, vec![-1.0; 8].into());
        play(&mut e, &[route(0, 0, 0.5, 0), route(2, 5, 2.0, 0)], 0, None);
        let out = render(&mut e, 4, 16);
        assert!(channel(&out, 4, 0).iter().all(|s| *s == 0.5));
        assert!(channel(&out, 4, 1).iter().all(|s| *s == 0.0), "an output not listed is silent, never left as it was");
        assert!(channel(&out, 4, 2).iter().all(|s| *s == -2.0));
        assert!(channel(&out, 4, 3).iter().all(|s| *s == 0.0));
        assert_eq!(e.frame(), 16);
    }

    #[test]
    fn a_gain_change_ramps_linearly_over_exactly_the_ramp_frames() {
        let (mut e, _) = engine(1);
        load(&mut e, 0, vec![1.0; 64].into());
        // From silence, up to 1.0 over 4 frames: 0.25, 0.5, 0.75, 1.0, then 1.0.
        play(&mut e, &[route(0, 0, 1.0, 0)], 4, None);
        assert_eq!(render(&mut e, 1, 6), vec![0.25, 0.5, 0.75, 1.0, 1.0, 1.0]);
        // Down to 0.5 over 5 frames: 0.9, 0.8, 0.7, 0.6, 0.5.
        play(&mut e, &[route(0, 0, 0.5, 0)], 5, None);
        let got = render(&mut e, 1, 7);
        let want = [0.9, 0.8, 0.7, 0.6, 0.5, 0.5, 0.5];
        assert!(got.iter().zip(want).all(|(a, b)| close(*a, b)), "{got:?}");
        // A ramp of 0 is a step.
        play(&mut e, &[route(0, 0, 2.0, 0)], 0, None);
        assert_eq!(render(&mut e, 1, 2), vec![2.0, 2.0]);
    }

    #[test]
    fn a_ramp_split_across_callbacks_is_the_same_ramp() {
        let (mut a, _) = engine(1);
        let (mut b, _) = engine(1);
        for e in [&mut a, &mut b] {
            load(e, 0, vec![1.0; 1000].into());
            play(e, &[route(0, 0, 1.0, 0)], 960, None);
        }
        let whole = render(&mut a, 1, 1000);
        let mut parts = render(&mut b, 1, 333);
        parts.extend(render(&mut b, 1, 667));
        assert_eq!(whole, parts);
        assert!(close(whole[479], 0.5) && whole[959] == 1.0 && whole[958] < 1.0);
    }

    #[test]
    fn a_loop_wraps_and_start_offsets_it_mod_its_length() {
        let (mut e, _) = engine(2);
        load(&mut e, 3, ramp_loop(0.0, 5));
        // Output 1 starts at frame 7 of a 5-frame loop, which is frame 2.
        play(&mut e, &[route(0, 3, 1.0, 0), route(1, 3, 1.0, 7)], 0, None);
        let out = render(&mut e, 2, 12);
        assert_eq!(channel(&out, 2, 0), vec![0.0, 1.0, 2.0, 3.0, 4.0, 0.0, 1.0, 2.0, 3.0, 4.0, 0.0, 1.0]);
        assert_eq!(channel(&out, 2, 1), vec![2.0, 3.0, 4.0, 0.0, 1.0, 2.0, 3.0, 4.0, 0.0, 1.0, 2.0, 3.0]);
    }

    #[test]
    fn a_gain_change_on_the_same_slot_and_start_keeps_the_loop_running() {
        let (mut e, _) = engine(1);
        load(&mut e, 0, ramp_loop(0.0, 100));
        play(&mut e, &[route(0, 0, 1.0, 0)], 0, None);
        assert_eq!(render(&mut e, 1, 3), vec![0.0, 1.0, 2.0]);
        play(&mut e, &[route(0, 0, 2.0, 0)], 0, None);
        assert_eq!(render(&mut e, 1, 2), vec![6.0, 8.0], "frames 3 and 4, not back to 0");
    }

    #[test]
    fn a_slot_change_ramps_the_old_down_then_the_new_up() {
        let (mut e, _) = engine(1);
        load(&mut e, 0, vec![1.0; 64].into());
        load(&mut e, 1, ramp_loop(10.0, 64));
        play(&mut e, &[route(0, 0, 1.0, 0)], 0, None);
        assert_eq!(render(&mut e, 1, 2), vec![1.0, 1.0]);
        play(&mut e, &[route(0, 1, 1.0, 4)], 4, None);
        let got = render(&mut e, 1, 10);
        // Down over 4: 0.75, 0.5, 0.25, 0. Then slot 1 up over 4 (x0.25 .. x1) where its start 4 is on the timeline:
        // it begins at frame 6, so loop frame 10 (20, 21, ...), not 4 (finding 1).
        let want = [0.75, 0.5, 0.25, 0.0, 20.0 * 0.25, 21.0 * 0.5, 22.0 * 0.75, 23.0, 24.0, 25.0];
        assert!(got.iter().zip(want).all(|(a, b)| close(*a, b)), "{got:?}");
        // A start change on the same slot is a change of source too: start 0 begins at frame 14, loop frame 14.
        play(&mut e, &[route(0, 1, 1.0, 0)], 2, None);
        let got = render(&mut e, 1, 4);
        let want = [26.0 * 0.5, 0.0, 24.0 * 0.5, 25.0];
        assert!(got.iter().zip(want).all(|(a, b)| close(*a, b)), "{got:?}");
    }

    #[test]
    fn silence_ramps_every_output_to_zero() {
        let (mut e, _) = engine(3);
        load(&mut e, 0, vec![1.0; 64].into());
        play(&mut e, &[route(0, 0, 1.0, 0), route(2, 0, 0.5, 0)], 0, None);
        render(&mut e, 3, 4);
        assert!(e.apply(Cmd::Silence(2)).is_none());
        let out = render(&mut e, 3, 4);
        assert_eq!(channel(&out, 3, 0), vec![0.5, 0.0, 0.0, 0.0]);
        assert_eq!(channel(&out, 3, 2), vec![0.25, 0.0, 0.0, 0.0]);
        assert!(channel(&out, 3, 1).iter().all(|s| *s == 0.0));
    }

    #[test]
    fn an_output_past_the_count_and_an_empty_slot_play_silence_and_are_counted() {
        let (mut e, c) = engine(2);
        load(&mut e, 0, vec![1.0; 8].into());
        play(&mut e, &[route(0, 7, 1.0, 0), route(1, 0, 1.0, 0), route(2, 0, 1.0, 0), route(NO_OUT, 0, 1.0, 0), route(0, 64, 1.0, 0)], 0, None);
        let out = render(&mut e, 2, 4);
        assert!(channel(&out, 2, 0).iter().all(|s| *s == 0.0), "slot 7 never uploaded, slot 64 does not exist");
        assert!(channel(&out, 2, 1).iter().all(|s| *s == 1.0));
        assert_eq!(c.bad_routes.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn a_new_upload_replaces_the_slot_and_the_old_buffer_goes_back() {
        let (mut e, _) = engine(1);
        load(&mut e, 2, vec![1.0; 4].into());
        play(&mut e, &[route(0, 2, 1.0, 0)], 0, None);
        assert_eq!(render(&mut e, 1, 3), vec![1.0; 3]);
        match e.apply(Cmd::Loop { slot: 2, data: vec![0.5; 2].into() }) {
            Some(Retired::Loop(old)) => assert_eq!(&*old, &[1.0; 4]),
            _ => panic!("the old loop must go back to the socket thread"),
        }
        // The voice was at frame 3 of 4; the new loop has 2, so it wraps.
        assert_eq!(render(&mut e, 1, 3), vec![0.5; 3]);
    }

    #[test]
    fn five_hundred_and_twelve_outputs_each_carry_their_own_route() {
        let (mut e, c) = engine(512);
        for s in 0..SLOTS {
            load(&mut e, s, vec![(s + 1) as f32; 512].into());
        }
        let routes: Vec<Route> = (0..512u32).map(|k| route(k, k % 64, 1.0 + (k / 64) as f32 * 0.25, 0)).collect();
        play(&mut e, &routes, 0, src(63, 1.0, 0));
        let ring = RefRing::new(RATE);
        let mut out = vec![0.0f32; 512 * 512];
        e.render(&mut out, Some(&ring));
        for k in 0..512usize {
            let want = (k % 64 + 1) as f32 * (1.0 + (k / 64) as f32 * 0.25);
            assert!(channel(&out, 512, k).iter().all(|s| *s == want), "output {k}");
        }
        let mut lane = vec![0.0; 512];
        assert_eq!(ring.read(0, 512, |i, v| lane[i] = v), 0);
        assert!(lane.iter().all(|v| *v == 64.0), "the reference is slot 63 at gain 1, before output 511's 2.75");
        assert_eq!(c.bad_routes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_ring_holds_two_seconds_and_reads_back_what_was_written_at_the_same_frames() {
        let ring = RefRing::new(RATE);
        assert!(ring.capacity() >= 2 * RATE as u64);
        let a: Vec<f32> = (0..480).map(|i| i as f32).collect();
        let b: Vec<f32> = (480..1000).map(|i| i as f32).collect();
        ring.write_block(0, &a);
        ring.write_block(480, &b);
        let mut got = vec![-1.0; 300];
        assert_eq!(ring.read(400, 300, |i, v| got[i] = v), 0);
        assert_eq!(got, (400..700).map(|i| i as f32).collect::<Vec<_>>());
    }

    #[test]
    fn frames_not_yet_written_or_overwritten_read_zero_and_are_counted() {
        let ring = RefRing::new(RATE);
        let cap = ring.capacity();
        ring.write_block(0, &vec![1.0; 100]);
        let mut got = vec![-1.0; 50];
        assert_eq!(ring.read(80, 50, |i, v| got[i] = v), 30, "frames 100 to 129 are not written yet");
        assert!(got[..20].iter().all(|v| *v == 1.0) && got[20..].iter().all(|v| *v == 0.0));
        // Write on past one whole ring: frames 0..100 are overwritten.
        let mut f = 100;
        while f < cap + 100 {
            ring.write_block(f, &vec![2.0; 1000]);
            f += 1000;
        }
        let mut old = vec![-1.0; 10];
        assert_eq!(ring.read(0, 10, |i, v| old[i] = v), 10);
        assert!(old.iter().all(|v| *v == 0.0), "{old:?}");
        let mut late = vec![-1.0; 10];
        assert_eq!(ring.read(f - 10, 10, |i, v| late[i] = v), 0);
        assert!(late.iter().all(|v| *v == 2.0));
    }

    #[test]
    fn the_reference_is_its_own_source_on_the_outputs_frame_counter() {
        let (mut e, c) = engine(2);
        load(&mut e, 0, ramp_loop(0.0, 1000));
        // Output 0 trimmed to 0.5; the reference is the same slot at 1, before any trim.
        play(&mut e, &[route(0, 0, 0.5, 0), route(1, 0, 1.0, 0)], 0, src(0, 1.0, 0));
        let ring = RefRing::new(RATE);
        let mut out = vec![0.0f32; 2 * 256];
        e.render(&mut out, Some(&ring));
        let first = out.clone();
        e.render(&mut out, Some(&ring));
        let mut lane = vec![0.0; 100];
        assert_eq!(ring.read(300, 100, |i, v| lane[i] = v), 0);
        assert_eq!(lane, (300..400).map(|i| i as f32).collect::<Vec<_>>(), "sample for sample with what the outputs play");
        let mut early = vec![0.0; 256];
        ring.read(0, 256, |i, v| early[i] = v);
        assert_eq!(channel(&first, 2, 0).iter().map(|s| s * 2.0).collect::<Vec<_>>(), early, "output 0 is the lane x its 0.5");
        // A reference from its own start frame, and with no outputs routed at all: start 10 on the timeline, 512 in.
        play(&mut e, &[], 0, src(0, 0.25, 10));
        e.render(&mut out, Some(&ring));
        let mut moved = vec![0.0; 4];
        ring.read(512, 4, |i, v| moved[i] = v);
        assert_eq!(moved, vec![522.0 * 0.25, 523.0 * 0.25, 524.0 * 0.25, 525.0 * 0.25]);
        // None: the lane carries zeros, still written, so nothing is counted as missed.
        play(&mut e, &[route(0, 0, 0.5, 0)], 0, None);
        e.render(&mut out, Some(&ring));
        let mut none = vec![-1.0; 256];
        assert_eq!(ring.read(768, 256, |i, v| none[i] = v), 0);
        assert!(none.iter().all(|v| *v == 0.0));
        // A slot never uploaded is silence and counted.
        play(&mut e, &[], 0, src(9, 1.0, 0));
        assert_eq!(c.bad_routes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_master_level_opens_at_0_and_ramps_over_every_route_and_the_reference() {
        let c = Arc::new(PlayCounters::default());
        let mut e = Engine::new(2, c);
        load(&mut e, 0, vec![1.0; 64].into());
        play(&mut e, &[route(0, 0, 0.5, 0), route(1, 0, 2.0, 0)], 0, src(0, 1.0, 0));
        let ring = RefRing::new(RATE);
        let mut out = vec![9.0f32; 2 * 4];
        e.render(&mut out, Some(&ring));
        assert!(out.iter().all(|s| *s == 0.0), "silent until the page sets the level: {out:?}");
        // Up to 1 over 4 frames, on every output and the lane alike.
        assert!(e.apply(Cmd::Level { gain: 1.0, ramp: 4 }).is_none());
        let mut out = vec![0.0f32; 2 * 6];
        e.render(&mut out, Some(&ring));
        let m = [0.25, 0.5, 0.75, 1.0, 1.0, 1.0];
        assert_eq!(channel(&out, 2, 0), m.iter().map(|g| g * 0.5).collect::<Vec<_>>());
        assert_eq!(channel(&out, 2, 1), m.iter().map(|g| g * 2.0).collect::<Vec<_>>());
        let mut lane = vec![0.0; 6];
        ring.read(4, 6, |i, v| lane[i] = v);
        assert_eq!(lane, m.to_vec());
        // A play leaves the level; a silence leaves it too, and the routes come back at it.
        play(&mut e, &[route(0, 0, 1.0, 0)], 0, None);
        assert_eq!(channel(&render(&mut e, 2, 1), 2, 0), vec![1.0]);
        assert!(e.apply(Cmd::Level { gain: 0.5, ramp: 0 }).is_none());
        assert!(e.apply(Cmd::Silence(0)).is_none());
        assert_eq!(render(&mut e, 2, 1), vec![0.0, 0.0]);
        play(&mut e, &[route(0, 0, 1.0, 0)], 0, None);
        assert_eq!(channel(&render(&mut e, 2, 1), 2, 0), vec![0.5], "the level held through the silence");
    }

    #[test]
    fn forty_level_changes_a_second_each_ramp_from_where_the_last_left_off() {
        let (mut e, _) = engine(1);
        load(&mut e, 0, vec![1.0; 4800].into());
        play(&mut e, &[route(0, 0, 1.0, 0)], 0, None);
        assert!(e.apply(Cmd::Level { gain: 0.0, ramp: 0 }).is_none());
        let mut got = Vec::new();
        // A fade up in 40 steps of 1200 frames (25 ms at 48 kHz), each ramping over 960.
        for step in 1..=40 {
            assert!(e.apply(Cmd::Level { gain: step as f32 / 40.0, ramp: 960 }).is_none());
            got.extend(render(&mut e, 1, 1200));
        }
        assert!(got.windows(2).all(|w| w[1] >= w[0]), "no step down anywhere");
        assert!(got.windows(2).all(|w| (w[1] - w[0]).abs() <= 1.0 / 40.0 / 960.0 + 1e-6), "no jump bigger than one ramp step");
        assert_eq!(*got.last().unwrap(), 1.0);
    }

    // Code review finding 1, 24 Nov 2026: a voice that began while the reference ran started at its `start`, so its
    // measured delay was off by the frames the reference had already played.
    #[test]
    fn a_route_added_later_lands_on_the_references_timeline() {
        let (mut e, _) = engine(2);
        load(&mut e, 0, ramp_loop(0.0, 1000));
        play(&mut e, &[route(0, 0, 1.0, 0)], 0, src(0, 1.0, 0));
        let ring = RefRing::new(RATE);
        let mut out = vec![0.0f32; 2 * 300];
        e.render(&mut out, Some(&ring));
        // Route B joins the same plan (the same slot, start 0) 300 frames in.
        play(&mut e, &[route(0, 0, 1.0, 0), route(1, 0, 1.0, 0)], 0, src(0, 1.0, 0));
        e.render(&mut out, Some(&ring));
        let mut lane = vec![0.0; 300];
        assert_eq!(ring.read(300, 300, |i, v| lane[i] = v), 0);
        assert_eq!(lane[0], 300.0, "the reference is 300 frames into the loop");
        assert_eq!(channel(&out, 2, 0), lane, "route A ran on");
        assert_eq!(channel(&out, 2, 1), lane, "route B is where the reference is, not at loop frame 0");
        // A crossfade to another slot lands on the same timeline too: down over 4, then up at frame 604 + its start.
        load(&mut e, 1, ramp_loop(0.0, 1000));
        play(&mut e, &[route(0, 0, 1.0, 0), route(1, 1, 1.0, 5)], 4, src(0, 1.0, 0));
        let mut out = vec![0.0f32; 2 * 8];
        e.render(&mut out, Some(&ring));
        let b = channel(&out, 2, 1);
        let want = [0.75 * 600.0, 0.5 * 601.0, 0.25 * 602.0, 0.0, 0.25 * 609.0, 0.5 * 610.0, 0.75 * 611.0, 612.0];
        assert!(b.iter().zip(want).all(|(a, w)| close(*a, w)), "{b:?}");
    }

    // NGF's late-route check, 24 Nov 2026 3:00 PM (lane align 154867): with the page's ramp, an output never routed
    // before stayed silent for good, its ramp stuck on a slot with no loop.
    #[test]
    fn an_output_never_routed_joins_a_plan_with_a_ramp() {
        let (mut e, _) = engine(2);
        load(&mut e, 0, ramp_loop(0.0, 1000));
        play(&mut e, &[route(0, 0, 1.0, 0)], 4, src(0, 1.0, 0));
        let ring = RefRing::new(RATE);
        let mut out = vec![0.0f32; 2 * 300];
        e.render(&mut out, Some(&ring));
        play(&mut e, &[route(0, 0, 1.0, 0), route(1, 0, 1.0, 0)], 4, src(0, 1.0, 0));
        let mut out = vec![0.0f32; 2 * 300];
        e.render(&mut out, Some(&ring));
        let b = channel(&out, 2, 1);
        assert!(b.iter().any(|x| *x != 0.0), "output 2 plays after it is added");
        // Past its ramp up it plays where output 1 does, on the one timeline.
        assert_eq!(&b[10..], &channel(&out, 2, 0)[10..], "output 2 lands on output 1's frame");
    }

    #[test]
    fn a_route_to_a_slot_with_no_loop_still_lets_the_next_source_start() {
        let (mut e, _) = engine(1);
        // Routed to slot 3, never uploaded: silent, and its ramp down must still run out.
        play(&mut e, &[route(0, 3, 1.0, 0)], 4, None);
        let mut out = vec![0.0f32; 8];
        e.render(&mut out, None);
        load(&mut e, 0, vec![1.0; 64].into());
        play(&mut e, &[route(0, 0, 1.0, 0)], 4, None);
        let mut out = vec![0.0f32; 16];
        e.render(&mut out, None);
        assert_eq!(out[15], 1.0, "the loaded source plays once the empty one's ramp is down");
    }

    // Code review finding 6, 24 Nov 2026: a full queue made the socket thread wait 2 s per command.
    #[test]
    fn a_full_queue_never_blocks_and_the_newest_level_wins() {
        let (tx, mut rx) = rtrb::RingBuffer::new(4);
        let (mut back_tx, back_rx) = rtrb::RingBuffer::<Retired>::new(4);
        let mut q = CmdQueue::new(tx, back_rx);
        let (mut e, _) = engine(1);
        load(&mut e, 0, vec![1.0; 64].into());
        let plan = || Cmd::Play(Plan { routes: vec![route(0, 0, 1.0, 0)].into_boxed_slice(), ramp: 0, reference: None });
        for _ in 0..4 {
            assert_eq!(q.send(plan()), Ok(()));
        }
        // The output callback is stalled: the queue is full.
        let t = std::time::Instant::now();
        for step in 1..=5 {
            assert_eq!(q.send(Cmd::Level { gain: step as f32 / 10.0, ramp: 0 }), Ok(()), "a level is never refused");
        }
        assert_eq!(q.send(plan()), Err(QueueFull), "any other command fails fast");
        assert!(t.elapsed() < std::time::Duration::from_millis(50), "{:?}: the socket thread waited", t.elapsed());
        // The callback runs again; the level waiting goes when room appears, and only the newest.
        service(&mut e, &mut rx, &mut back_tx);
        q.flush();
        service(&mut e, &mut rx, &mut back_tx);
        assert!(rx.pop().is_err(), "one level went, not five");
        assert_eq!(render(&mut e, 1, 1), vec![0.5]);
        // An output stream error reaches the page once, the first one.
        let c = PlayCounters::default();
        c.note_out_error("device removed".into());
        c.note_out_error("a second".into());
        assert_eq!(c.take_out_error().as_deref(), Some("device removed"));
        assert_eq!(c.take_out_error(), None);
    }

    fn head(magic: &[u8; 4], slot: u32, frames: u32, reserved: u32) -> Vec<u8> {
        let mut b = magic.to_vec();
        for v in [slot, frames, reserved] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b
    }

    #[test]
    fn a_loop_upload_is_read_only_with_a_good_head() {
        let mut good = head(LOOP_MAGIC, 63, 3, 0);
        for s in [0.25f32, -0.5, 1.0] {
            good.extend_from_slice(&s.to_le_bytes());
        }
        let (slot, data) = parse_loop(&good, RATE).expect("a good upload");
        assert_eq!((slot, &*data), (63, &[0.25f32, -0.5, 1.0][..]));
        assert_eq!(parse_loop(&good[..15], RATE), Err(LoopError::Short));
        assert_eq!(parse_loop(&[good[..16].to_vec(), vec![0; 12]].concat()[..0], RATE), Err(LoopError::Short));
        let mut bad = good.clone();
        bad[3] = b'B';
        assert_eq!(parse_loop(&bad, RATE), Err(LoopError::Magic), "an ALNB block sent back is not a loop");
        assert_eq!(parse_loop(&[head(LOOP_MAGIC, 64, 3, 0), good[16..].to_vec()].concat(), RATE), Err(LoopError::Slot(64)));
        assert_eq!(parse_loop(&head(LOOP_MAGIC, 0, 0, 0), RATE), Err(LoopError::Frames(0)));
        let too_long = RATE * LOOP_MAX_SECONDS + 1;
        assert_eq!(parse_loop(&head(LOOP_MAGIC, 0, too_long, 0), RATE), Err(LoopError::Frames(too_long)));
        assert_eq!(parse_loop(&good[..good.len() - 1], RATE), Err(LoopError::Size { want: 28, got: 27 }));
        assert_eq!(parse_loop(&[good.clone(), vec![0; 4]].concat(), RATE), Err(LoopError::Size { want: 28, got: 32 }));
        // 120 s exactly is allowed.
        let max = RATE * LOOP_MAX_SECONDS;
        let mut long = head(LOOP_MAGIC, 1, max, 0);
        long.resize(LOOP_HEAD + max as usize * 4, 0);
        assert_eq!(parse_loop(&long, RATE).map(|(s, d)| (s, d.len())), Ok((1, max as usize)));
    }

    #[test]
    fn play_reads_its_routes_with_defaults_and_clamps() {
        let p = parse_play(&json!({"t":"play","routes":[{"out":3,"slot":2,"gain":0.5,"start":100},{"out":0,"slot":1}]}), RATE);
        assert_eq!(&*p.routes, &[route(3, 2, 0.5, 100), route(0, 1, 1.0, 0)]);
        assert_eq!(p.ramp, 960, "20 ms at 48 kHz");
        assert_eq!(p.reference, None, "no reference named: the lane is silent");
        let p = parse_play(&json!({"t":"play","routes":[{"out":1,"slot":0,"gain":9.0},{"out":2,"slot":0,"gain":-1}],"ramp_ms":5000,"reference":null}), RATE);
        assert_eq!((p.routes[0].gain, p.routes[1].gain), (GAIN_MAX, 0.0), "gain clamped to 0..=4");
        assert_eq!(p.ramp, 96_000, "ramp_ms clamped to 2000");
        assert_eq!(p.reference, None);
        let p = parse_play(&json!({"t":"play","routes":[{"out":1,"slot":0}],"ramp_ms":0,"reference":{"slot":4,"gain":0.5,"start":48}}), RATE);
        assert_eq!((p.ramp, p.reference), (0, src(4, 0.5, 48)));
        let p = parse_play(&json!({"t":"play","reference":{"slot":2,"gain":7}}), RATE);
        assert_eq!(p.reference, src(2, GAIN_MAX, 0), "its gain clamped, its start 0 by default");
        assert_eq!(parse_play(&json!({"t":"play","reference":{"gain":1}}), RATE).reference, src(u32::MAX, 1.0, 0), "no slot: counted");
        assert_eq!(parse_play(&json!({"t":"play","reference":3}), RATE).reference, None, "an output index is not a source");
        let p = parse_play(&json!({"t":"play","routes":[]}), RATE);
        assert!(p.routes.is_empty());
        assert_eq!(parse_level(&json!({"t":"level","gain":0.3,"ramp_ms":25}), RATE), (0.3, 1200));
        assert_eq!(parse_level(&json!({"t":"level","gain":12,"ramp_ms":-4}), RATE), (GAIN_MAX, 0));
        assert_eq!(parse_level(&json!({"t":"level","gain":-1}), RATE), (0.0, 960));
        let p = parse_play(&json!({"t":"play"}), RATE);
        assert!(p.routes.is_empty());
        // A route with a missing or negative output or slot is kept as one that cannot play, so it is counted.
        let p = parse_play(&json!({"t":"play","routes":[{"slot":0},{"out":-2,"slot":0},{"out":0,"slot":-1},{"out":0,"slot":0,"start":-5}]}), RATE);
        assert_eq!(p.routes.iter().map(|r| (r.out, r.slot, r.start)).collect::<Vec<_>>(), vec![(NO_OUT, 0, 0), (NO_OUT, 0, 0), (0, u32::MAX, 0), (0, 0, 0)]);
        assert_eq!(ramp_frames(&json!({"t":"silence","ramp_ms":10}), 96_000), 960);
        assert_eq!(ramp_frames(&json!({"t":"silence"}), 44_100), 882);
    }
}
