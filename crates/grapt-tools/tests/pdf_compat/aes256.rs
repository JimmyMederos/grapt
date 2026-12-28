//! Revision 5 and 6 vectors from hashlib and cryptography, cross-checked with
//! an independent PDF library. The file key is bytes 20 to 3f, the content IV
//! is bytes 00 to 0f, and the salts are bytes 01 to 10.
use super::*;

const SALTS: &str = "0102030405060708090a0b0c0d0e0f10";
const CONTENT: &str = "000102030405060708090a0b0c0d0e0f6d7288b28692284c7c87a07dfa93d24a608ceb64d87a909fc45d4d575c1aed526cb12074f29846f3ed2aac1934b7fd40";
const META: &str = "000102030405060708090a0b0c0d0e0f53d6a23cf4fe2824f197f9731c03d025a5b28429214916239e8a18ff53a538b9";
// Sixteen bytes and a full padding block. Without the block, padding is bad.
const STRING: &str = "000102030405060708090a0b0c0d0e0fdb3e8b755de9cbc2001c2387790ccea7b1195414d8238e51cdca1682a18d2beb";
const PERMS: &str = "7b39de95913b4c96c763f67e452ab03a";
const PERMS_PLAIN_METADATA: &str = "6fe2e9a3b3c295dd8f96bcd9e8ba95d1";

struct Entry {
    revision: u8,
    hash: &'static str,
    wrapped: &'static str,
}

const EMPTY: [Entry; 2] = [
    Entry {
        revision: 5,
        hash: "66840dda154e8a113c31dd0ad32f7f3a366a80e8136979d8f5a101d3d29d6f72",
        wrapped: "2a3a630c3993c9add9ae6caa467e25d354d0ebed15695637937acb113899acc7",
    },
    Entry {
        revision: 6,
        hash: "8d1efb4f1bdbb651341704c2139de4f6be05d6d4609af56916b21646ed74825c",
        wrapped: "ae32f029b6a9eced4b72f35c2a6b8e71938dd825fb2c1c81e3d085c594fb9ceb",
    },
];
// Valid user entries for the nonempty password "fixture-reader".
const LOCKED: [Entry; 2] = [
    Entry {
        revision: 5,
        hash: "3084b215299e0f9bb31e7e53b6bc043381bcec44b540f3fe91e11da3217019de",
        wrapped: "0bd7e6a963c2eb80ea479817e89bd471fbeb9c225be8c01d13d94cc069b3c6a7",
    },
    Entry {
        revision: 6,
        hash: "0b1ec868a00b4394deda2a4b70ac9a2ffed301d578697c02488f719cf4cd293e",
        wrapped: "35b32312dede41b6852ba77b4cd23a97092f0f30ae070c075a1b5fb526d8a7c8",
    },
];

impl Entry {
    fn keys(&self) -> String {
        let Self { hash, wrapped, .. } = self;
        format!("/U <{hash}{SALTS}> /UE <{wrapped}>")
    }

    fn dict(&self, keys: &str, extra: &str) -> String {
        self.raw_dict(keys, &format!("/P -4 /Perms <{PERMS}> {extra}"))
    }

    fn raw_dict(&self, keys: &str, extra: &str) -> String {
        let revision = self.revision;
        format!("<< /Filter /Standard /V 5 /R {revision} {keys} /StmF /StdCF /StrF /StdCF /CF << /StdCF << /CFM /AESV3 /Length 32 >> >> {extra} >>")
    }
}

fn unhex(text: &str) -> TestResult<Vec<u8>> {
    text.as_bytes()
        .chunks_exact(2)
        .map(|pair| Ok(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?))
        .collect()
}

fn document(encrypt: &str, content: &[u8], string: &str) -> TestResult<Vec<u8>> {
    let catalog = format!("<< /Type /Catalog /Pages 2 0 R /Empty () /Extra [<{string}>] >>");
    classic(
        &[
            catalog.as_bytes(),
            PAGES,
            PAGE,
            content,
            FONT,
            encrypt.as_bytes(),
        ],
        "/Encrypt 6 0 R",
    )
}

fn read(encrypt: &str, content: &[u8], string: &str) -> TestResult<Result<String, PdfError>> {
    let pdf = document(encrypt, content, string)?;
    Ok(read_page_report(&pdf, &PageRange::parse("1")?)
        .and_then(|report| report.into_pages())
        .map(|mut pages| pages.remove(0).text))
}

