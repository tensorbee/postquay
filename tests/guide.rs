//! F-060 guide drift and self-containment test.
//!
//! The offline guide at `docs/guide/index.html` and the operator reference at
//! `docs/guide/operator-reference.html` must stay honest about the shipped CLI.
//! Every command in a `<code class="cmd">` or `<pre class="cmd">`
//! block is matched against `postquay --help`: the full literal verb path and
//! every flag must exist. A command that names a verb or flag the binary does
//! not accept fails this test, so a guide edit and a CLI edit cannot drift.
//!
//! The test also proves the guide is self-contained: no script, no external
//! stylesheet, font, linked image or `url(http...)`, no `@import`, and no Windows
//! command (S11-O1). Relative links to repository documents are allowed.
//!
//! It runs on every host that can build the client. The `sh -n` installer check
//! is gated to Unix because it invokes the POSIX shell.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, Clone)]
struct Signature {
    path: Vec<String>,
    flags: BTreeSet<String>,
    /// Whether a word may follow the path.
    argument: bool,
    raw: String,
}

const GUIDES: [&str; 3] = [
    "index.html",
    "operator-reference.html",
    "multi-repo-fleet-playbook.html",
];

fn read_guide(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("docs/guide")
        .join(name);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("the F-060 guide must exist at {}: {error}", path.display()))
}

fn help_text() -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_postquay"))
        .arg("--help")
        .output()
        .expect("run postquay --help");
    assert!(
        output.status.success(),
        "postquay --help failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("help is UTF-8")
}

fn is_uppercase_placeholder(token: &str) -> bool {
    let core = token.trim_matches(|c: char| c == '[' || c == ']' || c == '(' || c == ')');
    !core.is_empty()
        && core
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '|')
        && core.chars().any(|c| c.is_ascii_uppercase())
}

fn parse_signature(text: &str) -> Signature {
    let mut path = Vec::new();
    let mut flags = BTreeSet::new();
    let mut building_path = true;
    let mut argument = false;
    if let Some(first) = text.split_whitespace().next() {
        let first = first.trim_matches(|c: char| {
            c == '('
                || c == ')'
                || c == '['
                || c == ']'
                || c == '{'
                || c == '}'
                || c == ','
                || c == ';'
        });
        if first.starts_with('-') {
            path.push(first.to_owned());
        }
    }
    for token in text.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| {
            c == '('
                || c == ')'
                || c == '['
                || c == ']'
                || c == '{'
                || c == '}'
                || c == ','
                || c == ';'
        });
        if trimmed.starts_with('-') {
            // `--one|--two` names two of them.
            let named = trimmed.split('|').filter(|flag| flag.starts_with('-'));
            flags.extend(named.map(str::to_owned));
            building_path = false;
            continue;
        }
        if token.starts_with('[')
            || token.starts_with('(')
            || token.starts_with('<')
            || token.contains(']')
            || token.contains(')')
            || token.contains('>')
        {
            argument |= building_path;
            building_path = false;
            continue;
        }
        if is_uppercase_placeholder(token) {
            argument |= building_path;
            building_path = false;
            continue;
        }
        let mixed_case = token.chars().all(|c| c.is_ascii_alphabetic())
            && token.chars().any(|c| c.is_ascii_uppercase())
            && !token.chars().all(|c| c.is_ascii_uppercase());
        if mixed_case {
            // Inline description such as `agent context --json Read ...`.
            break;
        }
        if building_path && token.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
            path.push(token.to_owned());
        } else {
            argument |= building_path;
            building_path = false;
        }
    }
    Signature {
        path,
        flags,
        argument,
        raw: text.to_owned(),
    }
}

fn signatures(help: &str) -> Vec<Signature> {
    let lines: Vec<&str> = help.lines().collect();
    let mut result = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if let Some(rest) = line.strip_prefix("  postquay ") {
            let mut text = rest.trim().to_owned();
            let mut next = index + 1;
            while next < lines.len() {
                let candidate = lines[next];
                // Signature continuations are indented 32 spaces and begin
                // with a bracket, parenthesis or alternative marker.
                let trimmed = candidate.trim_start();
                let indent = candidate.len() - trimmed.len();
                let shallow_continuation = (16..32).contains(&indent);
                let deep_continuation = indent >= 32
                    && (trimmed.starts_with('(')
                        || trimmed.starts_with('[')
                        || trimmed.starts_with('|'));
                if shallow_continuation || deep_continuation {
                    text.push(' ');
                    text.push_str(trimmed);
                    next += 1;
                } else {
                    break;
                }
            }
            // `postquay agent <command>` would accept any made-up command.
            if !text.contains("<command>") {
                result.push(parse_signature(&text));
            }
            index = next;
        } else {
            index += 1;
        }
    }
    result
}

