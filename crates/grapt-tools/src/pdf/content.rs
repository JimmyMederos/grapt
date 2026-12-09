use std::collections::BTreeMap;

use super::syntax::{Lexer, Token, Value};
use super::PdfError;

const MAX_OPERANDS: usize = 64;
const MAX_GRAPHICS_DEPTH: usize = 32;

#[derive(Clone, Copy)]
pub(super) enum Encoding {
    Standard,
    WinAnsi,
}

#[derive(Default)]
pub(super) struct Text {
    output: String,
    line_break: bool,
    text_y: f64,
    in_text: bool,
    encoding: Option<Encoding>,
    graphics: Vec<Option<Encoding>>,
    fonts: BTreeMap<Vec<u8>, Encoding>,
}

impl Text {
    pub fn read(
        &mut self,
        bytes: &[u8],
        font: impl Fn(&[u8]) -> Result<Encoding, PdfError>,
        image: impl Fn(&[u8]) -> Result<(), PdfError>,
    ) -> Result<(), PdfError> {
        let mut lexer = Lexer::new(bytes);
        let mut operands = Vec::new();
        while let Some(token) = lexer.next()? {
            match token {
                Token::Word(word) if is_operator(word) => {
                    self.operator(word, &operands, &font, &image)?;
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
        operands: &[Value<'_>],
        font: &impl Fn(&[u8]) -> Result<Encoding, PdfError>,
        image: &impl Fn(&[u8]) -> Result<(), PdfError>,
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
            (b"Do", [Value::Name(name)]) => image(name)?,
            (b"q", []) => {
                if self.graphics.len() == MAX_GRAPHICS_DEPTH {
                    return Err(PdfError::StructureLimit("graphics state nesting"));
                }
                self.graphics.push(self.encoding);
            }
            (b"Q", []) => {
                self.encoding = self
                    .graphics
                    .pop()
                    .ok_or(PdfError::Malformed("unmatched Q"))?;
            }
            (b"BI", _) => return Err(PdfError::Unsupported("inline images")),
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
        resolve: &impl Fn(&[u8]) -> Result<Encoding, PdfError>,
    ) -> Result<(), PdfError> {
        let encoding = if let Some(&encoding) = self.fonts.get(name) {
            encoding
        } else {
            let encoding = resolve(name)?;
            self.fonts.insert(name.to_owned(), encoding);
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

    fn show_array(&mut self, parts: &[Value<'_>]) -> Result<(), PdfError> {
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
            .ok_or(PdfError::Malformed("text shown without a font"))?;
        if self.line_break && !self.output.is_empty() && !self.output.ends_with('\n') {
            self.output.push('\n');
        }
        self.line_break = false;
        for &byte in text {
            self.output.push(character(byte, encoding)?);
        }
        Ok(())
    }
}

fn numeric(value: &Value<'_>) -> Result<f64, PdfError> {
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
    )
}

fn character(byte: u8, encoding: Encoding) -> Result<char, PdfError> {
    const WIN_ANSI_PUNCTUATION: [char; 32] = [
        '€', '•', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '•', 'Ž', '•', '•', '‘',
        '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '•', 'ž', 'Ÿ',
    ];
    match (encoding, byte) {
        (Encoding::Standard, b'\'') => Ok('’'),
        (Encoding::Standard, b'`') => Ok('‘'),
        (Encoding::Standard, 161..=251) => standard_high_character(byte),
        (Encoding::WinAnsi, 127) => Ok('•'),
        (Encoding::WinAnsi, 128..=159) => Ok(WIN_ANSI_PUNCTUATION[usize::from(byte - 128)]),
        (_, b'\t' | b'\n' | b'\r' | b' '..=b'~') | (Encoding::WinAnsi, 160..=255) => {
            Ok(char::from(byte))
        }
        _ => Err(PdfError::Unsupported("character code in page text")),
    }
}

// PDF Reference 1.6 Appendix D.1, StandardEncoding assignments above ASCII.
fn standard_high_character(byte: u8) -> Result<char, PdfError> {
    Ok(match byte {
        161 => '¡',
        162 => '¢',
        163 => '£',
        164 => '⁄',
        165 => '¥',
        166 => 'ƒ',
        167 => '§',
        168 => '¤',
        169 => '\'',
        170 => '“',
        171 => '«',
        172 => '‹',
        173 => '›',
        174 => 'ﬁ',
        175 => 'ﬂ',
        177 => '–',
        178 => '†',
        179 => '‡',
        180 => '·',
        182 => '¶',
        183 => '•',
        184 => '‚',
        185 => '„',
        186 => '”',
        187 => '»',
        188 => '…',
        189 => '‰',
        191 => '¿',
        193 => '`',
        194 => '´',
        195 => 'ˆ',
        196 => '˜',
        197 => '¯',
        198 => '˘',
        199 => '˙',
        200 => '¨',
        202 => '˚',
        203 => '¸',
        205 => '˝',
        206 => '˛',
        207 => 'ˇ',
        208 => '—',
        225 => 'Æ',
        227 => 'ª',
        232 => 'Ł',
        233 => 'Ø',
        234 => 'Œ',
        235 => 'º',
        241 => 'æ',
        245 => 'ı',
        248 => 'ł',
        249 => 'ø',
        250 => 'œ',
        251 => 'ß',
        _ => return Err(PdfError::Unsupported("character code in page text")),
    })
}
