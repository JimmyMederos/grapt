//! Lex env's split-string operand into argv, with no shell operators.
use super::lexer::Word;

pub(super) fn words(input: &str) -> Option<Vec<Word>> {
    let mut words = Vec::new();
    let mut current: Option<Word> = None;
    let mut quote = None;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '#' if quote.is_none() && current.is_none() => break,
            ch if quote.is_none() && ch.is_ascii_whitespace() => {
                words.extend(current.take());
            }
            '\'' | '"' if quote.is_none() => {
                quote = Some(ch);
                current.get_or_insert_with(Word::default);
            }
            ch if quote == Some(ch) => quote = None,
            '\\' if quote == Some('\'') => {
                let next = match chars.peek() {
                    Some('\\' | '\'') => chars.next()?,
                    _ => '\\',
                };
                current.get_or_insert_with(Word::default).text.push(next);
            }
            '\\' => {
                let next = chars.next()?;
                let decoded = match next {
                    'c' if quote.is_none() => break,
                    '_' if quote.is_none() => {
                        words.extend(current.take());
                        continue;
                    }
                    '_' => ' ',
                    'f' => '\x0c',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'v' => '\x0b',
                    '\\' | '\'' | '"' | '#' | '$' => next,
                    _ => return None,
                };
                current.get_or_insert_with(Word::default).text.push(decoded);
            }
            '$' if quote != Some('\'') => {
                if chars.next()? != '{' {
                    return None;
                }
                let word = current.get_or_insert_with(Word::default);
                word.dynamic = true;
                word.text.push_str("${");
                loop {
                    let ch = chars.next()?;
                    word.text.push(ch);
                    if ch == '}' {
                        break;
                    }
                }
            }
            ch => current.get_or_insert_with(Word::default).text.push(ch),
        }
    }
    if quote.is_some() {
        return None;
    }
    words.extend(current);
    Some(words)
}
