# murdock daemon, first version

## Overview

Build murdock, a macOS daemon in Rust that turns recordings into text, and the Python workers that run the models. It replaces a one-shot Python job that a process manager starts for each queue message.

What the replacement gives:

- An urgent recording overtakes a normal one at the next segment. Today a message waits until the previous recording is finished.
- A crash costs one segment. Today it costs the whole recording.
- A caller without a queue client can use HTTP.

`docs/architecture.md` is the design. This plan is the order of work and the exact rules. Where the two differ, fix the document in the same commit.

### Non-goals

- No upload, no output formats other than the JSON result and the `.txt` beside the source, no list of models in the API.
- No notifications to people, no knowledge of who the callers are.
- No live stream, no summary, no replacement of a model that cannot start.
- No settings for the constants listed in Technical Details.
- No Rust inference engine. The workers stay in Python in this version.
- No metrics or tracing export. Logs only.

### Rejected alternatives

- One Python process for all: a model that hangs or leaks stops the queue, and the three model packages pin conflicting dependencies.
- HTTP between daemon and worker: ports to manage, and the worker can outlive the daemon.
- Selection of a model by required properties: the caller names a model or gets the default of the language.
- Diarization beside recognition from the start: a more complex scheduler without a measurement. Task 2 measures it.
- The queue message held until the job ends: the daemon would see one job at a time and priority would have no effect.

## Skills to invoke

Load each skill below with the Skill tool and follow its conventions before implementing any task in this plan.

- `rust-style` - all code under `src/` and `tests/`
- `python` - all code under `workers/`
- `local-env` - before running the daemon locally, getting a token or adding a client to the local authorization server
- `writing-style` - commit messages and the PR description

## Context

- The repository holds only `docs/`. There is no remote and no code. Until the owner makes a remote, the local gate is the criterion and "CI is green" does not apply.
- Toolchain: Rust 1.101 through `.mise.toml`, edition 2024.
- Crates, current on 2027-01-01: axum 0.8.9, tokio 1.55, async-nats 0.53, rusqlite 0.44 (`bundled`), jsonwebtoken 12.0 (`default-features = false`, `rust_crypto`), reqwest 0.13.6, serde 1.0.230, toml 1.2, thiserror 2.0.30, anyhow, tracing 0.1.45, hound 3.5.1 for WAV. Read the release notes again if the version moves before the task starts.
- jsonwebtoken 11 and 12: `Algorithm` is non-exhaustive, unknown critical header extensions are refused, a `CryptoProvider` must exist before the first use.
- async-nats 0.52: a header value is made with `TryFrom`, not `From`.
- Python packages: `gigaam` from GitHub at `559d88d6b72541412743929f633a6ae7c9950b85` with torch and torchaudio 2.8.0, `parakeet-mlx` 0.5.2 with mlx 0.31.2, `senko` from GitHub at `1fd77b097ddeb5ab1d1bd1535f29fde3d632255d`. These are the versions in use today. An upgrade is a separate change, because it changes the text.

Load of the present service, 311 jobs from 2026-09-05 to 2027-01-01, on an M1 Max with 64 GB:

| | Meetings | Streams and podcasts |
|---|---|---|
| Jobs | 156 | 155 |
| Time of a job | median 5.0 min, max 62.1 | median 11.0 min, max 87.7 |
| Speed of recognition | gigaam-v3 6.5x with two channels and detection, parakeet 15.1x | gigaam-multilingual-large 68.6x |
| Diarization | none | median 1.9 min, p90 7.7, max 34.8 |

## Development Approach

- **Testing approach**: tests in the same task as the code. A rule from Technical Details gets a table test first, then the code.
- Finish a task, with its tests green, before the next one.
- No test needs a model, a GPU, the NAS or a production server. Models are replaced by a fake worker, a real program that speaks the protocol.
- NATS tests run against a real `nats-server` from `.mise.toml`, started by the test on a free port with a temporary store directory and stopped by the test.
- Update this file when the scope changes. New tasks get ➕, blockers get ⚠️.

## Code-Quality Rules (verify before marking each task complete)

### Rust

The `rust-style` skill has no block of hard rules. These are its rules that a linter does not catch, with its gate:

