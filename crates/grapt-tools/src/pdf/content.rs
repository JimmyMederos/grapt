use std::collections::BTreeMap;
use std::rc::Rc;

use super::font::Encoding;
use super::syntax::{space, Lexer, Token, Value};
use super::PdfError;

const MAX_OPERANDS: usize = 64;
const MAX_GRAPHICS_DEPTH: usize = 32;

type Font = Rc<Encoding>;
type Draw<'a> = dyn Fn(&[u8], Option<Font>) -> Result<String, PdfError> + 'a;

#[derive(Default)]
pub(super) struct Text {
    output: String,
    limit: usize,
    line_break: bool,
    text_y: f64,
    in_text: bool,
    encoding: Option<Font>,
    graphics: Vec<Option<Font>>,
    fonts: BTreeMap<Vec<u8>, Font>,
}

impl Text {
    pub fn new(encoding: Option<Font>, limit: usize) -> Self {
        Self {
            encoding,
            limit,
            ..Self::default()
        }
    }

    pub fn read(
        &mut self,
        bytes: &[u8],
        font: impl Fn(&[u8]) -> Result<Font, PdfError>,
        draw: &Draw<'_>,
    ) -> Result<(), PdfError> {
        let mut lexer = Lexer::new(bytes);
        let mut operands = Vec::new();
        while let Some(token) = lexer.next()? {
            match token {
                Token::Word(word) if is_operator(word) => {
                    if word == b"BI" && operands.is_empty() {
                        inline_image(&mut lexer)?;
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

    pub fn finish(self) -> Result<String, PdfError> {
        if self.in_text || !self.graphics.is_empty() {
            return Err(PdfError::Malformed("unclosed text or graphics state"));
        }
        Ok(self.output)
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
                self.text_y = 0.0;
                self.line_break = true;
            }
            (b"ET", []) if self.in_text => self.in_text = false,
            (b"Tf", [Value::Name(name), size]) if size.as_number().is_some() => {
                self.set_font(name, font)?;
            }
            (b"Tj", [Value::String(text)]) if self.in_text => self.show(text)?,
            (b"TJ", [Value::Array(parts)]) if self.in_text => self.show_array(parts)?,
            (b"'", [Value::String(text)]) if self.in_text => {
                self.line_break = true;
                self.show(text)?;
            }
            (b"\"", [word, character, Value::String(text)])
                if self.in_text
                    && word.as_number().is_some()
                    && character.as_number().is_some() =>
            {
                self.line_break = true;
                self.show(text)?;
            }
            (b"T*", []) if self.in_text => self.line_break = true,
            (b"Td" | b"TD", [x, y]) if x.as_number().is_some() && self.in_text => {
                self.move_line(self.text_y + numeric(y)?);
            }
            (b"Tm", [a, b, c, d, x, y])
                if [a, b, c, d, x]
                    .iter()
                    .all(|value| value.as_number().is_some())
                    && self.in_text =>
            {
                self.move_line(numeric(y)?);
            }
            (b"Do", [Value::Name(name)]) => {
                let text = draw(name, self.encoding.clone())?;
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
                self.graphics.push(self.encoding.clone());
            }
            (b"Q", []) => {
                self.encoding = self
                    .graphics
                    .pop()
                    .ok_or(PdfError::Malformed("unmatched Q"))?;
            }

            (
                b"BT" | b"ET" | b"Tf" | b"Tj" | b"TJ" | b"'" | b"\"" | b"T*" | b"Td" | b"TD"
                | b"Tm" | b"Do" | b"q" | b"Q",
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
        self.encoding = Some(encoding);
        Ok(())
    }

    fn move_line(&mut self, y: f64) {
        if (self.text_y - y).abs() > 0.01 {
            self.line_break = true;
        }
        self.text_y = y;
    }

    fn show_array(&mut self, parts: &[Value]) -> Result<(), PdfError> {
        let mut gap = false;
        for part in parts {
            match part {
                Value::String(text) if !text.is_empty() => {
                    if gap
                        && !self.line_break
                        && !self.output.ends_with(char::is_whitespace)
                        && !text.first().is_some_and(u8::is_ascii_whitespace)
                    {
                        self.output.push(' ');
                    }
                    self.show(text)?;
                    gap = false;
                }
                Value::String(_) => {}
                value if value.as_number().is_some_and(|shift| shift <= -200.0) => gap = true,
                value if value.as_number().is_some() => {}
                _ => return Err(PdfError::Malformed("invalid TJ array entry")),
            }
        }
        Ok(())
    }

    fn show(&mut self, text: &[u8]) -> Result<(), PdfError> {
        if text.is_empty() {
            return Ok(());
        }
        let encoding = self
            .encoding
            .as_ref()
            .ok_or(PdfError::Malformed("text shown without a font"))?;
        if self.line_break && !self.output.is_empty() && !self.output.ends_with('\n') {
            self.output.push('\n');
        }
        self.line_break = false;
        encoding.show(text, &mut self.output, self.limit)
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
            | b"Tc"
            | b"Tw"
            | b"Tz"
            | b"TL"
            | b"Tr"
            | b"Ts"
            | b"d0"
            | b"d1"
    )
}

// Image samples are binary. Never feed them to the content lexer. For
// unfiltered images with known dimensions prefer the exact sample length
// over searching for a delimiter that could also occur in the pixels.
fn inline_image(lexer: &mut Lexer<'_>) -> Result<(), PdfError> {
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
        if get(b"F", b"Filter").is_some() {
            return None;
        }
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
    let start = length().unwrap_or(0);
    let data = data
        .get(start..)
        .ok_or(PdfError::Malformed("short inline image"))?;
    for (i, chunk) in data.windows(3).enumerate() {
        if space(chunk[0])
            && &chunk[1..] == b"EI"
            && data
                .get(i + 3)
                .is_none_or(|&b| space(b) || b"/[<(".contains(&b))
        {
            lexer.rest = &data[i + 3..];
            return Ok(());
        }
    }
    Err(PdfError::Malformed("unterminated inline image"))
}
