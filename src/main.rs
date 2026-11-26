//! Align Link (the binary and crate stay align-helper): every input of one audio interface, read through the computer's own audio layer (Core Audio on
//! the Mac, WASAPI on Windows, ALSA on Linux) and handed to the Align page on this computer over a WebSocket at
//! ws://127.0.0.1:47800. A browser gives a page 2 inputs of an interface; the helper gives all of them
//! (Chromium issue 40403559).
//!
//! `align-helper [--port 47800] [--allow-origin <origin>]...`, and on a Mac also `--foreground` (serve in front inside
//! the .app) and `--uninstall` (stop it and remove the login start); see mac.rs.
//!
//! Safety: it listens on the loopback address only, and answers only a page whose Origin is Align's own
//! (align.netlco.com, or the dev server on port 5400), so no other website can open the inputs through it.
//! Chrome also asks the user once before any public page reaches 127.0.0.1 (Local Network Access, Chrome 142).
//!
//! Protocol v2 (the page side is in Align itself); every v1 message is unchanged, and a page
//! that sends no v2 field gets v1 exactly (inputs only):
//! - to the page, text: hello {devices, and since v2 "protocol":2 and output_devices [{id, name, outputs, rate}]},
//!   opened, error, status every 5 s (callbacks, xruns, dropped, and blocks: the protocol blocks sent, more than the
//!   callbacks where a large callback is split; since v2 also out_callbacks, out_xruns, ref_misses, bad_loops,
//!   bad_routes; since 0.3.1, still protocol 2, anchors: the times the lane's offset was taken from scratch, and
//!   lane_offset: that offset in frames now, output frame = input frame + it, null while not anchored), closed
//! - from the page, text: {"t":"open","device":<id>}, {"t":"close"}; since v2 the open may carry "play":true (open
//!   that device's outputs too) or "out_device":<id> (the outputs of that device instead, an id from output_devices);
//!   the outputs open at the inputs' rate, or the inputs open alone and an error follows the opened
//! - since v2, to the page: opened adds "outputs":N (0 when none), "out_device":<id or null>, "reference_lane"
//! - since v2, from the page, text: {"t":"play","routes":[{"out","slot","gain","start"}],"ramp_ms",
//!   "reference":{"slot","gain","start"} or null}, {"t":"silence","ramp_ms"} (routes and reference to 0) and
//!   {"t":"level","gain","ramp_ms"} (the master level over every route and the reference, 0 at open); binary loops:
//!   "ALNL", u32 slot (0..=63), u32 frames (1..=rate x 120), u32 0, then frames f32 mono samples (play.rs)
//! - to the page, binary, one block per message, little-endian: "ALNB", u32 channels, u32 rate, u64 the block's
//!   first frame counted from 0 at open (a jump means blocks were lost), u32 frames, u64 capture ns (the device
//!   clock, informational: cpal 0.18.2's Mac timestamps are two buffers off, cpal issue 1398), u64 unix ns when
//!   written, then frames x channels f32 samples, interleaved. While outputs are open (reference_lane true) every
//!   block carries the opened's channels + 1: the last is the reference source as played (times the level), written by
//!   output frame (play::RefRing) and read at the block's input frames anchored to the outputs at the first input
//!   callback (`lane_offset`), 0 where it was not there (ref_misses). An xrun keeps that offset, moved by exactly the
//!   frames counted lost on either side; it is taken again only where the lane cannot be read at it (`LaneAnchor`). On
//!   one clock (one Core Audio device, one ASIO driver, one ALSA card) the lane's offset from the inputs is constant
//!   while the streams run: the output latency plus the input latency plus one output block. On two clocks it is not
//!   corrected: the drift shows as a delay that slides, until the lane can no longer be read and the anchor is taken
//!   again (status anchors).
//!
//! Windows and Linux: the same server, origins and
//! protocol; the start differs (windows.rs, linux.rs). Every channel the device reports goes through, with no top in
//! the helper: cpal counts channels in a u16, the block header in a u32.

// A release build on Windows opens no console window: the buyer double-clicks it and it runs in the background, its
// log in %LOCALAPPDATA%\Align Link (windows.rs). A debug build keeps its console for development.
#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, Sample, SampleFormat, SizedSample};
use play::{Cmd, CmdQueue, Engine, PlayCounters, RefRing, Retired};
use serde_json::{json, Value};
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAGIC: &[u8; 4] = b"ALNB";
/// Blocks in flight between the audio callback and the socket at most; the callback never waits for one.
const POOL: usize = 64;
/// ...and at least, however wide the device.
const POOL_MIN: usize = 4;
/// What the pool may hold in all, so a 512-input device does not take 629 MB (64 buffers of 0.1 s each).
const POOL_BYTES: usize = 32 << 20;

/// How many buffers of 0.1 s of every channel the pool keeps: as many as fit in POOL_BYTES, from POOL_MIN to POOL.
fn pool_size(channels: u16, rate: u32) -> usize {
    let one = (rate as usize * channels as usize / 10).max(1) * std::mem::size_of::<f32>();
    (POOL_BYTES / one).clamp(POOL_MIN, POOL)
}
/// Audio the pool keeps in hand when the callback size is known, so a socket send that stalls this long drops nothing.
const POOL_HAND_MS: usize = 500;
/// The most buffers a pool of small fixed callbacks keeps (a stereo device at 64 frames would want 375).
const POOL_MAX_FIXED: usize = 1024;

/// The pool for one stream: how many buffers, and the frames each is made for. A fixed callback size (`pick_buffer`)
/// gets buffers of that size, enough for POOL_HAND_MS of audio, or as many as POOL_BYTES holds where that is less (512
/// inputs at 48 kHz: 32 of 512 frames, 0.34 s); a device's own size, unknown until it runs, gets pool_size's 0.1 s
/// buffers as before (code review, 24 Nov 2026: 4 buffers of 10 ms callbacks were 43 ms of slack).
fn pool_plan(channels: u16, rate: u32, buffer: &cpal::BufferSize) -> (usize, usize) {
    match *buffer {
        cpal::BufferSize::Fixed(frames) if frames > 0 => {
            let frames = frames as usize;
            let one = frames * channels.max(1) as usize * std::mem::size_of::<f32>();
            let in_hand = (rate as usize * POOL_HAND_MS / 1000).div_ceil(frames);
            (in_hand.min(POOL_BYTES / one).clamp(POOL_MIN, POOL_MAX_FIXED), frames)
        }
        _ => (pool_size(channels, rate), (rate as usize / 10).max(1)),
    }
}

/// Whether the device's layer takes the small fixed buffer (`pick_buffer`): ALSA and JACK, where the jack plugin's own
/// size was 32,768 frames. Every other layer opens on its own default buffer, exactly as 0.2.1 did: the Mac's Core Audio
/// and ASIO (code review, 24 Nov 2026), and WASAPI, whose shared mode gives 10 ms already and lost frames on a fixed one
/// (this PC, 24 Nov 2026: 22,383 and 46,222 frames a wall second with xruns, against 48,026.7 with none on its own).
fn fixed_buffer_for(host: Option<cpal::HostId>) -> bool {
    match host {
        #[cfg(target_os = "linux")]
        Some(cpal::HostId::Alsa) => true,
        #[cfg(all(target_os = "linux", feature = "jack"))]
        Some(cpal::HostId::Jack) => true,
        _ => false,
    }
}

/// The most frames one protocol block carries. A callback larger than this (32,768 frames over ALSA's jack plugin, 0.68 s
/// at 512 inputs, more than the page's ring holds) leaves as several blocks (Linux box, 24 Nov 2026).
const MAX_BLOCK_FRAMES: usize = 2048;

/// The protocol blocks for one callback's samples: at most `cap` frames each, in order, each block's first frame and
/// capture time moved on by the frames before it, so the page reads them as one unbroken run.
fn protocol_blocks(channels: u16, rate: u32, first: u64, capture_ns: u64, written_ns: u64, data: &[f32], cap: usize) -> Vec<Vec<u8>> {
    let ch = channels.max(1) as usize;
    let cap = cap.max(1);
    data.chunks(cap * ch)
        .enumerate()
        .map(|(i, part)| {
            let done = (i * cap) as u64;
            let ns = if rate > 0 { done * 1_000_000_000 / rate as u64 } else { 0 };
            encode_block(channels, rate, first + done, capture_ns + ns, written_ns, part)
        })
        .collect()
}

/// The buffer asked of the device: about 10 ms (the power of two at or above a hundredth of the rate: 512 frames at
/// 48 kHz, 1024 at 96 kHz), inside the range it offers; its own default where it gives none.
fn pick_buffer(supported: &cpal::SupportedBufferSize, rate: u32) -> cpal::BufferSize {
    match *supported {
        cpal::SupportedBufferSize::Range { min, max } if min <= max && max > 0 => {
            let want = (rate / 100).max(1).next_power_of_two();
            cpal::BufferSize::Fixed(want.clamp(min, max))
        }
        _ => cpal::BufferSize::Default,
    }
}

/// Commands in flight to the output callback, and buffers on their way back to be freed.
const CMD_QUEUE: usize = 256;
const BACK_QUEUE: usize = 256;
/// The largest message the socket takes: a 120 s loop at 384 kHz (184 MB) with its head. tungstenite's own defaults
/// (64 MB a message, 16 MB a frame) would refuse a 120 s loop at 48 kHz (23 MB) and end the connection.
const MAX_MESSAGE: usize = 192 << 20;

const ALIGN_ORIGINS: [&str; 3] = ["https://align.netlco.com", "http://localhost:5400", "http://127.0.0.1:5400"];