- `for` loops with accumulators, not iterator chains. `let ... else` for early exit, one let chain in place of nested `if let`.
- No wildcard arm except for a foreign non-exhaustive enum, where every known variant is listed. No `matches!`.
- Structs are destructured with every field. Values are shadowed, not renamed with `raw_` or `parsed_`.
- Newtypes for ids and names, two-variant enums in place of `bool` parameters.
- At most 3 parameters, `clippy.toml` has `too-many-arguments-threshold = 3`.
- `unwrap()` only in tests. `thiserror` in modules, `anyhow` with context in `main.rs`.
- No narrating comments, no section dividers, no TODO. Private by default.
- No `#[allow]`. An `#[expect]` needs a question to the owner first.

Gate: `mise run check` is green. It runs `cargo fmt --all -- --check`, `cargo clippy --all-targets --all-features --locked -- -D warnings` and `cargo test --locked`.

### Python

**Signatures:**
- No function or method has 4+ parameters (`self`/`cls` do not count). Past the budget, pass a `@dataclass` or `TypedDict` of options.
- A function returning 3+ values returns a `@dataclass`/`NamedTuple`, not a bare tuple unpacked at call sites.
- Adjacent same-type parameters (`start: int, end: int`) are a swap hazard - use a small dataclass or keyword-only params (`*,`).
- Public callables are fully type-annotated (params + return).

**Visibility (private by default):**
- Prefix internal names with a single underscore (`_helper`, `_State`); the public API is the non-underscore names.
- Pin each module's public surface with `__all__`; nothing outside it is API.
- Before making a new name public (no underscore), confirm an out-of-module caller; if none, underscore it.

**Functions vs methods:**
- Prefer free module-level functions for stateless logic. If a function only manipulates one class's internals (reaches into several of its attributes), make it a method on that class.
- Do not create a class just to hold one function - a module function is enough.

**Comments / docstrings (default: none):**
- No comments or docstrings unless the WHY is non-obvious; clear names over comments.
- Comments never restate what the code does.

**Per-task gate (before marking a checkbox `[x]`):**
1. `ruff format` clean, `ruff check` zero issues, `ty check` clean, `pytest` passes.
2. Grep new code: `grep -nE 'def [^(]*\(([^)]*,){3,}'` for 4+ params (drop `self`/`cls`); for each new public (non-underscore) name confirm a cross-module caller or a deliberate `__all__` entry.
3. Only after 1-2 pass: mark complete.

## Technical Details

### Configuration

`~/.config/murdock/config.toml`. An unknown key is an error that names the key. `murdock --check-config` loads and checks it without a network call.

```toml
listen = "127.0.0.1:8791"
[auth]      # issuer, audience, jwks_url (https only), all required
[nats]      # url, jobs_subject, events_subject, durable, all required
[storage]   # name = "/absolute/root"
[defaults]  # language = model name, for example ru = "gigaam-v3", en = "parakeet-v3"
```

Optional top-level `workers_dir`, default `~/Library/Application Support/murdock/workers`. The daemon reads every `*/models/*.toml` in it.

### Constants

| What | Value |
|---|---|
| Detector segment | 22 s at most, whatever the descriptor of the detector says |
| Least sound in a recognition segment | 0.3 s |
| `metadata` in a request | 64 KiB |
| Error text in an event | 4 KiB |
| Attempts for one segment or one diarization | 3 |
| Time limit, recognition | 5 times the audio, at least 60 s |
| Time limit, diarization | 1 time the audio, at least 300 s |
| Time limit from start of a worker to `ready` | 180 s |
| Idle time before a worker stops | 10 min |
| Retry in `waiting` | 1 min, doubled each time, at most 30 min |
| Limit of `waiting` | 24 h, checked when an attempt fails, so a job always gets one more attempt after the Mac was off |
| Storage without an answer | 30 s, counted again from each finished block of a copy or step of a write. At most 3 calls without an answer for each disk, the next ones fail at once |

### Request rules

- `id`: 1 to 128 characters of `A-Z a-z 0-9 . _ -`. Files on disk use the row number, never the id.
- `source.path` with `storage` must be relative and must not contain `..`. Without `storage` it must be absolute.
- A request from the queue must have an `id`.
- `languages`: at least one, no duplicates. Each needs a model: the named one, or the default of the language. A named model must have `task = "recognize"` and support every language of the request.
- `voice` is refused when there is no diarization model. A request that needs detection is refused when there is no detector.
- Languages that resolve to different models need detection. Detection separates `ru` (Cyrillic) and `en` (Latin) only. Any other combination is refused. Languages that resolve to one model need no detection.
- `speakers: channel` needs exactly two channels. This is found in the prepare step and fails the job.
- A source with the extension `.txt` is refused, because the transcript would replace it.
- `metadata` is over its limit: refused. The NATS payload limit is 1 MiB by default, and an event that cannot be published would block all later ones.
- The same id again gives the existing job and no new one. The id of a deleted job is refused.

