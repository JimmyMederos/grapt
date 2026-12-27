use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::font::Encoding;
use super::layout::{Cursor, Style};
use super::syntax::{space, Lexer, Token, Value};
use super::PdfError;

const MAX_OPERANDS: usize = 64;
const MAX_GRAPHICS_DEPTH: usize = 32;

type Font = Rc<Encoding>;
type Draw<'a> = dyn Fn(&[u8], Style, usize) -> Result<Rendered, PdfError> + 'a;

#[derive(Default)]
pub(super) struct Rendered {
    pub text: String,
    pub unmapped: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct Text {
    unmapped: BTreeSet<String>,
    output: String,
    limit: usize,
    line_break: bool,
    cursor: Cursor,
    in_text: bool,
    style: Style,
    graphics: Vec<Style>,
    fonts: BTreeMap<Vec<u8>, Font>,
}

impl Text {
    pub fn new(style: Style, limit: usize) -> Self {
        Self {
            style,
            limit,
            ..Self::default()
        }
    }

    pub fn read(
        &mut self,
        bytes: &[u8],
        budget: &Cell<usize>,
        font: impl Fn(&[u8]) -> Result<Font, PdfError>,
        draw: &Draw<'_>,
    ) -> Result<(), PdfError> {
        let mut lexer = Lexer::new(bytes);
        let mut operands = Vec::new();
        while let Some(token) = lexer.next()? {
            match token {
                Token::Word(word) if is_operator(word) => {
                    if word == b"BI" && operands.is_empty() {
                        inline_image(&mut lexer, budget)?;
                    } else {
                        self.operator(word, &operands, &font, draw)?;
                    }
                    operands.clear();
                }
                token => {
                    if operands.len() == MAX_OPERANDS {
                        return Err(PdfError::StructureLimit("content operands"));
                    }
                    operands.push(lexer.content_value(token)?);
                }
            }
        }
        if !operands.is_empty() {
            return Err(PdfError::Malformed("content ends with unused operands"));
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Rendered, PdfError> {
        if self.in_text || !self.graphics.is_empty() {
            return Err(PdfError::Malformed("unclosed text or graphics state"));
        }
        Ok(Rendered {
            text: self.output,
            unmapped: self.unmapped,
        })
    }

    fn note_unmapped(&mut self, name: &str) {
        if self.unmapped.contains(name) {
            return;
        }
        if self.unmapped.len() < 16 {
            self.unmapped.insert(name.to_owned());
        } else {
            self.unmapped.insert("(additional fonts)".into());
        }
    }

    fn operator(
        &mut self,
        operator: &[u8],
        operands: &[Value],
        font: &impl Fn(&[u8]) -> Result<Font, PdfError>,
        draw: &Draw<'_>,
    ) -> Result<(), PdfError> {
        match (operator, operands) {
            (b"BT", []) if !self.in_text => {
                self.in_text = true;
                self.cursor = Cursor::default();
                self.line_break = true;
            }
            (b"ET", []) if self.in_text => self.in_text = false,
            (b"Tf", [Value::Name(name), size]) if size.as_number().is_some() => {
                self.set_font(name, font)?;
                self.style.size = numeric(size)?;
            }
            (b"Tj", [Value::String(text)]) if self.in_text => self.show(text)?,
            (b"TJ", [Value::Array(parts)]) if self.in_text => self.show_array(parts)?,
            (b"'", [Value::String(text)]) if self.in_text => {
                self.next_line()?;
                self.show(text)?;
            }
            (b"\"", [word, character, Value::String(text)])
                if self.in_text
                    && word.as_number().is_some()
                    && character.as_number().is_some() =>
            {
                self.style.word = numeric(word)?;
                self.style.character = numeric(character)?;
                self.next_line()?;
                self.show(text)?;
            }
            (b"Tc", [value]) => self.style.character = numeric(value)?,
            (b"Tw", [value]) => self.style.word = numeric(value)?,
            (b"Tz", [value]) => self.style.scale = numeric(value)? / 100.,
            (b"TL", [value]) => self.style.leading = numeric(value)?,
            (b"T*", []) if self.in_text => self.next_line()?,
            (b"Td" | b"TD", [x, y]) if self.in_text => {
                let y = numeric(y)?;
                if operator == b"TD" {
                    self.style.leading = -y;
                }
                self.cursor.translate(numeric(x)?, y)?;
            }
            (b"Tm", [a, b, c, d, x, y]) if self.in_text => {
                self.cursor.place([
                    numeric(a)?,
                    numeric(b)?,
                    numeric(c)?,
                    numeric(d)?,
                    numeric(x)?,
                    numeric(y)?,
                ]);
            }
            (b"Do", [Value::Name(name)]) => {
                let remaining = self.limit.saturating_sub(self.output.len());
                let Rendered { text, unmapped } = draw(
                    name,
                    self.style.clone(),
                    remaining.saturating_sub(usize::from(!self.output.is_empty())),
                )?;
                for name in unmapped {
                    self.note_unmapped(&name);
                }
                if !text.is_empty() {
                    if !self.output.is_empty() {
                        self.output.push('\n');
                    }
                    self.output.push_str(&text);
                    if self.output.len() > self.limit {
                        return Err(PdfError::StructureLimit("extracted text"));
                    }
                    self.line_break = true;
                }
            }
            (b"q", []) => {
                if self.graphics.len() == MAX_GRAPHICS_DEPTH {
                    return Err(PdfError::StructureLimit("graphics state nesting"));
                }
                self.graphics.push(self.style.clone());
            }
            (b"Q", []) => {
                self.style = self
                    .graphics
                    .pop()
                    .ok_or(PdfError::Malformed("unmatched Q"))?;
            }

            (
                b"BT" | b"ET" | b"Tf" | b"Tj" | b"TJ" | b"'" | b"\"" | b"T*" | b"Td" | b"TD"
                | b"Tm" | b"Do" | b"q" | b"Q" | b"Tc" | b"Tw" | b"Tz" | b"TL",
                _,
            ) => {
                return Err(PdfError::Malformed(
                    "invalid content operands or operator state",
                ));
            }
            (word, _) if non_text_operator(word) => {}
            _ => return Err(PdfError::Unsupported("content operator")),
        }
        Ok(())
    }

    fn set_font(
        &mut self,
        name: &[u8],
        resolve: &impl Fn(&[u8]) -> Result<Font, PdfError>,
    ) -> Result<(), PdfError> {
        let encoding = if let Some(encoding) = self.fonts.get(name) {
            encoding.clone()
        } else {
            let encoding = resolve(name)?;
            self.fonts.insert(name.to_owned(), encoding.clone());
            encoding
        };
        self.style.encoding = Some(encoding);
        Ok(())
    }

    fn next_line(&mut self) -> Result<(), PdfError> {
        self.cursor.translate(0., -self.style.leading)?;
        self.line_break = true;
        Ok(())
    }

    fn show_array(&mut self, parts: &[Value]) -> Result<(), PdfError> {
        for part in parts {
            match part {
                Value::String(text) => self.show(text)?,
                shift => self.cursor.adjust(numeric(shift)?, &self.style)?,
            }
        }
        Ok(())
    }

    fn show(&mut self, text: &[u8]) -> Result<(), PdfError> {
        if text.is_empty() {
            return Ok(());
        }
        let encoding = self
            .style
            .encoding
            .clone()
            .ok_or(PdfError::Malformed("text shown without a font"))?;
        let separator = if self.line_break {
            Some('\n')
        } else {
            self.cursor.separator(&self.style, encoding.space_width())?
        };
        let start = self.output.len();
        let advance = encoding.show(text, &mut self.output, self.limit)?;
        if self.output[start..].contains(char::REPLACEMENT_CHARACTER) {
            self.note_unmapped(&encoding.name);
        }
        if let Some(separator) = separator.filter(|_| start > 0) {
            let before = &self.output[..start];
            let after = &self.output[start..];
            let needed = if separator == '\n' {
                !before.ends_with('\n')
            } else {
                !before.ends_with(char::is_whitespace) && !after.starts_with(char::is_whitespace)
            };
            if needed {
                if self.output.len() >= self.limit {
                    return Err(PdfError::StructureLimit("extracted text"));
                }
                self.output.insert(start, separator);
            }
        }
        self.line_break = false;
        self.cursor.advance(advance, &self.style)
    }
}

fn numeric(value: &Value) -> Result<f64, PdfError> {
    value
        .as_number()
        .ok_or(PdfError::Malformed("expected numeric content operand"))
}

fn is_operator(word: &[u8]) -> bool {
    !matches!(word, b"true" | b"false" | b"null")
        && !word
            .first()
            .is_some_and(|byte| matches!(byte, b'+' | b'-' | b'.' | b'0'..=b'9'))
}

fn non_text_operator(word: &[u8]) -> bool {
    matches!(
        word,
        b"cm"
            | b"w"
            | b"J"
            | b"j"
            | b"M"
            | b"d"
            | b"ri"
            | b"i"
            | b"gs"
            | b"m"
            | b"l"
            | b"c"
            | b"v"
            | b"y"
            | b"h"
            | b"re"
            | b"S"
            | b"s"
            | b"f"
            | b"F"
            | b"f*"
            | b"B"
            | b"B*"
            | b"b"
            | b"b*"
            | b"n"
            | b"W"
            | b"W*"
            | b"CS"
            | b"cs"
            | b"SC"
            | b"SCN"
            | b"sc"
            | b"scn"
            | b"G"
            | b"g"
            | b"RG"
            | b"rg"
            | b"K"
            | b"k"
            | b"sh"
            | b"MP"
            | b"DP"
            | b"BMC"
            | b"BDC"
            | b"EMC"
            | b"BX"
            | b"EX"
            | b"Tr"
            | b"Ts"
            | b"d0"
            | b"d1"
    )
}

// Never feed image samples to the content lexer. Unfiltered images require
// an exact sample length because delimiter bytes can occur in the pixels.
fn inline_image(lexer: &mut Lexer<'_>, budget: &Cell<usize>) -> Result<(), PdfError> {
    let mut dict = BTreeMap::new();
    loop {
        match lexer.next()? {
            Some(Token::Word(b"ID")) => break,
            Some(Token::Name(name)) if dict.len() < MAX_OPERANDS => {
                let value = lexer
                    .next()?
                    .ok_or(PdfError::Malformed("missing inline image parameter"))?;
                dict.insert(name.into_owned(), lexer.content_value(value)?);
            }
            _ => return Err(PdfError::Malformed("invalid inline image parameters")),
        }
    }
    let data = lexer
        .rest
        .strip_prefix(b"\r\n")
        .or_else(|| {
            lexer
                .rest
                .split_first()
                .filter(|(c, _)| space(**c))
                .map(|(_, tail)| tail)
        })
        .ok_or(PdfError::Malformed("missing inline image delimiter"))?;
    let get = |short: &[u8], long: &[u8]| dict.get(short).or_else(|| dict.get(long));
    let length = || -> Option<usize> {
        let width = get(b"W", b"Width")?.as_uint()?;
        let height = get(b"H", b"Height")?.as_uint()?;
        let (colors, bits) = if matches!(get(b"IM", b"ImageMask"), Some(Value::Bool(true))) {
            (1, 1)
        } else {
            let colors = match get(b"CS", b"ColorSpace")?.name()? {
                b"G" | b"DeviceGray" => 1,
                b"RGB" | b"DeviceRGB" => 3,
                b"CMYK" | b"DeviceCMYK" => 4,
                _ => return None,
            };
            (colors, get(b"BPC", b"BitsPerComponent")?.as_uint()?)
        };
        width
            .checked_mul(colors)?
            .checked_mul(bits)?
            .div_ceil(8)
            .checked_mul(height)
    };
    // The outermost filter determines the payload boundary. A delimited
    // EI inside compressed data is not a content operator.
    let start = match get(b"F", b"Filter") {
        None | Some(Value::Null) => {
            length().ok_or(PdfError::Unsupported("inline image dimensions"))?
        }
        Some(filter) => {
            let first = match filter {
                Value::Array(filters) => filters.first().and_then(Value::name),
                _ => filter.name(),
            };
            match first {
                Some(b"Fl" | b"FlateDecode") => super::filters::inflate(data, budget, None)?,
                Some(b"AHx" | b"ASCIIHexDecode") => data
                    .iter()
                    .position(|&c| c == b'>')
                    .map(|i| i + 1)
                    .ok_or(PdfError::Malformed("missing ASCIIHex EOD"))?,
                Some(b"A85" | b"ASCII85Decode") => data
                    .windows(2)
                    .position(|pair| pair == b"~>")
                    .map(|i| i + 2)
                    .ok_or(PdfError::Malformed("missing ASCII85 EOD"))?,
                _ => return Err(PdfError::Unsupported("inline image filter")),
            }
        }
    };
    lexer.rest = data
        .get(start..)
        .filter(|tail| tail.first().is_some_and(|&c| space(c)))
        .ok_or(PdfError::Malformed("missing inline image terminator"))?;
    lexer.require(b"EI")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_form_receives_only_space_left_after_the_separator() -> Result<(), PdfError> {
        let mut text = Text::new(Style::default(), 10);
        text.read(
            b"/First Do /Second Do",
            &Cell::new(0),
            |_| Err(PdfError::Malformed("unexpected font")),
            &|name, _, limit| {
                if name == b"First" {
                    assert_eq!(limit, 10);
                    Ok(Rendered {
                        text: "first".into(),
                        ..Rendered::default()
                    })
                } else {
                    assert_eq!(limit, 4);
                    Ok(Rendered {
                        text: "next".into(),
                        ..Rendered::default()
                    })
                }
            },
        )?;
        assert_eq!(text.finish()?.text, "first\nnext");
        Ok(())
    }
}
