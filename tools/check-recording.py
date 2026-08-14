#!/usr/bin/env python3
"""Check a recording of the sink for the faults you would otherwise have to
listen for.

Written against a known input: the mock source's steady sine. That is what
makes the checks meaningful — against arbitrary music, silence is a rest and a
level change is a mix decision, but against a continuous tone at fixed
amplitude, every one of those is a defect.

What it reports, and why each matters:

* dropouts  - runs of digital silence. A stream that stops for 30 ms is the
              "playback is interrupted" symptom, and it is invisible in any
              log the daemon writes.
* clicks    - sample-to-sample jumps far larger than the waveform's own slope.
              This is what a volume change applied in one step sounds like: a
              step discontinuity, heard as a tick, not as a smooth fade.
* levels    - RMS per window, so a volume ramp can be seen for what it is.
              A change spread over several windows was smooth; one that
              completes inside a single window was abrupt.

Exit status is 1 if any dropout or click was found, so it can gate a test.

    tools/check-recording.py capture.wav [--window-ms 50] [--json]
"""

import argparse
import json
import math
import struct
import sys


def read_wav(path):
    """Return (interleaved samples as floats in [-1, 1], rate, channels).

    RIFF is parsed here rather than with the `wave` module because pw-record
    writes IEEE float (format 3), which `wave` refuses outright.
    """
    with open(path, "rb") as handle:
        data = handle.read()

    if data[:4] != b"RIFF" or data[8:12] != b"WAVE":
        raise SystemExit(f"{path}: not a RIFF/WAVE file")

    fmt = None
    payload = None
    offset = 12
    while offset + 8 <= len(data):
        chunk_id = data[offset : offset + 4]
        (size,) = struct.unpack("<I", data[offset + 4 : offset + 8])
        body = data[offset + 8 : offset + 8 + size]
        if chunk_id == b"fmt ":
            fmt = struct.unpack("<HHIIHH", body[:16])
        elif chunk_id == b"data":
            payload = body
        # Chunks are word-aligned; an odd size carries a pad byte.
        offset += 8 + size + (size & 1)

    if fmt is None or payload is None:
        raise SystemExit(f"{path}: missing fmt or data chunk")

    audio_format, channels, rate, _byte_rate, _align, bits = fmt
    width = bits // 8
    count = len(payload) // width

    if audio_format == 3 and width == 4:
        samples = struct.unpack(f"<{count}f", payload[: count * 4])
    elif audio_format == 1 and width == 2:
        ints = struct.unpack(f"<{count}h", payload[: count * 2])
        samples = [value / 32768.0 for value in ints]
    elif audio_format == 1 and width == 4:
        ints = struct.unpack(f"<{count}i", payload[: count * 4])
        samples = [value / 2147483648.0 for value in ints]
    else:
        raise SystemExit(f"{path}: unsupported format {audio_format}, {bits} bit")

    return samples, rate, channels


def mono(samples, channels):
    """Average the channels. The mock puts the same frame on each, so this
    loses nothing and halves the work."""
    if channels == 1:
        return list(samples)
    return [
        sum(samples[i : i + channels]) / channels
        for i in range(0, len(samples) - channels + 1, channels)
    ]


def find_dropouts(frames, rate, floor=1e-4, min_ms=5.0):
    """Runs where the signal is at or below `floor` for at least `min_ms`.

    A floor rather than exact zero: a resampler's output near a discontinuity
    is small but not identically zero, and calling that "not a dropout" would
    miss the very case worth catching.
    """
    min_len = max(1, int(rate * min_ms / 1000.0))
    runs = []
    start = None
    for index, value in enumerate(frames):
        if abs(value) <= floor:
            if start is None:
                start = index
        elif start is not None:
            if index - start >= min_len:
                runs.append((start, index))
            start = None
    if start is not None and len(frames) - start >= min_len:
        runs.append((start, len(frames)))
    return [
        {
            "at_s": round(begin / rate, 4),
            "duration_ms": round((end - begin) * 1000.0 / rate, 2),
        }
        for begin, end in runs
    ]


def find_clicks(frames, rate, tolerance=6.0):
    """Sample-to-sample jumps more than `tolerance` times the median slope.

    Comparing against the signal's own slope rather than a fixed threshold is
    what makes this work at any volume: a loud sine has a steep slope
    everywhere, and a fixed threshold would either miss quiet clicks or flag
    loud music as broken.
    """
    if len(frames) < 3:
        return []
    deltas = [abs(frames[i + 1] - frames[i]) for i in range(len(frames) - 1)]
    ordered = sorted(deltas)
    median = ordered[len(ordered) // 2]
    if median <= 0:
        return []
    limit = median * tolerance
    clicks = []
    for index, delta in enumerate(deltas):
        if delta > limit:
            clicks.append(
                {
                    "at_s": round(index / rate, 4),
                    "jump": round(delta, 5),
                    "times_median_slope": round(delta / median, 1),
                }
            )
    # Adjacent samples of one discontinuity are one click, not several.
    merged = []
    for click in clicks:
        if merged and click["at_s"] - merged[-1]["at_s"] < 0.002:
            continue
        merged.append(click)
    return merged


def levels(frames, rate, window_ms):
    size = max(1, int(rate * window_ms / 1000.0))
    out = []
    for start in range(0, len(frames) - size + 1, size):
        chunk = frames[start : start + size]
        rms = math.sqrt(sum(value * value for value in chunk) / len(chunk))
        out.append({"at_s": round(start / rate, 3), "rms": round(rms, 5)})
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("wav")
    parser.add_argument("--window-ms", type=float, default=50.0)
    # The capture stream is linked a moment before the source it is recording
    # produces anything, so every recording opens with silence and the step
    # into the waveform. Both are artefacts of recording, not of playback.
    parser.add_argument("--skip-ms", type=float, default=250.0)
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()

    samples, rate, channels = read_wav(args.wav)
    frames = mono(samples, channels)
    skip = int(rate * args.skip_ms / 1000.0)
    frames = frames[skip:]
    if not frames:
        raise SystemExit("the recording is empty")

    dropouts = find_dropouts(frames, rate)
    clicks = find_clicks(frames, rate)
    windows = levels(frames, rate, args.window_ms)

    report = {
        "seconds": round(len(frames) / rate, 3),
        "rate": rate,
        "channels": channels,
        "peak": round(max(abs(value) for value in frames), 5),
        "dropouts": dropouts,
        "clicks": clicks,
        "levels": windows,
    }

    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(
            f"{report['seconds']}s  {rate} Hz  {channels}ch  peak {report['peak']}"
        )
        print(f"dropouts: {len(dropouts)}")
        for item in dropouts[:10]:
            print(f"  {item['at_s']:>7.3f}s  {item['duration_ms']} ms of silence")
        print(f"clicks:   {len(clicks)}")
        for item in clicks[:10]:
            print(
                f"  {item['at_s']:>7.3f}s  jump {item['jump']} "
                f"({item['times_median_slope']}x the waveform's own slope)"
            )
        print("levels (rms per window):")
        line = "  " + " ".join(f"{w['rms']:.3f}" for w in windows)
        for start in range(0, len(line), 100):
            print(line[start : start + 100])

    return 1 if dropouts or clicks else 0


if __name__ == "__main__":
    sys.exit(main())
