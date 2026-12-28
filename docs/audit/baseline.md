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

## After review cycle 2

Measured on `5f0e889`, twice for each version, taking turns, with 2,600 messages in the channel and little else running. [bench.py](bench.py) now counts wake-ups thread by thread, so the server's figure is usable. Threads that end during the 20 seconds are not counted.

| What | Before (`6cfe5ac`) | After (`5f0e889`) |
|---|---|---|
| List an inbox, median | 238 to 240 ms | 5.6 to 6.0 ms |
| Message reaches the other computer after sending, median | 221 to 226 ms | 87 ms |
| Send on this computer, median | 1.2 to 1.3 ms | 1.5 ms |
| Send on this computer with a full history, median | 1.2 to 1.9 ms | 1.5 to 1.6 ms |
| Start a program with `postquay run`, median | 2.3 to 2.4 ms | 3.0 to 3.1 ms |
| Eight senders at once | 1,337 to 1,616 a second | 1,748 to 1,981 a second |
| Send to a server, median | 12.5 to 12.8 ms | 12.7 to 13.0 ms |
| Send to a server, slowest 5% | 15.5 to 16.0 ms | 15.4 to 16.9 ms |
| Idle service, processor | 3.65 to 5.5% | 0.15 to 0.3% |
| Idle service, wake-ups a second | 116 to 118 | 9.8 |
| Idle service connected to a server, processor | 3.6 to 5.65% | 0.3 to 0.4% |
| Idle service connected to a server, wake-ups a second | 125 to 126 | 29 |
| Idle server with two computers, processor | 2.05 to 5.8% | 0 to 0.1% |
| Idle server with two computers, wake-ups a second | 84 to 224 | 1.4 to 1.9 |
| Restart after being killed | 18 to 33 ms | 18 to 35 ms |
| Messages kept after being killed, of 2,800 | 2,800 | 2,800 |
| Disk for each 1,000-byte message | 3.7 to 3.8 KB | 3.9 KB |
| Program size | 27.35 MB | 28.36 MB |
| Service memory, idle | 12 to 16 MB | 12 to 16 MB |
| Server memory | 18 MB | 18 to 19 MB |

Some things cost a little more than before the audit: about 0.2 to 0.3 ms for a single local send, about 0.7 ms to start a program, about 0.15 KB of disk for each message and 1 MB of program size.

## After review cycle 3

Measured on `0202282` in the same way: twice for each version, taking turns, with 2,600 messages in the channel. The computer was a little busier than before (load 4 to 5), which both versions felt.

| What | Before (`6cfe5ac`) | After (`0202282`) |
|---|---|---|
| List an inbox, median | 244 to 245 ms | 5.6 to 5.7 ms |
| Message reaches the other computer after sending, median | 225 ms | 90 to 92 ms |
| Send on this computer, median | 1.3 to 1.4 ms | 1.5 to 1.7 ms |
| Send on this computer with a full history, median | 1.3 to 1.4 ms | 1.5 to 1.7 ms |
| Start a program with `postquay run`, median | 2.3 to 3.1 ms | 3.0 ms |
| Eight senders at once | 1,394 to 1,610 a second | 1,840 to 1,877 a second |
| Send to a server, median | 12.5 to 12.7 ms | 13.0 to 13.1 ms |
| Send to a server, slowest 5% | 15.2 to 16.5 ms | 16.8 ms |
| Idle service, processor | 1.4 to 5.05% | 0.05 to 0.1% |
| Idle service, wake-ups a second | 112 to 116 | 9.8 to 9.9 |
| Idle service connected to a server, processor | 1.55 to 1.75% | 0.1% |
| Idle service connected to a server, wake-ups a second | 125 to 126 | 29 |
| Idle server with two computers, processor | 2.05 to 2.25% | 0 to 0.05% |
| Idle server with two computers, wake-ups a second | 63 to 102 | 1.5 to 1.6 |
| Restart after being killed | 16 to 25 ms | 19 ms |
| Messages kept after being killed, of 2,800 | 2,800 | 2,800 |
| Disk for each 1,000-byte message | 3.7 KB | 3.9 to 4.0 KB |
| Program size | 27.35 MB | 28.29 MB |
| Service memory, idle | 12 to 16 MB | 12 to 17 MB |
| Server memory | 19 MB | 19 MB |

Not in these runs: removing old messages. One batch in a channel of 2,100 messages took about 1,287,000 database steps before the fix of ARCH3-003 and takes about 23,900 now (the unit test counts them). The small costs named after cycle 2 are still there, and a send to a server takes about 0.4 ms longer.

## After review cycle 4

Measured on `9fc80a5`. Other work kept the computer busy this time (load 6 to 10), so single values vary by up to three times, also for the version before the audit. The first five rows are therefore the median and the best of six short runs of each version, taking turns, with 2,400 messages. The others are two full runs of each.

