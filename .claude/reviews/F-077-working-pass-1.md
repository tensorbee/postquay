# F-077 working review, pass 1

Reviewed the seven-host project installer and common task-memory skill against S15 base `022a737`. Grok Build and Pi have separate managed roots and installer selections. Antigravity and OpenCode keep the shared root, and Oh My Pi retains its existing root. Project scope and manifest ownership use the existing path. The updated skill separates authorised team updates from local drafts and describes the manual offline and checkpoint paths.

Controlled runs on Linux x86-64 used Pi 1.12.0, Oh My Pi 19.9.1, OpenCode 2.5.1 and Grok Build 1.0.122 with a synthetic model on loopback. Each read the installed skill, resumed the requested task, saved an explicit decision and received `not_found` for a task in a separate approved workspace. Pi loaded its own project skill after project trust. OpenCode used its skill tool. Grok Build used the explicit project file reader in headless mode. Pi and Oh My Pi also committed an explicitly staged summary from an opt-in `agent_end` callback after a normal turn. The other tested hosts use the explicit fallback in this pass.

Antigravity 1.6.5 completed native ACP initialization in a disposable home, then required authentication to open a conversation. Its managed installation passed and the native conversation, checkpoint and save path remain unverified. This pass did not exercise native macOS or Windows or provider traffic.

All 29 skill tests, 38 CLI tests and six guide tests passed. The guides describe the verified discovery roots, startup through the approved session and the copyable Pi and Oh My Pi checkpoint configuration.

Verdict: clean
