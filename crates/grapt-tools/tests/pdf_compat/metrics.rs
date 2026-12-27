//! Character decoding and placement in synthetic page content.
use super::*;

#[test]
fn explicit_differences_do_not_imply_a_latin_base() -> TestResult {
    let run = stream("", b"BT /F 10 Tf (AB) Tj ET");
    for base in ["", "/BaseFont /Helvetica"] {
        let font = format!("<< /Subtype /Type1 {base} /Encoding << /Differences [65 /alpha] >> >>");
        assert_eq!(text(&run, font.as_bytes(), b"null")?, "α�");
        let empty = format!("<< /Subtype /Type1 {base} /Encoding << >> >>");
        assert!(text(&run, empty.as_bytes(), b"null").is_err());
    }
    Ok(())
}

#[test]
fn symbolic_descriptors_and_invalid_encoding_shapes_do_not_guess() -> TestResult {
    let run = stream("", b"BT /F 10 Tf (m) Tj ET");
    let font = b"<< /Subtype /TrueType /BaseFont /Helvetica /FontDescriptor 6 0 R >>";
    for descriptor in [b"<< /Flags 4 >>".as_slice(), b"<< /FontFile2 7 0 R >>"] {
        let program = stream("", b"synthetic font");
        let pdf = classic(
            &[CATALOG, PAGES, PAGE, &run, font, descriptor, &program],
            "",
        )?;
        assert!(matches!(
            read_pages(&pdf, &PageRange::parse("1")?),
            Err(PdfError::Unsupported("font encoding"))
        ));
    }
    let map = stream("", b"1 beginbfchar <6D> <03BC> endbfchar");
    for subtype in ["Type1", "Type0"] {
        let invalid = format!("<< /Subtype /{subtype} /Encoding 17 /ToUnicode 6 0 R >>");
        assert!(text(&run, invalid.as_bytes(), &map).is_err());
    }
    Ok(())
}

#[test]
fn type3_widths_use_the_font_matrix_scale() -> TestResult {
    let font = b"<< /Subtype /Type3 /Encoding /StandardEncoding /FontMatrix [0.002 0 0 0.002 0 0]
        /FirstChar 65 /LastChar 66 /Widths [400 400] >>";
    let run = stream("", b"BT /F 10 Tf (A) Tj 8 0 Td (B) Tj 10 0 Td (A) Tj ET");
    assert_eq!(text(&run, font, b"null")?, "AB A");
    Ok(())
}

fn composite(encoding: &str, fields: &str, dx: f64) -> TestResult<String> {
    let font = format!(
        "<< /Subtype /Type0 /Encoding /{encoding} /DescendantFonts [7 0 R] /ToUnicode 6 0 R >>"
    );
    let child = format!("<< /Subtype /CIDFontType2 {fields} >>");
    let map = stream("", b"1 beginbfrange <0007> <0008> <0041> endbfrange");
    let run = stream(
        "",
        format!("BT /F 10 Tf <0007> Tj {dx} 0 Td <0008> Tj ET").as_bytes(),
    );
    let pdf = classic(
        &[
            CATALOG,
            PAGES,
            PAGE,
            &run,
            font.as_bytes(),
            &map,
            child.as_bytes(),
            b"[800 800]",
        ],
        "",
    )?;
    Ok(read_pages(&pdf, &PageRange::parse("1")?)?.remove(0).text)
}

#[test]
fn cid_widths_are_optional_compact_and_identity_only() -> TestResult {
    for fields in ["/W [7 8 0 R]", "/W [0 65535 800]", "/DW 800 /W null"] {
        assert_eq!(composite("Identity-H", fields, 8.)?, "AB");
        assert_eq!(composite("Identity-V", fields, 10.)?, "A B");
    }
    assert_eq!(composite("Custom", "/DW 800 /W [7 8 800]", 8.)?, "A B");
    assert_eq!(composite("Identity-H", "/W [7 8]", 8.)?, "A B");
    // CID 32 is narrow, but is not necessarily a space.
    assert_eq!(
        composite("Identity-H", "/DW 500 /W [32 [100]]", 11.)?,
        "A B"
    );
    Ok(())
}

