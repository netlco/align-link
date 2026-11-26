# Align Link

A small program that runs on the engineer's computer and hands every input of an audio interface to the Align page,
since a browser gives a page only 2 inputs of an interface. Mac, Windows and
Linux: cpal 0.18.2 reads Core Audio; ASIO and WASAPI; JACK and ALSA. Every channel the
device reports goes through, with no top in the helper. On ALSA and JACK the helper asks
for a callback of about 10 ms inside the device's range (the jack plugin's own was 32,768 frames, 0.68 s at 512 inputs);
Core Audio, WASAPI (10 ms already; a fixed size lost frames, 24 Nov 2026) and ASIO keep their own. Any callback over
2048 frames leaves as several protocol blocks. The buffer pool holds 0.5 s of the chosen callback size within a 32 MB
budget (512 inputs at 48 kHz: 32 buffers of 512 frames, 0.34 s), or 0.1 s buffers within it where the size is the
device's own (512 inputs: 4 rather than 629 MB).

- Listens on `ws://127.0.0.1:47800` only, and answers only Align's own origin (`https://align.netlco.com`, or the dev
  server on port 5400); any other website gets 403. Chrome 142+ also asks the user once before a public page reaches
  127.0.0.1 (Local Network Access).
- Protocol v2 is in the header of `src/main.rs`; the page side is in Align itself, which is not part of this repository. A page that sends no
  v2 field gets v1 exactly: inputs only.

## Outputs (v0.3.0, protocol v2)

Align plays its test signals on every output of an interface (up to 512), not
Chrome's 32 at most. cpal 0.18.2 opens an output stream at any count; WASAPI shared mode takes only its mix format's.

- hello lists `output_devices` (widest output layout at its own rate; ALSA's own range past cpal's 64, as for inputs).
- An open with `"play":true` also opens that device's outputs (same id, else same name in the same layer), or
  `"out_device"`'s; always at the inputs' rate, else the inputs open alone and an error follows the `opened`.
- The page uploads mono loops into 64 slots (binary `ALNL`), routes outputs to slots with a gain and a start frame
  (`play`), ramps every change over `ramp_ms` with no click, and sets a master `level` (0 at open). The engine is
  `src/play.rs`: the output callback never allocates, locks or frees (rtrb queues both ways).
- Every route and the reference play on one timeline: a source sits at (its start + frames since the timeline began)
  mod its loop, so a route added or crossfaded mid-plan lines up with the reference. A play that finds every output
  and the reference silent begins the timeline again.
- While outputs play, every input block carries one more channel, the reference lane: the play's own reference source
  as played, by output frame, read at the input's frames. Two streams (cpal 0.18.2 has no duplex stream), so the lane
  is anchored to the inputs at their first callback, one output block behind the last frame written. The offset that
  remains is the output latency plus the input latency plus one output block, about a buffer each; on one Core Audio
  device, one ASIO driver or one ALSA card it stays constant while the streams run. Since 0.3.1 an xrun keeps it:
  frames counted lost on either side (the gap in that stream's own capture or playback times at its next callback
  after the xrun) move it by exactly that many, and it is taken again from scratch, by up to a block, only at each
  open, after an input block whose lane missed whole, and after an xrun where the lane can no longer be read whole at
  it (Windows, 24 Nov 2026: re-taken at every xrun, it moved the delay Align found by 2 to 10 ms). cpal 0.18.2's
  WASAPI outputs report no xrun, so a lost output block there is not counted. Two clocks (two devices) are not
  corrected: the drift shows as a delay that slides until the lane cannot be read and the anchor is taken again.
  Inputs that start before the outputs carry a lane of zeros, not counted in `ref_misses`, until the outputs render.
- An upload that is refused (a bad head, or a full queue) marks its slot: until an upload to that slot is taken, a
  `play` routes nothing to it, so those outputs and a reference naming it are silent (counted in `bad_routes`), never
  the slot's older loop.
