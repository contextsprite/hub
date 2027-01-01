//! An answer cut into phrases a voice can say, while it is still being
//! written: each sentence goes to the voice as soon as it is whole, and
//! what only a screen can show (Markdown, links) is taken out.

/// A sentence shorter than this waits for the next one.
const SHORT: usize = 12;

#[derive(Default)]
pub struct Phrases {
    rest: String,
}

impl Phrases {
    /// More words arrived: the phrases that are now whole.
    pub fn push(&mut self, words: &str) -> Vec<String> {
        self.rest.push_str(words);
        let mut out = Vec::new();
        while let Some(end) = boundary(&self.rest) {
            let piece: String = self.rest.drain(..end).collect();
            out.extend(plain(&piece));
        }
        out
    }

    /// The answer is complete: what was still waiting.
    pub fn end(&mut self) -> Option<String> {
        plain(&std::mem::take(&mut self.rest))
    }
}

/// Where the first whole phrase ends, if one is whole.
fn boundary(text: &str) -> Option<usize> {
    let mut count = 0;
    for (at, c) in text.char_indices() {
        count += 1;
        if c == '\n' {
            return Some(at + 1);
        }
        if !matches!(c, '.' | '!' | '?') {
            continue;
        }
        // Past what closes the sentence, there has to be a space: "3.50" and "e.g." go on.
        let mut rest = text[at + c.len_utf8()..].char_indices().peekable();
        let mut after = at + c.len_utf8();
        while let Some((_, close)) = rest
            .peek()
            .copied()
            .filter(|(_, c)| matches!(c, '"' | '\'' | ')' | '*' | '_' | '”' | '’' | '.' | '!' | '?'))
        {
            after += close.len_utf8();
            rest.next();
        }
        let (_, space) = rest.next()?;
        if !space.is_whitespace() || count < SHORT {
            continue;
        }
        if c == '.' {
            let word = text[..at].rsplit(char::is_whitespace).next().unwrap_or("").to_lowercase();
            let short = word.chars().count() == 1 && word.chars().all(char::is_alphabetic);
            if short || word.chars().all(|c| c.is_ascii_digit()) || ["e.g", "i.e", "mr", "mrs", "ms", "dr", "vs", "etc"].contains(&word.as_str()) {
                continue;
            }
        }
        return Some(after + space.len_utf8());
    }
    None
}

/// A phrase as a voice says it; none when nothing of it can be said.
pub fn plain(piece: &str) -> Option<String> {
    let mut text = piece.trim();
    // What starts a heading or a point of a list.
    text = text.trim_start_matches('#').trim_start();
    for mark in ["- ", "* ", "• ", "> "] {
        text = text.strip_prefix(mark).unwrap_or(text);
    }
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && (text[digits..].starts_with(". ") || text[digits..].starts_with(") ")) {
        text = &text[digits + 2..];
    }
    // A link is said as its words; an address alone is not read out.
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let found = rest[open..]
            .find("](")
            .and_then(|mid| rest[open + mid..].find(')').map(|end| (open + mid, open + mid + end)));
        let Some((mid, end)) = found else {
            break;
        };
        out.push_str(&rest[..open]);
        out.push_str(&rest[open + 1..mid]);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    let words: Vec<&str> = out
        .split_whitespace()
        .map(|w| if w.starts_with("http://") || w.starts_with("https://") { "a link" } else { w })
        .collect();
    let out = words.join(" ").replace("**", "").replace("__", "").replace(['`', '*'], "");
    out.chars().any(char::is_alphanumeric).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Said in pieces of `size` letters, as a model writes.
    fn said(text: &str, size: usize) -> Vec<String> {
        let mut phrases = Phrases::default();
        let letters: Vec<char> = text.chars().collect();
        let mut out = Vec::new();
        for piece in letters.chunks(size) {
            out.extend(phrases.push(&piece.iter().collect::<String>()));
        }
        out.extend(phrases.end());
        out
    }

    #[test]
    fn each_sentence_is_said_as_soon_as_it_is_whole() {
        let mut phrases = Phrases::default();
        assert_eq!(phrases.push("Let me look at Fri"), Vec::<String>::new());
        assert_eq!(phrases.push("day.\n\n"), ["Let me look at Friday."]);
        // The end of a sentence shows only when the next one starts.
        assert_eq!(phrases.push("Your afternoon is clear."), Vec::<String>::new());
        assert_eq!(phrases.push(" How about"), ["Your afternoon is clear."]);
        assert_eq!(phrases.push(" a walk?"), Vec::<String>::new());
        assert_eq!(phrases.end().as_deref(), Some("How about a walk?"));
        assert_eq!(phrases.end(), None);
    }

    #[test]
    fn figures_short_words_and_short_sentences_do_not_cut_a_phrase() {
        for size in [1, 5, 400] {
            assert_eq!(
                said("It was 3.50 euros, e.g. for coffee. Yes. Dr. Jansen said \"no.\" Then J. K. left!", size),
                ["It was 3.50 euros, e.g. for coffee.", "Yes. Dr. Jansen said \"no.\"", "Then J. K. left!"]
            );
        }
    }

    #[test]
    fn what_only_a_screen_shows_is_left_out() {
        for size in [1, 7, 400] {
            assert_eq!(
                said(
                    "## Today\n\n- **Dentist** at `three`\n2. Pay the [water bill](https://example.com/pay?x=1) today\n\n---\nSee https://example.com/a.b for *more*.",
                    size
                ),
                ["Today", "Dentist at three", "Pay the water bill today", "See a link for more."]
            );
        }
    }
}