### State

States are `queued`, `running`, `waiting`, `done`, `failed`, `cancelled`. `deleted_at` is a column, not a state. Deletion of a job that has not ended sets `cancelled` and `deleted_at`. The request a worker is doing at that moment finishes and its result is dropped.

The event row is written in the transaction that sets `done` or `failed`. `cancelled` has no event.

At start, each `running` job goes to `queued`. Steps that have a stored result are not repeated.

### Outcomes of a unit

| What happened | Result |
|---|---|
| Prepare: the source is missing or is not audio, or the channel count is wrong | The job fails at once |
| Prepare or transcript: the storage is not available, no permission, input/output error, local disk full | `waiting` |
| A worker exits or passes the limit before `ready` | The job fails at once with the last stderr lines. One start, no attempts |
| An `unavailable` error from a worker | `waiting` |
| A `failed` error, an exit, a time limit or a protocol error during a request | One attempt. After the third the job fails |

A unit that succeeds resets the retry interval and the 24 h limit of `waiting`.

### Segmentation

- Frames of 30 ms with a step of 15 ms. A frame is silent when its RMS is under -40 dBFS.
- The longest segment is `segment_seconds` of the model, the shortest is `min_segment_seconds`. The cut is at the first start of a silence between the shortest and the longest. Without one it is at the longest if that point is silent, then at the last silent point of a silence that began before the shortest, and then at the longest.
- A tail under 1 s is joined to the segment before it, which can then be up to 1 s over the longest. With no segment before it, it is a segment of its own.
- A detector segment with under 10% of its frames (30 ms, no overlap) at or above -40 dBFS is not sent to the detector. Its label is unknown.
- A recognition segment is stored with no words, and not sent, only when its frames at or above -40 dBFS are under 0.3 s together. A share would lose speech: 10% of a 120 s segment is 12 s.

### Language detection

The detector is the model with `detector = true`. Each detector segment gets a label from the letters in its text: under 8 letters is unknown, else Cyrillic when it has at least as many Cyrillic letters as Latin, else Latin.

1. Unknown takes the label before it. At the start it takes the first known label. If all are unknown, the track has no words.
2. Neighbours with the same label are joined. Their letters are added.
3. Find one weak span and give it a new label. First the first inner span, from the left, that is between two spans of the same language and is under 30 s or has under 80 letters. If there is none, the first span, then the last span, when it has under 80 letters. It takes the language of its neighbour.
4. Go to step 2. Stop when step 3 finds nothing.

Only one span changes at a time, so each pass removes at least one span and the rule always ends. The present service changes all spans at once and never ends on `ru` 20 s with 40 letters followed by `en` 20 s with 40 letters. Here the answer is one `en` span. For `ru, en, ru, en` of 20 s and 200 letters each, the answer is `ru` 60 s and `en` 20 s.

The letter rule exists because the detector invents short English phrases on silence. The 30 s rule exists because terms in another language are not a change of language.

### Speakers and utterances

With `voice`:

- A word belongs to the turn that holds its middle. When turns overlap, only the turn with the latest start is looked at. A word outside all turns takes the speaker of the word before it, and words before the first known speaker take that speaker. With no turns at all, every word is speaker 1.
- At a change of speaker, the change moves to the widest pause between two words, when that pause is at least 0.1 s and wider than the pause at the change. Only pauses whose middle is within 0.5 s of the start of the first word after the change are looked at. Of two equal pauses the earlier one is taken. A change does not move past another change.
- Words in a row with one speaker are one utterance. Speakers are numbered from 1 in the order they first speak.

With `channel`, the first channel is speaker 1. With `channel` and `none`, a pause over 1.5 s starts a new utterance. Utterances of two channels are ordered by start time.

### Deliberate differences from the present service

Task 9 compares texts, so these are expected: the span rule changes one span at a time, a tail under 1 s is kept and not dropped, parakeet gets segments cut at a silence and not 120 s windows with 15 s of overlap, speakers are numbered.

### Transcript file

