//! PDF Standard handler. The only credential tried is the empty user
//! password. Construct a reader only after the user entry has verified.
use super::cipher::{
    aes128_schedule, aes256_schedule, aes_cbc, cbc_decrypt, hash_revision_6, md5, rc4,
    rc4_schedule, sha256,
};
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

enum FileKey {
    /// Mixed with each object's identity to derive that object's key.
    PerObject(Vec<u8>),
    /// The expanded AES-256 key that opens every string and stream.
    Direct(Box<[[u8; 16]; 15]>),
}

pub(super) struct Security {
    schedules: RefCell<BTreeMap<(ObjectId, Method), Schedule>>,
    strings_left: Cell<usize>,
    key: FileKey,
    strings: Method,
    streams: Method,
    metadata: bool,
}

fn method(dict: &Dict, key: &[u8], version: usize) -> Result<Method, PdfError> {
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
    match (version, cf.get(b"CFM".as_slice()).and_then(Value::name)) {
        (4, Some(b"V2")) => Ok(Method::Rc4),
        (4, Some(b"AESV2")) => Ok(Method::Aes),
        (5, Some(b"AESV3")) => match cf.get(b"Length".as_slice()) {
            None | Some(Value::Integer(32)) => Ok(Method::Aes),
            _ => Err(PdfError::Encrypted),
        },
        (_, Some(b"None")) => Ok(Method::Identity),
        _ => Err(PdfError::Encrypted),
    }
}

/// Recover the AES-256 file key from the user entry with the empty password.
fn aes256_key(dict: &Dict, revision: usize, metadata: bool) -> Result<FileKey, PdfError> {
    if !matches!(
        dict.get(b"Length".as_slice()),
        None | Some(Value::Integer(256))
    ) {
        return Err(PdfError::Encrypted);
    }
    let string = |key: &[u8]| {
        dict.get(key)
            .and_then(Value::bytes)
            .ok_or(PdfError::Encrypted)
    };
    let hash = if revision == 5 {
        sha256
    } else {
        hash_revision_6
    };
    // Hash, validation salt and key salt. Some writers zero-pad U to 127 bytes.
    let user = string(b"U")?;
    if user.len() != 48 && !(user.len() == 127 && user[48..].iter().all(|&b| b == 0)) {
        return Err(PdfError::Encrypted);
    }
    let mut key = <[u8; 32]>::try_from(string(b"UE")?).map_err(|_| PdfError::Encrypted)?;
    if hash(&user[32..40]) != user[..32] {
        return Err(PdfError::Encrypted);
    }
    // UE is exactly two blocks, with an implicit zero IV and no padding.
    cbc_decrypt(&aes256_schedule(&hash(&user[40..48])), [0; 16], &mut key);
    let keys = Box::new(aes256_schedule(&key));

    const INVALID_PERMISSIONS: PdfError = PdfError::Malformed("invalid encryption permissions");
    let Some(Value::Integer(permissions)) = dict.get(b"P".as_slice()) else {
        return Err(INVALID_PERMISSIONS);
    };
    let mut perms = dict
        .get(b"Perms".as_slice())
        .and_then(Value::bytes)
        .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
        .ok_or(INVALID_PERMISSIONS)?;
    // Perms is one ECB block, equivalent to one CBC block with a zero IV.
    cbc_decrypt(keys.as_slice(), [0; 16], &mut perms);
    if &perms[9..12] != b"adb"
        || perms[..4] != (*permissions as u32).to_le_bytes()
        || perms[8] != if metadata { b'T' } else { b'F' }
    {
        return Err(INVALID_PERMISSIONS);
    }
    Ok(FileKey::Direct(keys))
}

/// Recover the file key of revisions 2–4 with the empty password.
fn legacy_key(
    dict: &Dict,
    id: &[u8],
    revision: usize,
    bits: usize,
    metadata: bool,
) -> Result<Vec<u8>, PdfError> {
    let string = |key: &[u8]| {
        dict.get(key)
            .and_then(Value::bytes)
            .filter(|s| s.len() == 32)
            .ok_or(PdfError::Encrypted)
    };
    if !(40..=128).contains(&bits) || !bits.is_multiple_of(8) {
        return Err(PdfError::Encrypted);
    }
    let len = bits / 8;
    let Some(Value::Integer(permissions)) = dict.get(b"P".as_slice()) else {
        return Err(PdfError::Encrypted);
    };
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
    Ok(key)
}

impl Security {
    pub fn open(dict: &Dict, id: Option<&[u8]>) -> Result<Self, PdfError> {
        let number = |key: &[u8]| dict.get(key).and_then(Value::as_uint);
        if dict.get(b"Filter".as_slice()).and_then(Value::name) != Some(b"Standard") {
            return Err(PdfError::Encrypted);
        }
        let revision = number(b"R").ok_or(PdfError::Encrypted)?;
        let version = number(b"V").ok_or(PdfError::Encrypted)?;
        let metadata = revision < 4
            || !matches!(
                dict.get(b"EncryptMetadata".as_slice()),
                Some(Value::Bool(false))
            );
        let legacy = |bits| {
            let id = id.ok_or(PdfError::Encrypted)?;
            legacy_key(dict, id, revision, bits, metadata).map(FileKey::PerObject)
        };
        let key = match (version, revision) {
            (1, 2 | 3) => legacy(40)?,
            (2, 3) => legacy(number(b"Length").unwrap_or(40))?,
            (4, 4) => legacy(128)?,
            (5, 5 | 6) => aes256_key(dict, revision, metadata)?,
            _ => return Err(PdfError::Unsupported("encryption version or revision")),
        };
        let (strings, streams) = if version >= 4 {
            (
                method(dict, b"StrF", version)?,
                method(dict, b"StmF", version)?,
            )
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
        let file_key = match &self.key {
            FileKey::PerObject(key) => key,
            FileKey::Direct(keys) => return aes_cbc(keys.as_slice(), data),
        };
        // Each string restarts the same object cipher. Reuse the initial
        // schedule even across repeated references to the same Form.
        let mut schedules = self.schedules.borrow_mut();
        let schedule = match schedules.entry((id, method)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let mut input = file_key.clone();
                input.extend_from_slice(&id.number.to_le_bytes()[..3]);
                input.extend_from_slice(&id.generation.to_le_bytes());
                let schedule = if method == Method::Aes {
                    input.extend_from_slice(b"sAlT");
                    Schedule::Aes(aes128_schedule(&md5(&input)))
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
        // A leading Crypt filter replaces StmF. The decoder accepts only Identity.
        let filter = match dict.get(b"Filter".as_slice()) {
            Some(Value::Array(filters)) => filters.first(),
            filter => filter,
        };
        if filter.and_then(Value::name) == Some(b"Crypt") {
            return Ok(());
        }
        match dict.get(b"Type".as_slice()).and_then(Value::name) {
            Some(b"XRef") => Ok(()),
            Some(b"Metadata") if !self.metadata => Ok(()),
            _ => self.decrypt(id, self.streams, raw),
        }
    }
}