#[derive(Default)]
struct Counters {
    callbacks: AtomicU64,
    xruns: AtomicU64,
    dropped: AtomicU64,
}

fn arg_values<'a>(args: &'a [String], name: &str) -> Vec<&'a str> {
    args.windows(2).filter(|w| w[0] == name).map(|w| w[1].as_str()).collect()
}

fn unix_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

mod play;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "linux")]
mod linux;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // A Mac app hands itself to launchd and the launchd copy serves (`mac.rs`); a bare binary serves here.
    #[cfg(target_os = "macos")]
    if let mac::Next::Done = mac::start(&args) {
        return;
    }
    // Windows: a double-click installs it for this user and starts it at every login (`windows.rs`); from the Store's
    // MSIX package Windows does both, so it just serves.
    #[cfg(target_os = "windows")]
    if let windows::Next::Done = windows::start(&args) {
        return;
    }
    // Linux: `--install` and `--uninstall` set up or remove the login start (`linux.rs`); otherwise it serves here.
    #[cfg(target_os = "linux")]
    if let linux::Next::Done = linux::start(&args) {
        return;
    }
    let port: u16 = arg_values(&args, "--port").first().and_then(|p| p.parse().ok()).unwrap_or(47800);
    let mut origins: Vec<String> = ALIGN_ORIGINS.iter().map(|s| s.to_string()).collect();
    origins.extend(arg_values(&args, "--allow-origin").iter().map(|s| s.to_string()));
    // launchd's copy waits for the port, so a Terminal copy holding it never sends launchd into a restart loop
    // (code review, 24 Nov 2026); any other copy says so and stops.
    // `--from-login` is the Windows and Linux login start, which waits the same way.
    let from_launchd = args.iter().any(|a| a == "--from-launchd" || a == "--from-login");
    let listener = loop {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(l) => break l,
            Err(e) if from_launchd && e.kind() == std::io::ErrorKind::AddrInUse => {
                std::thread::sleep(Duration::from_secs(5));
            }
            Err(e) => {
                eprintln!("align-helper: cannot listen on 127.0.0.1:{port}: {e} (is another copy running?)");
                std::process::exit(2);
            }
        }
    };
    let names: Vec<&str> = hosts().iter().map(|h| h.id().name()).collect();
    eprintln!("align-helper {VERSION}: listening on ws://127.0.0.1:{port}, {} host", host_label(&names));
    // One page at a time: an interface is opened by one measurement.
    for stream in listener.incoming().flatten() {
        if let Err(e) = serve(stream, &origins) {
            eprintln!("align-helper: page left: {e}");
        }
    }
}

fn serve(stream: TcpStream, origins: &[String]) -> Result<(), String> {
    stream.set_nodelay(true).ok();
    let check = |req: &Request, res: Response| -> Result<Response, ErrorResponse> {
        let origin = req.headers().get("origin").and_then(|o| o.to_str().ok()).unwrap_or("");
        if origins.iter().any(|o| o == origin) {
            Ok(res)
        } else {
            eprintln!("align-helper: refused a page from {origin:?}");
            let mut refused = ErrorResponse::new(Some("only Align may use Align Link".to_string()));
            *refused.status_mut() = tungstenite::http::StatusCode::FORBIDDEN;
            Err(refused)
        }
    };
    let config = WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE)).max_frame_size(Some(MAX_MESSAGE));
    let mut ws = tungstenite::accept_hdr_with_config(stream, check, Some(config)).map_err(|e| format!("handshake: {e}"))?;
    ws.get_ref().set_read_timeout(Some(Duration::from_millis(10))).map_err(|e| e.to_string())?;
    send_text(&mut ws, hello())?;

    let mut open: Option<Opened> = None;
    let mut next_status = Instant::now() + Duration::from_secs(5);
    loop {
        match ws.read() {
            Ok(Message::Text(t)) => {
                let msg: Value = serde_json::from_str(t.as_str()).unwrap_or(Value::Null);
                match msg["t"].as_str() {
                    Some("open") => {
                        open = None; // the device before is released first, its outputs with it
                        let id = msg["device"].as_str().unwrap_or("");
                        // v2 only when the page asks: a v1 page gets inputs alone, its blocks the width it was told.
                        let out_id = msg["out_device"].as_str();
                        let play = msg["play"].as_bool() == Some(true) || out_id.is_some();
                        match open_device(id, play, out_id) {
                            Ok(o) => {
                                let mut opened = json!({"t":"opened","device":id,"name":o.name,"channels":o.channels,"rate":o.rate});
                                if play {
                                    opened["outputs"] = json!(o.playing.as_ref().map_or(0, |p| p.outputs));
                                    opened["out_device"] = json!(o.playing.as_ref().map(|p| p.device.clone()));
                                    opened["reference_lane"] = json!(o.playing.is_some());
                                }
                                send_text(&mut ws, opened)?;
                                // After the opened, so the page keeps the inputs it asked for and hears why outputs are off.
                                if let Some(e) = &o.out_error {
                                    send_text(&mut ws, json!({"t":"error","message":e}))?;
                                }
                                open = Some(o);
                            }
                            Err(e) => send_text(&mut ws, json!({"t":"error","message":e}))?,
                        }
                    }
                    Some("close") => {
                        open = None;
                        send_text(&mut ws, json!({"t":"closed"}))?;
                    }
                    Some("play") => {
                        if let Some(o) = &mut open {
                            let plan = o.refused.mask(play::parse_play(&msg, o.rate), &o.play_counters);
                            let routes = plan.routes.len().max(1) as u64;
                            let sent = o.send(Cmd::Play(plan));
                            if sent != Ok(true) {
                                o.play_counters.bad_routes.fetch_add(routes, Ordering::Relaxed);
                            }
                            if let Err(e) = sent {
                                send_text(&mut ws, json!({"t":"error","message":e}))?;
                            }
                        }
                    }
                    Some("silence") => {
                        if let Some(o) = &mut open {
                            let ramp = play::ramp_frames(&msg, o.rate);
                            if let Err(e) = o.send(Cmd::Silence(ramp)) {
                                send_text(&mut ws, json!({"t":"error","message":e}))?;
                            }
                        }
                    }
                    // Up to about 40 a second during a fade: one small command on the same queue, nothing allocated;
                    // on a full queue the newest waits and goes when there is room, so it is never refused.
                    Some("level") => {
                        if let Some(o) = &mut open {
                            let (gain, ramp) = play::parse_level(&msg, o.rate);
                            let _ = o.send(Cmd::Level { gain, ramp });
                        }
                    }
                    _ => {}
                }
            }
            Ok(Message::Binary(b)) => {
                if let Some(o) = &mut open {
                    let sent = match play::parse_loop(&b, o.rate) {
                        Ok((slot, data)) => o.send(Cmd::Loop { slot, data }),
                        Err(e) => {
                            eprintln!("align-helper: a loop upload was refused: {e:?}");
                            Ok(false)
                        }
                    };
                    // A refused upload leaves the slot's old loop: plays route nothing to it until one is taken.
                    if let Some(slot) = loop_slot(&b) {
                        o.refused.note(slot, sent == Ok(true));
                    }
                    if sent != Ok(true) {
                        o.play_counters.bad_loops.fetch_add(1, Ordering::Relaxed);
                    }
                    if let Err(e) = sent {
                        send_text(&mut ws, json!({"t":"error","message":e}))?;
                    }
                }
            }
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(e) => return Err(e.to_string()),
        }
        if let Some(o) = &mut open {
            o.free_retired();
            // An output stream error that is not an xrun, once (code review finding 6, 24 Nov 2026).
            if let Some(e) = o.playing.as_ref().and_then(|_| o.play_counters.take_out_error()) {
                send_text(&mut ws, json!({"t":"error","message":format!("the outputs stopped: {e}")}))?;
            }
            loop {
                match o.full.try_recv() {
                    Ok((data, first, capture_ns)) => {
                        // Split here, not in the audio callback, so a large callback takes one pool buffer, not many.
                        let blocks = protocol_blocks(o.block_channels, o.rate, first, capture_ns, unix_ns(), &data, MAX_BLOCK_FRAMES);
                        let _ = o.free.send(data);
                        for buf in blocks {
                            o.blocks.fetch_add(1, Ordering::Relaxed);
                            ws.send(Message::binary(buf)).map_err(|e| e.to_string())?;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        open = None;
                        send_text(&mut ws, json!({"t":"error","message":"the interface stopped sending (unplugged?)"}))?;
                        break;
                    }
                }
            }
        }
        if Instant::now() >= next_status {
            next_status += Duration::from_secs(5);
            if let Some(o) = &open {
                let (c, p) = (&o.counters, &o.play_counters);
                let n = |a: &AtomicU64| a.load(Ordering::Relaxed);
                send_text(
                    &mut ws,
                    json!({"t":"status","callbacks":n(&c.callbacks),"xruns":n(&c.xruns),"dropped":n(&c.dropped),"blocks":n(&o.blocks),
                        "out_callbacks":n(&p.out_callbacks),"out_xruns":n(&p.out_xruns),"ref_misses":n(&p.ref_misses),
                        "bad_loops":n(&p.bad_loops),"bad_routes":n(&p.bad_routes),
                        "anchors":n(&p.anchors),"lane_offset":p.lane_offset()}),
                )?;
            }
        }
    }
}