`[HH:MM:SS - HH:MM:SS] Speaker N: text`, UTF-8, one line for each utterance, times cut to whole seconds. With `none` there is no speaker part. The path is the source with the extension `.txt`. It is written as the hidden temporary file `.<UUID of the attempt>.murdock` in the same directory, synced and renamed.

### Worker protocol

As in `docs/architecture.md`, one JSON object on a line. A line over 16 MiB is a protocol error. Any protocol error kills the worker and counts as an attempt. `language` is left out for a detector segment and when one model does all languages of the request.

### Authorization rules

A token is accepted when all of these hold: algorithm RS256, `typ` is `at+jwt` or `application/at+jwt`, `kid` is in the key set, the signature is right, `iss` equals the setting, `aud` contains the setting, `exp` and `nbf` hold with 60 s of tolerance, `sub` is not empty. The scope comes from the string `scope` or the array `scp`.

No valid token is `401`, a missing scope is `403`. The log has the kind of refusal and the client id, never the token.

The key set is at most 64 KiB, is saved beside the data, is fetched at start and every 12 h, and again for an unknown `kid` but not more than once in 60 s. The daemon starts when the authorization server cannot be reached. Then it uses the saved keys.

### Queue rules

- The daemon binds a durable pull consumer with explicit acknowledgement to the stream that has `jobs_subject`. It makes the consumer if it is missing. It never makes a stream.
- A valid message is stored, then acknowledged. A message that is not valid makes no job. It makes a `failed` event with `"accepted": false` and is then terminated. The `id` is the one in the message, or null when it cannot be read.
- If the store fails, the message is not acknowledged and comes again.
- The `Nats-Msg-Id` of an event is `<id>:<state>` for a job, and `message:<time of publication>:<stream sequence>:failed` for a message that made no job. It is a unique key in the event table, so a message that comes again after a crash makes no second event, and a wrong message with the id of a real job does not hide the event of that job.
- Events are published in order and marked as sent only after JetStream confirms them.
- If NATS cannot be reached, HTTP and the jobs go on. The connection is tried again without a limit.

## Implementation Steps

### Task 1: Skeleton, configuration and store

**Files:**
- Create: `Cargo.toml`, `Cargo.lock`, `.mise.toml`, `clippy.toml`, `.gitignore`, `.github/workflows/ci.yml`, `CLAUDE.md`
- Create: `src/main.rs`, `src/lib.rs`, `src/config.rs`, `src/models.rs`, `src/request.rs`, `src/store/mod.rs`, `src/store/schema.sql`

The store is the only module with SQL. Every later module uses its methods, so the state rules live in one place. rusqlite blocks, so one connection sits behind a mutex and is used through `spawn_blocking`. WAL mode, foreign keys on, `user_version` for the schema version.

Tables: `jobs` (with the utterances), `tracks` (with the spans and the turns), `segments` (times in samples, with the words) and `events` (message id unique, job or null, body, sent at). Lists are JSON in a column, because they are always read and written whole.

`models.rs` reads the descriptors, because the checks of a request need them. Two models with one name, a default that does not exist or does not support its language, more than one detector or more than one diarization model stop the daemon at start with the reason.

`request.rs` holds the serde types and one pure `validate` that both inputs call. Its error lists every reason, not the first one.

- [x] the crate builds, `mise run check` and CI run the whole gate on macOS, `rust-style` lints are in `Cargo.toml`
- [x] configuration and descriptors load, `--check-config` reports the key or the descriptor that is wrong
- [x] requests are validated by all rules in "Request rules", with a table test for each rule
- [x] the store has insert with a repeated id, next job by priority and arrival, state changes, stored results of steps, deletion, and the event in the same transaction
- [x] tests for the store: a restart returns `running` to `queued`, an illegal state change is an error, a failed transaction leaves neither the state nor the event
- [x] gate is green

### Task 2: Workers and the measurement of diarization

**Files:**
- Create: `workers/gigaam/{pyproject.toml,uv.lock,worker.py,models/gigaam-v3.toml,models/gigaam-multilingual-large.toml,tests/}`
- Create: `workers/parakeet/{pyproject.toml,uv.lock,worker.py,models/parakeet-v3.toml,tests/}`
- Create: `workers/senko/{pyproject.toml,uv.lock,worker.py,models/senko.toml,tests/}`
- Create: `scripts/measure.py`, `docs/measurements.md`
- Modify: `.mise.toml`, `.github/workflows/ci.yml`

