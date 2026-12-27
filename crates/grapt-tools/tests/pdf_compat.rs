//! Synthetic documents with deliberately small cross-reference tables.
use flate2::{write::ZlibEncoder, Compression};
use grapt_tools::pdf::{read_page_report, read_pages, PageRange, PdfError};
use std::io::Write;

#[path = "pdf_compat/metrics.rs"]
mod metrics;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const CATALOG: &[u8] = b"<< /Type /Catalog /Pages 2 0 R >>";
const PAGES: &[u8] = b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>";
const PAGE:&[u8]=b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources << /Font << /F 5 0 R >> /XObject << /X 6 0 R >> >> >>";
const FONT: &[u8] = b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>";

fn stream(params: &str, bytes: &[u8]) -> Vec<u8> {
    let mut data = format!("<< /Length {} {params} >>\nstream\n", bytes.len()).into_bytes();
    data.extend_from_slice(bytes);
    data.extend_from_slice(b"\nendstream");
    data
}

fn compressed(bytes: &[u8]) -> TestResult<Vec<u8>> {
    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    z.write_all(bytes)?;
    Ok(z.finish()?)
}

fn append(pdf: &mut Vec<u8>, id: usize, obj: &[u8]) -> TestResult<usize> {
    let offset = pdf.len();
    writeln!(pdf, "{id} 0 obj")?;
    pdf.extend_from_slice(obj);
    pdf.extend_from_slice(b"\nendobj\n");
    Ok(offset)
}

fn classic(objects: &[&[u8]], trailer: &str) -> TestResult<Vec<u8>> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for obj in objects {
        offsets.push(append(&mut pdf, offsets.len() + 1, obj)?);
    }
    let start = pdf.len();
    let size = objects.len() + 1;
    writeln!(pdf, "xref\n0 {size}\n0000000000 65535 f ")?;
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ")?;
    }
    writeln!(
        pdf,
        "trailer\n<< /Size {size} /Root 1 0 R {trailer} >>\nstartxref\n{start}\n%%EOF"
    )?;
    Ok(pdf)
}

fn text(content: &[u8], font: &[u8], extra: &[u8]) -> TestResult<String> {
    let pdf = classic(&[CATALOG, PAGES, PAGE, content, font, extra], "")?;
    Ok(read_pages(&pdf, &PageRange::parse("1")?)?.remove(0).text)
}

#[test]
fn unicode_ranges_variable_width_and_surrogate_pairs() -> TestResult {
    let cmap = b"begincmap
    3 begincodespacerange <00> <7F> <8000> <8FFF> <900000> <9FFFFF> endcodespacerange
    2 beginbfchar <01> <00660069> <900001> <D83DDE80> endbfchar
    2 beginbfrange <8000> <8002> <0041> <03> <04> [<03B1> <03B2>] endbfrange endcmap";
    for encoding in ["Identity-H", "Identity-V"] {
        let font = format!("<< /Subtype /Type0 /Encoding /{encoding} /ToUnicode 6 0 R >>");
        let content = stream("", b"BT /F 12 Tf <018000800180020304900001> Tj ET");
        assert_eq!(
            text(
                &content,
                font.as_bytes(),
                &stream("/Filter /FlateDecode", &compressed(cmap)?)
            )?,
            "fiABCαβ🚀"
        );
    }
    assert_eq!(
        text(
            &stream("", b"BT /F 12 Tf <004103b2> Tj ET"),
            b"<< /Subtype /Type0 /Encoding /Identity-H /ToUnicode 6 0 R >>",
            &stream("", b"1 beginbfchar <0041> <03B1> endbfchar")
        )?,
        "α�"
    );
    let huge = stream(
        "",
        b"1 beginbfrange <00000000> <FFFFFFFF> <0000> endbfrange",
    );
    assert!(text(
        &stream("", b"BT /F 12 Tf (A) Tj ET"),
        b"<< /Subtype /Type0 /ToUnicode 6 0 R >>",
        &huge
    )
    .is_err());
    Ok(())
}

