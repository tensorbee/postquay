# Links, keys and the server web app

Status: approved on 2026-12-26 and built in S12 (F-066 to F-069). Passwords were added on 2026-12-27.

## Goal

The server issues its own sign-ins, so nobody needs an OpenID provider. A small web app handles setup, people and reading conversations. **A new user connects by pasting one command.** They never see a configuration file or a key, and choose a password or a passkey only for the web app. Both are kept on this server; no outside service is involved.

## What each person does

### The person running the server

1. Run `postquay serve`. With no users yet, it prints a one-time setup link in the terminal.
2. Open the link and give the organisation's name, your name and the address people will use.
3. Choose a password, or create a passkey (Touch ID, Windows Hello, a phone or a security key).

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
| A browser, by password or passkey | A cookie that may change things | 7 days |
| A browser, by `postquay web` | A cookie that may only look | 12 hours |

- A computer keeps the rotating credential instead of a fixed key, because a copied one is noticed: using an old copy revokes the computer. The one exception is a renewal whose answer was lost. For an hour the old credential works again, as long as nobody has used the new one.
- `POST /v1/auth/exchange` takes an invite code or a script key and returns the same short-lived tokens as before. Permission checks after that point did not change.
- A script key belongs to a device record. Revoking it ends its tokens and live connections, and its tokens never outlive it.
- The server stores only SHA-256 hashes of codes, keys, tokens and cookies, and Argon2id hashes of passwords.
- Removing a person ends all of their computers, keys, browsers, passkeys and their password. Adding the same name later asks whether it is the same person. Restoring them keeps the same account, so old messages keep their author. Anyone else becomes `sam-2`.
- Two organisations on one server can each have a “Sam”. They are different accounts.

## Passwords

A password does everything a passkey does: it signs a browser in, makes changes and approves deletions. People choose one from their link, and can add a passkey later in Settings, or the other way round.

- The sign-in name is the short name, such as `sam-lee`. The display name works too.
- A password has at least 12 characters. One made mostly of a common word or the person's or organisation's name is refused. There are no rules about symbols, and passwords do not expire.
- Each password belongs to one person in one organisation. If one name and password open several organisations, the page asks which.
- The stored form is Argon2id (19 MiB, 2 passes) with a random salt for each password. The server works out at most two at a time, off the thread that writes messages, so sign-ins cannot fill its memory or hold up agents.
- Ten wrong passwords for one person within 15 minutes stop password sign-in for that person until the 15 minutes end, wherever the guesses come from. Browsers that are already signed in and passkeys keep working, and a reset link lets the person back in at once. A name that does not exist gets the same answers and takes as long.
- Changing a password needs the current one and signs out the person's other browsers, including those that `postquay web` opened. Their computers stay connected and can open a new one. Someone with only a passkey can set a password within 10 minutes of using it.
- There is no email, so a forgotten password needs a reset link from an administrator or from `postquay server reset NAME`.

## Web app

`postquay serve` serves it. The built files are committed in `web/dist` and compiled into the program, so installing with `cargo` needs no Node.js and the page loads nothing from other sites.

| Screen | Everyone | Administrators also |
|---|---|---|
| Channels | Channels they belong to, threads, messages, live updates | - |
| Computers | Their own, and the script keys that act as them | Anyone's; create script keys for themselves or a workload |
| People | The list | Add, change role, reset sign-in, remove |
| Settings | Their password and passkeys, and the changes made to their account | Organisation name, all activity |

Messages are read-only in this version. Unsent messages, folder bindings and the local service exist only on each person's computer, so the web app cannot show them.

**Stack.** React, Radix and Tailwind with shadcn/ui-style components, built by Vite. The server stays on axum. Moving it to actix would rewrite every route and its tests without changing anything a user sees.

**Look.** The web app follows tensorbee.io: warm paper `#f3f0eb`, near-black text `#292622`, brown `#57463a` for buttons and the current page, and DM Sans. Every page credits TENSORBEE with its mark and a link to tensorbee.io.

**Terminal screen.** `postquay tui` stays and gets no new features. The commands and the web app cover everyday work, and the terminal screen is still the only live view for people with no server.

