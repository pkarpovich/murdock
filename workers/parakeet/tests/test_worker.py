import json
import subprocess
import sys
from pathlib import Path

import worker

FAKES = {
    "parakeet_mlx": """
from types import SimpleNamespace


def piece(text, start):
    return SimpleNamespace(text=text, start=start, end=start + 0.1)


def sentence(*texts):
    return SimpleNamespace(tokens=[piece(text, index) for index, text in enumerate(texts)])


class Model:
    def transcribe(self, path):
        print("a print of the model", path)
        if path == "bad":
            raise RuntimeError("no such audio")
        return SimpleNamespace(sentences=[sentence(" Hel", "lo", "", " you", "."), sentence("And")])


def from_pretrained(name):
    return Model()
""",
}


def converse(tmp_path: Path, requests: list[dict[str, str]]) -> tuple[list[dict[str, object]], str]:
    for name, text in FAKES.items():
        (tmp_path / f"{name}.py").write_text(text)
    process = subprocess.Popen(
        [sys.executable, str(Path(worker.__file__)), "--model", "any"],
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
    assert process.wait(timeout=10) == 0
    assert process.stdout.read() == ""
    return answers, process.stderr.read()


def test_an_end_of_input_stops_a_request_in_work(tmp_path: Path) -> None:
    hangs = {"parakeet_mlx": "import time\nprint('loading')\ntime.sleep(60)\n"}
    for name, text in (FAKES | hangs).items():
        (tmp_path / f"{name}.py").write_text(text)
    done = subprocess.run(
        [sys.executable, str(Path(worker.__file__)), "--model", "any"],
        env={"PYTHONPATH": str(tmp_path)},
        input="",
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert (done.returncode, done.stdout) == (0, "")


def test_pieces_become_words_and_errors_follow_the_protocol(tmp_path: Path) -> None:
    requests = [
        {"type": "recognize", "id": "1", "audio": "good"},
        {"type": "recognize", "id": "2", "audio": "bad"},
    ]
    answers, log = converse(tmp_path, requests)
    assert answers == [
        {"type": "ready", "protocol": 1},
        {
            "type": "words",
            "id": "1",
            "words": [
                {"text": "Hello", "start": 0, "end": 1.1},
                {"text": "you.", "start": 3, "end": 4.1},
                {"text": "And", "start": 0, "end": 0.1},
            ],
        },
        {"type": "error", "id": "2", "kind": "failed", "message": "RuntimeError: no such audio"},
    ]
    assert "a print of the model good" in log