#[test]
fn simple_fonts_apply_differences_and_replace_controls() -> TestResult {
    for subtype in ["TrueType", "MMType1", "Type1", "Type3"] {
        for (base, last) in [
            ("MacRomanEncoding", "Ä"),
            ("PDFDocEncoding", "•"),
            ("WinAnsiEncoding", "€"),
            ("StandardEncoding", "�"),
        ] {
            let font = format!("<< /Subtype /{subtype} /Encoding 6 0 R >>");
            let encoding=format!("<< /BaseEncoding /{base} /Differences [65 /eacute /uni03A3 /u1F600 /fi /A_B /unknown] >>");
            assert_eq!(
                text(
                    &stream("", b"BT /F 12 Tf <4142434445460080> Tj ET"),
                    font.as_bytes(),
                    encoding.as_bytes()
                )?,
                format!("éΣ😀ﬁAB��{last}")
            );
        }
    }
    Ok(())
}

#[test]
fn forms_shadow_and_inherit_resources_and_skip_binary_pixels() -> TestResult {
    let form=stream("/Subtype /Form /Resources << /Font << /F << /Subtype /TrueType /Encoding /WinAnsiEncoding >> >> >>",
        b"BT /F 12 Tf <80> Tj ET");
    let content = stream(
        "",
        b"q 1 0 0 1 0 0 cm /P BMC 0 0 m 8 8 l S 0 0 d0 EMC
        BI /W 6 /H 1 /BPC 8 /CS /G ID \xff EI ( EI /X Do Q BT /F 12 Tf (After) Tj ET",
    );
    assert_eq!(text(&content, FONT, &form)?, "€\nAfter");
    let content = stream("", b"/X Do");
    assert_eq!(
        text(
            &content,
            FONT,
            &stream("/Subtype /Form", b"BT /F 12 Tf (Inherited) Tj ET")
        )?,
        "Inherited"
    );
    assert!(text(&content, FONT, &stream("/Subtype /Form", b"/X Do")).is_err());
    Ok(())
}

#[test]
fn ascii_filters_and_tiff_prediction() -> TestResult {
    // Independently encoded zlib bytes in Adobe ASCII85.
    let ascii = br#"Garg^;:'Mc0JlZ58Q3uTc:H1'do6Up;K*'G!)C`BF8~>"#;
    assert_eq!(
        text(
            &stream(
                "/Filter [/ASCII85Decode /FlateDecode] /DecodeParms [null null]",
                ascii
            ),
            FONT,
            b"null"
        )?,
        "Chain"
    );
    assert_eq!(
        text(
            &stream(
                "/Filter /ASCIIHexDecode",
                b"4254202f4620313220546620284865782920546a204554>"
            ),
            FONT,
            b"null"
        )?,
        "Hex"
    );
    let mut data = b"BT /F 12 Tf (TIFF) Tj ET".to_vec();
    for i in (3..data.len()).rev() {
        data[i] = data[i].wrapping_sub(data[i - 3]);
    }
    let filter=format!("/Filter /FlateDecode /DecodeParms << /Predictor 2 /Columns {} /Colors 3 /BitsPerComponent 8 >>",data.len()/3);
    assert_eq!(
        text(&stream(&filter, &compressed(&data)?), FONT, b"null")?,
        "TIFF"
    );
    assert!(text(
        &stream(
            "/Filter /FlateDecode /DecodeParms << /Predictor 2 /Columns 0 >>",
            &compressed(&data)?
        ),
        FONT,
        b"null"
    )
    .is_err());
    Ok(())
}

#[test]
fn reports_unreadable_pages_without_losing_later_pages() -> TestResult {
    let pdf = classic(
        &[
            CATALOG,
            b"<< /Type /Pages /Kids [6 0 R 3 0 R] /Count 2 >>",
            PAGE,
            &stream("", b"BT /F 12 Tf (Readable) Tj ET"),
            FONT,
            b"<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>",
            &stream("/Filter /LZWDecode", b"bad"),
        ],
        "",
    )?;
    let report = read_page_report(&pdf, &PageRange::parse("1-2")?)?;
    assert_eq!(report.pages[0].number, 2);
    assert_eq!(report.pages[0].text, "Readable");
    assert!(matches!(
        report.unreadable.as_slice(),
        [(1, PdfError::Unsupported(_))]
    ));
    assert!(matches!(
        read_page_report(&pdf, &PageRange::parse("1")?),
        Err(PdfError::Unsupported(_))
    ));
    Ok(())
}

fn modern(hybrid: bool, predictor: u8, padded: bool) -> TestResult<Vec<u8>> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let header = format!(
        "1 0 2 {} 3 {} ",
        CATALOG.len() + 1,
        CATALOG.len() + PAGES.len() + 2
    );
    let mut members = [header.as_bytes(), CATALOG, b" ", PAGES, b" ", PAGE].concat();
    if padded {
        // The xref stream accounts for eight seven-byte rows and eight predictor tags.
        members.resize(grapt_tools::pdf::MAX_DECODED_BYTES - 64, b' ');
    }
    let group = stream(
        &format!(
            "/Type /ObjStm /N 3 /First {} /Filter /FlateDecode",
            header.len()
        ),
        &compressed(&members)?,
    );
    let content = append(&mut pdf, 4, &stream("", b"BT /F 12 Tf (Modern) Tj ET"))?;
    let font = append(&mut pdf, 5, FONT)?;
    let container = append(&mut pdf, 6, &group)?;
    let xref = pdf.len();
    let mut data = Vec::new();
    let mut previous = [0u8; 7];
    for (kind, offset, index) in [
        (0, 0, 0),
        (2, 6, 0),
        (2, 6, 1),
        (2, 6, 2),
        if hybrid { (0, 0, 0) } else { (1, content, 0) },
        (1, font, 0),
        (1, container, 0),
        (1, xref, 0),
    ] {
        let mut row = [kind, 0, 0, 0, 0, 0, index];
        row[1..5].copy_from_slice(&u32::try_from(offset)?.to_be_bytes());
        data.push(predictor);
        for i in 0..7 {
            let left = if i == 0 { 0 } else { row[i - 1] };
            let up = previous[i];
            let corner = if i == 0 { 0 } else { previous[i - 1] };
            let predicted = match predictor {
                0 => 0,
                1 => left,
                2 => up,
                3 => left / 2 + up / 2 + (left % 2 + up % 2) / 2,
                _ => {
                    let estimate = i32::from(left) + i32::from(up) - i32::from(corner);
                    [left, up, corner]
                        .into_iter()
                        .min_by_key(|&x| (estimate - i32::from(x)).abs())
                        .ok_or("predictor")?
                }
            };
            data.push(row[i].wrapping_sub(predicted));
        }
        previous = row;
    }
    let params=format!("/Type /XRef /Root 1 0 R /Size 8 /W [1 4 2] /Index [0 4 4 4] /Filter /FlateDecode /DecodeParms << /Predictor {} /Columns 7 >>",10+predictor);
    append(&mut pdf, 7, &stream(&params, &compressed(&data)?))?;
    let start = if hybrid {
        let classic = pdf.len();
        writeln!(pdf,"xref\n0 5\n0000000000 65535 f \n0000000000 00000 f \n0000000000 00000 f \n0000000000 00000 f \n{content:010} 00000 n \ntrailer\n<< /Root 1 0 R /Size 8 /XRefStm {xref} >>")?;
        classic
    } else {
        xref
    };
    writeln!(pdf, "startxref\n{start}\n%%EOF")?;
    let update = pdf.len();
    writeln!(pdf,"xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 8 /Prev {start} >>\nstartxref\n{update}\n%%EOF")?;
    Ok(pdf)
}

