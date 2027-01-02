# /// script
# requires-python = ">=3.12"
# dependencies = ["numpy>=2"]
# ///
"""Send recordings to the installed daemon over the queue and compare the text with another one.

uv run scripts/acceptance.py CASES.json --server nats://127.0.0.1:4222

CASES.json is a list. murdock writes a .txt beside the source, so give it copies:
[{"name": "podcast", "request": {"source": {"path": "/tmp/podcast.mp3"}, "languages": ["ru"],
  "recognition_model": "default", "speaker_model": "default"}, "expected": "/tmp/old/podcast.txt",
  "speakers": {"Me": "Speaker 1", "Others": "Speaker 2"}}]

"speakers" connects the names of the speakers in the two texts. The words of each speaker are then
compared apart, because two people who speak at once can be in another order.
"""

import argparse
import base64
import json
import re
import subprocess
import time
import uuid
from collections import defaultdict
from pathlib import Path

import numpy as np

LINE = re.compile(r"\[[\d:]+ - [\d:]+\] (?:([^:]{1,20}): )?(.*)")


def _words(text: str, names: dict[str, str]) -> dict[str, list[str]]:
    words = defaultdict(list)
    for line in text.splitlines():
        found = LINE.fullmatch(line)
        if found is None:
            raise ValueError(f"not a line of a transcript: {line[:80]}")
        speaker = names.get(found[1], found[1]) if names else ""
        words[speaker] += re.findall(r"\w+", found[2].lower())
    return words


def _changes(first: list[str], second: list[str]) -> int:
    """The number of words to insert, delete or replace."""
    numbers: dict[str, int] = {}
    a, b = (
        np.array([numbers.setdefault(w, len(numbers)) for w in side]) for side in (first, second)
    )
    steps = np.arange(len(b) + 1)
    row = steps.copy()
    for index, word in enumerate(a):
        below = row + 1
        below[1:] = np.minimum(below[1:], row[:-1] + (b != word))
        below[0] = index + 1
        row = np.minimum.accumulate(below - steps) + steps
    return int(row[-1])


def _difference(expected: str, actual: str, names: dict[str, str]) -> tuple[int, int, float]:
    first, second = _words(expected, names), _words(actual, names)
    changes = sum(_changes(first[name], second[name]) for name in {*first, *second})
    count = sum(len(words) for words in first.values())
    return count, sum(len(words) for words in second.values()), changes / max(count, 1)


def _nats(server: str, *arguments: str) -> str:
    done = subprocess.run(
        ["nats", "-s", server, *arguments], check=True, capture_output=True, text=True
    )
    return done.stdout


def _event(options: argparse.Namespace, job: str) -> dict[str, object] | None:
    """The last event, when it is about the job."""
    command = ["stream", "get", options.stream, "--last-for", options.events, "--json"]
    try:
        message = json.loads(_nats(options.server, *command))
    except subprocess.CalledProcessError:
        return None
    event = json.loads(base64.b64decode(message["data"]))
    return event if event["id"] == job else None


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("cases", type=Path)
    parser.add_argument("--server", required=True)
    parser.add_argument("--stream", default="murdock")
    parser.add_argument("--jobs", default="murdock.jobs")
    parser.add_argument("--events", default="murdock.events")
    parser.add_argument("--only", nargs="*")
    options = parser.parse_args()

    _nats(options.server, "stream", "info", options.stream)
    for case in json.loads(options.cases.read_text()):
        if options.only and case["name"] not in options.only:
            continue
        job = f"acceptance-{case['name']}-{uuid.uuid4().hex[:8]}"
        request = json.dumps({"id": job, **case["request"]})
        started = time.monotonic()
        _nats(options.server, "pub", "--jetstream", options.jobs, request)
        while (event := _event(options, job)) is None:
            time.sleep(1)
        seconds = time.monotonic() - started
        print(
            f"{case['name']}: {event['state']} in {seconds:.0f} s, error {event['error']}",
            flush=True,
        )
        if event["state"] == "done" and "expected" in case:
            written = Path(case["request"]["source"]["path"]).with_suffix(".txt").read_text()
            expected = Path(case["expected"]).read_text()
            before, after, share = _difference(expected, written, case.get("speakers", {}))
            print(f"  {before} words before, {after} now, {share:.2%} differ", flush=True)


main()
