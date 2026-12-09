use std::io::Write;

use flate2::{write::ZlibEncoder, Compression};
use grapt_tools::notebook::{CellKind, CellSelector, Notebook, NotebookError};
use grapt_tools::pdf::{
    read_pages, PageRange, PdfError, PdfPage, MAX_DECODED_BYTES, MAX_PDF_BYTES,
};
use serde_json::{json, Value};

const PDF: &[u8] = include_bytes!("fixtures/pdf/pages.pdf");
const NOTEBOOK: &[u8] = include_bytes!("fixtures/notebook/cells.ipynb");

#[test]
fn pdf_page_tree_order_and_text_match_poppler() -> Result<(), Box<dyn std::error::Error>> {
    // The fixture's per-page text was independently extracted with pdftotext.
    let pages = read_pages(PDF, &PageRange::parse("3,1-2,2")?)?;
    assert_eq!(
        pages,
        [
            PdfPage {
                number: 1,
                text: "First (literal) endstream\ncafé".to_owned()
            },
            PdfPage {
                number: 2,
                text: "Second page".to_owned()
            },
            PdfPage {
                number: 3,
                text: String::new()
            },
        ]
    );
    assert_eq!(read_pages(PDF, &PageRange::parse("2")?)?, pages[1..2]);
    assert!(matches!(
        read_pages(PDF, &PageRange::parse("1,4")?),
        Err(PdfError::PageOutOfBounds {
            requested: 4,
            available: 3
        })
    ));
    Ok(())
}

#[test]
fn pdf_selection_rejects_bad_inputs_without_expanding_huge_ranges() {
    for range in ["", "0", "1,", "4-3", "1--3", "+1", "0-1", "1.0"] {
        assert!(
            matches!(PageRange::parse(range), Err(PdfError::InvalidPageRange)),
            "{range}"
        );
    }
    assert!(matches!(
        PageRange::parse("1-100000000"),
        Err(PdfError::TooManySelectedPages)
    ));
    assert!(matches!(
        PageRange::parse("1-32,34"),
        Err(PdfError::TooManySelectedPages)
    ));
    assert!(PageRange::parse("1-32,2").is_ok());
}

#[test]
fn pdf_budgets_and_invalid_streams_fail_with_typed_errors() -> Result<(), Box<dyn std::error::Error>>
{
    let second = PageRange::parse("2")?;
    let first = PageRange::parse("1")?;
    let zip_bomb = compress(&vec![b' '; MAX_DECODED_BYTES + 1])?;
    let fixture = two_pages(&zip_bomb, b"1 0 R", false)?;
    assert_eq!(read_pages(&fixture, &first)?[0].text, "");
    assert!(matches!(
        read_pages(&fixture, &second),
        Err(PdfError::StreamBudgetExceeded)
    ));

    let one_stream = compress(&vec![b' '; MAX_DECODED_BYTES / 2 + 1])?;
    let combined = two_pages(&one_stream, b"1 0 R", true)?;
    assert!(matches!(
        read_pages(&combined, &second),
        Err(PdfError::StreamBudgetExceeded)
    ));

    let mut truncated = compress(b"q Q")?;
    truncated.pop();
    let malformed = two_pages(&truncated, b"1 0 R", false)?;
    assert!(matches!(
        read_pages(&malformed, &second),
        Err(PdfError::Malformed(_))
    ));
    assert!(matches!(
        read_pages(&malformed[..malformed.len() - 8], &first),
        Err(PdfError::Malformed(_))
    ));
    let encrypted = two_pages(&one_stream, b"1 0 R /Encrypt 6 0 R", false)?;
    assert!(matches!(
        read_pages(&encrypted, &first),
        Err(PdfError::Encrypted)
    ));
    assert!(matches!(
        read_pages(&vec![0; MAX_PDF_BYTES + 1], &first),
        Err(PdfError::FileTooLarge)
    ));
    Ok(())
}

fn compress(content: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(content)?;
    encoder.finish()
}