fn decode_entities(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '&' {
            output.push(c);
            continue;
        }
        let mut entity = String::new();
        while let Some(&next) = chars.peek() {
            if next == ';' {
                chars.next();
                break;
            }
            if entity.len() > 8 {
                break;
            }
            entity.push(next);
            chars.next();
        }
        match entity.as_str() {
            "amp" => output.push('&'),
            "lt" => output.push('<'),
            "gt" => output.push('>'),
            "quot" => output.push('"'),
            "#39" | "apos" => output.push('\''),
            "nbsp" => output.push(' '),
            _ => {
                output.push('&');
                output.push_str(&entity);
                output.push(';');
            }
        }
    }
    output
}

fn strip_tags(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => output.push(c),
            _ => {}
        }
    }
    output
}

fn block_contents(html: &str, tag: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut search = 0;
    while let Some(start) = html[search..].find(&format!("<{tag}")) {
        let start = search + start;
        let Some(tag_end) = html[start..].find('>') else {
            break;
        };
        let tag_end = start + tag_end + 1;
        let attributes = &html[start..tag_end];
        let close = format!("</{tag}>");
        let Some(end) = html[tag_end..].find(&close) else {
            break;
        };
        let end = tag_end + end;
        if attributes.contains("class=\"cmd\"") || attributes.contains("class='cmd'") {
            let raw = &html[tag_end..end];
            blocks.push(decode_entities(&strip_tags(raw)));
        }
        search = end + close.len();
    }
    blocks
}

#[test]
fn a_redirect_does_not_hide_the_commands_after_it() {
    let html = "<pre class=\"cmd\"><b>one</b> --json &lt; one.json\ntwo --json</pre>";
    assert_eq!(
        block_contents(html, "pre"),
        ["one --json < one.json\ntwo --json"]
    );
}

fn shell_tokens(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in line.chars() {
        if escaped {
            current.push(c);
            escaped = false;
            continue;
        }
        if c == '\\' && quote.is_none() {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                current.push(c);
            }
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            continue;
        }
        if c.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn command_lines(html: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut blocks = block_contents(html, "pre");
    blocks.extend(block_contents(html, "code"));
    for block in blocks {
        // Join shell continuations so a multi-line command is one line.
        let mut joined = String::new();
        for raw in block.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("$ ").unwrap_or(line);
            joined = match joined.strip_suffix('\\') {
                Some(before) => format!("{before} {line}"),
                None => line.to_owned(),
            };
            if !joined.ends_with('\\') {
                lines.push(std::mem::take(&mut joined));
            }
        }
        if !joined.is_empty() {
            lines.push(joined);
        }
    }
    lines
}

/// Whether the help shows `--json` outside brackets, so it cannot be left out.
fn needs_json(signature: &Signature) -> bool {
    let mut depth = 0;
    signature.raw.split_whitespace().any(|word| {
        let outside = depth == 0;
        depth += word.matches(['[', '(']).count();
        depth -= word.matches([']', ')']).count().min(depth);
        outside && word == "--json"
    })
}

/// `[--a|--b VALUE]...` as one command that gives all of them, and the first of
/// `one|two`.
fn without_choices(code: &str) -> String {
    let code = code
        .replace("|--", " --")
        .replace(['[', ']', '(', ')'], " ");
    let words = code.split_whitespace().filter(|word| *word != "...");
    let words = words.map(|word| word.split('|').next().unwrap_or(word));
    words.collect::<Vec<_>>().join(" ")
}