Workers come before the daemon's pipeline, because the measurement decides how the scheduler treats diarization. Each worker is one file with its own environment. The protocol part is repeated in the three files on purpose: a shared package would join their environments.

Decisions:

- The model libraries print to stdout. Before any import of them, the worker keeps a copy of file descriptor 1 for the protocol and points descriptor 1 at stderr.
- A descriptor has `name`, `task`, `languages`, `segment_seconds`, `min_segment_seconds`, `detector` and `command`. The command is relative to the worker's directory: `[".venv/bin/python", "worker.py", "--model", "v3_e2e_rnnt"]`. `uv` is needed only to install, because launchd has no mise paths.
- gigaam: `v3_e2e_rnnt` for `gigaam-v3` and `multilingual_large_ctc` for `gigaam-multilingual-large`, on `mps`, segments of 15 to 22 s. Word times come from the private `_decode(..., word_timestamps=True)`, which is why the commit is pinned. `torch.mps.empty_cache()` after each request.
- parakeet: `mlx-community/parakeet-tdt-0.6b-v3`, languages `ru` and `en`, `detector = true`, segments of 80 to 120 s. The model gives sentences made of pieces of words. An empty piece is skipped. A new word starts at a piece that begins with a space and at the first piece of each sentence.
- senko: `Diarizer(device="auto", warmup=True, quiet=True)`, the turns are `merged_segments`. It needs 16 kHz mono 16-bit WAV.
- On very long audio senko starts child processes. Its worker leads its own process group and ends the whole group, so the daemon must also stop a worker by its group (Task 3).
- A separate thread reads stdin and ends the process at once at its end. Otherwise a worker that hangs on the GPU outlives a daemon that was killed.
- An exception in a request gives an `error` line of kind `failed`, and the worker goes on. An exception at load ends the process with a code other than 0.

`scripts/measure.py` takes recordings as arguments and talks to the workers over the protocol. It has an option for the segment length. It measures: recognition alone, diarization alone, both together, time to `ready`, memory of each worker and of all three, and the difference in text between two segment lengths. One run takes about a minute on a cut of the recording.

- [x] the three workers answer the protocol, with tests on fake model modules for word joining, errors and prints that must not reach the protocol
- [x] CI runs the Python gate without the model packages
- [x] `docs/measurements.md` has the numbers, the commands and the machine
- [x] the result is shown to the owner, who decides: diarization in turn or beside recognition. Decided: in turn
- [x] gate is green

### Task 3: Worker supervisor

**Files:**
- Create: `src/worker/mod.rs`, `src/worker/protocol.rs`, `src/bin/fake_worker.rs`, `tests/worker.rs`
- Modify: `Cargo.toml`

The supervisor has one worker for each model and one call: give a request and an audio length, get words, turns or an error. It starts the worker on first use in its own process group, waits for `ready`, applies the time limit, and on a limit, an exit or a protocol error kills the group and starts again at the next request. An idle worker gets its stdin closed, and is killed if it does not exit in 10 s. Its stderr goes to the log with the model name.

`fake_worker` is a second binary of the crate, which tests find through `CARGO_BIN_EXE_fake_worker`. The bundle does not include it. Its argument chooses how it starts and ends. The file name of the audio chooses how it answers, so one process can give a good and a bad answer.

- [x] normal requests, one process reused for several, idle stop
- [x] every failure of `fake_worker` gives the right error, and the next request works
- [x] no process of the group is alive after a kill, after the daemon stops, or after the daemon is killed while the worker hangs
- [x] gate is green

### Task 4: Audio and text rules

**Files:**
- Create: `src/audio/mod.rs`, `src/audio/prepare.rs`, `src/audio/segment.rs`, `src/language.rs`, `src/transcript.rs`
- Create: `src/files.rs`, the place of a source and the two kinds of its errors, which the transcript needs too
- Modify: `.github/workflows/ci.yml`, which installs ffmpeg. The tests make their audio themselves

Everything except `prepare.rs` and the file write is pure: samples or words in, values out. That makes each rule a table test.

`prepare.rs` runs `ffprobe` for the channel count and `ffmpeg` to 16 kHz mono 16-bit WAV, one file for each track. `none` and `voice` mix to one track. Each output is written under a temporary name and renamed, so a file that exists is complete. This module also cuts the WAV file of each segment, with a temporary name and a rename. Samples are read through `hound` in blocks: a recording of 5 hours must not be in memory whole.