/// One block as the page reads it (protocol v1, the header above): 40 bytes, then the samples. The channel count is
/// a u32 here and a u16 (cpal's ChannelCount) at the device, so the helper itself puts no top on it.
fn encode_block(channels: u16, rate: u32, first: u64, capture_ns: u64, written_ns: u64, data: &[f32]) -> Vec<u8> {
    let frames = data.len() / channels as usize;
    let mut buf = Vec::with_capacity(40 + data.len() * 4);
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&(channels as u32).to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    buf.extend_from_slice(&first.to_le_bytes());
    buf.extend_from_slice(&(frames as u32).to_le_bytes());
    buf.extend_from_slice(&capture_ns.to_le_bytes());
    buf.extend_from_slice(&written_ns.to_le_bytes());
    for s in data {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    buf
}

fn send_text(ws: &mut WebSocket<TcpStream>, v: Value) -> Result<(), String> {
    ws.send(Message::text(v.to_string())).map_err(|e| e.to_string())
}

fn device_id(d: &Device) -> String {
    d.id().map(|i| i.to_string()).unwrap_or_default()
}

fn device_name(d: &Device) -> String {
    d.description().map(|x| x.name().to_string()).unwrap_or_default()
}

/// The audio layers whose devices the page is offered, in this order. Windows: ASIO first, since a large desk (a WING
/// over USB, Dante Virtual Soundcard) shows all its channels only through its maker's ASIO driver and WASAPI shows it
/// as stereo pairs; WASAPI next, for every other device. Linux: JACK first when built with it (PipeWire's JACK or a
/// JACK server shows a pro interface whole), then ALSA. Empty means the computer's default layer alone (the Mac's
/// Core Audio, exactly as in v0.2.1). A device id carries its layer (`asio:...`, `wasapi:...`), so ids never clash.
#[cfg(all(target_os = "windows", feature = "asio"))]
const LISTED_HOSTS: &[cpal::HostId] = &[cpal::HostId::Asio, cpal::HostId::Wasapi];
#[cfg(all(target_os = "linux", feature = "jack"))]
const LISTED_HOSTS: &[cpal::HostId] = &[cpal::HostId::Jack, cpal::HostId::Alsa];
#[cfg(not(any(all(target_os = "windows", feature = "asio"), all(target_os = "linux", feature = "jack"))))]
const LISTED_HOSTS: &[cpal::HostId] = &[];

fn hosts() -> Vec<cpal::Host> {
    let mut list: Vec<cpal::Host> = LISTED_HOSTS.iter().filter_map(|id| cpal::host_from_id(*id).ok()).collect();
    if list.is_empty() {
        list.push(cpal::default_host());
    }
    list
}

/// The `host` word in hello: one layer's name, or the layers joined ("ASIO, WASAPI").
fn host_label(names: &[&str]) -> String {
    names.join(", ")
}

/// The rate a device is opened at: its own default; a driver that reports 0 until it runs (some ASIO drivers do,
/// cpal's asio/device.rs) gets 48 kHz when it offers it, else its highest rate.
fn pick_rate(default_rate: u32, ranges: &[cpal::SupportedStreamConfigRange]) -> u32 {
    if default_rate > 0 {
        return default_rate;
    }
    if ranges.iter().any(|r| r.min_sample_rate() <= 48_000 && r.max_sample_rate() >= 48_000) {
        return 48_000;
    }
    ranges.iter().map(|r| r.max_sample_rate()).max().unwrap_or(0)
}

/// The widest input layout at that rate, f32 first among equals. Every channel the device reports, with no top.
fn widest_of(ranges: &[cpal::SupportedStreamConfigRange], rate: u32) -> Option<cpal::SupportedStreamConfigRange> {
    let mut best: Option<cpal::SupportedStreamConfigRange> = None;
    for r in ranges.iter().copied() {
        if r.min_sample_rate() > rate || r.max_sample_rate() < rate {
            continue;
        }
        let better = match &best {
            None => true,
            Some(b) => {
                r.channels() > b.channels()
                    || (r.channels() == b.channels() && r.sample_format() == SampleFormat::F32 && b.sample_format() != SampleFormat::F32)
            }
        };
        if better {
            best = Some(r);
        }
    }
    best
}

/// The device's layouts one way: its default rate and the ranges it lists.
fn layouts(d: &Device, capture: bool) -> Result<(u32, Vec<cpal::SupportedStreamConfigRange>), String> {
    if capture {
        let rate = d.default_input_config().map_err(|e| e.to_string())?.sample_rate();
        Ok((rate, d.supported_input_configs().map_err(|e| e.to_string())?.collect()))
    } else {
        let rate = d.default_output_config().map_err(|e| e.to_string())?.sample_rate();
        Ok((rate, d.supported_output_configs().map_err(|e| e.to_string())?.collect()))
    }
}

/// The layout chosen from `ranges` at `rate`, with the buffer rules of every stream (`fixed_buffer_for`).
fn layout_at(d: &Device, ranges: &[cpal::SupportedStreamConfigRange], rate: u32) -> Option<(cpal::StreamConfig, SampleFormat)> {
    let chosen = widest_of(ranges, rate)?.with_sample_rate(rate);
    let mut config = chosen.config();
    if fixed_buffer_for(d.id().ok().map(|i| i.host())) {
        config.buffer_size = pick_buffer(chosen.buffer_size(), rate);
    }
    Some((config, chosen.sample_format()))
}

/// The widest layout the device offers one way at its own default rate, f32 first.
fn widest(d: &Device, capture: bool) -> Result<(cpal::StreamConfig, SampleFormat), String> {
    // An ALSA card wider than cpal's list of 64 (linux.rs).
    // Its own default rate first, as pick_rate does; a card cpal does not list may have none.
    #[cfg(target_os = "linux")]
    {
        let default_rate = if capture { d.default_input_config() } else { d.default_output_config() };
        if let Some(wide) = linux::alsa_wide(&device_id(d), default_rate.ok().map(|c| c.sample_rate()), capture) {
            return Ok(wide);
        }
    }
    let (default_rate, ranges) = layouts(d, capture)?;
    let rate = pick_rate(default_rate, &ranges);
    let way = if capture { "input" } else { "output" };
    layout_at(d, &ranges, rate).ok_or_else(|| format!("no {way} layout at the device's own rate"))
}

/// The widest input layout the device offers at its own default rate, f32 first.
fn widest_input(d: &Device) -> Result<(cpal::StreamConfig, SampleFormat), String> {
    widest(d, true)
}

/// The widest output layout at the inputs' rate, so both streams run at one rate; none there is an error the page reads.
fn outputs_at(d: &Device, rate: u32) -> Result<(cpal::StreamConfig, SampleFormat), String> {
    let cannot = || format!("the outputs cannot run at {rate} Hz");
    #[cfg(target_os = "linux")]
    if let Some(wide) = linux::alsa_wide(&device_id(d), Some(rate), false) {
        return if wide.0.sample_rate == rate { Ok(wide) } else { Err(cannot()) };
    }
    let (_, ranges) = layouts(d, false)?;
    layout_at(d, &ranges, rate).ok_or_else(cannot)
}

/// Whether the device can play. cpal 0.18.2's JACK layer lists its input as an output device too and then refuses it
/// ("Device does not support output", host/jack/device.rs), so the device's own direction decides; a layer that names
/// none is taken at its word.
fn plays(d: &Device) -> bool {
    d.description().map(|x| x.supports_output()).unwrap_or(true)
}

/// Every output device of the listed layers that can play, the first that `pick` takes.
fn find_output(pick: impl Fn(&cpal::Host, &Device) -> bool) -> Option<Device> {
    hosts().iter().find_map(|h| h.output_devices().ok().and_then(|mut list| list.find(|d| plays(d) && pick(h, d))))
}

/// The outputs of the input device itself: the same id (Core Audio, ASIO and ALSA list one device both ways), else the
/// same name within the same layer.
fn same_device_outputs(input: &Device) -> Option<Device> {
    let (id, name, host) = (device_id(input), device_name(input), input.id().ok().map(|i| i.host()));
    find_output(|_, d| device_id(d) == id).or_else(|| find_output(|h, d| Some(h.id()) == host && device_name(d) == name))
}

fn hello() -> Value {
    let hosts = hosts();
    let mut devices = Vec::new();
    let mut output_devices = Vec::new();
    for host in &hosts {
        if let Ok(list) = host.input_devices() {
            for d in list {
                let (inputs, rate) = match widest_input(&d) {
                    Ok((c, _)) => (c.channels, c.sample_rate),
                    Err(_) => continue,
                };
                let outputs = d.supported_output_configs().ok().and_then(|it| it.map(|r| r.channels()).max()).unwrap_or(0);
                devices.push(json!({"id":device_id(&d),"name":device_name(&d),"inputs":inputs,"outputs":outputs,"rate":rate}));
            }
        }
        if let Ok(list) = host.output_devices() {
            for d in list.filter(plays) {
                if let Ok((c, _)) = widest(&d, false) {
                    output_devices.push(json!({"id":device_id(&d),"name":device_name(&d),"outputs":c.channels,"rate":c.sample_rate}));
                }
            }
        }
    }
    let names: Vec<&str> = hosts.iter().map(|h| h.id().name()).collect();
    json!({"t":"hello","helper":"align-helper","version":VERSION,"protocol":2,"engine":"cpal 0.18.2","host":host_label(&names),
        "devices":devices,"output_devices":output_devices})
}

/// An output stream playing: the queues to its callback and back (play.rs), its width and its device's id.
struct Playing {
    queue: CmdQueue,
    outputs: u16,
    device: String,
    _stream: cpal::Stream,
}

struct Opened {
    name: String,
    /// The input count, as opened says; a block carries one more while outputs play (`block_channels`).
    channels: u16,
    block_channels: u16,
    rate: u32,
    full: Receiver<(Vec<f32>, u64, u64)>,
    free: mpsc::Sender<Vec<f32>>,
    counters: Arc<Counters>,
    /// Protocol blocks sent to the page, counted apart from the device's callbacks (`Counters::callbacks`): a callback
    /// over MAX_BLOCK_FRAMES leaves as several blocks, so status may read more blocks than callbacks.
    blocks: AtomicU64,
    play_counters: Arc<PlayCounters>,
    playing: Option<Playing>,
    /// Why outputs asked for did not open, sent after the opened.
    out_error: Option<String>,
    /// Slots whose last upload was refused; a play routes nothing to them (`RefusedSlots`).
    refused: RefusedSlots,
    _stream: cpal::Stream,
}

/// The slots whose last upload was refused, one bit each (code review R4, 24 Nov 2026: the page counts an upload sent
/// as done, so a play after a refused one routed to the slot's loop from two changes before). A play's routes and
/// reference naming one are taken out, so those outputs and the lane go silent, until an upload to it is taken.
#[derive(Default)]
struct RefusedSlots(u64);

impl RefusedSlots {
    /// An upload to `slot` was taken (true) or refused (false).
    fn note(&mut self, slot: usize, taken: bool) {
        if slot < play::SLOTS {
            let bit = 1u64 << slot;
            self.0 = if taken { self.0 & !bit } else { self.0 | bit };
        }
    }

    fn refused(&self, slot: u32) -> bool {
        (slot as usize) < play::SLOTS && self.0 & (1u64 << slot) != 0
    }

    /// The plan with every route and the reference naming a refused slot taken out, each counted in bad_routes.
    fn mask(&self, mut plan: play::Plan, counters: &PlayCounters) -> play::Plan {
        if self.0 == 0 {
            return plan;
        }
        let before = plan.routes.len();
        if plan.routes.iter().any(|r| self.refused(r.slot)) {
            plan.routes = plan.routes.iter().filter(|r| !self.refused(r.slot)).copied().collect();
        }
        let mut dropped = (before - plan.routes.len()) as u64;
        if plan.reference.is_some_and(|s| self.refused(s.slot)) {
            plan.reference = None;
            dropped += 1;
        }
        counters.bad_routes.fetch_add(dropped, Ordering::Relaxed);
        plan
    }
}

/// The slot an upload names, from its head, where the head has one (`play::parse_loop`).
fn loop_slot(msg: &[u8]) -> Option<usize> {
    if msg.len() < 8 || &msg[0..4] != play::LOOP_MAGIC {
        return None;
    }
    let slot = u32::from_le_bytes([msg[4], msg[5], msg[6], msg[7]]) as usize;
    (slot < play::SLOTS).then_some(slot)
}

/// Why a play command was not taken, as the page reads it in an error.
const QUEUE_FULL: &str = "the outputs are not taking commands (stalled or unplugged?)";

impl Opened {
    /// Hands one command to the output callback without waiting (`CmdQueue`); false when no outputs play, Err when the
    /// queue is full (a level is never refused: the newest waits and goes when there is room).
    fn send(&mut self, cmd: Cmd) -> Result<bool, &'static str> {
        let Some(p) = &mut self.playing else { return Ok(false) };
        p.queue.send(cmd).map(|()| true).map_err(|_| QUEUE_FULL)
    }

    /// Frees, here on the socket thread, what the output callback let go of, and sends a pending level.
    fn free_retired(&mut self) {
        if let Some(p) = &mut self.playing {
            p.queue.flush();
        }
    }
}

