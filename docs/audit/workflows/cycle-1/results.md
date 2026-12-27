| Area | Step | Result | Time | Detail |
|---|---|---|---|---|
| CLI local | set up folder api | pass | 801 ms |  |
| CLI local | set up folder web | pass | 434 ms |  |
| CLI local | send a question | pass | 16 ms |  |
| CLI local | sending it twice gives one message | pass |  |  |
| CLI local | the other agent finds it | pass | 9 ms |  |
| CLI local | reply | pass | 8 ms |  |
| CLI identity | a made-up sender name is refused | pass |  | reserved_field |
| CLI errors | agent command outside a session is refused | pass |  |  |
| CLI help and errors | postquay | pass |  | exit 2: postquay run PROGRAM [ARGS] Start an agent in this folder, for example postquay run claude. postquay web [--print] Open your team's web page in the br |
| CLI help and errors | postquay --help | pass |  | exit 0: the writer are up, and exposes public health routes plus the auth routes (/v1/auth/exchange, /v1/auth/refresh, /v1/auth/logout), the web app, the auth |
| CLI help and errors | postquay here --help | pass |  | exit 0: postquay here Set up this folder: pick a channel and name its agent. postquay here [--channel NAME] [--agent NAME] [--profile NAME] [--local] [--yes]  |
| CLI help and errors | postquay server --help | pass |  | exit 0: postquay server setup [--organisation NAME --name NAME --address URL] Answer three questions, or give the answers here, and get your first link. postq |
| CLI help and errors | postquay inbxo | pass |  | exit 2: Unsupported command. Run postquay --help for supported commands. (unsupported_command) |
| CLI help and errors | postquay bind | pass |  | exit 2: postquay bind PATH --channel NAME --agent AGENT [--profile NAME] Bind a workspace root to a channel and agent. |
| CLI help and errors | postquay channel start nosuch | pass |  | exit 2: The channel does not exist. (unknown_channel) |
| CLI help and errors | postquay connect nonsense | pass |  | exit 2: Paste the whole link you were given: postquay connect https://SERVER/join/CODE (invalid_connect_args ) |
| CLI help and errors | postquay doctor | pass |  | exit 0: binary: ok version 0.1.0; release source; target aarch64-unknown-linux-gnu; protocol 1.1 install: ok source install (no managed install record) state: |
| CLI errors | run in a folder that is not set up | pass |  | This folder is not set up yet. Run: postquay here (unknown_binding) |
| CLI team | sam joins with one command | pass | 808 ms |  |
| CLI team | maya joins with one command | pass | 841 ms |  |
| CLI errors | a used link is refused | pass |  | This link can only set up signing in now. Open it in your browser. (invite_consumed) |
| CLI team | send to another computer | pass | 21 ms |  |
| CLI team | the sender can read their own message | pass | 225 ms |  |
| CLI team | it arrives there | pass | 10 ms | includes starting a session |
| CLI team | answer it | pass |  |  |
| CLI team | the answer comes back | pass | 232 ms |  |
| TUI | opens and shows the channel | pass | 136 ms |  |
| TUI | shows the question and answer | pass |  |  |
| TUI | ? lists the keys | pass | 1 ms |  |
| TUI | resize to 86x24 | pass |  |  |
| TUI | resize to 60x20 | pass |  |  |
| TUI | resize to 40x12 | pass |  |  |
| TUI | resize to 20x5 | pass |  |  |
| TUI | resize to 160x50 | pass |  |  |
| TUI | resize to 100x30 | pass |  |  |
| TUI | c opens coordinator, Esc returns | pass |  |  |
| TUI | h opens handover, Esc returns | pass |  |  |
| TUI | t opens transfer, Esc returns | pass |  |  |
| TUI | j opens join, Esc returns | pass |  |  |
| TUI | v opens leave, Esc returns | pass |  |  |
| TUI | l opens detach, Esc returns | pass |  |  |
| TUI | z opens history, Esc returns | pass |  |  |
| TUI | w opens wake, Esc returns | pass |  |  |
| TUI | y opens lifecycle, Esc returns | pass |  |  |
| TUI | , opens updates, Esc returns | pass |  |  |
| TUI | says the server is away | pass |  |  |
| CLI offline | without allow_queue it is refused with the reason | pass |  | remote_unavailable |
| CLI offline | send while the server is away | pass | 10 ms | {"allow_queue": true, "created_at": null, "expires_at": "2026-12-28T11:41:10Z", "generation": 1, "kind": null, "message_id": "218ac461-0ce8-4625-b31d-b926f3525461", "operation_id": "bdb097d7-e3b7-4e26-825e-4e39d9ae943c", "parent_id": null, "queued_at": "2026-12-27T11:41:10Z", "recipient_id": null, "null |
| CLI offline | it is delivered once the server is back | pass | 2263 ms |  |
| CLI offline | delivered exactly once | pass |  |  |
| TUI | Q closes it and restores the terminal | pass |  | exit 0 |
| CLI recovery | stop the service | pass |  | { "context": { "service": "local" }, "data": { "installed_at_login": false, "manual_stop": true, "paused": false, "state": "stopped" }, "ok": true, "request_id" |
| CLI recovery | a command while it is stopped explains what to do | pass |  | The local service is not running. Start it with `postquay service start`, or run `postquay here` in your project folder. (service_unavailable) |
| CLI recovery | run starts it again with messages kept | pass | 114 ms |  |
| CLI access | a removed person cannot send | pass |  | account_disabled |
| CLI access | a removed person is told so | pass | 24286 ms |  |
| CLI access | their message does not reach anyone | pass |  |  |
