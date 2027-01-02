# murdock architecture

murdock is a macOS daemon that turns speech into text. A caller sends a recording, and murdock does the work and keeps the result.

The first version is built and checked on real recordings. The numbers are in `docs/measurements.md`.

## Scope

murdock does five things:

- It accepts transcription jobs over HTTP and from a queue.
- It keeps the queue on disk and continues unfinished work after a crash or a restart.
- It runs the models that the request names: one that recognizes the speech and, if the caller wants it, one that separates the speakers.
- It runs models as separate worker processes.
- It publishes an event to a queue when a job ends.

murdock does not do these things:

- It does not know who its callers are. No field, rule or message format in the daemon names a caller.
- It does not know where a model runs. A worker can call a model on this Mac or a remote service, and the daemon sees no difference.
- It does not notify people. A reader of the event can do that.
- It does not transcribe a live stream. A job is a complete recording.
- It does not summarize or edit the text.

## Terms

| Term | Meaning |
|---|---|
| Job | One recording to transcribe, with its request, state and result |
| Request | What the caller sends: source, languages, models, priority |
| Source | Where the recording is |
| Track | The mono audio of a job, with all channels of the source mixed |
| Segment | A part of a track, cut at a silence. It is the unit of work, of retry and of recovery |
| Model | Something that recognizes speech or separates speakers, with a descriptor of what it can do |
| Worker | The process that runs one model |

## Overview

```mermaid
flowchart LR
    caller[Caller] -->|HTTP| api[API]
    caller -->|message| queue[(NATS JetStream)]
    queue --> consumer
    subgraph daemon[murdock daemon, Rust]
        api --> store[(SQLite and job files)]
        consumer[Queue consumer] --> store
        scheduler[Scheduler] <--> store
        scheduler --> pipeline[Pipeline]
        store --> publisher[Event publisher]
        pipeline --> supervisor[Worker supervisor]
    end
    publisher -->|job ended| queue
    supervisor <-->|JSON lines| w1[Recognition worker, Python]
    supervisor <-->|JSON lines| w2[Diarization worker, Python]
```

The daemon owns the queue, audio preparation, segmentation and assembly. A worker owns only one model. It gets a WAV file and returns words or speaker turns.

## Request

```json
{
  "id": "2026-12-30-standup",
  "source": {"storage": "nas", "path": "media/podcasts/episode.mp3"},
  "languages": ["ru", "en"],
  "recognition_model": "default",
  "speaker_model": "senko",
  "priority": "normal",
  "metadata": {"title": "Episode 42"}
}
```

| Field | Values | Default | Meaning |
|---|---|---|---|
| `id` | text | made by murdock | The job id. A message from the queue must have it, because the queue can deliver a message twice. A second request with the same id does not make a second job |
| `source` | see below | required | The recording |
| `languages` | list of codes | required | One code sets the language. More than one code tells murdock to detect the language of each part |
| `recognition_model` | model name, `default` | required | The model that recognizes the whole recording. `default` is the default model for each language |
| `speaker_model` | model name, `default`, `null` | `null` | The model that separates the speakers. `null` or no field: the speakers are not separated |
| `priority` | `urgent`, `normal` | `normal` | The queue the job goes to. The caller decides |
| `metadata` | any JSON | none | murdock does not read it and returns it in the event and in the job |

The two models are two independent steps, and the caller names both. A name is that model, `default` is the model from the configuration, and `null` or no field means that the step is not needed. A job without recognition has no work, so `recognition_model` is required. `default` becomes a name when murdock accepts the request, so a later change of the configuration does not change the job.

### Source

A source is a file on this Mac or on the NAS:

- `{"path": "/absolute/path"}` is a file on this Mac.
- `{"storage": "nas", "path": "relative/path"}` is a file under a named root from the configuration. Use it when the caller sees the same storage at a different mount point.

murdock does not accept an upload.

## Input

A request comes over HTTP or from a NATS JetStream subject. Both use the same JSON, the same checks and the same path after the checks.

