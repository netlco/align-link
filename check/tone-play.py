"""Plays a distinct tone on every output channel of one device, output only, for the Align Helper check
(check.mjs here): channel k (0-based) at 300 + 40*k Hz, as helper-proto.py does, so each input of a
loopback device (the WING copy, BlackHole) carries a tone the page can name.

Output only on purpose: the Rust helper opens the same device's inputs in its own process, and this proves
whether Core Audio lets two processes share one device (the prototype's -50 came from two streams in one).

  python3 tone-play.py --device WING --channels 48 --seconds 120
"""
import argparse
import sys
import time

import numpy as np
import sounddevice as sd

p = argparse.ArgumentParser()
p.add_argument('--device', required=True)
p.add_argument('--channels', type=int, required=True)
p.add_argument('--seconds', type=float, default=120)
p.add_argument('--rate', type=int, default=48000)
a = p.parse_args()

idx = next((i for i, d in enumerate(sd.query_devices())
            if a.device.lower() in d['name'].lower() and d['max_output_channels'] >= a.channels), None)
if idx is None:
    print(f'tone-play: no output device {a.device!r} with {a.channels} channels', flush=True)
    sys.exit(2)
freqs = 300 + 40 * np.arange(a.channels)
phase = np.zeros(a.channels)
step = 2 * np.pi * freqs / a.rate


def cb(outdata, frames, _time, status):
    global phase
    t = np.arange(frames)[:, None]
    outdata[:] = (0.1 * np.sin(phase + step * t)).astype(np.float32)
    phase = (phase + step * frames) % (2 * np.pi)


with sd.OutputStream(device=idx, channels=a.channels, samplerate=a.rate, dtype='float32', callback=cb):
    print(f'tone-play: playing {a.channels} tones on {sd.query_devices(idx)["name"]}', flush=True)
    time.sleep(a.seconds)
