import json
import subprocess
import sys
import wave
from pathlib import Path

import worker

FAKES = {
    "torch": """
import sys
from unittest.mock import MagicMock

sys.modules[__name__] = MagicMock()
""",
    "gigaam": """
from types import SimpleNamespace
from unittest.mock import MagicMock

print("a print of the library")


def load_model(name, device):
    print("a print of the model", name, device)
    model = MagicMock()
    model.forward.return_value = ("encoded", "length")
    word = SimpleNamespace(text="привет", start=0.3, end=0.7)
    model._decode.return_value = [("привет", [word])]
    return model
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
    hangs = {"gigaam": "import time\nprint('loading')\ntime.sleep(60)\n"}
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


def write_audio(path: Path, *, rate: int) -> str:
    with wave.open(str(path), "wb") as audio:
        audio.setnchannels(1)
        audio.setsampwidth(2)
        audio.setframerate(rate)
        audio.writeframes(b"\0\0" * rate)
    return str(path)


def test_words_and_errors_follow_the_protocol(tmp_path: Path) -> None:
    good = write_audio(tmp_path / "good.wav", rate=16_000)
    bad = write_audio(tmp_path / "bad.wav", rate=8_000)
    requests = [
        {"type": "recognize", "id": "1", "audio": good, "language": "ru"},
        {"type": "recognize", "id": "2", "audio": bad},
        {"type": "recognize", "id": "3", "audio": good},
    ]
    answers, log = converse(tmp_path, requests)
    words = [{"text": "привет", "start": 0.3, "end": 0.7}]
    assert answers == [
        {"type": "ready", "protocol": 1},
        {"type": "words", "id": "1", "words": words},
        {
            "type": "error",
            "id": "2",
            "kind": "failed",
            "message": "ValueError: the audio is not 16 kHz mono",
        },
        {"type": "words", "id": "3", "words": words},
    ]
    assert "a print of the library" in log
    assert "a print of the model any" in log