The daemon first copies the source into the directory of the job with its own file calls and checks that the size is the same. `ffprobe` and `ffmpeg` read only the copy, and it is removed after decoding. So a NAS that goes away in the middle is a typed input/output error, never a recording that looks complete and has half of the text.

Errors of this step have two kinds. Not available: the root of the storage is missing or is an empty directory, or the copy gives a permission, input/output or disk-full error. Failed: the file is missing in an available root or at an absolute path, or ffmpeg does not find audio. The last line of ffmpeg's stderr is in the message. `ffprobe` and `ffmpeg` have a limit of 30 min.

- [x] segmentation, speech share, labels and spans follow Technical Details, with a table test for each rule
- [x] speakers and utterances follow Technical Details, with tests for a word outside all turns, a moved change of speaker and two channels that overlap
- [x] a 120 s recognition segment with 8 s of speech reaches the model, and the two examples of the span rule give the stated answers
- [x] prepare works on generated audio and video, and each error gets the right kind, a source that is cut off during the copy included
- [x] the transcript file replaces an old one whole, and a failed write leaves the old one
- [x] gate is green

### Task 5: Pipeline and scheduler

**Files:**
- Create: `src/pipeline.rs`, `src/scheduler.rs`, `tests/pipeline.rs`
- Modify: `src/store/mod.rs`, `src/bin/fake_worker.rs`. The daemon starts in `src/main.rs` in Task 6, together with its input

The scheduler is a loop that takes one unit of work at a time: the ready unit of the oldest urgent job that has one, else of the oldest normal job that has one. A job in prepare or in `waiting` has no ready unit, so it never keeps the GPU idle. A unit is one of prepare, one detection segment, one recognition segment, diarization, assemble and write. The unit is found from the store, not from memory, so a restart and a normal step are the same code.

Prepare uses no GPU and can take minutes from the NAS, so it runs beside the other units. One prepare of each priority can run at the same time, so an urgent recording does not wait for a normal one to come from the NAS. Diarization runs in turn with recognition, as decided in task 2.

The write of the transcript also runs beside the other units: a storage can hang, and then it must not stop the recognition of other jobs. So there are four lanes, each with one unit at a time: prepare urgent, prepare normal, models, write.

Results follow the table "Outcomes of a unit". The error of a job names the unit, the model and the last message. The directory of a job is removed when the job ends.

- [x] a job with each value of `speakers`, with one and two languages, goes from request to `.txt` with `fake_worker`
- [x] an urgent job that arrives in the middle of a normal one gets the next unit, and the normal one ends with the same text as without it
- [x] normal segments go on while an urgent job is in prepare, and an urgent prepare starts while a normal one runs
- [x] the daemon is killed after each kind of unit and started again: no finished unit is repeated and the text is the same
- [x] each row of "Outcomes of a unit" has a test
- [x] `waiting` returns to work, reaches its limit, and does not use attempts
- [x] gate is green

### Task 6: HTTP and authorization

**Files:**
- Create: `src/http.rs`, `src/auth/mod.rs`, `src/auth/keys.rs`, `tests/http.rs`
- Modify: `src/main.rs`, `src/store/mod.rs`

Routes and scopes are in `docs/architecture.md`. The scope check is a layer in front of the routes, so a new route without a scope does not compile or is refused, never open.

Answers: `202` for a new job, `200` for a repeated id, `409` for the id of a deleted job and for the result of a job that is not done, `422` with all reasons, `404` for a job that is missing or deleted, `204` for a deletion. A body is at most 1 MiB.

Tests sign tokens with a key made in the test and serve its key set from a local server.

- [x] every route works with a right token, and a table test covers each rule in "Authorization rules"
- [x] the key set: saved keys are used when the server is away, an unknown `kid` causes one fetch in 60 s
- [x] no log line has a token, checked in a test
- [x] gate is green

### Task 7: Queue input and events

**Files:**
- Create: `src/queue/mod.rs`, `src/queue/consumer.rs`, `src/queue/publisher.rs`, `tests/queue.rs`
- Modify: `.mise.toml` (`nats-server`, which CI installs too), `src/main.rs`

Follow "Queue rules". The consumer and the publisher are two tasks with one connection. A durable name that belongs to a consumer of another subject is an error, so that murdock never takes the messages of another service. The publisher wakes when the store has a new event and also every 30 s.

