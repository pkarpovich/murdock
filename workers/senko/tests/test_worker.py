import json
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

import pytest

import worker

FAKES = {
    "senko": """
import subprocess


class Diarizer:
    def __init__(self, device, warmup, quiet):
        print("a print of the model")

    def diarize(self, path):
        if path == "bad":
            raise RuntimeError("no such audio")
        if path == "children":
            quiet = subprocess.DEVNULL
            child = subprocess.Popen(["/bin/sleep", "60"], stdout=quiet, stderr=quiet)
            raise RuntimeError(child.pid)
        if path == "silence":
            return None
        return {"merged_segments": [{"speaker": "SPEAKER_01", "start": 0, "end": 4.2}]}
""",
}


def converse(tmp_path: Path, requests: list[dict[str, str]]) -> tuple[list[dict[str, object]], str]:
    for name, text in FAKES.items():
        (tmp_path / f"{name}.py").write_text(text)
    process = subprocess.Popen(
        [sys.executable, str(Path(worker.__file__))],
        env={"PYTHONPATH": str(tmp_path)},
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    assert process.stdin is not None
    assert process.stdout is not None
    assert process.stderr is not None
    answers = [json.loads(process.stdout.readline())]
    for request in requests:
        process.stdin.write(json.dumps(request) + "\n")
        process.stdin.flush()
        answers.append(json.loads(process.stdout.readline()))
    process.stdin.close()
    assert process.wait(timeout=10) == -signal.SIGTERM
    assert process.stdout.read() == ""
    return answers, process.stderr.read()


def test_an_end_of_input_stops_a_request_in_work(tmp_path: Path) -> None:
    hangs = {"senko": "import time\nprint('loading')\ntime.sleep(60)\n"}
    for name, text in (FAKES | hangs).items():
        (tmp_path / f"{name}.py").write_text(text)
    done = subprocess.run(
        [sys.executable, str(Path(worker.__file__))],
        env={"PYTHONPATH": str(tmp_path)},
        input="",
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert (done.returncode, done.stdout) == (-signal.SIGTERM, "")


def test_turns_and_errors_follow_the_protocol(tmp_path: Path) -> None:
    requests = [
        {"type": "diarize", "id": "1", "audio": "good"},
        {"type": "diarize", "id": "2", "audio": "silence"},
        {"type": "diarize", "id": "3", "audio": "bad"},
    ]
    answers, log = converse(tmp_path, requests)
    turns = [{"speaker": "SPEAKER_01", "start": 0.0, "end": 4.2}]
    assert answers == [
        {"type": "ready", "protocol": 1},
        {"type": "turns", "id": "1", "turns": turns},
        {"type": "turns", "id": "2", "turns": []},
        {"type": "error", "id": "3", "kind": "failed", "message": "RuntimeError: no such audio"},
    ]
    assert "a print of the model" in log


def test_the_children_of_the_model_end_with_the_worker(tmp_path: Path) -> None:
    answers, _ = converse(tmp_path, [{"type": "diarize", "id": "1", "audio": "children"}])
    child = int(str(answers[1]["message"]).removeprefix("RuntimeError: "))
    with pytest.raises(ProcessLookupError):
        for _ in range(50):
            os.kill(child, 0)
            time.sleep(0.1)