fn two_pages(stream: &[u8], root: &[u8], repeated: bool) -> std::io::Result<Vec<u8>> {
    let mut pdf = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut offsets = vec![0];
    let contents = if repeated { "[5 0 R 5 0 R]" } else { "5 0 R" };
    let page = format!("<< /Type /Page /Parent 2 0 R /Contents {contents} >>");
    let wrapped = format!(
        "<< /Length {} /Filter /FlateDecode >>\nstream\n",
        stream.len()
    );
    for obj in [
        b"<< /Type /Catalog /Pages 2 0 R >>".as_slice(),
        b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /Resources << >> /MediaBox [0 0 400 400] >>",
        b"<< /Type /Page /Parent 2 0 R >>",
        page.as_bytes(),
        wrapped.as_bytes(),
    ] {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj", offsets.len() - 1)?;
        pdf.extend_from_slice(obj);
        if offsets.len() == 6 {
            pdf.extend_from_slice(stream);
            pdf.extend_from_slice(b"\nendstream");
        }
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let start = pdf.len();
    writeln!(pdf, "xref\n0 {}\n0000000000 65535 f ", offsets.len())?;
    for offset in offsets.iter().skip(1) {
        writeln!(pdf, "{offset:010} 00000 n ")?;
    }
    write!(pdf, "trailer\n<< /Size {} /Root ", offsets.len())?;
    pdf.extend_from_slice(root);
    writeln!(pdf, " >>\nstartxref\n{start}\n%%EOF")?;
    Ok(pdf)
}

#[test]
fn notebook_edits_preserve_unrelated_json_and_source_conventions(
) -> Result<(), Box<dyn std::error::Error>> {
    let before: Value = serde_json::from_slice(NOTEBOOK)?;
    let mut notebook = Notebook::from_bytes(NOTEBOOK)?;
    {
        let mut cells = notebook.read_cells();
        assert_eq!(cells.len(), 3);
        let markdown = cells.next().ok_or("missing Markdown cell")?;
        assert_eq!(
            (markdown.id, markdown.kind, markdown.source.as_str()),
            (Some("intro"), "markdown", "# Report\r\nA notebook.")
        );
        assert_eq!(
            cells
                .next()
                .ok_or("missing code cell")?
                .fields
                .get("outputs"),
            before["cells"][1].get("outputs")
        );
    }

    notebook.edit_cell(CellSelector::Id("intro"), "# Changed\r\n\nLast line")?;
    notebook.insert_cell(2, CellKind::Code, "continue_here()\n")?;
    notebook.delete_cell(CellSelector::Id("appendix"))?;
    let bytes = notebook.to_bytes()?;
    assert_eq!(bytes.last(), Some(&b'\n'));
    assert!(std::str::from_utf8(&bytes)?.contains("184467440737095516150000000000001"));
    assert_eq!(Notebook::from_bytes(&bytes)?.to_bytes()?, bytes);

    let mut before = before;
    before["cells"][0]["source"] = json!(["# Changed\r\n", "\n", "Last line"]);
    before["cells"][2] = json!({
        "cell_type": "code", "execution_count": null, "id": "cell-1", "metadata": {},
        "source": ["continue_here()\n"], "outputs": [],
    });
    assert_eq!(serde_json::from_slice::<Value>(&bytes)?, before);

    notebook.edit_cell(CellSelector::Index(1), "print('changed')\n")?;
    notebook.clear_outputs(CellSelector::Id("cell-0"))?;
    let cleared: Value = serde_json::from_slice(&notebook.to_bytes()?)?;
    before["cells"][1]["source"] = json!("print('changed')\n");
    before["cells"][1]["execution_count"] = Value::Null;
    before["cells"][1]["outputs"] = json!([]);
    assert_eq!(cleared, before);
    Ok(())
}

#[test]
fn notebook_legacy_cells_and_failed_operations_are_lossless(
) -> Result<(), Box<dyn std::error::Error>> {
    let legacy = br#"{"nbformat":4,"nbformat_minor":4,"metadata":{},"cells":[{"cell_type":"raw","source":[],"metadata":{}}]}"#;
    let mut notebook = Notebook::from_bytes(legacy)?;
    assert!(matches!(
        notebook.delete_cell(CellSelector::Id("missing")),
        Err(NotebookError::UnknownCellId(_))
    ));
    assert!(matches!(
        notebook.clear_outputs(CellSelector::Index(0)),
        Err(NotebookError::InvalidCell { index: 0, .. })
    ));
    assert!(matches!(
        notebook.insert_cell(2, CellKind::Raw, ""),
        Err(NotebookError::IndexOutOfBounds(2))
    ));
    assert_eq!(
        serde_json::from_slice::<Value>(&notebook.to_bytes()?)?,
        serde_json::from_slice::<Value>(legacy)?
    );
    notebook.insert_cell(1, CellKind::Markdown, "")?;
    let cells: Vec<_> = notebook.read_cells().collect();
    assert_eq!(cells.len(), 2);
    assert_eq!(
        (cells[1].kind, cells[1].id, cells[1].source.as_str()),
        ("markdown", None, "")
    );

    let mut malformed: Value = serde_json::from_slice(NOTEBOOK)?;
    malformed["cells"][1]["id"] = json!("intro");
    assert!(matches!(
        Notebook::from_bytes(&serde_json::to_vec(&malformed)?),
        Err(NotebookError::InvalidCell { index: 1, .. })
    ));
    malformed["cells"][1]["id"] = json!("code");
    malformed["cells"][1]["source"] = json!(["ok", 42]);
    assert!(matches!(
        Notebook::from_bytes(&serde_json::to_vec(&malformed)?),
        Err(NotebookError::InvalidCell { index: 1, .. })
    ));
    Ok(())
}
