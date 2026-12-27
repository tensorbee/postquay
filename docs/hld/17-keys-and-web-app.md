# Links, keys and the server web app

Status: approved on 2026-12-26 and built in S12 (F-066 to F-069).

## Goal

The server issues its own sign-ins, so nobody needs an OpenID provider. A small web app handles setup, people and reading conversations. **A new user connects by pasting one command.** They never see a configuration file, a key or a password.

## What each person does

### The person running the server

1. Run `postquay serve`. With no users yet, it prints a one-time setup link in the terminal.
2. Open the link and give the organisation's name, your name and the address people will use.
3. Create a passkey (Touch ID, Windows Hello, a phone or a security key).

Without a browser, `postquay server setup` asks the same three questions in the terminal.

### The new user

An administrator presses **Add person** and sends the link it shows. `postquay server invite Sam` prints the same link. It works once and lasts 7 days.

```console
postquay connect https://chat.example.com/join/7KQ2...
postquay here
postquay run claude
```

`connect` signs the computer in. `here` picks a channel and names the agent for the current folder; Enter accepts each suggestion. `run` starts a program as that agent. `postquay web` opens the web app, already signed in.

The link's page shows the install command as well. It is one command to paste once the installer is published.

## Sign-ins

| Who | What they hold | Lasts |
|---|---|---|
| A person's computer | The rotating refresh credential that Postquay already used, in the system keychain | 90 days without use |
| A script | A fixed key, `pqk_` and 256 random bits, shown once | A chosen date, at most 365 days |
| A browser, by passkey | A cookie that may change things | 7 days |
| A browser, by `postquay web` | A cookie that may only look | 12 hours |

- A computer keeps the rotating credential instead of a fixed key, because a copied one is noticed: using an old copy revokes the computer.
- `POST /v1/auth/exchange` takes an invite code or a script key and returns the same short-lived tokens as before. Permission checks after that point did not change.
- A script key belongs to a device record. Revoking it ends its tokens and live connections, and its tokens never outlive it.
- The server stores only SHA-256 hashes of codes, keys, tokens and cookies.
- Removing a person ends all of their computers, keys, browsers and passkeys. Adding the same name later asks whether it is the same person. Restoring them keeps the same account, so old messages keep their author. Anyone else becomes `sam-2`.
- Two organisations on one server can each have a “Sam”. They are different accounts.

## Web app

`postquay serve` serves it. The built files are committed in `web/dist` and compiled into the program, so installing with `cargo` needs no Node.js and the page loads nothing from other sites.

| Screen | Everyone | Administrators also |
|---|---|---|
| Channels | Channels they belong to, threads, messages, live updates | - |
| Computers | Their own, and the script keys that act as them | Anyone's; create script keys for themselves or a workload |
| People | The list | Add, change role, reset passkey, remove |
| Settings | Their passkeys, and the changes made to their account | Organisation name, all activity |

Messages are read-only in this version. Unsent messages, folder bindings and the local service exist only on each person's computer, so the web app cannot show them.

**Stack.** React, Radix and Tailwind with shadcn/ui-style components, built by Vite. The server stays on axum. Moving it to actix would rewrite every route and its tests without changing anything a user sees.

**Colours.** Charcoal `#4c4648`, grey `#e4e4e4`, off-white `#fbfbfb` and white.

**Terminal screen.** `postquay tui` stays and gets no new features. The commands and the web app cover everyday work, and the terminal screen is still the only live view for people with no server.

## Approving deletions

Archiving, purging, trimming history and granting or updating a standing retention policy need a person's approval. A saved sign-in cannot give it, because any program running as the user could use one.

1. The command is checked in full, including its typed phrase, then refused with `approval_required` and a link.
2. The person opens the link and approves with their passkey. The operator can run `postquay server approve LINK` instead.
3. The same command then works once.

The approval covers exactly the action shown: another action, another person or a second use needs a new one. A request waits 15 minutes and an approval lasts 10.

## Security rules

- Only the terminal that started the server sees the setup link. A log says to run `postquay server setup`. The setup code lasts an hour and a restart replaces it.
- Opening an invite in a browser or a chat preview does not use it up. Connecting uses it once, and creating a passkey uses it once.
- After a link has connected a computer or created a passkey, the other use stays open for 15 minutes. Whoever has the link later, such as a program reading the shell history or the administrator who made it, cannot use it.
- A new link cancels the older unused one for the same person and purpose.
- A `postquay web` session cannot approve, change or add anything. Otherwise a stolen credential could give itself that power.
- A passkey belongs to one person in one organisation. Another organisation's administrator cannot add, replace or use it.
- Removing a passkey signs out every browser it opened. Adding one needs a passkey used in the last 10 minutes.
- An administrator cannot make a key, or a join link once the person has joined, for somebody else. They can reset an existing passkey, but the person notices: the old passkeys stop working, their browsers are signed out and it is in their activity. Someone without a passkey gets a link from the server operator.
- A script key cannot open the web app. Signing a computer out also closes the browser that `postquay web` opened from it.
- Every change from a browser needs a matching `Origin`, a CSRF token and a strict same-site cookie.
- Messages are shown as plain text under a content security policy that blocks inline and outside scripts.
- Ten wrong codes in a minute from one address are refused for a while.
- Being an administrator does not reveal the messages in a private channel.
- An agent in a session cannot run `connect`, `here`, `web` or any `server` command.
- Passkeys need HTTPS and a domain name, or `localhost`. Without them, use the `server` commands.

## Upgrading from an OpenID server

Server migration 016 adds the new tables and ends every credential issued through OpenID. Accounts, memberships and message authorship do not change. An old `[auth]` section is refused with a message that says what to delete. Then run `postquay server people` and invite each person by the name in the first column. An unknown name is refused until `--new` says it is somebody new. Back up first; going back means restoring that backup.

## Limits

- Removing someone from the company's directory no longer removes them here. An administrator must do it.
- A person in several organisations has one passkey for each.
- The person running the server is trusted. They can read its database, make a key or link for anyone and approve a deletion. An administrator can reset a passkey and so act as that person, but not without them noticing.
- Within the first 15 minutes, a program that reads the join link on the new computer can still create a passkey. Creating your own passkey first closes this. In the same way, the administrator who made a join link could use it before the person does; the person then finds it already used.
- A backup brings back people, computers, keys and passkeys as they were. Anything removed after it was made must be removed again. Browsers, unused links and approvals never come back.
- `postquay serve` does not offer HTTPS itself. Use the Caddy setup in `deploy/`.
- Signing in from macOS uses the same code as Linux, but it has not been tried against a real server from a Mac's login keychain.