#[test]
fn compressed_page_tree_hybrid_revisions_and_png_rows() -> TestResult {
    for hybrid in [true, false] {
        for predictor in 0..5 {
            let pdf = modern(hybrid, predictor, false)?;
            assert_eq!(read_pages(&pdf, &PageRange::parse("1")?)?[0].text, "Modern");
        }
    }
    Ok(())
}

#[test]
fn compressed_page_tree_does_not_spend_the_content_budget() -> TestResult {
    let pdf = modern(false, 0, true)?;
    assert_eq!(read_pages(&pdf, &PageRange::parse("1")?)?[0].text, "Modern");
    Ok(())
}

#[test]
fn empty_user_password_requires_a_matching_user_entry() -> TestResult {
    // Independent known answers from hashlib and cryptography for object
    // 4 generation 0, fixed file ID and the content "BT /F 12 Tf (Open) Tj ET".
    for (revision,aes,owner,user,cipher) in [
(2,false,"c92422687facee686e373f10b5c7d04738053152f7e2ee30e11c69ec442576ab","19794f9d50ebc9182f8a72bb20274501272fe2bee8bbe219d98cb9360ba26be1","e731039863954e169ff7e44311023a91ca22a392e8c497c9"),
(3,false,"566fa873ee33c797cd3b904fdadf814afa34df9a38f6ed41b984e2c6da2aa6f5","36abf419f6a4696788160b0259a1f80c00000000000000000000000000000000","e408ab9480fdc38d1e5a0605fde3d9dd8d3f6fa63d54e074"),
(4,false,"566fa873ee33c797cd3b904fdadf814afa34df9a38f6ed41b984e2c6da2aa6f5","36abf419f6a4696788160b0259a1f80c00000000000000000000000000000000","e408ab9480fdc38d1e5a0605fde3d9dd8d3f6fa63d54e074"),
(4,true,"566fa873ee33c797cd3b904fdadf814afa34df9a38f6ed41b984e2c6da2aa6f5","cf35f9992f284ce58a24912b1af1009100000000000000000000000000000000","000102030405060708090a0b0c0d0e0f3de2f305692857c509b9ed196a296c4b037d266349d66d59ff7826925f2e52e6"),
    ]{
        let options=match (revision,aes){
            (2,_)=>"/V 1 /Length 40",
            (3,_)=>"/V 2 /Length 128",
            (4,false)=>"/V 4 /Length 128 /StmF /StdCF /StrF /StdCF /CF << /StdCF << /CFM /V2 >> >>",
            _=>"/V 4 /Length 128 /StmF /StdCF /StrF /StdCF /CF << /StdCF << /CFM /AESV2 >> >> /EncryptMetadata false",
        };
        let bytes=cipher.as_bytes().chunks_exact(2).map(|s|->TestResult<u8>{Ok(u8::from_str_radix(std::str::from_utf8(s)?,16)?)}).collect::<TestResult<Vec<_>>>()?;
        let content=stream("",&bytes);
        let build=|entry:&str, content:&[u8]|{
            let dict=format!("<< /Filter /Standard /R {revision} {options} /P -4 /O <{owner}> /U <{entry}> >>");
            classic(&[b"<< /Type /Catalog /Pages 2 0 R /Empty () >>",PAGES,PAGE,content,FONT,dict.as_bytes()],
            "/ID [<000102030405060708090a0b0c0d0e0f> <000102030405060708090a0b0c0d0e0f>] /Encrypt 6 0 R")
        };
        let range=PageRange::parse("1")?;
        assert_eq!(read_pages(&build(user, &content)?,&range)?[0].text,"Open");
        if aes {
            assert!(read_pages(&build(user, &stream("", b""))?, &range)?[0].text.is_empty());
            for length in [1, 16, 31, 33] {
                assert!(matches!(read_pages(&build(user, &stream("", &vec![0;length]))?, &range), Err(PdfError::Malformed(_))));
            }
        }
        assert!(matches!(read_pages(&build(&"0".repeat(64), &content)?,&range),Err(PdfError::Encrypted)));
    }
    Ok(())
}