fn command_paths(html: &str, help: &str) -> Vec<Vec<String>> {
    let sigs = signatures(help);
    let mut matched = Vec::new();
    for line in command_lines(html) {
        let mut tokens = shell_tokens(&line);
        // `runuser -u NAME -- postquay ...` runs it as another account.
        if tokens.first().is_some_and(|word| word == "runuser")
            && let Some(end) = tokens.iter().position(|word| word == "--")
        {
            tokens.drain(..=end);
        }
        // `NAME=value` in front sets a variable for this command.
        let variables = tokens.iter().take_while(|word| {
            word.split_once('=').is_some_and(|(name, _)| {
                !name.is_empty() && name.chars().all(|c| c.is_ascii_uppercase() || c == '_')
            })
        });
        let variables = variables.count();
        tokens.drain(..variables);
        // The fleet playbook enters each checkout before configuring it.
        if tokens.first().is_some_and(|word| word == "cd")
            && tokens.get(2).is_some_and(|word| word == "&&")
        {
            tokens.drain(..=2);
        }
        let program = tokens.first().and_then(|word| word.rsplit('/').next());
        if program != Some("postquay") {
            continue;
        }
        let mut args: Vec<String> = tokens.into_iter().skip(1).collect();
        if matches!(args.as_slice(), [run, executable, ..] if run == "run" && executable == "postquay")
        {
            // The nested command is the CLI used by the approved workspace session.
            args.drain(..2);
        }
        let separator = args
            .iter()
            .position(|token| token == "--")
            .unwrap_or(args.len());
        let head = &args[..separator];
        let flags: BTreeSet<String> = head
            .iter()
            .filter(|token| token.starts_with('-'))
            .map(|token| token.trim_end_matches(',').to_owned())
            .collect();

        let mut best: Option<&Signature> = None;
        let mut prefix_seen = false;
        for signature in &sigs {
            if signature.path.len() > head.len() {
                continue;
            }
            let path_matches = signature
                .path
                .iter()
                .zip(head.iter())
                .all(|(expected, actual)| expected == actual);
            let word = head.get(signature.path.len()).is_some_and(|next| {
                next.chars().all(|c| c.is_ascii_lowercase() || c == '-') && !next.starts_with('-')
            });
            if !path_matches || (word && !signature.argument) {
                continue;
            }
            prefix_seen = true;
            if flags.is_subset(&signature.flags)
                && (flags.contains("--json") || !needs_json(signature))
                && best.is_none_or(|current| signature.path.len() > current.path.len())
            {
                best = Some(signature);
            }
        }

        match best {
            Some(signature) => matched.push(signature.path.clone()),
            None if prefix_seen => {
                panic!(
                    "guide command `{line}` uses an unknown flag or lacks --json; known flags are {:?}",
                    sigs.iter()
                        .filter(|signature| signature
                            .path
                            .iter()
                            .zip(head.iter())
                            .all(|(a, b)| a == b))
                        .map(|signature| (&signature.raw, &signature.flags))
                        .collect::<Vec<_>>()
                );
            }
            None => panic!(
                "guide command `{line}` names an unknown verb path; postquay --help has no matching command"
            ),
        }
    }
    matched
}

fn assert_no_external_resources(html: &str) {
    let lower = html.to_ascii_lowercase();
    assert!(
        !lower.contains("<script"),
        "the guide must not contain <script>"
    );
    assert!(!lower.contains("@import"), "the guide must not use @import");
    assert!(
        !lower.contains("url(http"),
        "the guide must not load a remote url() asset"
    );
    assert!(
        !lower.contains("@font-face"),
        "the guide must not embed an external font"
    );
    // Screenshots are inside the file, so it still works offline.
    for image in lower.split("<img").skip(1) {
        let tag = image.split('>').next().unwrap_or_default();
        assert!(
            tag.contains("src=\"data:image/webp;base64,") && tag.contains("alt=\""),
            "every guide picture must be embedded and described"
        );
    }
    // Every href/src that appears must be relative, a fragment, or a data URI
    // that cannot be a remote load.
    for attribute in ["href=", "src="] {
        let mut search = 0;
        while let Some(start) = lower[search..].find(attribute) {
            let start = search + start + attribute.len();
            let rest = &lower[start..];
            let quote = rest.chars().next().unwrap_or(' ');
            if quote != '"' && quote != '\'' {
                search = start;
                continue;
            }
            let value_start = start + 1;
            let value_end = lower[value_start..]
                .find(quote)
                .map(|offset| value_start + offset)
                .unwrap_or(lower.len());
            let value = &lower[value_start..value_end];
            assert!(
                !value.starts_with("http://") && !value.starts_with("https://"),
                "the guide must not load an external resource: {value}"
            );
            search = value_end + 1;
        }
    }
    // Picture bytes are not words: "pwsh" can turn up in them by chance.
    let words: String = lower
        .split("base64,")
        .enumerate()
        .map(|(index, part)| match (index, part.find('"')) {
            (0, _) | (_, None) => part,
            (_, Some(end)) => &part[end..],
        })
        .collect();
    for term in [
        "install.ps1",
        "powershell",
        "pwsh",
        "cmd.exe",
        ".exe",
        "winget",
        "choco",
        "setx",
        "%localappdata%",
        "programdata",
        "system32",
    ] {
        assert!(
            !words.contains(term),
            "the guide must not contain a Windows command term: {term}"
        );
    }
}