## Approving deletions

Archiving, purging, trimming history and granting or updating a standing retention policy need a person's approval. A saved sign-in cannot give it, because any program running as the user could use one.

1. The command is checked in full, including its typed phrase, then refused with `approval_required` and a link.
2. The person opens the link and approves with their password or passkey, even if they are already signed in. The operator can run `postquay server approve LINK` instead.
3. The same command then works once.

The approval covers exactly the action shown: another action, another person or a second use needs a new one. A request waits 15 minutes and an approval lasts 10.

## Security rules

- Only the terminal that started the server sees the setup link. A log says to run `postquay server setup`. The setup code lasts an hour and a restart replaces it.
- Opening an invite in a browser or a chat preview does not use it up. Connecting uses it once, and choosing a password or creating a passkey uses it once.
- After a link has connected a computer or set up signing in, the other use stays open for 15 minutes. Whoever has the link later, such as a program reading the shell history or the administrator who made it, cannot use it.
- A new link cancels the older unused one for the same person and purpose.
- A `postquay web` session cannot approve, change or add anything. Otherwise a stolen credential could give itself that power.
- A passkey or password belongs to one person in one organisation. Another organisation's administrator cannot add, replace or use it.
- Removing a passkey signs out every browser it opened. Adding one needs a sign-in, or the password again, in the last 10 minutes. So does making a link for a computer or a person, or a script key, making somebody an administrator and turning a person on again, because a browser that somebody left open must not hand out a lasting way in. The last way to sign in cannot be removed.
- An administrator cannot make a key, or a join link once the person has joined, for somebody else. They can reset how someone signs in, but the person notices: the old password and passkeys stop working, their browsers are signed out and it is in their activity. Someone who never set up signing in gets a link from the server operator.
- A script key cannot open the web app. Signing a computer out also closes the browser that `postquay web` opened from it.
- Every change from a browser needs a matching `Origin`, a CSRF token and a strict same-site cookie.
- Messages are shown as plain text under a content security policy that blocks inline and outside scripts.
- After ten wrong codes or passwords in a minute from one address, that address is refused for a while.
- Being an administrator does not by itself reveal the messages in a private channel. An administrator of the organisation who knows the channel can invite people to it, themselves included. Its members see the invitation and who joined.
- An agent in a session cannot run `connect`, `here`, `web` or any `server` command.
- Passkeys need HTTPS and a domain name, or `localhost`. Passwords also work on an HTTPS address that is only a number. The page warns when the connection is not encrypted.

## Upgrading from an OpenID server

Server migration 016 adds the new tables and ends every credential issued through OpenID. Accounts, memberships and message authorship do not change. An old `[auth]` section is refused with a message that says what to delete. Server migration 017 adds passwords and changes nothing else. Then run `postquay server people` and invite each person by the name in the first column. An unknown name is refused until `--new` says it is somebody new. Back up first; going back means restoring that backup.

## Limits

- Removing someone from the company's directory no longer removes them here. An administrator must do it.
- A person in several organisations has a separate password and passkeys for each.
- The person running the server is trusted. They can read its database, make a key or link for anyone and approve a deletion. An administrator can reset how someone signs in and so act as that person, but not without them noticing.
- Within the first 15 minutes, a program that reads the join link on the new computer can still set up signing in. Doing it yourself first closes this. In the same way, the administrator who made a join link could use it before the person does; the person then finds it already used.
- A backup brings back people, computers, keys, passwords and passkeys as they were. Keep backups private: someone who has one can try to guess weak passwords from it. Anything removed after it was made must be removed again. Browsers, unused links and approvals never come back.
- The question for a recent sign-in protects the browser only. The administrator routes for programs (`/v1/admin/members`) take the saved sign-in of an administrator's computer or a script key, and can make somebody an administrator or turn a person on again. Such a change is in the activity list, and it stays after that computer is disconnected. If an administrator's computer was in the wrong hands, look through the list of people as well.
- `postquay serve` does not offer HTTPS itself. Use the Caddy setup in `deploy/`.
- Signing in from macOS uses the same code as Linux, but it has not been tried against a real server from a Mac's login keychain.
