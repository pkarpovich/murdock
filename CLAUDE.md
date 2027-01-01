# CLAUDE.md

murdock is a macOS daemon that turns recordings into text. `docs/architecture.md` is the design, `docs/plans/` has the plan in work.

- The gate is `mise run check`.
- All SQL is in `src/store/`. The rules for job states live there and nowhere else.
- Both inputs, HTTP and the queue, call the same `request::validate`.
- No test needs a model, a GPU, the NAS or a production server.