- [x] a message becomes a job, and the same message again does not make a second one
- [x] a message that is not valid gives a `failed` event and does not come back. Three unreadable messages give three events, and a wrong message with the id of a running job does not change that job or its event
- [x] NATS stops and starts again: jobs go on, and every event arrives in order
- [x] the daemon is killed between the confirmation and the mark: the event is sent again with the same message id
- [x] gate is green

### Task 8: Installation on macOS

**Files:**
- Create: `src/service.rs`, `Info.plist.template`, `scripts/bundle.sh`, `scripts/deploy.fish`, `scripts/load_models.py`, `README.md`
- Modify: `src/main.rs`, `.mise.toml`

macOS gives access to network volumes to an application by its signature and bundle id. An unsigned binary loses the access with each build, and the log of the present service has this permission error. So the daemon ships as `Murdock.app` with the id `dev.pkarpovich.murdock`, signed with a Developer ID that is found in the keychain, never written in the repository. The id must never change.

- `murdock install` writes the LaunchAgent and starts it, `murdock uninstall` removes it. The agent has `KeepAlive`, logs in `~/Library/Logs/murdock`, and a `PATH` with `/opt/homebrew/bin` for ffmpeg.
- `LSUIElement` and the bundle keys are only in the bundle, not in the bare binary.
- `mise run deploy` builds, signs, copies the app and the workers, and runs `uv sync --frozen` in each worker directory outside the bundle, because a file added to a bundle breaks its signature. Then it starts each model once without a time limit, so the weights are downloaded here and not inside the 180 s limit of the daemon. It fails if a model does not reach `ready`.
- On SIGTERM the daemon stops taking units, closes the workers and exits within 20 s.

- [x] `install` and `uninstall` work, with tests on the generated plist and paths
- [x] the bundle passes `codesign --verify --strict`
- [x] README: installation, configuration, a client in the authorization server, a request over HTTP and over the queue, where the logs are
- [x] gate is green

### Task 9: Check on real recordings

**Files:**
- Create: `scripts/acceptance.py`
- Modify: `docs/measurements.md`, `docs/architecture.md`, `src/audio/segment.rs`, `src/files.rs`, `src/audio/prepare.rs`

**Needs the owner first:** a JetStream stream for the two subjects, and the audience `murdock`, the scopes and one client in the authorization server. Ask before this task starts.

Run the installed daemon beside the present service, on other subjects, so that nothing is taken from it. Measure times only while the present service is idle, because both use one GPU. Send copies of recordings, because murdock replaces the `.txt` beside the source. Compare the new text with the existing one.

Recordings: a Russian stream, a podcast over 3 hours, a Russian meeting, an English meeting, a meeting with both languages, a file without speech.

- [x] word difference from the present text is at most 2% for the same model. A larger one is explained in `docs/measurements.md`
- [x] time of each job is not over that of the present service by more than 10%
- [x] an urgent job sent in the middle of the podcast starts after the current unit
- [x] the daemon is killed in the middle of the podcast, and the job ends with the same words. The speaker turns differ, because senko gives another result each time
- [x] a storage root that is not mounted puts the job in `waiting`, and it ends after the mount

### Task 10: Verify acceptance criteria

- [ ] each statement of `docs/architecture.md` is true in the code or is corrected
- [ ] `mise run check` and the Python gate are green
- [ ] "To measure" in `docs/architecture.md` is replaced by the results

### Task 11: [Final] Update documentation

- [ ] `README.md` and `CLAUDE.md` describe what was built
- [ ] this plan is moved to `docs/plans/completed/`

## Post-Completion

*Work in other repositories and on servers. Each needs its own approval.*

**Before the cutover:**

- Add a client to the authorization server for each other HTTP caller.
- Write a small adapter for the present `recordings.completed` messages. It drops messages without `transcribe: true`, makes a murdock request and puts the old message in `metadata`. Streams name `gigaam-multilingual-large`, as today. Meetings use both languages, `speakers: channel` and the default models.
- Write the second half of the adapter: from a `done` event it publishes `recordings.transcribed` in the present form, so its readers do not change. It also sends the Telegram messages that the present service sends.
- Change the skill that reads meetings: `Speaker 1` is the owner, `Speaker 2` is everyone else. Today it looks for `Me` and `Others`.

**Cutover:** stop the consumer of the present service, let its current job end, then start the adapter. To go back, stop the adapter and start the old consumer. Its durable keeps its position.

**After a week without a fault:** remove the old service.
