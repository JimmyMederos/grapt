//! The declarative ToUnicode subset of a CMap. Do not execute PostScript.
use super::filters::take_budget;
use super::syntax::{Lexer, Token};
use super::PdfError;
use std::cell::Cell;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct CMap {
    entries: BTreeMap<(usize, u32), String>,
    spaces: Vec<(usize, u32, u32)>,
}

fn string(lexer: &mut Lexer<'_>) -> Result<Vec<u8>, PdfError> {
    match lexer.next()? {
        Some(Token::String(bytes)) => Ok(bytes),
        _ => Err(PdfError::Malformed("expected CMap string")),
    }
}

fn code(lexer: &mut Lexer<'_>) -> Result<(usize, u32), PdfError> {
    let bytes = string(lexer)?;
    if !(1..=4).contains(&bytes.len()) {
        return Err(PdfError::Unsupported("CMap code width"));
    }
    Ok((
        bytes.len(),
        bytes.into_iter().fold(0, |v, b| v << 8 | u32::from(b)),
    ))
}

fn increment(bytes: &mut [u8]) {
    for byte in bytes.iter_mut().rev() {
        *byte = byte.wrapping_add(1);
        if *byte != 0 {
            break;
        }
    }
}

fn unicode(bytes: &[u8]) -> Result<String, PdfError> {
    if bytes.len() > 512 {
        return Err(PdfError::StructureLimit("CMap destination length"));
    }
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
        return Ok("�".into());
    }
    let units = bytes
        .chunks_exact(2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]));
    Ok(char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect())
}

impl CMap {
    pub fn read(data: &[u8], budget: &Cell<usize>) -> Result<Self, PdfError> {
        let mut map = Self::default();
        let mut lexer = Lexer::new(data);
        while let Some(token) = lexer.next()? {
            let Token::Word(word) = token else {
                continue;
            };
            let end = match word {
                b"beginbfchar" => b"endbfchar".as_slice(),
                b"beginbfrange" => b"endbfrange",
                b"begincodespacerange" => b"endcodespacerange",
                _ => continue,
            };
            loop {
                let mut probe = Lexer::new(lexer.rest);
                if matches!(probe.next()?,Some(Token::Word(w)) if w==end) {
                    lexer = probe;
                    break;
                }
                let (width, start) = code(&mut lexer)?;
                let last = if word == b"beginbfchar" {
                    start
                } else {
                    let (other, end) = code(&mut lexer)?;
                    if width != other || end < start {
                        return Err(PdfError::Malformed("invalid CMap range"));
                    }
                    end
                };
                if word == b"begincodespacerange" {
                    if map.spaces.len() >= 64 {
                        return Err(PdfError::StructureLimit("CMap code spaces"));
                    }
                    map.spaces.push((width, start, last));
                    continue;
                }
                let count = u64::from(last) - u64::from(start) + 1;
                if count > 65536 {
                    return Err(PdfError::StructureLimit("CMap range"));
                }
                take_budget(
                    budget,
                    count as usize * 32,
                    PdfError::StructureLimit("font mappings"),
                )?;
                match lexer.next()? {
                    Some(Token::String(mut dst)) => {
                        for n in start..=last {
                            map.insert(width, n, &dst, budget)?;
                            increment(&mut dst);
                        }
                    }
                    Some(Token::OpenArray) => {
                        for n in start..=last {
                            map.insert(width, n, &string(&mut lexer)?, budget)?;
                        }
                        if !matches!(lexer.next()?, Some(Token::CloseArray)) {
                            return Err(PdfError::Malformed("invalid CMap array"));
                        }
                    }
                    _ => return Err(PdfError::Malformed("missing CMap destination")),
                }
            }
        }
        Ok(map)
    }

    fn insert(
        &mut self,
        width: usize,
        n: u32,
        dst: &[u8],
        budget: &Cell<usize>,
    ) -> Result<(), PdfError> {
        let text = unicode(dst)?;
        take_budget(
            budget,
            text.len(),
            PdfError::StructureLimit("font mappings"),
        )?;
        self.entries.insert((width, n), text);
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn lookup(&self, bytes: &[u8], composite: bool) -> (usize, Option<&str>) {
        if !composite {
            let entry = self.entries.get(&(1, u32::from(bytes[0])));
            return (1, entry.map(String::as_str));
        }
        let mut code = 0;
        for (i, &byte) in bytes.iter().take(4).enumerate() {
            code = code << 8 | u32::from(byte);
            let width = i + 1;
            if self.spaces.is_empty() {
                if let Some(text) = self.entries.get(&(width, code)) {
                    return (width, Some(text));
                }
            } else if self.spaces.iter().any(|&(w, lo, hi)| {
                // Each byte position has its own interval (ISO 32000-1, 9.7.6.2).
                let low = lo.to_be_bytes();
                let high = hi.to_be_bytes();
                w == width
                    && (0..width).all(|i| {
                        let j = 4 - width + i;
                        (low[j]..=high[j]).contains(&bytes[i])
                    })
            }) {
                return (width, self.entries.get(&(width, code)).map(String::as_str));
            }
        }
        // An invalid prefix must not swallow the next valid code.
        let width = if self.spaces.is_empty() {
            2.min(bytes.len())
        } else {
            1
        };
        (width, None)
    }
}
