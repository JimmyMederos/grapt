//! PDF Standard handler. The only credential tried is the empty user
//! password. Construct a reader only after the user entry has verified.
use super::cipher::{aes_cbc, aes_schedule, md5, rc4, rc4_schedule};
use super::filters::take_budget;
use super::syntax::{Dict, ObjectId, Value};
use super::PdfError;
use std::cell::{Cell, RefCell};
use std::collections::{btree_map::Entry, BTreeMap};

const MAX_STRINGS_PER_PASS: usize = 262_144;

const PADDING: [u8; 32] = [
    0x28, 0xbf, 0x4e, 0x5e, 0x4e, 0x75, 0x8a, 0x41, 0x64, 0, 0x4e, 0x56, 0xff, 0xfa, 1, 8, 0x2e,
    0x2e, 0, 0xb6, 0xd0, 0x68, 0x3e, 0x80, 0x2f, 0x0c, 0xa9, 0xfe, 0x64, 0x53, 0x69, 0x7a,
];

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Method {
    Identity,
    Rc4,
    Aes,
}

enum Schedule {
    Rc4([u8; 256]),
    Aes([[u8; 16]; 11]),
}

pub(super) struct Security {
    schedules: RefCell<BTreeMap<(ObjectId, Method), Schedule>>,
    strings_left: Cell<usize>,
    key: Vec<u8>,
    strings: Method,
    streams: Method,
    metadata: bool,
}

fn method(dict: &Dict, key: &[u8]) -> Result<Method, PdfError> {
    let Some(filter) = dict.get(key) else {
        return Ok(Method::Identity);
    };
    let name = filter.name().ok_or(PdfError::Encrypted)?;
    if name == b"Identity" {
        return Ok(Method::Identity);
    }
    let cf = dict
        .get(b"CF".as_slice())
        .and_then(Value::dict)
        .and_then(|d| d.get(name))
        .and_then(Value::dict)
        .ok_or(PdfError::Encrypted)?;
    match cf.get(b"CFM".as_slice()).and_then(Value::name) {
        Some(b"V2") => Ok(Method::Rc4),
        Some(b"AESV2") => Ok(Method::Aes),
        Some(b"None") => Ok(Method::Identity),
        Some(b"AESV3") => Err(PdfError::Unsupported("AES-256 encryption (AESV3)")),
        _ => Err(PdfError::Encrypted),
    }
}

impl Security {
    pub fn open(dict: &Dict, id: &[u8]) -> Result<Self, PdfError> {
        let number = |key: &[u8]| dict.get(key).and_then(Value::as_uint);
        let string = |key: &[u8]| {
            dict.get(key)
                .and_then(Value::bytes)
                .filter(|s| s.len() == 32)
                .ok_or(PdfError::Encrypted)
        };
        if dict.get(b"Filter".as_slice()).and_then(Value::name) != Some(b"Standard") {
            return Err(PdfError::Encrypted);
        }
        let revision = number(b"R").ok_or(PdfError::Encrypted)?;
        let bits = match (number(b"V"), revision) {
            (Some(1), 2 | 3) => 40,
            (Some(2), 3) => number(b"Length").unwrap_or(40),
            (Some(4), 4) => 128,
            (Some(5), _) => return Err(PdfError::Unsupported("AES-256 encryption (V=5)")),
            (Some(_), _) => return Err(PdfError::Unsupported("encryption version or revision")),
            _ => return Err(PdfError::Encrypted),
        };
        if !(40..=128).contains(&bits) || bits % 8 != 0 {
            return Err(PdfError::Encrypted);
        }
        let len = bits / 8;
        let Some(Value::Integer(permissions)) = dict.get(b"P".as_slice()) else {
            return Err(PdfError::Encrypted);
        };
        let metadata = revision < 4
            || !matches!(
                dict.get(b"EncryptMetadata".as_slice()),
                Some(Value::Bool(false))
            );
        let mut input = PADDING.to_vec();
        input.extend_from_slice(string(b"O")?);
        input.extend_from_slice(&(*permissions as u32).to_le_bytes());
        input.extend_from_slice(id);
        if !metadata {
            input.extend_from_slice(&[0xff; 4]);
        }
        let mut digest = md5(&input);
        if revision >= 3 {
            for _ in 0..50 {
                digest = md5(&digest[..len]);
            }
        }
        let key = digest[..len].to_vec();
        let user = string(b"U")?;
        let expected = if revision == 2 {
            let mut u = PADDING.to_vec();
            rc4(rc4_schedule(&key)?, &mut u);
            u
        } else {
            let mut seed = PADDING.to_vec();
            seed.extend_from_slice(id);
            let mut u = md5(&seed).to_vec();
            for iteration in 0..20 {
                let round = key.iter().map(|byte| byte ^ iteration).collect::<Vec<_>>();
                rc4(rc4_schedule(&round)?, &mut u);
            }
            u
        };
        if user[..expected.len()] != expected {
            return Err(PdfError::Encrypted);
        }
        let (strings, streams) = if revision == 4 {
            (method(dict, b"StrF")?, method(dict, b"StmF")?)
        } else {
            (Method::Rc4, Method::Rc4)
        };
        Ok(Self {
            schedules: RefCell::default(),
            strings_left: Cell::new(MAX_STRINGS_PER_PASS),
            key,
            strings,
            streams,
            metadata,
        })
    }

    pub fn begin_render(&mut self) {
        self.strings_left.set(MAX_STRINGS_PER_PASS);
    }

    fn decrypt(&self, id: ObjectId, method: Method, data: &mut Vec<u8>) -> Result<(), PdfError> {
        if data.is_empty() || method == Method::Identity {
            return Ok(());
        }
        // Each string restarts the same object cipher. Reuse the initial
        // schedule even across repeated references to the same Form.
        let mut schedules = self.schedules.borrow_mut();
        let schedule = match schedules.entry((id, method)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let mut input = self.key.clone();
                input.extend_from_slice(&id.number.to_le_bytes()[..3]);
                input.extend_from_slice(&id.generation.to_le_bytes());
                let schedule = if method == Method::Aes {
                    input.extend_from_slice(b"sAlT");
                    Schedule::Aes(aes_schedule(md5(&input)))
                } else {
                    Schedule::Rc4(rc4_schedule(&md5(&input)[..input.len().min(16)])?)
                };
                entry.insert(schedule)
            }
        };
        match schedule {
            Schedule::Rc4(seed) => {
                rc4(*seed, data);
                Ok(())
            }
            Schedule::Aes(keys) => aes_cbc(keys, data),
        }
    }

    pub fn strings(&self, id: ObjectId, value: &mut Value) -> Result<(), PdfError> {
        match value {
            Value::String(data) if !data.is_empty() && self.strings != Method::Identity => {
                take_budget(
                    &self.strings_left,
                    1,
                    PdfError::StructureLimit("encrypted strings"),
                )?;
                self.decrypt(id, self.strings, data)?;
            }
            Value::Array(items) => {
                for item in items {
                    self.strings(id, item)?;
                }
            }
            Value::Dict(dict) => {
                for item in dict.values_mut() {
                    self.strings(id, item)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn stream(&self, id: ObjectId, dict: &Dict, raw: &mut Vec<u8>) -> Result<(), PdfError> {
        match dict.get(b"Type".as_slice()).and_then(Value::name) {
            Some(b"XRef") => Ok(()),
            Some(b"Metadata") if !self.metadata => Ok(()),
            _ => self.decrypt(id, self.streams, raw),
        }
    }
}