/// A stream started, the receiver of its filled buffers, and the sender that hands buffers back to its pool.
type Started = (cpal::Stream, Receiver<(Vec<f32>, u64, u64)>, mpsc::Sender<Vec<f32>>);

/// An output stream built: the stream, the queue to its callback and the way back.
type OutStarted = (cpal::Stream, rtrb::Producer<Cmd>, rtrb::Consumer<Retired>);

/// Opens the outputs at `rate` and starts them: `out_id`'s device, or the input device's own. The engine and both
/// queues are made here, before the callback runs.
fn open_outputs(input: &Device, out_id: Option<&str>, rate: u32, counters: &Arc<PlayCounters>) -> Result<(Playing, Arc<RefRing>), String> {
    let device = match out_id {
        Some(id) => find_output(|_, d| device_id(d) == id).ok_or("that output device is not connected now")?,
        None => same_device_outputs(input).ok_or("that interface has no outputs")?,
    };
    let name = device_name(&device);
    let (config, format) = outputs_at(&device, rate)?;
    let outputs = config.channels;
    let ring = Arc::new(RefRing::new(rate));
    let open = |config: cpal::StreamConfig| -> Result<OutStarted, String> {
        let (cmds, cmd_rx) = rtrb::RingBuffer::new(CMD_QUEUE);
        let (back_tx, back) = rtrb::RingBuffer::new(BACK_QUEUE);
        let engine = Engine::new(outputs, counters.clone());
        let (r, c) = (ring.clone(), counters.clone());
        let stream = match format {
            SampleFormat::F32 => build_output::<f32>(&device, config, engine, cmd_rx, back_tx, r, c),
            SampleFormat::I16 => build_output::<i16>(&device, config, engine, cmd_rx, back_tx, r, c),
            SampleFormat::I32 => build_output::<i32>(&device, config, engine, cmd_rx, back_tx, r, c),
            SampleFormat::I24 => build_output::<cpal::I24>(&device, config, engine, cmd_rx, back_tx, r, c),
            SampleFormat::F64 => build_output::<f64>(&device, config, engine, cmd_rx, back_tx, r, c),
            other => Err(format!("{name}: output sample format {other:?} not handled yet")),
        }?;
        Ok((stream, cmds, back))
    };
    let (stream, cmds, back) = match open(config.clone()) {
        Ok(s) => s,
        Err(e) if config.buffer_size != cpal::BufferSize::Default => {
            eprintln!("align-helper: {name}: a {:?} output buffer was refused ({e}); opening with its default", config.buffer_size);
            open(cpal::StreamConfig { buffer_size: cpal::BufferSize::Default, ..config })?
        }
        Err(e) => return Err(e),
    };
    stream.play().map_err(|e| format!("{name}: {e}"))?;
    eprintln!("align-helper: opened {name}, {outputs} outputs at {rate} Hz");
    Ok((Playing { queue: CmdQueue::new(cmds, back), outputs, device: device_id(&device), _stream: stream }, ring))
}

fn open_device(id: &str, play: bool, out_id: Option<&str>) -> Result<Opened, String> {
    let device = hosts()
        .iter()
        .find_map(|h| h.input_devices().ok().and_then(|mut list| list.find(|d| device_id(d) == id)))
        .ok_or("that interface is not connected now")?;
    let name = device_name(&device);
    let (config, format) = widest_input(&device)?;
    let (channels, rate) = (config.channels, config.sample_rate);
    let counters = Arc::new(Counters::default());
    let play_counters = Arc::new(PlayCounters::default());
    // The outputs first, at the inputs' rate: whether they open decides the blocks' width. The lane needs one more
    // channel than the inputs, which a u16 count of 65,535 inputs has no room for.
    let (mut playing, mut out_error, mut ring) = (None, None, None);
    if play {
        let opened = if channels == u16::MAX {
            Err("no room for the reference lane past 65,535 inputs".to_string())
        } else {
            open_outputs(&device, out_id, rate, &play_counters)
        };
        match opened {
            Ok((p, r)) => (playing, ring) = (Some(p), Some(r)),
            Err(e) => {
                eprintln!("align-helper: {name}: outputs not opened: {e}");
                out_error = Some(e);
            }
        }
    }
    let block_channels = channels + ring.is_some() as u16;
    // Each try makes its own pool, sized for that try's buffer (`pool_plan`).
    let open = |config: cpal::StreamConfig| -> Result<Started, String> {
        let (pool, frames) = pool_plan(block_channels, rate, &config.buffer_size);
        let (full, full_rx) = mpsc::sync_channel(pool);
        let (free_tx, free) = mpsc::channel::<Vec<f32>>();
        for _ in 0..pool {
            free_tx.send(Vec::with_capacity(frames * block_channels as usize)).map_err(|e| e.to_string())?;
        }
        let c = counters.clone();
        let lane = ring.clone().map(|r| (r, play_counters.clone()));
        let stream = match format {
            SampleFormat::F32 => build::<f32>(&device, config, full, free, c, lane),
            SampleFormat::I16 => build::<i16>(&device, config, full, free, c, lane),
            SampleFormat::I32 => build::<i32>(&device, config, full, free, c, lane),
            // ASIO drivers also hand over packed 24-bit and 64-bit float (cpal's asio/device.rs convert_data_type).
            SampleFormat::I24 => build::<cpal::I24>(&device, config, full, free, c, lane),
            SampleFormat::F64 => build::<f64>(&device, config, full, free, c, lane),
            other => Err(format!("{name}: sample format {other:?} not handled yet")),
        }?;
        Ok((stream, full_rx, free_tx))
    };
    let (stream, full_rx, free_tx) = match open(config.clone()) {
        Ok(s) => s,
        // A driver that refuses the small fixed buffer opens with its own, as before; blocks are split anyway.
        Err(e) if config.buffer_size != cpal::BufferSize::Default => {
            eprintln!("align-helper: {name}: a {:?} buffer was refused ({e}); opening with its default", config.buffer_size);
            open(cpal::StreamConfig { buffer_size: cpal::BufferSize::Default, ..config })?
        }
        Err(e) => return Err(e),
    };
    stream.play().map_err(|e| format!("{name}: {e}"))?;
    eprintln!("align-helper: opened {name}, {channels} inputs at {rate} Hz");
    let blocks = AtomicU64::new(0);
    Ok(Opened { name, channels, block_channels, rate, full: full_rx, free: free_tx, counters, blocks, play_counters, playing, out_error, refused: RefusedSlots::default(), _stream: stream })
}

