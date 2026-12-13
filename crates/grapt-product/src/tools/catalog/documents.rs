//! The document tools' provider contract: names, descriptions and argument
//! shapes. Running them belongs to `tools::documents`.

use crate::tools::*;

pub(crate) const READ_PDF_TOOL: &str = "read_pdf";
pub(crate) const READ_NOTEBOOK_TOOL: &str = "read_notebook";
pub(crate) const EDIT_NOTEBOOK_TOOL: &str = "edit_notebook";

pub(in crate::tools) const READ_PDF_DESCRIPTION: &str = "Extract text from workspace PDF pages with read permission. pages like \"1-3,5\" selects at most 32; image-only pages read empty. Encrypted PDFs refuse.";
pub(in crate::tools) const READ_NOTEBOOK_DESCRIPTION: &str = "Read a workspace Jupyter notebook's cells (index, id, type, source) with read permission; outputs are omitted. start pages from a cell index.";
pub(in crate::tools) const EDIT_NOTEBOOK_DESCRIPTION: &str = "Change one Jupyter notebook cell with edit permission: replace or delete a cell's source, clear a code cell's outputs (cell_id or cell_index), or insert a cell (cell_type, at cell_index; omit to append). Other cells and metadata are kept.";

tool_arguments! {
    pub(in crate::tools) struct ReadPdfArguments => READ_PDF_TOOL {
        required path: NonEmptyString,
        required pages: NonEmptyString,
    }
}

tool_arguments! {
    pub(in crate::tools) struct ReadNotebookArguments => READ_NOTEBOOK_TOOL {
        required path: NonEmptyString,
        optional start: BoundedU64<0, 1_000_000>,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::tools) enum Operation {
    Replace,
    Insert,
    Delete,
    ClearOutputs,
}

impl ProviderFieldSchema for Operation {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type":"string", "enum":["replace","insert","delete","clear_outputs"]})
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(in crate::tools) enum CellType {
    Code,
    Markdown,
    Raw,
}

impl ProviderFieldSchema for CellType {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type":"string", "enum":["code","markdown","raw"]})
    }
}

tool_arguments! {
    pub(in crate::tools) struct EditNotebookArguments => EDIT_NOTEBOOK_TOOL {
        required path: NonEmptyString,
        required operation: Operation,
        optional cell_index: BoundedU64<0, 1_000_000>,
        optional cell_id: NonEmptyString,
        optional cell_type: CellType,
        optional source: String,
    }
}
