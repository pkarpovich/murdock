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