| What | Before (`6cfe5ac`) | After cycle 3 (`0202282`) | Now (`9fc80a5`) |
|---|---|---|---|
| List an inbox | 277 (best 253) ms | 9.0 (6.8) ms | 7.5 (5.9) ms |
| Send on this computer | 1.65 (1.3) ms | 1.9 (1.6) ms | 2.4 (1.8) ms |
| Send on this computer with a full history | 1.7 (1.4) ms | 2.2 (1.8) ms | 2.15 (1.9) ms |
| Eight senders at once | 1,186 (1,509) a second | 1,339 (1,424) a second | 1,145 (1,303) a second |
| Start a program with `postquay run` | 2.75 (2.5) ms | 3.65 (2.9) ms | 3.85 (3.1) ms |
| Message reaches the other computer after sending, median | 225 to 227 ms | | 86 to 90 ms |
| Send to a server, median | 12.5 to 13.4 ms | | 12.9 to 13.3 ms |
| Idle service, processor | 1.5 to 5.3% | | 0.05 to 0.2% |
| Idle service connected to a server, processor | 1.6 to 4.2% | | 0.2 to 0.35% |
| Idle server with two computers, processor | 2.3 to 2.7% | | 0.05% |
| Messages kept after being killed, of 2,800 | 2,800 | | 2,800 |
| Disk for each 1,000-byte message | 3.7 KB | | 4.0 KB |
| Program size | 27.35 MB | 28.29 MB | 28.60 MB |

The place of a message that PQ-083 stores costs a local send about 0.1 to 0.2 ms, going by the best runs. In return an inbox is quick for every mix of agents, which the earlier way was not. Counted in database steps by the unit tests, so without noise: 50 removed files take 49,200 steps instead of 559,200, and one batch of a trim among 2,100 messages, each with a finished action, stays below 42,000 where it took 73,100.

## After review cycle 5

Measured on `f987331`. The first five rows are the median of short runs that take turns with the version before the audit and the one after cycle 4. The others are one full run of each.

| What | Before (`6cfe5ac`) | After cycle 4 | Now (`f987331`) |
|---|---|---|---|
| List an inbox | 250.1 ms | 5.25 ms | 5.3 ms |
| Send on this computer | 1.3 ms | 1.6 ms | 1.65 ms |
| Send on this computer with a full history | 1.4 ms | 1.6 ms | 1.7 ms |
| Eight senders at once | 1,579 a second | 1,676 a second | 1,591 a second |
| Start a program with `postquay run` | 2.7 ms | 3.1 ms | 3.1 ms |
| Message reaches the other computer after sending, median | 226.3 ms | | 93.5 ms |
| Send to a server, median | 12.9 ms | | 12.7 ms |
| Idle service, processor | 3.9% | | 0.05% |
| Idle service, wake-ups a second | 111.8 | | 9.8 |
| Idle service connected to a server, processor | 2.6% | | 0.2% |
| Idle server with two computers, processor | 2.15% | | 0% |
| Restart after being killed | 18.4 ms | | 18.5 ms |
| Messages kept after being killed, of 2,800 | 2,800 | | 2,800 |
| Disk for each 1,000-byte message | 3.7 KB | | 4.0 KB |
| Service memory, idle | 15.3 MB | | 15.8 MB |

## After review cycle 6

Measured on `87ea65c`: the median of four short runs of each version, taking turns. Nothing changed that would show here, so the longer runs were not repeated.

| What | Before (`6cfe5ac`) | After cycle 5 (`f987331`) | Now (`87ea65c`) |
|---|---|---|---|
| List an inbox | 255.7 ms | 5.4 ms | 5.4 ms |
| Send on this computer | 1.35 ms | 1.6 ms | 1.55 ms |
| Send on this computer with a full history | 1.3 ms | 1.6 ms | 1.6 ms |
| Eight senders at once | 1,533 a second | 1,656 a second | 1,659 a second |
| Start a program with `postquay run` | 2.7 ms | 3.0 ms | 2.85 ms |

## After review cycle 7

Measured on `b79b482`: the median of four short runs of each version, taking turns.

| What | Before (`6cfe5ac`) | After cycle 6 | Now (`b79b482`) |
|---|---|---|---|
| List an inbox | 246.8 ms | 5.65 ms | 5.7 ms |
| Send on this computer | 1.3 ms | 1.6 ms | 1.65 ms |
| Send on this computer with a full history | 1.4 ms | 1.7 ms | 1.7 ms |
| Eight senders at once | 1,481 a second | 1,631 a second | 1,635 a second |
| Start a program with `postquay run` | 2.45 ms | 2.85 ms | 2.9 ms |

## After review cycle 10

Measured on `a2d78b5` while other work used the computer, so the runs differ widely (747 to 1,735 messages a second) and these medians are only an indication. They show no difference from cycle 7 beyond that.

| What | Before (`6cfe5ac`) | After cycle 7 | `a2d78b5` |
|---|---|---|---|
| List an inbox | 246.5 ms | 5.9 ms | 6.65 ms |
| Send on this computer | 1.35 ms | 2.0 ms | 1.85 ms |
| Send on this computer with a full history | 1.3 ms | 1.9 ms | 1.95 ms |
| Eight senders at once | 1,432 a second | 1,422 a second | 1,415 a second |
| Start a program with `postquay run` | 2.35 ms | 3.3 ms | 3.3 ms |

After cycles 11, 12 and 13 nothing was measured yet, for the same reason.