| | HTTP | Queue |
|---|---|---|
| Accepted | `202` and the job id | The message is acknowledged as soon as the job is in SQLite |
| The id is known | `200` and the state of that job | The message is acknowledged |
| The id is of a deleted job | `409` | A `failed` event, as below |
| Not valid | `422` with the reason | A `failed` event with the reason, and the message is not delivered again |

The consumer does not wait for the job to end. murdock thus knows all the jobs and can put an urgent one first.

## API

| Call | Scope | Result |
|---|---|---|
| `GET /v1/models` | `murdock:read` | The installed models, see below |
| `POST /v1/jobs` | `murdock:write` | Accepts a request |
| `GET /v1/jobs/{id}` | `murdock:read` | State, progress in segments, models in use, error, metadata |
| `GET /v1/jobs/{id}/result` | `murdock:read` | The utterances: speaker, start, end, text and words with their times. `409` if the job is not `done` |
| `DELETE /v1/jobs/{id}` | `murdock:write` | Cancels the job if it has not ended and marks it as deleted |

`GET /v1/models` shows the names that a request can use. `default_for` has the languages for which a recognition model is the default:

```json
{
  "models": [
    {"name": "gigaam-v3", "task": "recognize", "languages": ["ru"], "default_for": ["ru"]},
    {"name": "senko", "task": "diarize", "default": true}
  ]
}
```

### Authorization

Every call needs an access token from the shared authorization server, sent as `Authorization: Bearer`. murdock checks the signature against the JWKS of the server, then the issuer, the audience, the lifetime and the scope of the call. A caller gets its token with the `client_credentials` grant and its own key. murdock issues no tokens and holds no secret.

The issuer, the JWKS address, the audience and the listen address are settings.

## Job events

When a job becomes `done` or `failed`, murdock publishes one event to NATS JetStream. The subject is a setting.

```json
{"id": "2026-12-30-standup", "state": "done", "error": null, "metadata": {"title": "Episode 42"}}
```

murdock does not know who reads the event. The state in SQLite stays the source of truth, and `GET /v1/jobs/{id}` always shows it.

The event is stored in the same transaction as the final state and is published until JetStream confirms it. If NATS is not available, jobs continue and the events wait. A reader can get an event twice, so each event has its own message id. An event about a message that made no job has `"accepted": false`.

## Job states

```mermaid
stateDiagram-v2
    [*] --> queued
    queued --> running
    running --> waiting: source or service not available
    waiting --> queued: retry time
    running --> queued: daemon restarted
    running --> done
    running --> failed: fault of the job or waiting limit reached
    queued --> cancelled
    waiting --> cancelled
    running --> cancelled
```

`waiting` keeps a fault of the environment apart from a fault of the job. A storage root that is not mounted, a permission error on it or a model service that does not answer puts the job in `waiting`. This state has a time limit and an increasing interval between checks. The limit is checked after an attempt, so a job that waited while the Mac was off gets one more. It does not use the attempts of the job. A storage that gives no answer in 30 s is not available, also in the middle of a copy or a write. A file that does not exist in an available root fails at once.

## Pipeline

1. **Prepare.** ffmpeg decodes the source into one 16 kHz mono WAV file and mixes all channels. From this point the job does not read the source again.
2. **Segment.** The daemon cuts the track at the start of a silence, or inside a silence if none starts in time. Only a part without a silence is cut in the sound. The preferred length comes from the descriptor of the model. Parts with almost no speech are marked and not sent to a model.
3. **Detect the language.** This step runs only when the languages of the request need different models. See "Language detection".
4. **Recognize.** Each segment goes to the model for its language. Its words are stored as soon as they arrive.
5. **Separate speakers.** This step runs only when the request has a `speaker_model`. That model processes the whole track.
6. **Assemble.** The daemon moves the word times by the start of the segment, gives each word a speaker, if they were separated, and groups words into utterances.
7. **Write the text.** The daemon writes the transcript beside the source, with the same name and the extension `.txt`. The job becomes `done` only after this step, so a reader of the event always finds the file.

Each step stores its result before the next one starts. After a restart the job continues from the first segment that has no result.

### Transcript file

One line is one utterance:

```
[00:00:05 - 00:00:12] Speaker 1: text
```