#[test]
fn short_glyph_steps_preserve_numbers_and_backward_moves_separate() -> TestResult {
    let run = stream(
        "",
        b"BT /F 10 Tf (1) Tj 6 0 Td (2) Tj 6 0 Td (0) Tj -12 0 Td (3) Tj ET",
    );
    for base in [
        "Courier",
        "Courier-Bold",
        "Courier-Oblique",
        "Courier-BoldOblique",
        "Helvetica",
    ] {
        let font = format!("<< /Subtype /Type1 /BaseFont /{base} >>");
        assert_eq!(text(&run, font.as_bytes(), b"null")?, "120 3");
    }
    let run = stream(
        "",
        b"BT /F 10 Tf (a) Tj 2 0 Td (b) Tj 9 0 Td (c) Tj 25 0 Td (d) Tj ET",
    );
    assert_eq!(text(&run, FONT, b"null")?, "ab c\td");
    Ok(())
}

#[test]
fn overflow_in_derived_text_coordinates_is_rejected() {
    let large = format!("1{}.0", "0".repeat(200));
    for ops in [
        format!("{large} 0 0 1 0 0 Tm {large} 0 Td"),
        format!("{large} Tz /F {large} Tf (A) Tj"),
        format!("/F {large} Tf [{large}] TJ"),
    ] {
        let run = stream("", format!("BT {ops} ET").as_bytes());
        assert!(text(&run, FONT, b"null").is_err());
    }
}

#[test]
fn unmapped_glyphs_warn_only_when_drawn_and_never_replace_a_whole_page() -> TestResult {
    let page = b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources <<
        /Font << /Body 5 0 R /Math 6 0 R >> /XObject << /X 7 0 R >> >> >>";
    let math = b"<< /Subtype /Type1 /BaseFont /CMEX10 >>";
    let form = stream("/Subtype /Form", b"BT /Math 12 Tf (x) Tj ET");
    let selection = PageRange::parse("1")?;
    let pdf = |content: &[u8]| {
        classic(
            &[
                CATALOG,
                PAGES,
                page,
                &stream("", content),
                FONT,
                math,
                &form,
            ],
            "",
        )
    };
    let mixed = read_page_report(
        &pdf(b"BT /Body 12 Tf (Before ) Tj /Math 12 Tf (m) Tj /Body 12 Tf ( after) Tj ET /X Do")?,
        &selection,
    )?;
    assert_eq!(mixed.pages[0].text, "Before � after\n�");
    assert_eq!(mixed.warnings.len(), 1);
    assert_eq!(mixed.warnings[0].0, 1);
    assert!(mixed.warnings[0].1.contains("CMEX10"));
    assert!(mixed.warnings[0].1.contains("U+FFFD"));
    let unused = read_page_report(
        &pdf(b"BT /Math 12 Tf () Tj /Body 12 Tf (ok) Tj ET")?,
        &selection,
    )?;
    assert!(unused.warnings.is_empty());
    let nested = read_page_report(&pdf(b"BT /Body 12 Tf (ok) Tj ET /X Do")?, &selection)?;
    assert_eq!(nested.pages[0].text, "ok\n�");
    assert_eq!(nested.warnings, mixed.warnings);
    assert!(matches!(
        read_page_report(&pdf(b"BT /Body 12 Tf ( ) Tj ET /X Do")?, &selection),
        Err(PdfError::Unsupported("font encoding"))
    ));
    Ok(())
}

#[test]
fn explicitly_positioned_invoice_gap_is_smaller_than_a_kerning_break() -> TestResult {
    let font = b"<< /Subtype /TrueType /BaseFont /CourierNew /Encoding /WinAnsiEncoding /FirstChar 46 /LastChar 57 /Widths 6 0 R >>";
    let widths = format!("[{}]", "600 ".repeat(12));
    // Ten glyphs at 8.5pt span 51pt. The next column starts 1.5pt later.
    let invoice = stream(
        "",
        b"BT /F 8.5 Tf 1 0 0 1 10 20 Tm (08.02.2026) Tj 1 0 0 1 62.5 20 Tm (34) Tj ET",
    );
    assert_eq!(text(&invoice, font, widths.as_bytes())?, "08.02.2026 34");
    let kerned = stream("", b"BT /F 8.5 Tf [(1) -177 (2) -200 (3)] TJ ET");
    assert_eq!(text(&kerned, font, widths.as_bytes())?, "12 3");
    Ok(())
}

#[test]
fn justified_word_gaps_do_not_become_column_breaks() -> TestResult {
    let font =
        b"<< /Subtype /Type1 /BaseFont /Helvetica /FirstChar 32 /LastChar 66 /Widths 6 0 R >>";
    let widths = format!("[300 {}]", "500 ".repeat(34));
    let run = stream("", b"BT /F 10 Tf (A) Tj 10 0 Td (B) Tj 11 0 Td (A) Tj ET");
    assert_eq!(text(&run, font, widths.as_bytes())?, "A B\tA");
    Ok(())
}
