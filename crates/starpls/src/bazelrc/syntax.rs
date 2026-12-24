use line_index::LineIndex;
use starpls_syntax::TextRange;

use crate::convert;
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Word {
    pub value: String,
    pub start: usize,
    pub end: usize,
}
impl Word {
    pub fn range(&self, index: &LineIndex) -> Option<lsp_types::Range> {
        convert::lsp_range_from_text_range(
            TextRange::new(self.start.try_into().ok()?, self.end.try_into().ok()?),
            index,
        )
    }
}
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Line {
    pub words: Vec<Word>,
    pub unterminated: bool,
    pub end: usize,
}
impl Line {
    pub fn command(&self) -> &str {
        self.words[0].value.split(':').next().unwrap()
    }
    pub fn config(&self) -> Option<&str> {
        self.words[0].value.split_once(':').map(|(_, n)| n)
    }
    pub fn import(&self) -> Option<&Word> {
        matches!(self.command(), "import" | "try-import")
            .then(|| self.words.get(1))
            .flatten()
    }
}
// Keep byte spans in the original buffer, including continuation lines.
pub(crate) fn parse(text: &str) -> Vec<Line> {
    let mut result = vec![];
    let mut line = Line::default();
    let mut word = None;
    let mut quote = None;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\n' || (quote.is_none() && (c.is_whitespace() || c == '#')) {
            if let Some(w) = word.take() {
                line.words.push(w);
            }
            if c == '#' || c == '\n' {
                if c == '#' {
                    for (_, next) in chars.by_ref() {
                        if next == '\n' {
                            break;
                        }
                    }
                }
                line.end = i;
                line.unterminated = quote.take().is_some();
                if !line.words.is_empty() {
                    result.push(std::mem::take(&mut line));
                }
            }
            continue;
        }
        let mut ch = c;
        let mut end = i + c.len_utf8();
        let escaped = c == '\\' && quote != Some('\'');
        if escaped && let Some((pos, n)) = chars.next() {
            if n == '\n' {
                continue;
            }
            if n == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
                chars.next();
                continue;
            }
            ch = n;
            end = pos + n.len_utf8();
        }
        let w = word.get_or_insert_with(|| Word {
            start: i,
            ..Default::default()
        });
        w.end = end;
        if !escaped && quote == Some(ch) {
            quote = None;
        } else if !escaped && quote.is_none() && matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else {
            w.value.push(ch);
        }
    }
    if let Some(w) = word {
        line.words.push(w);
    }
    if !line.words.is_empty() {
        line.unterminated = quote.is_some();
        line.end = text.len();
        result.push(line);
    }
    result
}
#[test]
fn quoted_options() {
    let lines = parse("build:ci --define='x=# one' \\\r\n --foo=a\\ b # ignored\ntest --x=\\#");
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].words[1].value, "--define=x=# one");
    assert_eq!(lines[0].words[2].value, "--foo=a b");
    assert_eq!(lines[1].words[1].value, "--x=#");
}