Without a `speaker_model` the line has no speaker. Speakers are numbered in the order they first speak. The file is written under a temporary name and then renamed, so a reader never sees half of it. An existing transcript is replaced. If the storage is not available at this step, the job goes to `waiting` and keeps its words.

### Language detection

A model marked as a detector transcribes short segments of the track. The alphabet of the text gives the language. Neighbouring segments with the same language become one span. A span with little text takes the language of its neighbours, because models invent short phrases on silence. A span shorter than 30 seconds between two spans of the same language also takes that language, because it is usually a term and not a change of language. Then the track is segmented again inside each span, for the model of that language.

This method separates only languages with different alphabets. murdock refuses a language list that it cannot separate.

## Models

Each model has a descriptor:

```toml
name = "gigaam-v3"
task = "recognize"
languages = ["ru"]
segment_seconds = 22
min_segment_seconds = 15
command = [".venv/bin/python", "worker.py", "--model", "v3_e2e_rnnt"]
```

The configuration names one default recognition model for each language and, if it has one, the default speaker model. More than one speaker model can be installed. `default` cannot be the name of a model.

murdock checks this before it accepts a request. If a model does not exist or does not support a language of the request, or the request asks for a default that is not set, the request is refused with the reason. murdock never replaces the model with another one, because a wrong model can give text that looks correct. For example, a Russian model can write English speech as Cyrillic words with no meaning.

To add a model, write a worker and a descriptor. The daemon does not change.

## Worker protocol

A worker is a process with its own environment, so the dependencies of two models cannot conflict. The daemon writes one JSON object per line to stdin and reads one per line from stdout. stderr is for logs.

```
worker -> {"type": "ready", "protocol": 1}
daemon -> {"type": "recognize", "id": "42", "audio": "/…/seg-0042.wav", "language": "ru"}
worker -> {"type": "words", "id": "42", "words": [{"text": "привет", "start": 0.31, "end": 0.72}]}
daemon -> {"type": "diarize", "id": "43", "audio": "/…/track-1.wav"}
worker -> {"type": "turns", "id": "43", "turns": [{"speaker": "1", "start": 0.0, "end": 4.2}]}
worker -> {"type": "error", "id": "42", "kind": "unavailable", "message": "…"}
```

- Times are in seconds from the start of the file that the worker received.
- Every recognition model returns words with their times. Speakers cannot be separated without them.
- The error kind is `unavailable` when a later attempt can succeed without a change, and `failed` in all other cases.
- `language` is left out when the worker must find the language itself.
- A worker handles one request at a time and exits at once when stdin closes.

### Supervision

- A worker starts when it is first needed. It stays loaded between requests and stops after an idle period, so that the next job does not wait for the model to load.
- Each request has a time limit that depends on the length of its audio. If the limit passes, the daemon kills the process group and starts a new worker. A worker that hangs thus costs one segment, not the whole job.
- A segment has a small number of attempts. When they are used, the job fails and the error names the segment, the model and the last message. The finished segments stay.

## Scheduler

There are two queues, `urgent` and `normal`, each in order of arrival. One segment is recognized at a time. Before each segment the scheduler looks at the urgent queue first. An urgent job waits for the current segment, not for the current job.

Diarization needs the whole track and cannot be divided. It runs in turn with recognition: it takes 5 to 8 s for an hour of audio, and beside it the Russian models lose 27 to 38% of their speed. An urgent job waits at most for one diarization in work. The numbers are in `docs/measurements.md`.

## Storage

- SQLite holds jobs, segments, words, speaker turns and errors. It is the only source of truth about state.
- No record is removed from SQLite. A deleted job gets `deleted_at`, and the API does not show it.
- Each job has a directory for its tracks and segments. These are temporary copies made from the source, and they are removed when the job ends. murdock never changes or removes the source.

Locations follow macOS practice: `~/.config/murdock/config.toml` for settings, `~/Library/Application Support/murdock` for data and `~/Library/Logs` for logs. The daemon runs as a LaunchAgent.

## Failures