#[test]
fn a_command_that_does_not_exist_is_noticed() {
    let help = help_text();
    let block = |command: &str| format!("<pre class=\"cmd\">{command}</pre>");
    for command in [
        "postquay agent bogus --json",
        "postquay web bogus",
        "postquay agent claim \\\n  SYNTHETIC --json\npostquay agent bogus --json",
        "runuser -u postquay -- postquay server set-up",
        "runuser -u postquay -- /usr/local/bin/postquay server set-up",
        "POSTQUAY_HOME=\"$HOME/x\" postquay web bogus",
        // It exists, and it is refused without --json.
        "postquay agent claim SYNTHETIC",
    ] {
        let html = block(command);
        let checked = std::panic::catch_unwind(|| command_paths(&html, &help));
        assert!(checked.is_err(), "{command}");
    }
    let paths = command_paths(&block("postquay agent claim \\\n  SYNTHETIC --json"), &help);
    assert_eq!(paths, [["agent", "claim"]]);
}

#[test]
fn guide_commands_match_the_real_cli_and_the_files_are_self_contained() {
    let help = help_text();
    let mut found: BTreeSet<Vec<String>> = BTreeSet::new();
    for name in GUIDES {
        let html = read_guide(name);
        assert!(
            html.to_ascii_lowercase().contains("<!doctype html>"),
            "{name} must be a complete HTML document"
        );
        assert!(
            html.contains("@media print"),
            "{name} must carry a print stylesheet"
        );
        assert!(
            html.contains("class=\"toc\"") || html.contains("id=\"toc\""),
            "{name} must have a table of contents"
        );
        // The one Windows statement is allowed; a Windows command is not.
        assert!(
            html.contains("Windows is not supported in this release"),
            "{name} must state the S11-O1 Windows boundary"
        );
        assert_no_external_resources(&html);

        let paths = command_paths(&html, &help);
        let minimum_commands = if name == "multi-repo-fleet-playbook.html" {
            20
        } else {
            40
        };
        assert!(
            paths.len() >= minimum_commands,
            "{name} should carry a substantial set of copyable commands, found {}",
            paths.len()
        );
        found.extend(paths);
    }

    let required: &[&[&str]] = &[
        &["--version"],
        &["serve"],
        &["backup", "create"],
        &["backup", "restore"],
        &["backup", "deletions"],
        &["connect"],
        &["here"],
        &["run"],
        &["web"],
        &["server", "setup"],
        &["server", "invite"],
        &["server", "key", "create"],
        &["server", "approve"],
        &["project", "create"],
        &["project", "grant"],
        &["coordinator", "configure"],
        &["role", "claim"],
        &["lock", "acquire"],
        &["lock", "reclaim"],
        &["sequence", "create"],
        &["agent", "sequence", "take"],
        &["agent", "sync-check"],
        &["agent", "approval", "request"],
        &["profile", "list"],
        &["channel", "create"],
        &["channel", "join"],
        &["bind"],
        &["channel", "start"],
        &["channel", "stop"],
        &["service", "inspect"],
        &["task", "create"],
        &["task", "resume"],
        &["preferences", "list"],
        &["review", "list"],
        &["review", "show"],
        &["doctor"],
        &["service", "start"],
        &["service", "install-at-login"],
        &["self", "update"],
        &["self", "rollback"],
        &["self", "snapshot"],
        &["uninstall"],
        &["session", "launch"],
        &["agent", "context"],
        &["agent", "send"],
        &["agent", "reply"],
        &["agent", "resolve"],
        &["agent", "inbox"],
        &["agent", "thread"],
        &["agent", "wait"],
        &["agent", "receipt"],
        &["skills", "install"],
        &["wake", "configure"],
        &["legacy", "inventory"],
        &["legacy", "import"],
        &["legacy", "cutover", "freeze"],
        &["legacy", "cutover", "rollback-export"],
        &["channel", "status"],
        &["queue", "list"],
        &["sync", "status"],
    ];
    for path in required {
        let path: Vec<String> = path.iter().map(|part| (*part).to_owned()).collect();
        assert!(
            found.contains(&path),
            "the guides must show a copyable `postquay {}` command",
            path.join(" ")
        );
    }
}