fn open_content() -> TestResult<Vec<u8>> {
    Ok(stream("/Filter /FlateDecode", &unhex(CONTENT)?))
}

#[test]
fn empty_user_password_opens_strings_and_streams() -> TestResult {
    let content = open_content()?;
    let plain = b"BT /F 12 Tf (Meta) Tj ET";
    for entry in &EMPTY {
        for (perms, flag, metadata) in [
            (PERMS, "", unhex(META)?),
            (PERMS, "/EncryptMetadata true", unhex(META)?),
            (
                PERMS_PLAIN_METADATA,
                "/EncryptMetadata false",
                plain.to_vec(),
            ),
        ] {
            let extra = format!("/Length 256 /P -4 /Perms <{perms}> {flag}");
            let dict = entry.raw_dict(&entry.keys(), &extra);
            assert_eq!(read(&dict, &content, STRING)??, "Open");
            let metadata = stream("/Type /Metadata /Subtype /XML", &metadata);
            assert_eq!(read(&dict, &metadata, STRING)??, "Meta");
        }
        // Also accept writers that omit Length and zero-pad U.
        let padded = entry
            .keys()
            .replace(SALTS, &format!("{SALTS}{}", "0".repeat(158)));
        assert_eq!(read(&entry.dict(&padded, ""), &content, STRING)??, "Open");
    }
    Ok(())
}

#[test]
fn encrypted_pages_are_indexed_by_a_clear_xref_stream() -> TestResult {
    let content = open_content()?;
    let page =
        b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources << /Font << /F 5 0 R >> >> >>";
    for entry in &EMPTY {
        let encrypt = entry.dict(&entry.keys(), "/Length 256");
        let mut pdf = b"%PDF-2.0\n".to_vec();
        let mut offsets = Vec::new();
        for object in [CATALOG, PAGES, page, &content, FONT, encrypt.as_bytes()] {
            offsets.push(append(&mut pdf, offsets.len() + 1, object)?);
        }
        let start = pdf.len();
        offsets.push(start);
        // Object zero is free. Each live row has a four-byte offset and generation zero.
        let mut rows = vec![0, 0, 0, 0, 0, 255, 255];
        for offset in offsets {
            rows.push(1);
            rows.extend_from_slice(&u32::try_from(offset)?.to_be_bytes());
            rows.extend_from_slice(&[0, 0]);
        }
        let trailer = format!(
            "/Type /XRef /Size 8 /W [1 4 2] /Root 1 0 R /Encrypt 6 0 R /ID [<{SALTS}> <{SALTS}>]"
        );
        append(&mut pdf, 7, &stream(&trailer, &rows))?;
        writeln!(pdf, "startxref\n{start}\n%%EOF")?;
        assert_eq!(page_text(&pdf, "1")?, "Open");
    }
    Ok(())
}

#[test]
fn cross_reference_streams_and_identity_filters_stay_clear() -> TestResult {
    let dict = EMPTY[0].dict(&EMPTY[0].keys(), "");
    let plain = b"BT /F 12 Tf (Plain) Tj ET";
    let xref = stream("/Type /XRef /ID [<01> <02>]", plain);
    assert_eq!(read(&dict, &xref, STRING)??, "Plain");
    let streams = dict.replace("/StmF /StdCF", "/StmF /Identity");
    assert_eq!(read(&streams, &stream("", plain), STRING)??, "Plain");
    let strings = dict.replace("/StrF /StdCF", "/StrF /Identity");
    assert_eq!(read(&strings, &open_content()?, "0102")??, "Open");
    Ok(())
}

#[test]
fn crypt_filter_exempts_only_identity_streams() -> TestResult {
    let dict = EMPTY[1].dict(&EMPTY[1].keys(), "");
    let plain = b"BT /F 12 Tf (Plain) Tj ET";
    for params in [
        "/Filter /Crypt",
        "/Filter [/Crypt] /DecodeParms [<< /Name /Identity >>]",
    ] {
        assert_eq!(read(&dict, &stream(params, plain), STRING)??, "Plain");
    }
    let chain = "/Filter [/Crypt /FlateDecode] /DecodeParms [<< /Name /Identity >> null]";
    assert_eq!(
        read(&dict, &stream(chain, &compressed(plain)?), STRING)??,
        "Plain"
    );
    for params in [
        "/Filter /Crypt /DecodeParms << /Name /StdCF >>",
        "/Filter [/FlateDecode /Crypt]",
    ] {
        assert!(matches!(
            read(&dict, &stream(params, &unhex(CONTENT)?), STRING)?,
            Err(PdfError::Unsupported("stream filter"))
        ));
    }
    Ok(())
}

