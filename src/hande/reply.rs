//! Fitting an answer into the bot's messages (`docs/hande.md` §5.1).
//!
//! The bot bounds every message it posts and cuts what is over. An answer
//! longer than one message is split here into numbered pages before it
//! reaches the bot: all but the last go out as `interim` frames of kind
//! `part`, the last as the `result`. Pure text handling, no I/O.

/// The bot's bound on one posted message, in bytes.
pub(crate) const BOT_MESSAGE_MAX_BYTES: usize = 8 * 1024;
/// How many plain `interim` frames the bot posts for one turn. Pages past
/// this would be dropped without a word.
pub(crate) const BOT_INTERIM_MAX: usize = 40;

/// Room for the `(k/N)` marker and its newline in front of each page.
const MARKER_RESERVE_BYTES: usize = 16;

/// The answer as the messages to post, in order. One element means the
/// answer is sent as it is, without a marker — because it fits, or because
/// it would need more pages than the bot posts, in which case the bot cuts
/// it and says so, which beats pages that silently go missing.
pub(crate) fn split_reply(text: &str) -> Vec<String> {
    split_reply_within(text, BOT_MESSAGE_MAX_BYTES, BOT_INTERIM_MAX)
}

fn split_reply_within(text: &str, message_bytes: usize, interim_max: usize) -> Vec<String> {
    if text.len() <= message_bytes || message_bytes <= MARKER_RESERVE_BYTES {
        return vec![text.to_string()];
    }
    let budget = message_bytes - MARKER_RESERVE_BYTES;
    let mut pages: Vec<String> = Vec::new();
    let mut page = String::new();
    for line in text.split_inclusive('\n') {
        // A line that would overflow the page starts the next one.
        if !page.is_empty() && page.len() + line.len() > budget {
            pages.push(std::mem::take(&mut page));
        }
        if line.len() <= budget {
            page.push_str(line);
            continue;
        }
        // One line longer than a page: cut it between characters.
        let mut rest = line;
        while rest.len() > budget {
            let mut cut = budget;
            while !rest.is_char_boundary(cut) {
                cut -= 1;
            }
            pages.push(rest[..cut].to_string());
            rest = &rest[cut..];
        }
        page.push_str(rest);
    }
    if !page.is_empty() {
        pages.push(page);
    }
    if pages.len() < 2 || pages.len() - 1 > interim_max {
        return vec![text.to_string()];
    }
    let total = pages.len();
    pages
        .into_iter()
        .enumerate()
        .map(|(index, page)| format!("({}/{total})\n{}", index + 1, page.trim_end_matches('\n')))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(page: &str) -> &str {
        page.split_once('\n').expect("a marker line").1
    }

    #[test]
    fn an_answer_that_fits_is_sent_as_it_is() {
        assert_eq!(split_reply("short answer"), ["short answer"]);
        let exact = "x".repeat(BOT_MESSAGE_MAX_BYTES);
        assert_eq!(split_reply(&exact), std::slice::from_ref(&exact));
        assert_eq!(split_reply(""), [""]);
    }

    #[test]
    fn a_long_answer_becomes_numbered_pages_that_each_fit() {
        let line = "0123456789 0123456789 0123456789 0123456789\n";
        let text = line.repeat(600); // 26,400 bytes
        let pages = split_reply(&text);
        assert!(pages.len() >= 4, "{} pages", pages.len());
        for (index, page) in pages.iter().enumerate() {
            assert!(page.len() <= BOT_MESSAGE_MAX_BYTES, "page {index} fits");
            assert!(
                page.starts_with(&format!("({}/{})\n", index + 1, pages.len())),
                "page {index} is numbered"
            );
        }
        // Nothing is lost or reordered: the pages' bodies are the lines.
        let rejoined: Vec<&str> = pages.iter().flat_map(|page| body(page).lines()).collect();
        assert_eq!(rejoined.len(), 600);
        assert!(rejoined.iter().all(|got| *got == line.trim_end()));
    }

    #[test]
    fn pages_break_between_lines_and_a_single_long_line_between_characters() {
        // Small limits make the rule visible: 40-byte messages, 24-byte pages.
        let pages = split_reply_within("aaaaaaaaaa\nbbbbbbbbbb\ncccccccccc\ndddddddddd\n", 40, 40);
        assert_eq!(
            pages,
            [
                "(1/2)\naaaaaaaaaa\nbbbbbbbbbb",
                "(2/2)\ncccccccccc\ndddddddddd"
            ]
        );
        // Multi-byte text is never cut inside a character.
        let korean = "가".repeat(30); // 90 bytes, one line
        let pages = split_reply_within(&korean, 40, 40);
        assert!(pages.len() >= 4);
        let rejoined: String = pages.iter().map(|page| body(page)).collect();
        assert_eq!(rejoined, korean);
        assert!(pages.iter().all(|page| page.len() <= 40));
    }

    #[test]
    fn an_answer_needing_more_pages_than_the_bot_posts_is_not_split() {
        let text = "x\n".repeat(200);
        // 40-byte messages and room for only three interims.
        assert_eq!(
            split_reply_within(&text, 40, 3),
            std::slice::from_ref(&text)
        );
        // With room, it splits.
        assert!(split_reply_within(&text, 40, 40).len() > 1);
    }
}