#[cfg(unix)]
#[test]
fn installer_snippets_are_posix_sh() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packaging/install.sh");
    let output = Command::new("sh")
        .arg("-n")
        .arg(&script)
        .output()
        .expect("run sh -n");
    assert!(
        output.status.success(),
        "packaging/install.sh must parse under POSIX sh: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    for name in GUIDES {
        let commands = command_lines(&read_guide(name))
            .join("\n")
            .to_ascii_lowercase();
        for bash_only in ["[[ ", "function ", "local ", "let ", "pipefail"] {
            assert!(
                !commands.contains(bash_only),
                "{name} must not show Bash-only syntax in a command: {bash_only}"
            );
        }
    }
    assert!(
        read_guide("operator-reference.html").contains("sh packaging/install.sh"),
        "the operator reference must show the POSIX installer entry point"
    );
}

/// An agent follows its skill to the letter, so a command or flag that does not
/// exist stops it.
/// The commands somebody copies from the other documents.
#[test]
fn documents_show_only_commands_that_work() {
    let help = help_text();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = ["README.md", "deploy/README.md", "deploy/rollback.md"]
        .map(|name| root.join(name))
        .to_vec();
    for entry in fs::read_dir(root.join("docs")).expect("docs") {
        let path = entry.expect("entry").path();
        if path.extension().is_some_and(|kind| kind == "md") {
            files.push(path);
        }
    }
    let mut checked = 0;
    for path in files {
        let text = fs::read_to_string(&path).expect("document");
        let mut commands = Vec::new();
        for block in text.split("```").skip(1).step_by(2) {
            // The first line names the language. One without is a drawing.
            if let Some(("console" | "sh", block)) = block.split_once('\n') {
                commands.push(block);
            }
        }
        // The text names commands too. One with an option is a whole one.
        let deploy = path.starts_with(root.join("deploy"));
        let prose = text.split("```").step_by(2);
        let inline = prose.flat_map(|prose| prose.split('`').skip(1).step_by(2));
        let inline: Vec<String> = inline
            .filter(|code| code.contains("postquay ") && code.contains(" --"))
            // The pilot asks for one that does not exist.
            .filter(|code| !code.contains("unknown-verb"))
            .map(without_choices)
            .collect();
        commands.extend(inline.iter().map(String::as_str));
        let before = checked;
        for command in commands {
            let command = command
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            checked += command_paths(&format!("<pre class=\"cmd\">{command}</pre>"), &help).len();
        }
        assert!(!deploy || checked >= before + 3, "{}", path.display());
    }
    assert!(checked >= 30, "{checked}");
}

#[test]
fn skills_name_only_commands_that_exist() {
    let help = help_text();
    let signatures = signatures(&help);
    for name in ["postquay", "postquay-coordinator"] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("skills/{name}/SKILL.md"));
        let text = fs::read_to_string(path).expect("skill");
        let commands: Vec<_> = text
            .split('`')
            .skip(1)
            .step_by(2)
            .filter_map(|code| code.strip_prefix("postquay "))
            .collect();
        assert!(commands.len() >= 3, "{name}");
        if name == "postquay-coordinator" {
            // Nobody holds the role of a new channel, so there is nobody to ask.
            for needed in ["request", "release"] {
                let needed = format!("agent transition {needed} --json");
                assert!(commands.contains(&needed.as_str()), "{needed}");
            }
        }
        for command in commands {
            let used = parse_signature(command);
            let known = signatures
                .iter()
                .any(|known| known.path == used.path && used.flags.is_subset(&known.flags));
            assert!(known, "{name}: `postquay {command}` does not exist");
        }
    }
}
