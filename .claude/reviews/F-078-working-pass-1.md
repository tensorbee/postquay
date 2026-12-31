# F-078 working review, pass 1

Reviewed the optional stdio MCP bridge from `698cb0e`. It requires the inherited approved session before serving JSON-RPC, negotiates a supported protocol and forwards scoped memory operations to the daemon. It shares checkout annotation with the CLI and returns the task data without the session envelope. Unsupported methods and malformed input receive bounded errors. Daemon authorisation runs again on every tool call.

The local integration test checked SCM-aware resume and append parity with the CLI, the original receipt on an identical CLI retry, refusal of a task in another approved workspace, and an unbound subprocess launched after its session descriptor and broker address were removed. The two-home loopback case read the same confirmed remote records through CLI and MCP, saved an offline MCP update and settled its original receipt after daemon interruption. The revised guides passed the six command and shell checks.

A native Pi 1.12.0 run on Linux used the project’s stdio configuration and an approved workspace. Pi loaded the tools, resumed and appended through MCP, and received the expected refusal for the unrelated task. Its explicit CLI path also passed with the bridge disabled. The installed OpenCode and Oh My Pi versions used their verified CLI fallback after their attempted MCP configurations failed to expose the tools. Other native MCP configurations were not exercised.

Verdict: clean
