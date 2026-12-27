//! Synthetic documents with deliberately small cross-reference tables.
use flate2::{write::ZlibEncoder, Compression};
use grapt_tools::pdf::{read_page_report, read_pages, PageRange, PdfError};
use std::io::Write;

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
            b"<< /Subtype /Type0 /Encoding /Identity-V >>",
            b"null"
        )?,
        "Aβ"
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

fn modern(hybrid: bool, predictor: u8) -> TestResult<Vec<u8>> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let header = format!(
        "1 0 2 {} 3 {} ",
        CATALOG.len() + 1,
        CATALOG.len() + PAGES.len() + 2
    );
    let members = [header.as_bytes(), CATALOG, b" ", PAGES, b" ", PAGE].concat();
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
        (1, content, 0),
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
        writeln!(pdf,"xref\n0 4\n0000000000 65535 f \n0000000000 00000 f \n0000000000 00000 f \n0000000000 00000 f \ntrailer\n<< /Root 1 0 R /Size 8 /XRefStm {xref} >>")?;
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
            let pdf = modern(hybrid, predictor)?;
            assert_eq!(read_pages(&pdf, &PageRange::parse("1")?)?[0].text, "Modern");
        }
    }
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
        let build=|entry:&str|{
            let dict=format!("<< /Filter /Standard /R {revision} {options} /P -4 /O <{owner}> /U <{entry}> >>");
            classic(&[CATALOG,PAGES,PAGE,&content,FONT,dict.as_bytes()],
            "/ID [<000102030405060708090a0b0c0d0e0f> <000102030405060708090a0b0c0d0e0f>] /Encrypt 6 0 R")
        };
        let range=PageRange::parse("1")?;
        assert_eq!(read_pages(&build(user)?,&range)?[0].text,"Open");
        assert!(matches!(read_pages(&build(&"0".repeat(64))?,&range),Err(PdfError::Encrypted)));
    }
    Ok(())
}
