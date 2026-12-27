use std::borrow::Cow;
use std::collections::BTreeMap;

use super::PdfError;

const MAX_DEPTH: usize = 32;
const MAX_VALUES: usize = 32_768;
const MAX_TOKEN_BYTES: usize = 1024 * 1024;

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ObjectId {
    pub number: u32,
    pub generation: u16,
}

pub(super) type Dict = BTreeMap<Vec<u8>, Value>;

#[derive(Debug)]
pub(super) enum Value {
    Dict(Dict),
    Array(Vec<Self>),
    Name(Vec<u8>),
    String(Vec<u8>),
    Integer(i64),
    Real(f64),
    Ref(ObjectId),
    Null,
    Bool(bool),
}

impl Value {
    pub fn bytes(&self) -> Option<&[u8]> {
        if let Self::String(bytes) = self {
            Some(bytes)
        } else {
            None
        }
    }

    pub fn dict(&self) -> Option<&Dict> {
        if let Self::Dict(dict) = self {
            Some(dict)
        } else {
            None
        }
    }

    pub fn name(&self) -> Option<&[u8]> {
        match self {
            Self::Name(name) => Some(name),
            _ => None,
        }
    }

    pub fn as_uint(&self) -> Option<usize> {
        match self {
            Self::Integer(value) => usize::try_from(*value).ok(),
            _ => None,
        }
    }

    pub fn as_number(&self) -> Option<f64> {
        match self {
            Self::Integer(value) => Some(*value as f64),
            Self::Real(value) => Some(*value),
            _ => None,
        }
    }

