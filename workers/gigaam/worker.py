import argparse
import importlib
import json
import os
import queue
import sys
import threading
import traceback
import wave
from collections.abc import Callable
from typing import TextIO, TypedDict

__all__ = ["answer", "load", "main"]

SAMPLE_RATE = 16_000


class Word(TypedDict):
    text: str
    start: float
    end: float


type Work = Callable[[str], list[Word]]


def load(model_name: str) -> Work:
    torch = importlib.import_module("torch")
    gigaam = importlib.import_module("gigaam")
    device = "mps" if torch.backends.mps.is_available() else "cpu"
    model = gigaam.load_model(model_name, device=device)

    def recognize(path: str) -> list[Word]:
        with wave.open(path, "rb") as audio:
            if audio.getframerate() != SAMPLE_RATE or audio.getnchannels() != 1:
                raise ValueError("the audio is not 16 kHz mono")
            frames = bytearray(audio.readframes(audio.getnframes()))
        try:
            with torch.inference_mode():
                samples = torch.frombuffer(frames, dtype=torch.int16).float() / 32768
                batch = samples.to(model._device).unsqueeze(0).to(model._dtype)
                length = torch.full([1], batch.shape[-1], device=model._device)
                encoded, encoded_length = model.forward(batch, length)
                decoded = model._decode(encoded, encoded_length, length, word_timestamps=True)
            _, words = decoded[0]
            return [{"text": w.text, "start": w.start, "end": w.end} for w in words]
        finally:
            if device == "mps":
                torch.mps.empty_cache()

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
