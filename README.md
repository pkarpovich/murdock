# murdock

murdock is a macOS daemon that turns recordings into text. It takes a request over HTTP or from a NATS JetStream subject, recognizes the speech with local models, can separate the speakers, and writes the text beside the recording. `docs/architecture.md` is the design.

## Requirements

- A Mac with Apple silicon.
- A NATS server with JetStream.
- An OAuth 2.0 authorization server with the `client_credentials` grant.
- The `nats` command for the examples below: `brew install nats-io/nats-tools/nats`.

## Configuration

Write `~/.config/murdock/config.toml` before the installation:

```toml
listen = "127.0.0.1:8791"

[auth]
issuer = "https://auth.example.com"
audience = "murdock"
jwks_url = "https://auth.example.com/jwks.json"

[nats]
url = "nats://nats.example.com:4222"
jobs_subject = "murdock.jobs"
events_subject = "murdock.events"
durable = "murdock"

[storage]
media = "/Volumes/media"

[telemetry]
otlp = "http://otel.example.com:4318"
loki = "http://loki.example.com:3100"

[defaults]
ru = "gigaam-v3"
en = "parakeet-v3"
speaker_model = "senko"
```

- All keys are required, except `storage`, `telemetry`, `workers_dir` and `defaults.speaker_model`. An unknown key is an error.
- `[storage]` names the roots that a request can use in `{"storage": "media", "path": "…"}`.
- `[defaults]` names the models that `default` in a request stands for: the recognition model of each language, and the model that separates the speakers. The names are in `workers/*/models/*.toml`.
- `[telemetry]` sends the traces to an OTLP receiver over HTTP and the log to Loki. Both are base addresses, without the path of the call. Without this section murdock sends nothing.

## NATS

murdock does not make streams. One stream or two must hold both subjects:

```sh
nats stream add murdock --subjects 'murdock.jobs,murdock.events' --defaults
```

murdock makes the durable consumer on that stream itself. Without NATS, HTTP and the jobs continue, and the events wait.

## Authorization server

Each call over HTTP needs a JWT access token (RFC 9068) signed with `RS256`. The server must issue it with the audience `murdock` and these scopes:

| Scope | Calls |
|---|---|
| `murdock:read` | `GET /v1/models`, `GET /v1/jobs/{id}`, `GET /v1/jobs/{id}/result` |
| `murdock:write` | `POST /v1/jobs`, `DELETE /v1/jobs/{id}` |

Register one confidential client for each caller, with the `client_credentials` grant, the audience and the scopes that it needs. Ask for the scope and the audience in the token request, because some servers leave the audience out of the token without that.

A request from the queue needs no token. Access to the subject is the authorization.

## Installation

```sh
brew install --cask pkarpovich/apps/murdock
murdock install
```

`murdock install` installs the workers in `~/Library/Application Support/murdock/workers`, downloads the weights of the models and starts the LaunchAgent `dev.pkarpovich.murdock`. The first time it downloads several gigabytes. If the configuration has `workers_dir`, the workers there are yours and the command does not change them.

After `brew upgrade`, run `murdock install` again. Do it soon: the daemon that runs is still the old version, but after a restart the new version would start with the old workers. An interrupted job continues after the start.

macOS asks for access to a network volume when murdock reads it for the first time. Until somebody allows it, the jobs from that volume are in the state `waiting`. If the NATS server or the authorization server is on the local network, macOS asks for access to that too. Without it the log repeats `client error: nats: IO error`. The same is true for the receivers in `[telemetry]`: without the access the log has `Loki does not take the log` or `BatchSpanProcessor.ExportError`.

`murdock` has three commands:

| Command | Result |
|---|---|
| `murdock --check-config` | Checks the configuration and the model descriptors |
| `murdock install` | Installs the workers and starts the LaunchAgent, or starts it again after an upgrade or with a changed configuration |
| `murdock uninstall` | Stops and removes the LaunchAgent. The configuration, the jobs and the logs stay |

## Use

Over HTTP:

```sh
curl http://127.0.0.1:8791/v1/jobs \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"source": {"path": "/Users/me/talk.m4a"}, "languages": ["ru"], "recognition_model": "default", "speaker_model": "default"}'
```

Over the queue, where `id` is required:

```sh
nats pub --jetstream murdock.jobs \
  '{"id": "episode-42", "source": {"storage": "media", "path": "podcasts/42.mp3"}, "languages": ["ru", "en"], "recognition_model": "default"}'
```

When the job ends, the text is in `talk.txt` beside `talk.m4a`, and murdock sends an event to the events subject:

```json
{"id": "episode-42", "state": "done", "error": null, "metadata": null}
```

`GET /v1/models` shows the models that a request can name. Without `speaker_model` the speakers are not separated.

`GET /v1/jobs/{id}` shows the state and the progress. All fields of a request are in `docs/architecture.md`, section "Request".

## Files

| What | Where |
|---|---|
| Configuration | `~/.config/murdock/config.toml` |
| Database, key set and temporary audio | `~/Library/Application Support/murdock` |
| Log | `~/Library/Logs/murdock/murdock.log` |

## Development

[mise](https://mise.jdx.dev) installs Rust, uv and the other tools of the project. ffmpeg and fish come from Homebrew: `brew install ffmpeg fish`.

`mise run check` runs all checks. It needs ffmpeg, but no model, GPU or network storage.

`mise run deploy` builds and signs `/Applications/Murdock.app` from the source and runs `murdock install`. It needs exactly one "Developer ID Application" identity in the keychain. macOS connects the access to network volumes with the signature of the application. An unsigned program loses this access with each build.

## Release

A push to `main` runs only the checks. A tag makes the version:

1. Set `version` in `Cargo.toml` in the pull request, run `cargo build` to update `Cargo.lock`, and merge it.
2. Make a release with the tag `v<version>` on `main`, or push only the tag. Without a release, the workflow makes one with generated notes.

`.github/workflows/release.yml` then runs the checks, signs and notarizes the application, adds it to the release and writes the cask from `packaging/murdock.rb` to the Homebrew tap. A tag that differs from `Cargo.toml` is refused. To correct a release, make a new version.

The workflow needs these secrets: `MACOS_CERT_P12_BASE64`, `MACOS_CERT_PASSWORD`, `ASC_KEY_ID`, `ASC_ISSUER_ID`, `ASC_KEY_CONTENT` and `HOMEBREW_TAP_TOKEN`.