#[allow(clippy::too_many_arguments)]
fn build_output<T>(
    device: &Device,
    config: cpal::StreamConfig,
    mut engine: Engine,
    mut cmds: rtrb::Consumer<Cmd>,
    mut back: rtrb::Producer<Retired>,
    ring: Arc<RefRing>,
    counters: Arc<PlayCounters>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + cpal::FromSample<f32>,
{
    let errs = counters.clone();
    let (ch, rate) = (config.channels.max(1) as u64, config.sample_rate);
    // The outputs' own lost frames, from their playback times at a callback after an output xrun (`LossClock`). cpal
    // 0.18.2's WASAPI render path reports no xrun at all, so there none is counted here.
    let mut loss = LossClock::default();
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                counters.out_callbacks.fetch_add(1, Ordering::Relaxed);
                let frames = data.len() as u64 / ch;
                let at_ns = info.timestamp().playback.as_nanos() as u64;
                let lost = loss.step(at_ns, frames, rate, counters.out_xruns.load(Ordering::Relaxed));
                // Before the block is committed, so an input that sees the block's frames sees the loss too.
                if lost > 0 {
                    ring.add_lost(lost);
                }
                play::service(&mut engine, &mut cmds, &mut back);
                engine.render(data, Some(&ring));
            },
            move |e| {
                if e.kind() == cpal::ErrorKind::Xrun {
                    errs.out_xruns.fetch_add(1, Ordering::Relaxed);
                } else {
                    eprintln!("align-helper: output error: {e}");
                    // The socket thread sends the page the first one (`PlayCounters::take_out_error`).
                    errs.note_out_error(e.to_string());
                }
            },
            None,
        )
        .map_err(|e| format!("open the outputs: {e}"))
}

/// The lane's offset from the inputs, taken at an input callback (code review finding 2, 24 Nov 2026): the input
/// block's end lines up with one output block before the last frame written, so a block's lane frames are written
/// already and a callback's jitter of up to one output block still reads whole. Before this the lane was read at
/// input frame = output frame, both counted from their own `stream.play()`, so the offset was the start-up gap and past
/// the 2 s ring every frame missed.
///
/// What offset remains in the lane against the inputs: the output latency (rendered to played) plus the input latency
/// (captured to its callback) plus one output block, about as large as one buffer each way; constant while both
/// streams run on one clock. Taken from scratch (so it may move by up to a block) only at each open, after an input
/// block whose lane missed whole, and after an xrun where the lane cannot be read whole at it; an xrun that loses
/// nothing keeps it, and a counted loss moves it by exactly that (`LaneAnchor`, Windows, 24 Nov 2026: re-taken at
/// every xrun, it moved the delay Align found by 2 to 10 ms). Never before the outputs have rendered (the lane is
/// zeros until then, not counted as misses). cpal's timestamps never set the offset (its Mac capture times are two
/// buffers off, cpal issue 1398); only the gap between two of one stream's own, after its xrun, counts a loss
/// (`LossClock`).
fn lane_offset(written: u64, out_block: u64, input_end: u64) -> i64 {
    written as i64 - out_block as i64 - input_end as i64
}

/// The output frame (ring index) read for input frame `input`; below 0 is before the outputs' first frame.
fn lane_frame(input: u64, offset: i64) -> i64 {
    input as i64 + offset
}

/// What the input side has seen of both streams so far, each a running total: xruns reported, and frames counted lost
/// (`LossClock`). Any change is a reason to look at the lane's offset again (`LaneAnchor::lane_first`). `out_lost` is
/// the ring's own (`RefRing::lost`), filled in by `lane_first`; the caller's is ignored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Seen {
    in_xruns: u64,
    out_xruns: u64,
    in_lost: u64,
    out_lost: u64,
}

/// The frames lost between two callbacks of one stream, from the stream's own times: how far this callback's first
/// frame (`at_ns`) sits past where the last callback said it would (`due_ns`), rounded to frames; 0 within a
/// tolerance of an eighth of the callback or 1 ms, whichever is more, so timing jitter is never counted as a loss.
fn frames_lost(due_ns: u64, at_ns: u64, rate: u32, frames: u64) -> u64 {
    if at_ns <= due_ns || rate == 0 {
        return 0;
    }
    let lost = (((at_ns - due_ns) as u128 * rate as u128 + 500_000_000) / 1_000_000_000) as u64;
    let tolerance = (frames / 8).max(rate as u64 / 1000).max(1);
    if lost < tolerance {
        0
    } else {
        lost
    }
}

/// One stream's lost frames, counted at each callback (`frames_lost`), but only at a callback whose stream reported an
/// xrun since the one before: WASAPI reports a capture glitch (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY) on the same
/// thread just before the callback of the packet after the gap, whose capture time is that packet's first frame (cpal
/// 0.18.2 host/wasapi/stream.rs process_input; learn.microsoft.com IAudioCaptureClient::GetBuffer).
#[derive(Default)]
struct LossClock {
    due_ns: Option<u64>,
    xruns: u64,
}

impl LossClock {
    fn step(&mut self, at_ns: u64, frames: u64, rate: u32, xruns: u64) -> u64 {
        let lost = match self.due_ns {
            Some(due) if xruns != self.xruns => frames_lost(due, at_ns, rate, frames),
            _ => 0,
        };
        self.xruns = xruns;
        self.due_ns = (rate > 0).then(|| at_ns + frames * 1_000_000_000 / rate as u64);
        lost
    }
}

/// The input side's anchor to the lane: taken at the first input callback; held through an xrun that loses nothing;
/// moved by exactly the frames counted lost on either side; taken again from scratch only where the lane can no longer
/// be read at the offset it has (`lane_first`), or after a block whose lane missed whole (`missed`).
#[derive(Default)]
struct LaneAnchor {
    offset: Option<i64>,
    seen: Seen,
    /// Times the offset was taken from scratch (status `anchors`).
    anchors: u64,
}

impl LaneAnchor {
    /// The lane frame for the block of `frames` input frames from `first`, `seen` the two streams' xruns and losses so
    /// far. None while the outputs have not rendered a block's worth one block back (inputs that start first: separate
    /// WASAPI endpoints, Core Audio IOProcs starting apart; code review R1, 24 Nov 2026): the lane carries zeros, not
    /// counted, and the anchor is taken at the first callback after.
    fn lane_first(&mut self, first: u64, frames: u64, seen: Seen, ring: &RefRing) -> Option<i64> {
        let seen = Seen { out_lost: ring.lost(), ..seen };
        if let Some(o) = self.offset {
            if seen == self.seen {
                return Some(lane_frame(first, o));
            }
            // An xrun or a counted loss on either side. Frames the inputs lost put their counter behind by that many,
            // so the lane moves on by them; frames the outputs lost put the ring's frames later by that many, so it
            // moves back. With nothing counted the offset stands. It is kept wherever the lane reads whole at it.
            let gained = seen.in_lost.saturating_sub(self.seen.in_lost) as i64;
            let fell = seen.out_lost.saturating_sub(self.seen.out_lost) as i64;
            let moved = o + gained - fell;
            self.seen = seen;
            if ring.holds(lane_frame(first, moved), frames) {
                self.offset = Some(moved);
                return Some(lane_frame(first, moved));
            }
        }
        // From scratch: `written` first, then the outputs' losses again, so a loss in the frames written is seen now
        // and never applied a second time at the next callback (`RefRing::lost`).
        let (written, block) = (ring.written(), ring.block());
        self.seen = Seen { out_lost: ring.lost(), ..seen };
        if written == 0 || written < block + frames {
            self.offset = None;
            return None;
        }
        self.offset = Some(lane_offset(written, block, first + frames));
        self.anchors += 1;
        self.offset.map(|o| lane_frame(first, o))
    }

    /// After a block is read: one whose every lane frame missed drops the anchor, so the next callback takes it again.
    fn missed(&mut self, misses: u64, frames: u64) {
        if frames > 0 && misses >= frames {
            self.offset = None;
        }
    }
}

/// One callback's input samples as f32 into `buf`, and with outputs open the reference lane after each frame's inputs,
/// read from `lane` from output frame `lane_first` (`LaneAnchor`); says how many lane frames read 0 for not being there,
/// frames before the outputs' first among them. A lane not anchored yet (None) carries zeros, none counted.
fn fill_block<T>(buf: &mut Vec<f32>, data: &[T], ch: usize, lane: Option<&RefRing>, lane_first: Option<i64>) -> u64
where
    T: SizedSample,
    f32: cpal::FromSample<T>,
{
    buf.clear();
    let Some(ring) = lane else {
        buf.extend(data.iter().map(|s| f32::from_sample(*s)));
        return 0;
    };
    let ch = ch.max(1);
    for frame in data.chunks_exact(ch) {
        buf.extend(frame.iter().map(|s| f32::from_sample(*s)));
        buf.push(0.0);
    }
    let width = ch + 1;
    let frames = data.len() / ch;
    let Some(lane_first) = lane_first else { return 0 };
    // Frames before output frame 0 stay 0 and are counted.
    let before = (-lane_first).clamp(0, frames as i64) as usize;
    let from = lane_first.max(0) as u64;
    before as u64 + ring.read(from, frames - before, |i, v| buf[(i + before) * width + ch] = v)
}

