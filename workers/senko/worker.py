import importlib
import json
import os
import queue
import signal
import sys
import threading
import traceback
from collections.abc import Callable
from typing import TextIO, TypedDict

__all__ = ["answer", "load", "main"]


class Turn(TypedDict):
    speaker: str
    start: float
    end: float


type Work = Callable[[str], list[Turn]]


def load() -> Work:
    senko = importlib.import_module("senko")
    diarizer = senko.Diarizer(device="auto", warmup=True, quiet=True)

    def diarize(path: str) -> list[Turn]:
        result = diarizer.diarize(path)
        if result is None:
            return []
        return [
            {"speaker": str(t["speaker"]), "start": float(t["start"]), "end": float(t["end"])}
            for t in result["merged_segments"]
        ]

    return diarize


class Request(TypedDict):
    type: str
    id: str
    audio: str


def _claim_stdout() -> TextIO:
    # The model libraries print to stdout, which carries the protocol.
    channel = os.fdopen(os.dup(1), "w", encoding="utf-8")
    os.dup2(2, 1)
    sys.stdout = sys.stderr
    return channel


def _read_requests(requests: queue.SimpleQueue[Request]) -> None:
    for line in sys.stdin:
        requests.put(json.loads(line))
    # On long audio senko starts processes, which outlive a plain exit.
    os.killpg(0, signal.SIGTERM)


def _send(channel: TextIO, message: dict[str, object]) -> None:
    channel.write(json.dumps(message, ensure_ascii=False) + "\n")
    channel.flush()


def answer(request: Request, work: Work) -> dict[str, object]:
    try:
        return {"type": "turns", "id": request["id"], "turns": work(request["audio"])}
    except Exception as error:
        traceback.print_exc()
        message = f"{type(error).__name__}: {error}"
        return {"type": "error", "id": request["id"], "kind": "failed", "message": message}


def main() -> None:
    os.setpgid(0, 0)
    channel = _claim_stdout()
    requests: queue.SimpleQueue[Request] = queue.SimpleQueue()
    threading.Thread(target=_read_requests, args=(requests,), daemon=True).start()
    work = load()
    _send(channel, {"type": "ready", "protocol": 1})
    while True:
        _send(channel, answer(requests.get(), work))


if __name__ == "__main__":
    main()
