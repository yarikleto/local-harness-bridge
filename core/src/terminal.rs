//! Lines for the person at the terminal, on stderr.
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::time::timeout;

/// A reader of stderr that does not keep up must not delay the exit code for longer.
const NOTICE_LIMIT: Duration = Duration::from_secs(1);

/// Text that an agent may have chosen, such as a path, without characters that move the cursor, color the text, or
/// change the order in which it is shown. Everything else stays as it is, so that people can copy it.
pub fn printable(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() || reorders_text(c) {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    shown
}

/// Line separators and the marks that change the direction of writing.
fn reorders_text(c: char) -> bool {
    matches!(c, '\u{61c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Prints complete lines. The terminal may be gone, so a notice that cannot be written is no error.
pub async fn notice(lines: &str) {
    let output = async {
        let mut stderr = tokio::io::stderr();
        stderr.write_all(lines.as_bytes()).await?;
        stderr.flush().await
    };
    // Without a reader there is nobody left to tell.
    let _ = timeout(NOTICE_LIMIT, output).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_characters_that_affect_the_terminal_are_escaped() {
        let harmless = r#"/a b/"quoted"/it's\back/é/й/👩‍💻/עברית"#;
        assert_eq!(printable(harmless), harmless);
        assert_eq!(
            printable("a\u{1b}[31m\n\r\u{9b}\u{202e}b"),
            r"a\u{1b}[31m\n\r\u{9b}\u{202e}b"
        );
    }
}
