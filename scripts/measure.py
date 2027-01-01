# /// script
# requires-python = ">=3.12"
# ///
"""Measure the workers of this checkout on one recording.

Each worker needs its environment first: uv sync --frozen --directory workers/NAME

uv run scripts/measure.py RECORDING [--minutes 20] [--model gigaam-v3] [--seconds 22 11]
"""

import argparse
import difflib
import json
import re
import subprocess
import tempfile
import threading
import time
import tomllib
import wave
from array import array
from dataclasses import dataclass
from pathlib import Path
from typing import Self

WORKERS = Path(__file__).parent.parent / "workers"
RATE = 16_000
FRAME = RATE // 50
# One diarization is too short to show its effect on the recognition beside it.
REPEATS = 10


@dataclass(frozen=True, slots=True, kw_only=True)
class Recognition:
    seconds: float
    audio_seconds: float
    slowest: float
    text: str

    @property
    def speed(self) -> float:
        return self.audio_seconds / self.seconds


class Worker:
    def __init__(self, name: str) -> None:
        paths = [
            path
            for path in WORKERS.glob("*/models/*.toml")
            if tomllib.loads(path.read_text())["name"] == name
        ]
        command: list[str] = tomllib.loads(paths[0].read_text())["command"]
        started = time.monotonic()
        self._process = subprocess.Popen(
            [str(paths[0].parent.parent / command[0]), *command[1:]],
            cwd=paths[0].parent.parent,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        self._read()
        self.load_seconds = time.monotonic() - started

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *_: object) -> None:
        assert self._process.stdin is not None
        self._process.stdin.close()
        self._process.wait(timeout=10)

    def _read(self) -> dict[str, list[dict[str, str]]]:
        assert self._process.stdout is not None
        answer = json.loads(self._process.stdout.readline())
        if answer["type"] == "error":
            raise RuntimeError(answer["message"])
        return answer

    def ask(self, kind: str, audio: Path) -> dict[str, list[dict[str, str]]]:
        assert self._process.stdin is not None
        request = {"type": kind, "id": audio.stem, "audio": str(audio)}
        self._process.stdin.write(json.dumps(request) + "\n")
        self._process.stdin.flush()
        return self._read()

    def memory_mb(self) -> float:
        command = ["/usr/bin/footprint", "-p", str(self._process.pid), "-f", "bytes"]
        report = subprocess.run(command, capture_output=True, text=True, check=True).stdout
        found = re.search(r"Footprint: (\d+) B", report)
        if found is None:
            raise RuntimeError("footprint gave no number")
        return int(found[1]) / 1e6


def _quietest(samples: array, *, first: int, last: int) -> int:
    def loudness(start: int) -> int:
        return sum(abs(sample) for sample in samples[start : start + FRAME])

    return min(range(first, last, FRAME), key=loudness)


def _cut(track: Path, seconds: int, directory: Path) -> list[Path]:
    with wave.open(str(track), "rb") as audio:
        samples = array("h", audio.readframes(audio.getnframes()))
    directory.mkdir()
    pieces: list[Path] = []
    start = 0
    while start < len(samples):
        end = start + seconds * RATE
        if end < len(samples):
            end = _quietest(samples, first=start + seconds * RATE * 2 // 3, last=end)
        path = directory / f"{len(pieces):04d}.wav"
        with wave.open(str(path), "wb") as piece:
            piece.setnchannels(1)
            piece.setsampwidth(2)
            piece.setframerate(RATE)
            piece.writeframes(samples[start:end].tobytes())
        pieces.append(path)
        start = end
    return pieces


def _recognize(
    worker: Worker, pieces: list[Path], until: threading.Event | None = None
) -> Recognition:
    words: list[str] = []
    times: list[float] = []
    audio_seconds = 0.0
    for piece in pieces:
        started = time.monotonic()
        words += [word["text"] for word in worker.ask("recognize", piece)["words"]]
        times.append(time.monotonic() - started)
        audio_seconds += (piece.stat().st_size - 44) / 2 / RATE
        if until is not None and until.is_set():
            break
    return Recognition(
        seconds=sum(times),
        audio_seconds=audio_seconds,
        slowest=max(times),
        text=" ".join(words),
    )


def _word_difference(first: str, second: str) -> float:
    a, b = (re.findall(r"\w+", text.lower()) for text in (first, second))
    same = sum(
        block.size for block in difflib.SequenceMatcher(None, a, b, False).get_matching_blocks()
    )
    return 1 - 2 * same / max(1, len(a) + len(b))


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("recording", type=Path)
    parser.add_argument("--minutes", type=int, default=20)
    parser.add_argument("--speech-minutes", type=int, default=2)
    parser.add_argument("--start-minute", type=int, default=5)
    parser.add_argument("--model", default="gigaam-v3")
    parser.add_argument("--seconds", type=int, nargs=2, default=[22, 11])
    options = parser.parse_args()

    with tempfile.TemporaryDirectory() as name:
        directory = Path(name)
        track = directory / "track.wav"
        speech = directory / "speech.wav"
        for path, minutes in ((track, options.minutes), (speech, options.speech_minutes)):
            cut = ["-ss", str(options.start_minute * 60), "-t", str(minutes * 60)]
            source = ["ffmpeg", "-v", "error", *cut, "-i", str(options.recording)]
            subprocess.run([*source, "-vn", "-ac", "1", "-ar", str(RATE), str(path)], check=True)
        long_pieces = _cut(speech, options.seconds[0], directory / "long")
        short_pieces = _cut(speech, options.seconds[1], directory / "short")

        with Worker(options.model) as recognizer, Worker("senko") as diarizer:
            print(f"ready: {options.model} {recognizer.load_seconds:.1f} s, ", end="")
            print(f"senko {diarizer.load_seconds:.1f} s")
            _recognize(recognizer, long_pieces[:1])

            alone = _recognize(recognizer, long_pieces)
            print(f"recognition alone: {alone.speed:.1f}x, slowest {alone.slowest:.2f} s")
            # The GPU is slower on the first piece of each length, so compare repeats with repeats.
            repeated = _recognize(recognizer, long_pieces)
            print(f"recognition alone, repeated: {repeated.speed:.1f}x")
            short = _recognize(recognizer, short_pieces)
            difference = _word_difference(alone.text, short.text)
            print(f"segments of {options.seconds[1]} s: {short.speed:.1f}x, ", end="")
            print(f"{difference:.1%} of words differ")

            started = time.monotonic()
            turns = diarizer.ask("diarize", track)["turns"]
            diarization = time.monotonic() - started
            voices = len({turn["speaker"] for turn in turns})
            print(f"diarization alone: {diarization:.1f} s for {options.minutes} min, ", end="")
            print(f"{len(turns)} turns, {voices} voices")

            finished = threading.Event()
            together: list[float] = []

            def diarize() -> None:
                for _ in range(REPEATS):
                    started = time.monotonic()
                    diarizer.ask("diarize", track)
                    together.append(time.monotonic() - started)
                finished.set()

            thread = threading.Thread(target=diarize)
            thread.start()
            beside = _recognize(recognizer, long_pieces * 20, finished)
            thread.join()
            print(f"together, repeated: recognition {beside.speed:.1f}x, ", end="")
            print(f"slowest {beside.slowest:.2f} s, diarization {sum(together) / REPEATS:.1f} s")
            print(f"memory: {options.model} {recognizer.memory_mb():.0f} MB, ", end="")
            print(f"senko {diarizer.memory_mb():.0f} MB")


if __name__ == "__main__":
    main()