    pub fn reference(&self) -> Option<ObjectId> {
        match self {
            Self::Ref(id) => Some(*id),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(super) enum Token<'a> {
    Word(&'a [u8]),
    Name(Cow<'a, [u8]>),
    String(Vec<u8>),
    OpenArray,
    CloseArray,
    OpenDict,
    CloseDict,
}

pub(super) struct Lexer<'a> {
    pub rest: &'a [u8],
}

impl<'a> Lexer<'a> {
    pub fn new(rest: &'a [u8]) -> Self {
        Self { rest }
    }

    pub fn next(&mut self) -> Result<Option<Token<'a>>, PdfError> {
        self.rest = trim_space(self.rest);
        while self.rest.starts_with(b"%") {
            let end = self
                .rest
                .iter()
                .position(|byte| matches!(byte, b'\r' | b'\n'));
            self.rest = end.map_or(&[][..], |end| trim_space(&self.rest[end..]));
        }
        let word_start = self.rest;
        let Some((&first, rest)) = self.rest.split_first() else {
            return Ok(None);
        };
        self.rest = rest;
        let token = match first {
            b'(' => Token::String(self.literal()?),
            b'<' if self.consume(b'<') => Token::OpenDict,
            b'<' => Token::String(self.hex_string()?),
            b'>' if self.consume(b'>') => Token::CloseDict,
            b'[' => Token::OpenArray,
            b']' => Token::CloseArray,
            b'/' => Token::Name(decode_name(self.take_word(rest)?)?),
            b')' | b'>' | b'{' | b'}' => return Err(PdfError::Malformed("unexpected delimiter")),
            _ => Token::Word(self.take_word(word_start)?),
        };
        Ok(Some(token))
    }

    pub fn word(&mut self) -> Result<&'a [u8], PdfError> {
        match self.next()? {
            Some(Token::Word(word)) => Ok(word),
            _ => Err(PdfError::Malformed("expected a keyword or number")),
        }
    }

    pub fn require(&mut self, keyword: &[u8]) -> Result<(), PdfError> {
        if self.word()? != keyword {
            return Err(PdfError::Malformed("unexpected keyword"));
        }
        Ok(())
    }

    pub fn uint(&mut self) -> Result<usize, PdfError> {
        unsigned(self.word()?).ok_or(PdfError::Malformed("expected an unsigned integer"))
    }

    pub fn value(&mut self) -> Result<Value, PdfError> {
        let token = self.next()?.ok_or(PdfError::Malformed("missing value"))?;
        let mut budget = MAX_VALUES;
        self.value_from(token, 0, &mut budget, true)
    }

    pub fn content_value(&mut self, token: Token<'a>) -> Result<Value, PdfError> {
        let mut budget = MAX_VALUES;
        self.value_from(token, 0, &mut budget, false)
    }

    fn consume(&mut self, byte: u8) -> bool {
        if let Some(rest) = self.rest.strip_prefix(&[byte]) {
            self.rest = rest;
            return true;
        }
        false
    }

    fn take_word(&mut self, bytes: &'a [u8]) -> Result<&'a [u8], PdfError> {
        let len = bytes
            .iter()
            .position(|byte| space(*byte) || delimiter(*byte))
            .unwrap_or(bytes.len());
        if len > MAX_TOKEN_BYTES {
            return Err(PdfError::StructureLimit("token length"));
        }
        let (token, rest) = bytes.split_at(len);
        self.rest = rest;
        Ok(token)
    }

    fn value_from(
        &mut self,
        token: Token<'a>,
        depth: usize,
        budget: &mut usize,
        references: bool,
    ) -> Result<Value, PdfError> {
        if depth > MAX_DEPTH || *budget == 0 {
            return Err(PdfError::StructureLimit("object nesting or values"));
        }
        *budget -= 1;
        match token {
            Token::OpenArray => {
                let mut array = Vec::new();
                while let Some(token) = self.next()? {
                    if matches!(token, Token::CloseArray) {
                        return Ok(Value::Array(array));
                    }
                    array.push(self.value_from(token, depth + 1, budget, references)?);
                }
                Err(PdfError::Malformed("unterminated array"))
            }
            Token::OpenDict => {
                let mut dict = Dict::new();
                loop {
                    let key = match self.next()? {
                        Some(Token::Name(key)) => key,
                        Some(Token::CloseDict) => return Ok(Value::Dict(dict)),
                        _ => return Err(PdfError::Malformed("expected dictionary key")),
                    };
                    let value = self
                        .next()?
                        .ok_or(PdfError::Malformed("missing dictionary value"))?;
                    if dict
                        .insert(
                            key.into_owned(),
                            self.value_from(value, depth + 1, budget, references)?,
                        )
                        .is_some()
                    {
                        return Err(PdfError::Malformed("duplicate dictionary key"));
                    }
                }
            }
            Token::Name(name) => Ok(Value::Name(name.into_owned())),
            Token::String(string) => Ok(Value::String(string)),
            Token::Word(b"null") => Ok(Value::Null),
            Token::Word(b"true") => Ok(Value::Bool(true)),
            Token::Word(b"false") => Ok(Value::Bool(false)),
            Token::Word(word) => self.number(word, references),
            Token::CloseDict | Token::CloseArray => {
                Err(PdfError::Malformed("unexpected closing delimiter"))
            }
        }
    }

    fn number(&mut self, word: &[u8], references: bool) -> Result<Value, PdfError> {
        let word =
            std::str::from_utf8(word).map_err(|_| PdfError::Malformed("expected a number"))?;
        if let Ok(integer) = word.parse::<i64>() {
            if let (true, Ok(number)) = (references, u32::try_from(integer)) {
                let mut lookahead = Self::new(self.rest);
                if let Some(generation) = lookahead
                    .uint()
                    .ok()
                    .and_then(|value| u16::try_from(value).ok())
                    .filter(|_| lookahead.require(b"R").is_ok())
                {
                    self.rest = lookahead.rest;
                    return Ok(Value::Ref(ObjectId { number, generation }));
                }
            }
            return Ok(Value::Integer(integer));
        }
        let decimal = word
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b'+' | b'-'));
        match (decimal, word.parse::<f64>()) {
            (true, Ok(number)) if number.is_finite() => Ok(Value::Real(number)),
            _ => Err(PdfError::Malformed("expected a number")),
        }
    }