#[test]
fn never_guesses_text_for_unknown_encodings() -> TestResult {
    let content = stream("", b"BT /F 12 Tf (mm) Tj ET");
    let cmap = stream("", b"begincmap 1 begincidchar <6d> 12 endcidchar endcmap");
    for fields in [
        "/Subtype /Type0 /Encoding /Identity-H",
        "/Subtype /Type0 /Encoding /Identity-V",
        "/Subtype /Type0 /Encoding 6 0 R",
        "/Subtype /Type0 /ToUnicode 6 0 R",
        "/Subtype /Type0",
        "/Subtype /Type1 /BaseFont /Symbol",
        "/Subtype /Type1 /BaseFont /ZapfDingbats",
        "/Subtype /TrueType /BaseFont /Custom /Encoding << >>",
        "/Subtype /Type1 /BaseFont /Helvetica /Encoding 17",
    ] {
        let font = format!("<< {fields} >>");
        let pdf = classic(
            &[CATALOG, PAGES, PAGE, &content, font.as_bytes(), &cmap],
            "",
        )?;
        assert!(
            matches!(
                read_pages(&pdf, &PageRange::parse("1")?),
                Err(PdfError::Unsupported("font encoding"))
            ),
            "{fields}"
        );
    }
    Ok(())
}

#[test]
fn simple_and_composite_code_widths_respect_byte_boundaries() -> TestResult {
    let cmap = stream(
        "",
        b"1 begincodespacerange <0000> <FFFF> endcodespacerange
        3 beginbfchar <41> <0058> <42> <0059> <4142> <005A> endbfchar",
    );
    assert_eq!(
        text(
            &stream("", b"BT /F 12 Tf (AB) Tj ET"),
            b"<< /Subtype /TrueType /ToUnicode 6 0 R >>",
            &cmap
        )?,
        "XY"
    );
    let cmap = stream(
        "",
        b"2 begincodespacerange <00> <7F> <8140> <9FFC> endcodespacerange
        3 beginbfchar <20> <0041> <8220> <0042> <8240> <0043> endbfchar",
    );
    assert_eq!(
        text(
            &stream("", b"BT /F 12 Tf <82208240> Tj ET"),
            b"<< /Subtype /Type0 /ToUnicode 6 0 R >>",
            &cmap
        )?,
        "�AC"
    );
    Ok(())
}

