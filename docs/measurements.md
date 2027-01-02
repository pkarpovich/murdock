# Measurements

Machine: M1 Max, 64 GB. Date: 2027-01-01. The present service had no job in work, two other processes used about 1.5 CPU cores. Audio: a Russian podcast, 2 minutes of speech for recognition and 20 minutes for diarization.

```
uv run scripts/measure.py RECORDING --model gigaam-v3 --seconds 22 11
uv run scripts/measure.py RECORDING --model gigaam-multilingual-large --seconds 22 11
uv run scripts/measure.py RECORDING --model parakeet-v3 --seconds 120 60
```

## Recognition

Speed is the length of the audio divided by the time of the work.

| | gigaam-v3 | gigaam-multilingual-large | parakeet-v3 |
|---|---|---|---|
| Time to `ready` | 2.5 s | 7.1 s | 6.3 s |
| Speed | 23x | 37x | 61x |
| Slowest segment | 0.9 s | 1.5 s | 2.0 s |
| Speed on segments of half the length | 20x | 32x | 80x |
| Words that differ on segments of half the length | 5.6% | 3.8% | 10.7% |
| Memory | 1.8 GB | 5.1 GB | 7.5 GB |

parakeet-v3 had only two segments in 2 minutes of audio, so its speeds are rough. The three recognizers and senko together are about 15 GB, by addition.

## Diarization

| Audio | Time | Memory of senko |
|---|---|---|
| 20 min | 1.7 s | 0.7 GB |
| 2 h 59 min | 21 to 24 s | 1.7 to 2.9 GB |
| 18 h 28 min | 111 s | 11.3 GB |

The time to `ready` is 11 s. The first start after the installation took 101 s.

## Recognition beside diarization

The GPU is slower on the first segment of each length. Both columns are therefore a repeat on the same segments, and the speeds are higher than in the first table.

| | Alone | Beside diarization |
|---|---|---|
| gigaam-v3 | 25x | 16x |
| gigaam-multilingual-large | 110x | 80x |
| parakeet-v3 | 60x | 73x, no effect above the noise |

Diarization took the same 1.7 s alone and beside recognition.

In turn, a recording of an hour waits 5 to 8 s for its diarization. An urgent job waits at most for one diarization in work: about 2 s for 20 minutes of audio, about 24 s for a podcast of 2 h 59 min.

## Mixed channels

Date: 2027-01-02. Three meetings with one person in the first channel and the others in the second. senko got the mix, and its speakers are compared with the channel of each word. Whether senko separates the voices inside one channel correctly is not measured.

| Meeting | Speakers found | Words on a speaker of the other channel |
|---|---|---|
| Russian, 26 min | 4, of them 3 in the second channel | 3.0% of 3,686 |
| English, 25 min | 2 | 4.0% of 3,512 |
| Both languages, 53 min | 2 | 4.8% of 5,716 |

Recognition of the mix loses words where two people speak at once. The first 10 minutes of two meetings, compared with the text of the separate channels:

| Meeting | Same words, one voice | Same words, two voices at once |
|---|---|---|
| English, parakeet-v3 | 96% of 1,207 | 89% of 295 |
| Russian, gigaam-v3 | 91% of 1,299 | 75% of 107 |

## Comparison with the service that murdock replaces

Both services got copies of the same recordings on the same day, one at a time. The time of murdock is from the message to the event. The requests went through the queue with `scripts/acceptance.py`. In this version murdock still recognized each channel of a meeting apart.

| Recording | Length | Model | Before | murdock | Words that differ |
|---|---|---|---|---|---|
| Podcast, voice | 3 h 27 min | gigaam-multilingual-large | 233 s | 215 s | 0.00% of 29,759 |
| Russian stream, voice | 3 h 58 min | gigaam-multilingual-large | 275 s | 267 s | 0.21% of 27,062 |
| Russian meeting, 2 channels | 26 min | gigaam-v3 | 243 s | 172 s | 2.36% of 3,778 |
| English meeting, 2 channels | 25 min | parakeet-v3 | 80 s | 77 s | 4.73% of 3,703 |
| Meeting in both languages, 2 channels | 53 min | both | 348 s | 375 s | 7.36% of 5,817 |
| No speech | 3 min | none | 3 s | 1 s | no words |

Three recordings are over the target of 2%. The cause is the place of the cuts, not the audio, the workers or the text rules:

- **gigaam.** The worker of murdock got the segments of the other service for the Russian meeting and gave the same 3,778 words. With its own cuts, a few differ by 5 to 10 ms, because after a cut at the limit of 22 s the two services look for silence on other frames. This small move is enough to change 2% of the words of this model.
- **parakeet.** The other service gives it windows of 120 s with 15 s of overlap. murdock cuts at a silence after 80 to 120 s. The model leaves out phrases on long windows, in other places for each service. Counting only phrases of 4 words or more in the two meetings, 71 words are only in the old text and 133 are only in the text of murdock. The languages and their borders are the same.

The first version cut in the middle of a silence that began before the window. This changed 11.3% of the words of the Russian meeting. The rule is now the start of a silence, as in the other service.

## Faults

| Fault | Result |
|---|---|
| Urgent recording of 77 s in the middle of a podcast | Done in 10 s, with the time to load two models |
| The daemon is killed in the middle of a podcast | launchd starts it at once. All 799 segments have the same words, and no attempts are used |
| The disk of the source is not there | The job waits, another job overtakes it, and it ends by itself after the disk is back |
| macOS asks for the access to a network volume and nobody answers | The first version stood still as a whole. Now the job waits after 30 s and the others go on |

The speaker turns are not the same after the kill. senko gives another result for the same file each time, also in one process: 6 runs gave 6 results, with 666 or 668 turns.