- The socket never waits for the outputs: a `level` that finds the command queue full waits as the one pending level,
  with the newest replacing it, and goes when there is room. Any other command is refused with an `error` ("the
  outputs are not taking commands (stalled or unplugged?)"). An output stream error that is not an xrun sends one
  `error` ("the outputs stopped: <reason>").
- status adds `out_callbacks`, `out_xruns`, `ref_misses`, `bad_loops`, `bad_routes`; since 0.3.1 (still protocol 2)
  also `anchors`, the times the lane's offset was taken from scratch (1 in a clean run), and `lane_offset`, that offset
  in frames (output frame = input frame + it), null while not anchored.

## On a Mac: Align Link.app starts itself (v0.2)

Customers should not have to start it from Terminal. `mac/bundle.sh` wraps
the universal binary as `Align Link.app` (no Dock icon, Align's logo as its Finder icon from `mac/AppIcon.png`, the
`align-helper://` link, the microphone reason, signed ad hoc) and zips it as `Align-Link-mac.zip`, which Align offers as Get Align Link for Mac in I-O Config.

- **Opened as the app** (double-click, or Align's Start button through `align-helper://start`), it does not serve. It
  writes `~/Library/LaunchAgents/com.netlco.align-helper.plist` and hands itself to launchd, which starts it now and at
  every login, hidden, and restarts it after a crash (`src/mac.rs`). It shows no dialog of its own: macOS's own
  Background Activity notice says it, and names Align Link because the agent carries
  `AssociatedBundleIdentifiers` = `com.netlco.align-helper` (v0.2.1).
- **launchd's copy** runs with `--from-launchd --build <version>-<binary time>`; a newer app rewrites the agent and
  takes over. It waits for port 47800 if another copy holds it. Its log: `~/Library/Logs/Align Link.log`.
- **Opened from Downloads, or moved by anything but a Finder drag** (macOS runs it from a translocated copy): it moves
  itself (v0.2.1, the LetsMove pattern). It finds the real path (SecTranslocateCreateOriginalPathForURL, looked up
  at run time), copies the app with `ditto --noqtn` to `/Applications/Align Link.app` (`~/Applications` when
  `/Applications` is not writable), replaces any copy already there, clears quarantine, opens the copy with
  `--relaunched`, and removes the Downloads copy. If the copy is already in an Applications folder, it only clears
  quarantine there. If any step fails, it asks the user to move it to Applications by hand, as before.
- **Off:** System Settings, General, Login Items, or
  `"/Applications/Align Link.app/Contents/MacOS/align-helper" --uninstall`.
- **`--foreground`** serves in front even inside the app. The bare binary always serves in front, as in v0.1.
- **First open:** unsigned, so macOS asks once: Done, then System Settings, Privacy & Security, Open Anyway (macOS 15+).
- **Signed and notarized** once NETLCO's Apple Developer ID exists: set these in the
  repo's Actions settings and the next `align-helper` run signs with the hardened runtime
  (`mac/Align-Link.entitlements`, audio input only), notarizes, staples and zips, with no Open Anyway step. Secrets:
  `ALIGN_DEVELOPER_ID_P12` (the Developer ID Application certificate and key, exported as .p12, base64),
  `ALIGN_DEVELOPER_ID_P12_PASSWORD`, `ALIGN_NOTARY_KEY_P8` (an App Store Connect API key, base64). Variables:
  `ALIGN_DEVELOPER_ID_IDENTITY` (the certificate's SHA-1 hash), `ALIGN_NOTARY_KEY_ID`, `ALIGN_NOTARY_ISSUER`.

## On Windows: Align Link.exe installs itself (unsigned)

`windows/build.sh <out dir>` builds WASAPI only, with no ASIO SDK code in the exe, since the SDK's licence is not
settled (below); `ALIGN_LINK_ASIO=1` adds `--features asio` (ASIO, then WASAPI, both listed), for testing here only.
It zips `Align Link.exe` with `windows/HOW-TO-INSTALL.txt` as `Align-Link-windows.zip`, which Align offers as Get
Align Link for Windows in I-O Config. A Windows GUI exe: no console window.

- **Double-click** (no arguments): ends an older copy running from the install folder (by its exe path), copies
  itself to `%LOCALAPPDATA%\Programs\Align Link\Align Link.exe`, clears the download mark, writes
  `"<that path>" --from-login` to `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (per user, no admin), starts
  that copy and exits (`src/windows.rs`). A failed copy serves from where it is until sign-out and leaves Run as it
  was. **Off:** Settings, Apps, Startup, or `--uninstall`.
- **Any other argument** (`--port`, `--allow-origin`) serves in front.
- **Unsigned:** SmartScreen shows "Windows protected your PC", More info, Run anyway. Smart App Control, where it is
  on, blocks unsigned code with no Run anyway (learn.microsoft.com/en-us/windows/apps/develop/smart-app-control/overview).
- **Build needs** (free, per user): Rust's `x86_64-pc-windows-gnu` and WinLibs GCC with LLVM
  (`winget install --id BrechtSanders.WinLibs.POSIX.MSVCRT.LLVM --exact --scope user`). libstdc++ is linked into the exe
  (`CXXSTDLIB_STATIC`); the script also drops two bindgen offset checks on the SDK's `AsioDrivers` class that a Rust
  struct cannot match on this target (no Rust code reads those fields).
- **ASIO licence:** asio-sys downloads Steinberg's ASIO SDK 2.3.4, dual licensed since 15 Oct 2025: GPLv3, or
  Steinberg's proprietary licence, free ("non-royalty bearing", §4) but in force only once Steinberg signs it (§9.1),
  and it asks for the ASIO notice in an About box or the docs (§3). An exe built with the SDK may be shipped only under
  one of the two; without it, build with no `asio` feature (WASAPI only, the Windows mixer's channels). Source: the SDK's
  `LICENSE.txt` (also github.com/audiosdk/asio). **Settled 26 Nov 2026: both.** Align Link is published under
  GPL-3.0-only (`LICENSE`), so its ASIO build ships under the SDK's GPLv3 licence now; Steinberg's own licence is
  being signed too, for any later closed build.

## On Linux: one binary, `--install` for the login start

Built in Docker `rust:1-slim-bullseye` (glibc 2.31, so it runs on any newer distribution) with `--features jack`; it
needs `libasound.so.2`, and loads libjack at run time only where JACK or PipeWire's JACK is present.
`align-link --install` ends an older copy running from `~/.local/bin/align-link` (by its exe path), copies itself
there, writes `~/.config/autostart/align-link.desktop` (freedesktop Autostart) and starts that copy; `--uninstall`
removes the autostart file (`src/linux.rs`). Shipped as `Align-Link-linux.tar.gz` (`align-link`, mode 755, and
`linux/HOW-TO-INSTALL.txt`), which Align offers as Get Align Link for Linux.
cpal lists an ALSA device's channels only up to 64 and drops a card fixed wider; the helper reads ALSA's own range and
opens such a card whole (`linux::wide_channels`, `ALSA_RANGE_TOP` = 1024 for ranged plugins). JACK is still listed
through cpal, up to 64 channels.

## Build and run

Cargo's output goes outside the repo, since a `target/` here makes every Next dev server in the tree wait (NGC 24 Nov
2026 7:53 AM):

```sh
CARGO_TARGET_DIR=C:/GitHub/.cargo-target/align-helper cargo build --release --manifest-path Cargo.toml
<target dir>/release/align-helper [--port 47800] [--allow-origin <origin>]
# on a Mac, inside the .app: --foreground serves in front, --uninstall stops it and removes the login start
```

On this Windows PC cargo uses the GNU target, so put WinLibs' `mingw64/bin` first on `PATH`. The Mac workflow
(`.github/workflows/align-mac-device.yml`) builds on GitHub's runner and still names `target/release`, which is right
there.

## Check

`check/check.mjs` with `check/tone-play.py`, run on GitHub's Mac by the `align-helper` mode of
`.github/workflows/align-mac-device.yml` (hand-started only):

```sh
gh workflow run align-mac-device.yml -f mode=align-helper -f chrome_versions=158.0.8127.36
```

It plays a distinct tone on each of the 48 outputs of the WING copy, runs the helper, and in each Chrome connects from a
127.0.0.1 page, from `https://align.netlco.com` and from `https://example.com`. PASS: 48 of 48 channels carry their own
tone with no lost block from the first two, and the third is refused.