#[test]
fn indirect_arrays_and_a_broken_later_subtree() -> TestResult {
    let pdf = classic(
        &[
            CATALOG,
            b"<< /Type /Pages /Kids 6 0 R /Count 2 >>",
            PAGE,
            &stream("", b"BT /F 12 Tf (A) Tj ET"),
            b"<< /Subtype /Type1 /BaseFont /Helvetica /Encoding << /Differences 7 0 R >> >>",
            b"[3 0 R 8 0 R]",
            b"[65 /Omega]",
            b"<< /Type /Pages /Kids 8 0 R /Count 1 >>",
        ],
        "",
    )?;
    assert_eq!(read_pages(&pdf, &PageRange::parse("1")?)?[0].text, "Ω");
    let report = read_page_report(&pdf, &PageRange::parse("1-2")?)?;
    assert_eq!(report.pages[0].text, "Ω");
    assert!(matches!(
        report.unreadable.as_slice(),
        [(2, PdfError::Malformed(_))]
    ));
    Ok(())
}

#[test]
fn filtered_inline_image_ends_at_filter_eod() -> TestResult {
    let mut z = ZlibEncoder::new(Vec::new(), Compression::none());
    z.write_all(b"\nEI BT /F 12 Tf (fake) Tj ET ")?;
    let binary = z.finish()?;
    assert!(binary.windows(4).any(|w| w == b"\nEI "));
    for (filter, image) in [
        ("/Fl", binary.as_slice()),
        ("[/ASCII85Decode]", b"!\nEI !!~>"),
        ("/AHx", b"4142>"),
    ] {
        let content = [
            format!("BI /F {filter} ID ").as_bytes(),
            image,
            b" EI BT /F 12 Tf (real) Tj ET",
        ]
        .concat();
        assert_eq!(text(&stream("", &content), FONT, b"null")?, "real");
    }
    assert!(text(
        &stream("", b"BI /F /DCT ID x\nEI BT /F 12 Tf (fake) Tj ET"),
        FONT,
        b"null"
    )
    .is_err());
    Ok(())
}

#[test]
fn encrypted_form_reuses_object_keys_and_bounds_string_work() -> TestResult {
    // Synthetic V1/R3 vectors from hashlib and cryptography. Object 4 is
    // zlib("/X Do " x 64) and object 6 draws one letter Z per invocation.
    let draws = stream(
        "/Filter /FlateDecode",
        b"\x58\x07\x67\x2c\xb6\xa9\xf8\x80\xaf\xc2\xf2\xd1\xdb\xdd\xd2\xd3\x81\xfa\x6f",
    );
    let form =
        b"\x85\x11\x23\xa8\x18\xca\xcf\x53\x47\xdf\xb7\x84\x36\x91\x18\xb4\x36\xb3\x89\xca\x76";
    let catalog = b"<< /Type /Catalog /Pages 2 0 R /Extra [(a)] >>";
    let build = |strings: &str| {
        classic(&[
        catalog, PAGES, PAGE, &draws, FONT,
        &stream(&format!("/Subtype /Form /Strings [{strings}]"), form),
        b"<< /Filter /Standard /V 1 /R 3 /P -4
            /O <000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f>
            /U <e8de3738cfac9259ade9c410ae3fbf3400000000000000000000000000000000> >>",
    ], "/Encrypt 7 0 R /ID [<000102030405060708090a0b0c0d0e0f> <000102030405060708090a0b0c0d0e0f>]")
    };
    let range = PageRange::parse("1")?;
    let open = build(&"()".repeat(10000))?;
    assert_eq!(read_pages(&open, &range)?[0].text, ["Z"; 64].join("\n"));
    // 64 calls spend exactly the render allowance. The string in the
    // catalog belongs to the independent structure allowance.
    let full = build(&"(a)".repeat(4096))?;
    assert_eq!(read_pages(&full, &range)?[0].text, ["Z"; 64].join("\n"));
    let costly = build(&"(a)".repeat(5000))?;
    assert!(matches!(
        read_pages(&costly, &range),
        Err(PdfError::StructureLimit("encrypted strings"))
    ));
    Ok(())
}