| Failure | Behavior |
|---|---|
| The daemon stops or crashes | At the next start running jobs return to the queue and continue from the first segment without a result |
| A worker crashes or hangs | The worker is restarted and the segment is tried again |
| The storage is not available | The job waits, without using attempts, up to the limit |
| The file does not exist or is not audio | The job fails at once |
| A model cannot start | The jobs that need it fail with the reason. No other model replaces it |

## Telemetry

With `[telemetry]` in the configuration murdock sends its traces over OTLP/HTTP and its log to the push API of Loki. The log on this Mac stays complete in both cases.

One job is one trace. It starts at the call or the message that made the job, or at the caller, if the request has a W3C `traceparent` header. The job keeps that header in SQLite, so the work after a restart is in the same trace. The event of the job has the header too.

| Span | What it is |
|---|---|
| `GET /v1/jobs/{id}` | A call over HTTP, with the route and not the path |
| `HTTP GET` | The fetch of the keys of the authorization server |
| `nats.process`, `nats.publish` | A message from the queue, an event to the queue |
| `pipeline.stage.<step>` | One step of the pipeline: `prepare`, `detect`, `divide`, `recognize`, `diarize`, `assemble` or `write` |
| `worker.start` | The load of a model |

- The segments that follow each other in one step share one span, because an hour of audio has more than 150 of them. A wait, a restart or another step between them starts a new span. `app.segments` and `app.audio_seconds` count the finished segments, and `app.work_seconds` has the time of all attempts. The span is longer than `app.work_seconds` when another job came between the segments.
- A step that fails or must wait has the status `error` and the reason. `app.job_id` is on each step, and on the call or the message that made the job.
- A line in Loki has the labels `service` and `level`. Its text is JSON with `msg`, the fields and `trace_id`.
- A receiver that is away does not hold up the jobs. What it does not take is lost there. At the stop of the daemon each receiver gets 3 s for the rest.

## Repository

```
src/        the daemon
workers/    one directory for each worker: program, environment, descriptors
packaging/  the Homebrew cask
scripts/    installation, measurements and the comparison with another transcript
tests/      tests of the whole daemon with a worker that has no model
docs/       this document, the measurements and the plans
```

## Decisions

| Decision | Rejected alternative | Reason |
|---|---|---|
| Rust daemon, models in separate processes | All in Python | A model that hangs or leaks memory cannot stop the queue. Each model keeps its own dependencies |
| The segment is the unit of work | The whole file is the unit of work | A long recording continues after a failure, and an urgent job does not wait for it |
| JSON lines over stdin and stdout | HTTP between daemon and worker | No ports, and the life of the worker is tied to the daemon |
| The caller names a model or `default` for each step | murdock selects a model from a list of required properties | One rule is enough, and the caller knows which model did the work |
| The channels are mixed before every model | One speaker for each channel | A channel can have more than one voice. On three meetings senko put 3 to 5% of the words on a speaker of the other channel. The price is the words of people who speak at once, see `docs/measurements.md` |
| No silent replacement of a model | Use the nearest model | Wrong text can look correct |
| An event in a queue when a job ends | The caller holds a request open until the job ends | The caller can send the next recording at once, so an urgent job can overtake a normal one |
| Input over HTTP and from a queue | One of them only | A queue keeps recordings while the Mac is off. HTTP needs no queue client in the caller |
| The shared authorization server | A token in a local file | The same rule as in the other services, with a scope for each call |
| Records are marked as deleted | Records are removed | A deleted job can still be examined |
| The log goes to Loki directly | The log goes over OTLP with the traces | The other services write to Loki in this form, and the links between a line and its trace depend on it |
| SQLite | An external queue | One machine and one process, nothing more to operate |

## Measured assumptions

The numbers are in `docs/measurements.md`.

- Diarization runs in turn with recognition. It takes 5 to 8 s for an hour of audio, and beside it the Russian models are much slower.
- Short segments give the models less context, and a small move of a cut changes some words. So the length of a segment stays near the limit of the model, which is at most 22 s for the Russian models. An urgent job waits for one or two seconds of recognition.
- All models together use about 15 GB. A model that has no work for 10 minutes is stopped.
- A model is ready in 3 to 11 s. This is the delay of the first job after an idle period.