fn build<T>(
    device: &Device,
    config: cpal::StreamConfig,
    full: SyncSender<(Vec<f32>, u64, u64)>,
    free: Receiver<Vec<f32>>,
    counters: Arc<Counters>,
    lane: Option<(Arc<RefRing>, Arc<PlayCounters>)>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: cpal::FromSample<T>,
{
    let errs = counters.clone();
    let ch = config.channels as u64;
    let rate = config.sample_rate;
    let mut captured = 0u64;
    let mut anchor = LaneAnchor::default();
    // The inputs' own lost frames, counted from their capture times at a callback after an input xrun (`LossClock`).
    let mut loss = LossClock::default();
    let mut in_lost = 0u64;
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], info: &cpal::InputCallbackInfo| {
                counters.callbacks.fetch_add(1, Ordering::Relaxed);
                // Counted before any drop, so a lost block shows to the page as a jump in the first frame.
                let first = captured;
                let frames = data.len() as u64 / ch;
                captured += frames;
                let capture_ns = info.timestamp().capture.as_nanos() as u64;
                let in_xruns = counters.xruns.load(Ordering::Relaxed);
                in_lost += loss.step(capture_ns, frames, rate, in_xruns);
                // Anchored on every callback that has a lane, dropped or not, so the first sets it (`LaneAnchor`).
                let lane_first = match &lane {
                    Some((ring, play)) => {
                        // The outputs' lost frames are read from the ring inside, in order with `written`.
                        let seen = Seen { in_xruns, out_xruns: play.out_xruns.load(Ordering::Relaxed), in_lost, out_lost: 0 };
                        let at = anchor.lane_first(first, frames, seen, ring);
                        play.anchors.store(anchor.anchors, Ordering::Relaxed);
                        play.set_lane_offset(anchor.offset);
                        at
                    }
                    None => None,
                };
                let Ok(mut buf) = free.try_recv() else {
                    counters.dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                };
                let misses = fill_block(&mut buf, data, ch as usize, lane.as_ref().map(|l| &*l.0), lane_first);
                anchor.missed(misses, frames);
                if misses > 0 {
                    if let Some((_, play)) = &lane {
                        play.ref_misses.fetch_add(misses, Ordering::Relaxed);
                    }
                }
                if full.try_send((buf, first, capture_ns)).is_err() {
                    counters.dropped.fetch_add(1, Ordering::Relaxed);
                }
            },
            move |e| {
                if e.kind() == cpal::ErrorKind::Xrun {
                    errs.xruns.fetch_add(1, Ordering::Relaxed);
                } else {
                    eprintln!("align-helper: input error: {e}");
                }
            },
            None,
        )
        .map_err(|e| format!("open the inputs: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::{SupportedBufferSize, SupportedStreamConfigRange as Range};

    fn range(channels: u16, min: u32, max: u32, format: SampleFormat) -> Range {
        Range::new(channels, min, max, SupportedBufferSize::Unknown, format)
    }

    #[test]
    fn the_widest_layout_wins_with_no_top_on_the_count() {
        // No top on the count: a device that reports 256 or 1024 inputs opens with all of them.
        let ranges = [range(2, 48_000, 48_000, SampleFormat::F32), range(256, 48_000, 48_000, SampleFormat::I32), range(64, 48_000, 48_000, SampleFormat::F32)];
        assert_eq!(widest_of(&ranges, 48_000).map(|r| r.channels()), Some(256));
        let wide = [range(1024, 44_100, 96_000, SampleFormat::I24)];
        assert_eq!(widest_of(&wide, 48_000).map(|r| r.channels()), Some(1024));
    }

    #[test]
    fn f32_wins_among_equals_and_the_rate_must_fit() {
        let ranges = [range(48, 48_000, 48_000, SampleFormat::I32), range(48, 48_000, 48_000, SampleFormat::F32), range(96, 96_000, 96_000, SampleFormat::F32)];
        let best = widest_of(&ranges, 48_000).expect("a layout at 48 kHz");
        assert_eq!((best.channels(), best.sample_format()), (48, SampleFormat::F32));
        assert_eq!(widest_of(&ranges, 44_100), None);
    }

    #[test]
    fn a_driver_that_reports_rate_0_opens_at_48k_else_its_highest() {
        let ranges = [range(2, 44_100, 44_100, SampleFormat::I32), range(2, 48_000, 48_000, SampleFormat::I32), range(2, 96_000, 96_000, SampleFormat::I32)];
        assert_eq!(pick_rate(0, &ranges), 48_000);
        assert_eq!(pick_rate(0, &[range(8, 44_100, 44_100, SampleFormat::F32), range(8, 88_200, 88_200, SampleFormat::F32)]), 88_200);
        assert_eq!(pick_rate(44_100, &ranges), 44_100, "a device's own rate is kept, as before");
    }

    #[test]
    fn a_block_of_256_channels_carries_its_count_in_the_header() {
        let data: Vec<f32> = (0..256 * 3).map(|i| i as f32).collect();
        let b = encode_block(256, 48_000, 7, 11, 13, &data);
        assert_eq!(&b[0..4], MAGIC);
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 256);
        assert_eq!(u32::from_le_bytes(b[8..12].try_into().unwrap()), 48_000);
        assert_eq!(u64::from_le_bytes(b[12..20].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(b[20..24].try_into().unwrap()), 3, "frames");
        assert_eq!(u64::from_le_bytes(b[24..32].try_into().unwrap()), 11);
        assert_eq!(u64::from_le_bytes(b[32..40].try_into().unwrap()), 13);
        assert_eq!(b.len(), 40 + 256 * 3 * 4);
        assert_eq!(f32::from_le_bytes(b[b.len() - 4..].try_into().unwrap()), (256 * 3 - 1) as f32);
    }

    /// Each block's (first frame, frames, capture ns, samples).
    fn read_blocks(blocks: &[Vec<u8>]) -> Vec<(u64, u32, u64, Vec<f32>)> {
        blocks
            .iter()
            .map(|b| {
                let samples = b[40..].chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
                (
                    u64::from_le_bytes(b[12..20].try_into().unwrap()),
                    u32::from_le_bytes(b[20..24].try_into().unwrap()),
                    u64::from_le_bytes(b[24..32].try_into().unwrap()),
                    samples,
                )
            })
            .collect()
    }

    // Linux box, 24 Nov 2026: ALSA's jack plugin hands 32,768 frames a callback, more than the page's ring holds.
    #[test]
    fn a_32768_frame_callback_leaves_as_16_blocks_of_2048_frames_and_order_kept() {
        let data: Vec<f32> = (0..32_768 * 2).map(|i| i as f32).collect();
        let blocks = read_blocks(&protocol_blocks(2, 48_000, 100, 1_000_000_000, 5, &data, MAX_BLOCK_FRAMES));
        assert_eq!(blocks.len(), 16);
        for (i, (first, frames, capture, _)) in blocks.iter().enumerate() {
            assert_eq!(*frames, 2048, "block {i}");
            assert_eq!(*first, 100 + i as u64 * 2048, "block {i} starts where the one before ended");
            assert_eq!(*capture, 1_000_000_000 + i as u64 * 2048 * 1_000_000_000 / 48_000, "block {i}");
        }
        let joined: Vec<f32> = blocks.iter().flat_map(|b| b.3.iter().copied()).collect();
        assert_eq!(joined, data, "every sample, in order");
    }

    #[test]
    fn a_callback_within_the_cap_is_one_block_and_a_remainder_its_own() {
        let small: Vec<f32> = vec![0.5; 512 * 8];
        let one = read_blocks(&protocol_blocks(8, 48_000, 0, 0, 0, &small, MAX_BLOCK_FRAMES));
        assert_eq!(one.iter().map(|b| b.1).collect::<Vec<_>>(), vec![512]);
        let odd: Vec<f32> = vec![0.0; 5000 * 3];
        let three = read_blocks(&protocol_blocks(3, 48_000, 0, 0, 0, &odd, MAX_BLOCK_FRAMES));
        assert_eq!(three.iter().map(|b| b.1).collect::<Vec<_>>(), vec![2048, 2048, 904]);
        assert_eq!(three.iter().map(|b| b.0).collect::<Vec<_>>(), vec![0, 2048, 4096]);
    }

    #[test]
    fn the_buffer_asked_is_about_10_ms_inside_the_devices_range() {
        let range = |min, max| SupportedBufferSize::Range { min, max };
        assert_eq!(pick_buffer(&range(64, 8192), 48_000), cpal::BufferSize::Fixed(512));
        assert_eq!(pick_buffer(&range(64, 8192), 96_000), cpal::BufferSize::Fixed(1024));
        assert_eq!(pick_buffer(&range(64, 8192), 44_100), cpal::BufferSize::Fixed(512));
        assert_eq!(pick_buffer(&range(1024, 65_536), 48_000), cpal::BufferSize::Fixed(1024), "the jack plugin's floor");
        assert_eq!(pick_buffer(&range(16, 256), 48_000), cpal::BufferSize::Fixed(256), "its top");
        assert_eq!(pick_buffer(&SupportedBufferSize::Unknown, 48_000), cpal::BufferSize::Default);
    }

    #[test]
    fn the_pool_fits_its_byte_budget_however_wide_the_device() {
        let bytes = |ch: u16, rate: u32| pool_size(ch, rate) * (rate as usize * ch as usize / 10) * 4;
        assert_eq!(pool_size(2, 48_000), POOL, "a stereo device keeps all 64");
        assert_eq!(pool_size(48, 48_000), 36, "a WING at 48 kHz: 36 of 0.9 MB");
        assert!(bytes(48, 48_000) <= POOL_BYTES);
        assert_eq!(pool_size(512, 48_000), POOL_MIN, "512 inputs: 4 buffers, not 64 (629 MB)");
        assert!(bytes(512, 48_000) < 40 << 20);
        assert_eq!(pool_size(u16::MAX, 192_000), POOL_MIN);
        assert_eq!(pool_size(64, 96_000), 13);
        assert!(bytes(64, 96_000) <= POOL_BYTES);
    }

    // Code review, 24 Nov 2026: 10 ms callbacks, each taking a whole pool buffer, left 512 inputs 4 buffers (43 ms).
    #[test]
    fn a_fixed_callback_pool_holds_half_a_second_or_the_whole_budget() {
        let fixed = cpal::BufferSize::Fixed(512);
        let in_hand_s = |(count, frames): (usize, usize)| count as f64 * frames as f64 / 48_000.0;
        let bytes = |ch: usize, (count, frames): (usize, usize)| count * frames * ch * 4;
        for ch in [2u16, 48] {
            let plan = pool_plan(ch, 48_000, &fixed);
            assert_eq!(plan.1, 512, "{ch} inputs: buffers of the callback's size");
            assert!(in_hand_s(plan) >= 0.5, "{ch} inputs: {} s in hand", in_hand_s(plan));
            assert!(bytes(ch as usize, plan) <= POOL_BYTES);
        }
        let wide = pool_plan(512, 48_000, &fixed);
        assert_eq!(wide, (32, 512), "512 inputs: as many 1 MB buffers as 32 MB holds");
        assert!(in_hand_s(wide) > 0.33, "{} s, not 43 ms", in_hand_s(wide));
        assert!(bytes(512, wide) <= POOL_BYTES);
        assert_eq!(pool_plan(2, 48_000, &cpal::BufferSize::Fixed(64)).0, 375, "64 frames: half a second is 375");
        assert_eq!(pool_plan(2, 48_000, &cpal::BufferSize::Fixed(16)).0, POOL_MAX_FIXED, "16 frames: capped");
    }

    #[test]
    fn a_devices_own_buffer_keeps_the_tenth_of_a_second_pool() {
        for (ch, count) in [(2u16, POOL), (48, 36), (512, POOL_MIN)] {
            assert_eq!(pool_plan(ch, 48_000, &cpal::BufferSize::Default), (count, 4800), "{ch} inputs");
        }
    }

    // This PC, 24 Nov 2026, 11 s on a USB microphone over WASAPI: a Fixed(512) buffer read 22,383 and 46,222 frames a
    // wall second with 42 and 16 xruns; its own buffer (480 frames, 10 ms already) 48,026.7 with none.
    #[test]
    fn only_alsa_and_jack_take_the_fixed_buffer() {
        #[cfg(target_os = "windows")]
        assert!(!fixed_buffer_for(Some(cpal::HostId::Wasapi)), "WASAPI keeps its own 10 ms buffer");
        #[cfg(target_os = "linux")]
        assert!(fixed_buffer_for(Some(cpal::HostId::Alsa)));
        #[cfg(all(target_os = "linux", feature = "jack"))]
        assert!(fixed_buffer_for(Some(cpal::HostId::Jack)));
        #[cfg(all(target_os = "windows", feature = "asio"))]
        assert!(!fixed_buffer_for(Some(cpal::HostId::Asio)), "ASIO keeps its driver's own size");
        #[cfg(target_os = "macos")]
        assert!(!fixed_buffer_for(Some(cpal::HostId::CoreAudio)), "the Mac stays as 0.2.1");
        assert!(!fixed_buffer_for(None), "a device with no id keeps its own buffer");
    }

    #[test]
    fn the_host_word_is_one_name_or_the_layers_joined() {
        assert_eq!(host_label(&["CoreAudio"]), "CoreAudio", "the Mac's hello is unchanged");
        assert_eq!(host_label(&["ASIO", "WASAPI"]), "ASIO, WASAPI");
    }

    #[test]
    fn with_outputs_open_each_input_frame_carries_the_reference_as_its_last_channel() {
        let ring = play::RefRing::new(48_000);
        // Output frames 0..1000 carry 0.001 x their frame; the input's block starts at its captured frame 990.
        ring.write_block(0, &(0..1000).map(|i| i as f32 * 0.001).collect::<Vec<_>>());
        let data: Vec<i16> = (0..20 * 2).map(|i| i as i16).collect();
        let mut buf = Vec::new();
        let misses = fill_block(&mut buf, &data, 2, Some(&ring), Some(lane_frame(990, 0)));
        assert_eq!(buf.len(), 20 * 3, "inputs + 1");
        for f in 0..20 {
            assert_eq!(buf[f * 3], f32::from_sample((f * 2) as i16), "input 0, frame {f}");
            assert_eq!(buf[f * 3 + 1], f32::from_sample((f * 2 + 1) as i16), "input 1, frame {f}");
            let want = if 990 + f < 1000 { (990 + f) as f32 * 0.001 } else { 0.0 };
            assert_eq!(buf[f * 3 + 2], want, "the lane at frame {f}");
        }
        assert_eq!(misses, 10, "frames 1000 to 1009 were not played yet");
        let plain = fill_block(&mut buf, &data, 2, None, None);
        assert_eq!((buf.len(), plain), (40, 0), "no outputs: the inputs alone, as v1");
    }

    // Code review finding 2, 24 Nov 2026: the lane was read at input frame = output frame, both counted from their own
    // stream.play(), so the offset was the start-up gap, and past the 2 s ring every frame missed.
    #[test]
    fn the_lane_is_anchored_to_the_inputs_so_a_3_s_start_gap_reads_whole() {
        let ring = play::RefRing::new(48_000);
        // The outputs ran 3 s in blocks of 480 before the inputs' first callback; output frame f carries f.
        let gap = 3 * 48_000u64;
        let mut f = 0;
        while f < gap {
            ring.write_block(f, &(f..f + 480).map(|i| i as f32).collect::<Vec<_>>());
            f += 480;
        }
        let data = vec![0i16; 480 * 2];
        let mut buf = Vec::new();
        let mut anchor = LaneAnchor::default();
        let first = anchor.lane_first(0, 480, Seen::default(), &ring);
        assert_eq!(fill_block(&mut buf, &data, 2, Some(&ring), first), 0, "no frame missed");
        // Input frame 0 reads one output block behind the input block's end: 3 s - 480 - 480.
        assert_eq!(first, Some((gap - 960) as i64));
        assert_eq!(buf[2], (gap - 960) as f32);
        assert_eq!(buf[479 * 3 + 2], (gap - 481) as f32);
        // The pure map: input frame to ring frame, the offset held while the streams run.
        let offset = lane_offset(gap, 480, 480);
        assert_eq!(offset, gap as i64 - 960);
        assert_eq!(lane_frame(48_000, offset), (gap - 960 + 48_000) as i64);
        assert_eq!(anchor.lane_first(480, 480, Seen::default(), &ring), Some((gap - 480) as i64), "the same offset, the next block");
        ring.write_block(gap, &[0.0; 4800]);
        ring.write_block(gap + 4800, &[0.0; 480]);
        assert_eq!(anchor.lane_first(960, 480, Seen::default(), &ring), Some(gap as i64), "no xrun: the offset holds");
        // An xrun that loses nothing keeps the offset too, the lane still read whole at it (Windows, 24 Nov 2026: taken
        // again from `written` here, it moved the lane by up to a block, gap + 4320 here, and the delay Align found
        // moved with it). Before 0.3.1 this asserted that re-anchor.
        let xrun = Seen { in_xruns: 1, ..Seen::default() };
        assert_eq!(anchor.lane_first(960, 480, xrun, &ring), Some(gap as i64));
        assert_eq!(anchor.anchors, 1, "taken once, at the first callback");
        // Inputs ahead of the outputs: frames before output 0 read 0 and are counted.
        let early = play::RefRing::new(48_000);
        early.write_block(0, &[1.0; 100]);
        let offset = lane_offset(early.written(), early.block(), 480);
        assert_eq!(offset, 100 - 100 - 480);
        assert_eq!(fill_block(&mut buf, &data, 2, Some(&early), Some(lane_frame(0, offset))), 480);
        assert!(buf.chunks(3).all(|f| f[2] == 0.0));
    }

    // Code review R1, 24 Nov 2026: inputs that start before the outputs anchored to an empty ring, a negative offset,
    // and every lane frame missed for the whole session.
    #[test]
    fn inputs_that_start_before_the_outputs_wait_for_them_and_then_read_whole() {
        let ring = play::RefRing::new(48_000);
        let data = vec![0i16; 480 * 2];
        let mut buf = Vec::new();
        let mut anchor = LaneAnchor::default();
        let mut misses = Vec::new();
        // The inputs run 5 blocks before the outputs' first; then both run a block each, output frame f carrying f.
        for k in 0..20u64 {
            if k >= 5 {
                let f = (k - 5) * 480;
                ring.write_block(f, &(f..f + 480).map(|i| i as f32).collect::<Vec<_>>());
            }
            let first = anchor.lane_first(k * 480, 480, Seen::default(), &ring);
            let m = fill_block(&mut buf, &data, 2, Some(&ring), first);
            anchor.missed(m, 480);
            misses.push(m);
        }
        assert_eq!(misses, vec![0; 20], "nothing counted while the outputs had not rendered, then nothing missed");
        assert_eq!(buf.len(), 480 * 3, "the lane is there all along, zeros at first");
        let last = buf[479 * 3 + 2];
        assert!(last > 0.0 && last < (15 * 480) as f32, "the lane reads the outputs: {last}");
        // A block that misses whole (the outputs ran past the ring with no xrun counted) re-anchors at the next.
        let far = 15 * 480 + 3 * 48_000;
        ring.write_block(far, &(far..far + 480).map(|i| i as f32).collect::<Vec<_>>());
        let first = anchor.lane_first(20 * 480, 480, Seen::default(), &ring);
        let m = fill_block(&mut buf, &data, 2, Some(&ring), first);
        assert_eq!(m, 480, "the whole block missed");
        anchor.missed(m, 480);
        ring.write_block(far + 480, &(far + 480..far + 960).map(|i| i as f32).collect::<Vec<_>>());
        let first = anchor.lane_first(21 * 480, 480, Seen::default(), &ring);
        assert_eq!(fill_block(&mut buf, &data, 2, Some(&ring), first), 0, "re-anchored, read whole");
        assert_eq!(buf[2], far as f32);
    }

    /// Output blocks of 480 from `from` up to `to`, output frame f carrying f.
    fn play_to(ring: &RefRing, from: u64, to: u64) {
        let mut f = from;
        while f < to {
            ring.write_block(f, &(f..f + 480).map(|i| i as f32).collect::<Vec<_>>());
            f += 480;
        }
    }

    /// The outputs 20 blocks in (written 9600) and the anchor taken at the inputs' first block: offset 9600 - 480 - 480.
    fn anchored() -> (RefRing, LaneAnchor) {
        let ring = RefRing::new(48_000);
        play_to(&ring, 0, 9600);
        let mut anchor = LaneAnchor::default();
        assert_eq!(anchor.lane_first(0, 480, Seen::default(), &ring), Some(8640));
        (ring, anchor)
    }

    // Windows, Align 1.2.53 over VB-Cable, 24 Nov 2026: the delay Align found moved by 2 to 10 ms between Finds. Each
    // xrun took the offset again from `written` at whatever point the output callback was in its block.
    #[test]
    fn an_xrun_on_either_side_that_loses_no_frames_keeps_the_offset() {
        let (ring, mut anchor) = anchored();
        // The output callback ran twice before this input callback (jitter of a block), then the inputs report an xrun
        // that lost nothing: the lane still reads whole at 8640, so it stays there (from scratch it would be 9120).
        play_to(&ring, 9600, 10_560);
        let input = Seen { in_xruns: 1, ..Seen::default() };
        assert_eq!(anchor.lane_first(480, 480, input, &ring), Some(8640 + 480));
        // Then the outputs report one, with nothing counted lost.
        play_to(&ring, 10_560, 11_040);
        let output = Seen { out_xruns: 1, ..input };
        assert_eq!(anchor.lane_first(960, 480, output, &ring), Some(8640 + 960));
        assert_eq!((anchor.offset, anchor.anchors), (Some(8640), 1), "never taken again");
        // A capture time on time is no loss, and one within jitter (0.5 ms at 48 kHz) is none either.
        let mut clock = LossClock::default();
        assert_eq!(clock.step(1_000_000_000, 480, 48_000, 0), 0);
        assert_eq!(clock.step(1_010_000_000, 480, 48_000, 1), 0, "an xrun on time: nothing lost");
        assert_eq!(clock.step(1_020_500_000, 480, 48_000, 2), 0, "half a millisecond late is jitter");
    }

    #[test]
    fn a_counted_loss_corrects_the_offset_by_exactly_that_count() {
        // A capture 10 ms past where the last callback said it would be, at an xrun: 480 frames lost.
        assert_eq!(frames_lost(1_000_000_000, 1_010_000_000, 48_000, 480), 480);
        assert_eq!(frames_lost(1_000_000_000, 1_002_000_000, 48_000, 480), 96, "a 2 ms gap is 96 frames");
        assert_eq!(frames_lost(1_000_000_000, 990_000_000, 48_000, 480), 0, "early is no loss");
        let mut clock = LossClock::default();
        assert_eq!(clock.step(0, 480, 48_000, 0), 0);
        assert_eq!(clock.step(30_000_000, 480, 48_000, 0), 0, "a gap with no xrun reported is not counted");
        assert_eq!(clock.step(50_000_000, 480, 48_000, 1), 480, "due at 40 ms, here at 50 ms, with an xrun");
        let (ring, mut anchor) = anchored();
        // The inputs lose 480 frames: their counter is a block behind the outputs' from here, so the lane moves on by
        // exactly 480, not to wherever `written` is now (the outputs ran three blocks: from scratch it would be 9600).
        play_to(&ring, 9600, 11_040);
        let input = Seen { in_xruns: 1, in_lost: 480, ..Seen::default() };
        assert_eq!(anchor.lane_first(480, 480, input, &ring), Some(8640 + 480 + 480));
        // The outputs lose 480 (counted at their next callback, added to the ring before its block): back by 480.
        ring.add_lost(480);
        play_to(&ring, 11_040, 11_520);
        let output = Seen { out_xruns: 1, ..input };
        assert_eq!(anchor.lane_first(960, 480, output, &ring), Some(8640 + 480 - 480 + 960));
        assert_eq!(anchor.anchors, 1, "corrected, never taken from scratch");
        let mut buf = Vec::new();
        assert_eq!(fill_block(&mut buf, &[0i16; 480 * 2], 2, Some(&ring), Some(9600)), 0, "and the lane reads whole there");
    }

    #[test]
    fn a_whole_block_miss_still_re_anchors_and_an_unreadable_offset_is_taken_again() {
        let (ring, mut anchor) = anchored();
        let data = vec![0i16; 480 * 2];
        let mut buf = Vec::new();
        // The outputs ran on past the 2 s ring with no xrun: every lane frame of the next block was written over.
        let far = 9600 + 3 * 48_000;
        play_to(&ring, far, far + 960);
        let first = anchor.lane_first(480, 480, Seen::default(), &ring);
        let m = fill_block(&mut buf, &data, 2, Some(&ring), first);
        assert_eq!(m, 480, "missed whole");
        anchor.missed(m, 480);
        let first = anchor.lane_first(960, 480, Seen::default(), &ring);
        assert_eq!(first, Some(lane_frame(960, lane_offset(far + 960, 480, 1440))), "taken again from scratch");
        assert_eq!(anchor.anchors, 2);
        assert_eq!(fill_block(&mut buf, &data, 2, Some(&ring), first), 0);
        // An xrun after which the lane cannot be read at the offset (the outputs stalled, nothing counted): from scratch.
        let input = Seen { in_xruns: 1, ..Seen::default() };
        let first = anchor.lane_first(1920, 480, input, &ring);
        assert_eq!(first, Some(lane_frame(1920, lane_offset(far + 960, 480, 2400))));
        assert_eq!(anchor.anchors, 3);
    }

    #[test]
    fn status_carries_the_anchor_count_and_the_offset() {
        let c = PlayCounters::default();
        assert_eq!(c.lane_offset(), None, "null before the first anchor");
        c.set_lane_offset(Some(-480));
        assert_eq!(c.lane_offset(), Some(-480));
        c.set_lane_offset(None);
        assert_eq!(c.lane_offset(), None);
    }

    // Code review R4, 24 Nov 2026: a refused upload left the slot's old loop, and the next play routed to it.
    #[test]
    fn a_play_naming_a_slot_whose_last_upload_was_refused_is_silent_there() {
        let c = Arc::new(PlayCounters::default());
        let mut e = Engine::new(2, c.clone());
        let _ = e.apply(Cmd::Level { gain: 1.0, ramp: 0 });
        let mut refused = RefusedSlots::default();
        let plan = |slot: u32| play::Plan {
            routes: vec![play::Route { out: 0, slot, gain: 1.0, start: 0 }, play::Route { out: 1, slot: 1, gain: 1.0, start: 0 }].into_boxed_slice(),
            ramp: 0,
            reference: Some(play::Source { slot, gain: 1.0, start: 0 }),
        };
        let render = |e: &mut Engine, ring: &RefRing| {
            let mut out = vec![9.0f32; 2 * 4];
            e.render(&mut out, Some(ring));
            out
        };
        let ring = RefRing::new(48_000);
        let _ = e.apply(Cmd::Loop { slot: 0, data: vec![0.5; 8].into() });
        let _ = e.apply(Cmd::Loop { slot: 1, data: vec![0.25; 8].into() });
        refused.note(0, true);
        refused.note(1, true);
        let _ = e.apply(Cmd::Play(refused.mask(plan(0), &c)));
        assert_eq!(render(&mut e, &ring), vec![0.5, 0.25, 0.5, 0.25, 0.5, 0.25, 0.5, 0.25]);
        // The page's next upload to slot 0 is refused (queue full, or a bad head); the old loop is still there.
        refused.note(0, false);
        let _ = e.apply(Cmd::Play(refused.mask(plan(0), &c)));
        let out = render(&mut e, &ring);
        assert_eq!(out, vec![0.0, 0.25, 0.0, 0.25, 0.0, 0.25, 0.0, 0.25], "output 0 silent, not the old loop; output 1 plays");
        let mut lane = vec![-1.0; 4];
        ring.read(4, 4, |i, v| lane[i] = v);
        assert_eq!(lane, vec![0.0; 4], "the reference naming it is silent too");
        // A later upload to it that is taken plays again.
        refused.note(0, true);
        let _ = e.apply(Cmd::Play(refused.mask(plan(0), &c)));
        assert_eq!(render(&mut e, &ring)[0], 0.5);
        // The slot read from an upload's head, where there is one.
        let mut head = b"ALNL".to_vec();
        head.extend_from_slice(&5u32.to_le_bytes());
        assert_eq!(loop_slot(&head), Some(5));
        assert_eq!(loop_slot(b"ALNL"), None);
        head[4] = 64;
        assert_eq!(loop_slot(&head), None, "slot 64 does not exist");
    }

    #[test]
    fn every_listed_layer_is_one_this_build_has() {
        for id in LISTED_HOSTS {
            assert!(cpal::ALL_HOSTS.contains(id), "{id:?}");
        }
    }
}