#[test]
fn only_range_ends_are_clamped() -> TestResult {
    let pdf = classic(
        &[
            CATALOG,
            b"<< /Type /Pages /Kids [3 0 R 6 0 R] /Count 2 >>",
            PAGE,
            &stream("", b"BT /F 12 Tf (One) Tj ET"),
            FONT,
            b"<< /Type /Page /Parent 2 0 R >>",
        ],
        "",
    )?;
    let report = read_page_report(&pdf, &PageRange::parse("1-3")?)?;
    assert_eq!(report.clamped_to, Some(2));
    assert!(matches!(
        read_pages(&pdf, &PageRange::parse("1-3")?),
        Err(PdfError::PageOutOfBounds {
            requested: 3,
            available: 2
        })
    ));
    assert_eq!(report.pages.len(), 2);
    for invalid in ["3-4", "1,3", "1-3,3"] {
        assert!(matches!(
            read_page_report(&pdf, &PageRange::parse(invalid)?),
            Err(PdfError::PageOutOfBounds {
                requested: 3,
                available: 2
            })
        ));
    }
    Ok(())
}

#[test]
fn unsupported_encryption_does_not_imply_a_bad_password() -> TestResult {
    let pdf = classic(&[CATALOG,PAGES,PAGE],
        "/ID [<01> <01>] /Encrypt << /Filter /Standard /V 5 /R 6 /CF << /StdCF << /CFM /AESV3 >> >> >>")?;
    assert!(
        matches!(read_pages(&pdf, &PageRange::parse("1")?), Err(PdfError::Unsupported(reason)) if reason.contains("AES-256"))
    );
    Ok(())
}

#[test]
fn positioned_invoice_numbers_and_prose_stay_separate() -> TestResult {
    let font =
        b"<< /Subtype /Type1 /BaseFont /Helvetica /FirstChar 32 /LastChar 126 /Widths 6 0 R >>";
    let widths = format!("[250 {}]", "500 ".repeat(94));
    for content in [
        b"BT /F 10 Tf 10 30 Td (160) Tj 40 0 Td (2.30) Tj 45 0 Td (21.45) Tj ET".as_slice(),
        b"BT /F 10 Tf 1 0 0 1 10 30 Tm (160) Tj 1 0 0 1 50 30 Tm (2.30) Tj 1 0 0 1 95 30 Tm (21.45) Tj ET",
    ] {
        for face in [font.as_slice(), FONT] {
            assert_eq!(text(&stream("",content),face,widths.as_bytes())?, "160\t2.30\t21.45");
        }
    }
    let prose = stream(
        "",
        b"BT /F 10 Tf 10 30 Td (Points) Tj 32.5 0 Td (A,) Tj
        1 0 0 1 55 30 Tm (B,) Tj 12.5 0 Td (and) Tj 17.5 0 Td (C) Tj 7.5 0 Td (lie) Tj ET",
    );
    for face in [font.as_slice(), FONT] {
        assert_eq!(
            text(&prose, face, widths.as_bytes())?,
            "Points A, B, and C lie"
        );
    }
    let backward = stream("", b"BT /F 10 Tf 80 30 Td (21.45) Tj -40 0 Td (160) Tj ET");
    assert_eq!(text(&backward, font, widths.as_bytes())?, "21.45 160");
    Ok(())
}

#[test]
fn text_state_and_array_shifts_advance_the_same_cursor() -> TestResult {
    let font =
        b"<< /Subtype /Type1 /BaseFont /Helvetica /FirstChar 32 /LastChar 126 /Widths 6 0 R >>";
    let widths = format!("[{}]", "500 ".repeat(95));
    let content = stream(
        "",
        b"BT /F 10 Tf 1 Tc 2 Tw 50 Tz 10 30 Td
        (A B) Tj 10 0 Td (C) Tj 0 Tc 0 Tw 100 Tz [(D) -250 (E) -250] TJ
        18 0 Td (F) Tj 0 -12 TD (G) Tj T* (H) Tj ET",
    );
    assert_eq!(text(&content, font, widths.as_bytes())?, "A BCD E F\nG\nH");
    Ok(())
}

