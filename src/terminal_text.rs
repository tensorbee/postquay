//! Sanitize untrusted text before displaying it on a terminal.

/// Escape terminal controls and bound the visible length of untrusted text.
pub fn sanitize(text: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    for character in text.chars() {
        if count >= limit {
            out.push('…');
            break;
        }
        match character {
            '\n' | '\r' | '\t' => {
                out.push(' ');
                count += 1;
            }
            character if controls_the_screen(character) => {}
            character => {
                out.push(character);
                count += 1;
            }
        }
    }
    out
}

/// The same for a text of several lines, such as code. Also tells whether
/// something was left out at the end.
pub fn sanitize_lines(text: &str, limit: usize) -> (String, bool) {
    let cut = text.chars().nth(limit).is_some();
    let kept: String = text.chars().take(limit).collect();
    let lines: Vec<String> = kept
        .lines()
        .map(|line| sanitize(&line.replace('\t', "    "), usize::MAX))
        .collect();
    (lines.join("\n"), cut)
}

/// Whether a terminal may act on this character instead of showing it.
pub fn controls_the_screen(character: char) -> bool {
    character.is_control() || is_bidi_control(character)
}

fn is_bidi_control(character: char) -> bool {
    matches!(
        character,
        '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}
