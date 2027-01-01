"""Starts each model once, without a time limit, so that its weights are downloaded."""

import json
import subprocess
import sys
import tomllib
from pathlib import Path


def first_message(worker: Path, command: list[str]) -> dict[str, object]:
    program = [str(worker / command[0]), *command[1:]]
    # A worker ends when its stdin closes, also while it loads the model.
    with subprocess.Popen(
        program, cwd=worker, stdin=subprocess.PIPE, stdout=subprocess.PIPE
    ) as process:
        assert process.stdout is not None
        line = process.stdout.readline()
        process.communicate()
    if not line:
        return {"type": "nothing", "exit": process.returncode}
    return json.loads(line)


def main() -> None:
    failed = False
    for path in sorted(Path(sys.argv[1]).absolute().glob("*/models/*.toml")):
        model = tomllib.loads(path.read_text())
        print(f"{model['name']}: loading", flush=True)
        message = first_message(path.parent.parent, model["command"])
        if message["type"] != "ready":
            print(f"{model['name']}: not ready, {message}", file=sys.stderr)
            failed = True
    if failed:
        sys.exit(1)


main()
