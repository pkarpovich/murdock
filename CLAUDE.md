# CLAUDE.md

murdock is a macOS daemon that turns recordings into text. `docs/architecture.md` is the design, `docs/measurements.md` has the numbers behind it, `docs/plans/completed/` has the finished plan.

- The gate is `mise run check`.
- All SQL is in `src/store/`. The rules for job states live there and nowhere else.
- Both inputs, HTTP and the queue, call the same `request::validate`.
- No test needs a model, a GPU, the NAS or a production server.
- A call to the storage of a source goes through `files::ask`, never direct: a storage can hang, and an attempt that was given up can wake up later. Its files have a name of their own.
- Only a tag `v*` makes a version, see "Release" in `README.md`.
- `mise run deploy` installs the daemon on this Mac. `scripts/acceptance.py` compares it with other transcripts.
