import argparse
import importlib
import json
import os
import queue
import sys
import threading
import traceback
from collections.abc import Callable
from typing import Protocol, TextIO, TypedDict

__all__ = ["answer", "join_pieces", "load", "main"]


class Word(TypedDict):
    text: str
    start: float
    end: float


type Work = Callable[[str], list[Word]]


class Piece(Protocol):
    text: str
    start: float
    end: float


class Sentence(Protocol):
    tokens: list[Piece]


def join_pieces(sentences: list[Sentence]) -> list[Word]:
    words: list[Word] = []
    for sentence in sentences:
        starts_word = True
        for piece in sentence.tokens:
            if not piece.text:
                continue
            if starts_word or piece.text.startswith(" "):
                words.append({"text": piece.text.strip(), "start": piece.start, "end": piece.end})
            else:
                words[-1]["text"] += piece.text
                words[-1]["end"] = piece.end
            starts_word = False
    return [word for word in words if word["text"]]


def load(model_name: str) -> Work:
    parakeet = importlib.import_module("parakeet_mlx")
    model = parakeet.from_pretrained(model_name)

    def recognize(path: str) -> list[Word]:
        return join_pieces(model.transcribe(path).sentences)

    return recognize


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
    os._exit(0)


def _send(channel: TextIO, message: dict[str, object]) -> None:
    channel.write(json.dumps(message, ensure_ascii=False) + "\n")
    channel.flush()


def answer(request: Request, work: Work) -> dict[str, object]:
    try:
        return {"type": "words", "id": request["id"], "words": work(request["audio"])}
    except Exception as error:
        traceback.print_exc()
        message = f"{type(error).__name__}: {error}"
        return {"type": "error", "id": request["id"], "kind": "failed", "message": message}


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--model", required=True)
    model_name: str = parser.parse_args().model
    channel = _claim_stdout()
    requests: queue.SimpleQueue[Request] = queue.SimpleQueue()
    threading.Thread(target=_read_requests, args=(requests,), daemon=True).start()
    work = load(model_name)
    _send(channel, {"type": "ready", "protocol": 1})
    while True:
        _send(channel, answer(requests.get(), work))


if __name__ == "__main__":
    main()