    fn literal(&mut self) -> Result<Vec<u8>, PdfError> {
        let mut out = Vec::new();
        let mut depth = 1usize;
        while let Some((&byte, rest)) = self.rest.split_first() {
            self.rest = rest;
            match byte {
                b'(' => {
                    depth += 1;
                    if depth > MAX_DEPTH {
                        return Err(PdfError::StructureLimit("literal string nesting"));
                    }
                    out.push(byte);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(out);
                    }
                    out.push(byte);
                }
                b'\\' => out.extend(self.escape()?),
                b'\r' => {
                    self.consume(b'\n');
                    out.push(b'\n');
                }
                _ => out.push(byte),
            }
            check_string_size(&out)?;
        }
        Err(PdfError::Malformed("unterminated literal string"))
    }

    fn escape(&mut self) -> Result<Option<u8>, PdfError> {
        let (&byte, rest) = self
            .rest
            .split_first()
            .ok_or(PdfError::Malformed("unfinished escape"))?;
        self.rest = rest;
        Ok(match byte {
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b't' => Some(b'\t'),
            b'b' => Some(8),
            b'f' => Some(12),
            b'\r' => {
                self.consume(b'\n');
                None
            }
            b'\n' => None,
            b'0'..=b'7' => {
                let mut value = byte - b'0';
                for _ in 0..2 {
                    let Some((&digit @ b'0'..=b'7', rest)) = self.rest.split_first() else {
                        break;
                    };
                    value = value.wrapping_mul(8).wrapping_add(digit - b'0');
                    self.rest = rest;
                }
                Some(value)
            }
            _ => Some(byte),
        })
    }

    fn hex_string(&mut self) -> Result<Vec<u8>, PdfError> {
        let mut out = Vec::new();
        let mut high = None;
        while let Some((&byte, rest)) = self.rest.split_first() {
            self.rest = rest;
            if byte == b'>' {
                out.extend(high.map(|value| value << 4));
                check_string_size(&out)?;
                return Ok(out);
            }
            if !space(byte) {
                let digit = hex(byte)?;
                if let Some(value) = high.take() {
                    out.push((value << 4) | digit);
                    check_string_size(&out)?;
                } else {
                    high = Some(digit);
                }
            }
        }
        Err(PdfError::Malformed("unterminated hex string"))
    }
}

pub(super) fn unsigned(word: &[u8]) -> Option<usize> {
    if word.is_empty() || !word.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(word).ok()?.parse().ok()
}

pub(super) fn space(byte: u8) -> bool {
    matches!(byte, 0 | 9 | 10 | 12 | 13 | 32)
}

pub(super) fn trim_space(bytes: &[u8]) -> &[u8] {
    let count = bytes.iter().take_while(|&&byte| space(byte)).count();
    &bytes[count..]
}

fn delimiter(byte: u8) -> bool {
    b"()<>[]{}/%".contains(&byte)
}

fn check_string_size(bytes: &[u8]) -> Result<(), PdfError> {
    if bytes.len() > MAX_TOKEN_BYTES {
        return Err(PdfError::StructureLimit("string length"));
    }
    Ok(())
}

pub(super) fn hex(byte: u8) -> Result<u8, PdfError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(PdfError::Malformed("invalid hexadecimal digit")),
    }
}

fn decode_name(bytes: &[u8]) -> Result<Cow<'_, [u8]>, PdfError> {
    if !bytes.contains(&b'#') {
        return Ok(Cow::Borrowed(bytes));
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut bytes = bytes.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte == b'#' {
            let high = bytes
                .next()
                .ok_or(PdfError::Malformed("unfinished name escape"))?;
            let low = bytes
                .next()
                .ok_or(PdfError::Malformed("unfinished name escape"))?;
            out.push((hex(high)? << 4) | hex(low)?);
        } else {
            out.push(byte);
        }
    }
    Ok(Cow::Owned(out))
}
