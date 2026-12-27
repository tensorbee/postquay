# Audit measurements

Measured on 2026-12-27 with [bench.py](bench.py) in a Linux arm64 container on an Apple M1 Pro with 16 GB. The channel held 2,400 made-up messages of about 1,000 bytes. "Before" is release code from `6cfe5ac`; "after" is `9fb47d7`. Each ran twice, and a range shows both runs. Other work was running on the computer, so small differences mean nothing.

| What | Before | After |
|---|---|---|
| List an inbox, median | 204 to 205 ms | 5.1 to 5.4 ms |
| Message reaches the other computer after sending, median | 228 to 229 ms | 89 to 123 ms |
| Send on this computer with a full history, median | 1.3 ms | 1.4 ms |
| Eight senders at once | 1,527 to 1,645 a second | 1,500 to 1,689 a second |
| Send to a server, median | 12.5 to 13.2 ms | 12.5 to 12.9 ms |
| Send to a server, slowest 5% | 14.3 to 15.9 ms | 57.1 to 57.5 ms; **14.5 ms** after PQ-024 (one run) |
| Idle service, processor | 1.1 to 1.75% | 0.35 to 0.9% |
| Idle service, wake-ups a second | 112 to 123 | 47 to 48 |
| Idle service connected to a server, processor | 2.5 to 3.3% | 0.4 to 0.7% |
| Idle server with two computers, processor | 2.05 to 2.7% | 0.05 to 0.15% |
| Restart after being killed | 15 to 21 ms | 17 to 21 ms |
| Messages kept after being killed, of 2,400 | 2,400 | 2,400 |
| Disk for each 1,000-byte message | 3.7 to 3.8 KB | 3.8 KB |
| Program size | 27.35 MB | 27.37 MB |
| Service memory, idle | 12 to 16 MB | 12 to 15 MB |
| Server memory | 18 to 19 MB | 19 MB |

After 200 quick messages, a second computer stopped asking for old changes after about 2 seconds instead of about 20.

The benchmark's count of server wake-ups gave impossible values after the change, because a thread ended while it was counting. It is left out.

These figures do not yet include passwords. Working out one password takes about 19 MB, and the server does at most two at a time.

## After review cycle 1

Measured again on `b0d3b61`, twice for each version, taking turns, with 2,600 messages in the channel and little else running.

| What | Before (`6cfe5ac`) | After (`b0d3b61`) |
|---|---|---|
| List an inbox, median | 232 to 248 ms | 5.4 to 6.5 ms |
| Message reaches the other computer after sending, median | 222 to 226 ms | 87 to 90 ms |
| Send on this computer with a full history, median | 1.2 to 1.3 ms | 1.5 to 2.7 ms |
| Eight senders at once | 1,492 to 1,516 a second | 1,767 to 1,886 a second |
| Send to a server, median | 12.4 to 13.7 ms | 12.7 to 13.1 ms |
| Send to a server, slowest 5% | 14.3 to 17.0 ms | 15.5 to 17.1 ms |
| Idle service, processor | 1.6 to 3.25% | 0.05 to 0.2% |
| Idle service, wake-ups a second | 115 to 126 | 28 to 29 |
| Idle service connected to a server, processor | 1.95 to 5.05% | 0.15 to 0.25% |
| Idle server with two computers, processor | 3.2 to 4.45% | 0.05% |
| Restart after being killed | 15 to 24 ms | 23 to 25 ms |
| Messages kept after being killed, of 2,800 | 2,800 | 2,800 |
| Disk for each 1,000-byte message | 3.7 to 3.8 KB | 3.9 KB |
| Program size | 27.35 MB | 28.09 MB |
| Service memory, idle | 12 to 16 MB | 12 to 15 MB |
| Server memory | 18 to 19 MB | 19 MB |

These runs found two faults in the cycle 1 fixes. Listing an inbox had gone back to 117 to 123 ms (PQ-075); the table shows it after the fix. Each send read every earlier operation ID (PQ-076); that was fixed after these runs, and explains at most 0.1 ms of the slower local send.