#[test]
fn descendant_default_array_and_range_widths_measure_cids() -> TestResult {
    let pdf = classic(&[
        CATALOG,PAGES,PAGE,
        &stream("",b"BT /F 10 Tf 10 30 Td <000100020003> Tj 12 0 Td <0001> Tj 5 0 Td <0002> Tj ET"),
        b"<< /Subtype /Type0 /Encoding /Identity-H /DescendantFonts [7 0 R] /ToUnicode 6 0 R >>",
        &stream("",b"1 beginbfrange <0001> <0003> <0041> endbfrange"),
        b"<< /Subtype /CIDFontType2 /DW 500 /W [1 [300] 2 2 400] >>",
    ],"")?;
    assert_eq!(read_pages(&pdf, &PageRange::parse("1")?)?[0].text, "ABCA B");
    Ok(())
}

#[test]
fn stale_count_does_not_erase_a_completed_selection() -> TestResult {
    let content = stream("", b"BT /F 10 Tf (found) Tj ET");
    let pdf = classic(
        &[
            CATALOG,
            b"<< /Type /Pages /Kids [3 0 R] /Count 2 >>",
            PAGE,
            &content,
            FONT,
        ],
        "",
    )?;
    assert_eq!(read_pages(&pdf, &PageRange::parse("1")?)?[0].text, "found");
    // The indirect count on the first subtree is needed to continue the walk.
    let pdf = classic(
        &[
            CATALOG,
            b"<< /Type /Pages /Kids [6 0 R 3 0 R] /Count 2 >>",
            PAGE,
            &content,
            FONT,
            b"<< /Type /Pages /Kids [7 0 R] /Count 8 0 R >>",
            b"<< /Type /Page /Parent 6 0 R >>",
            b"1",
        ],
        "",
    )?;
    assert_eq!(read_pages(&pdf, &PageRange::parse("2")?)?[0].text, "found");
    Ok(())
}

#[test]
fn spacing_operators_require_one_number() -> TestResult {
    for op in ["Tc", "Tw", "Tz", "TL"] {
        let content = stream("", format!("BT 1 2 {op} ET").as_bytes());
        let pdf = classic(&[CATALOG, PAGES, PAGE, &content], "")?;
        assert!(matches!(
            read_pages(&pdf, &PageRange::parse("1")?),
            Err(PdfError::Malformed(_))
        ));
    }
    Ok(())
}

#[test]
fn page_tree_and_font_use_separate_compressed_member_allowances() -> TestResult {
    // Fill the structure pass's object stream with a catalog and unreferenced
    // members. The font needed by the render pass lives in a different stream.
    let mut header = b"1 0 ".to_vec();
    let mut members = CATALOG.to_vec();
    members.push(b' ');
    for id in 9..(9 + 65535) {
        write!(header, "{id} {} ", members.len())?;
        members.extend_from_slice(b"0 ");
    }
    let params = format!("/Type /ObjStm /N 65536 /First {}", header.len());
    header.extend_from_slice(&members);
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let pages = append(&mut pdf, 2, PAGES)?;
    let page = append(&mut pdf, 3, PAGE)?;
    let content = append(&mut pdf, 4, &stream("", b"BT /F 10 Tf (ok) Tj ET"))?;
    let catalog = append(&mut pdf, 6, &stream(&params, &header))?;
    let font = append(
        &mut pdf,
        7,
        &stream(
            "/Type /ObjStm /N 1 /First 4",
            &[b"5 0 ".as_slice(), FONT].concat(),
        ),
    )?;
    let xref = pdf.len();
    let mut data = Vec::new();
    for (kind, offset) in [
        (0, 0),
        (2, 6),
        (1, pages),
        (1, page),
        (1, content),
        (2, 7),
        (1, catalog),
        (1, font),
        (1, xref),
    ] {
        data.push(kind);
        data.extend_from_slice(&u32::try_from(offset)?.to_be_bytes());
        data.push(0);
    }
    append(
        &mut pdf,
        8,
        &stream(
            "/Type /XRef /Root 1 0 R /Size 65544 /Index [0 9] /W [1 4 1]",
            &data,
        ),
    )?;
    writeln!(pdf, "startxref\n{xref}\n%%EOF")?;
    assert_eq!(read_pages(&pdf, &PageRange::parse("1")?)?[0].text, "ok");
    Ok(())
}