#[test]
fn a_required_user_password_is_refused() -> TestResult {
    for entry in &LOCKED {
        let dict = entry.dict(&entry.keys(), "");
        assert!(matches!(
            read(&dict, &open_content()?, STRING)?,
            Err(PdfError::Encrypted)
        ));
    }
    Ok(())
}

#[test]
fn malformed_entries_and_versions_are_refused() -> TestResult {
    let content = open_content()?;
    for entry in &EMPTY {
        let keys = entry.keys();
        let good = entry.dict(&keys, "");
        for dict in [
            entry.dict("", ""),
            entry.dict(&keys.replace("0f10>", "0f>"), ""),
            entry.dict(&keys.replace("0f10>", "0f1001>"), ""),
            entry.dict(&keys.replace("/UE", "/Missing"), ""),
            entry.dict(&keys.replace("/UE <", "/UE <00"), ""),
            entry.dict(&keys.replace(entry.wrapped, &entry.wrapped[2..]), ""),
            entry.dict(&keys, "/Length 128"),
            entry.dict(&keys, "/Length /Bad"),
            good.replace("AESV3", "AESV2"),
            good.replace("/Length 32", "/Length 16"),
        ] {
            assert!(
                matches!(read(&dict, &content, STRING)?, Err(PdfError::Encrypted)),
                "{dict}"
            );
        }
        for revision in [4, 7] {
            let dict = good.replace(&format!("/R {}", entry.revision), &format!("/R {revision}"));
            assert!(matches!(
                read(&dict, &content, STRING)?,
                Err(PdfError::Unsupported("encryption version or revision"))
            ));
        }
    }
    Ok(())
}

#[test]
fn permissions_must_match_the_file_key_and_encryption_dictionary() -> TestResult {
    let content = open_content()?;
    for entry in &EMPTY {
        let keys = entry.keys();
        for dict in [
            entry.raw_dict(&keys, "/P -4"),
            entry.raw_dict(&keys, &format!("/Perms <{PERMS}>")),
            entry.raw_dict(&keys, &format!("/P /Bad /Perms <{PERMS}>")),
            entry.raw_dict(&keys, "/P -4 /Perms /Bad"),
            entry.raw_dict(&keys, &format!("/P -4 /Perms <{}>", &PERMS[2..])),
            entry.raw_dict(&keys, &format!("/P -4 /Perms <{PERMS}00>")),
            entry.raw_dict(&keys, &format!("/P -8 /Perms <{PERMS}>")),
            entry.dict(&keys, "/EncryptMetadata false"),
            entry.raw_dict(
                &keys,
                &format!("/P -4 /Perms <{PERMS_PLAIN_METADATA}> /EncryptMetadata true"),
            ),
            // Correct P and metadata, but the decrypted marker is "bad".
            entry.raw_dict(&keys, "/P -4 /Perms <bf99fe92036cee3dfacc46b064b3aa5f>"),
            entry.dict(&keys.replace(entry.wrapped, &"0".repeat(64)), ""),
        ] {
            assert!(
                matches!(
                    read(&dict, &content, STRING)?,
                    Err(PdfError::Malformed("invalid encryption permissions"))
                ),
                "{dict}"
            );
        }
    }
    Ok(())
}

#[test]
fn damaged_ciphertext_is_malformed() -> TestResult {
    for entry in &EMPTY {
        let dict = entry.dict(&entry.keys(), "");
        // Short, only an IV, not whole blocks, and without its padding block.
        for bytes in [1, 15, 16, 31, 33, 32] {
            let string = &STRING[..2 * bytes];
            assert!(matches!(
                read(&dict, &open_content()?, string)?,
                Err(PdfError::Malformed(_))
            ));
            assert!(matches!(
                read(&dict, &stream("", &unhex(string)?), STRING)?,
                Err(PdfError::Malformed(_))
            ));
        }
        // Valid final length byte, but the two padding bytes are 01 02.
        let mixed = "000102030405060708090a0b0c0d0e0f49839d81a919b5ef905284e9853031df";
        assert!(matches!(
            read(&dict, &open_content()?, mixed)?,
            Err(PdfError::Malformed("invalid AES padding"))
        ));
        assert_eq!(read(&dict, &stream("", b""), "")??, "");
    }
    Ok(())
}
