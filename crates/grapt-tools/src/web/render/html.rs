//! Bound the converter's intermediate Markdown before rendering hostile HTML.
use super::{FetchError, MAX_TEXT_BYTES};
use markup5ever_rcdom::{Node, NodeData};

pub(super) const SKIPPED_TAGS: &[&str] = &[
    "script", "style", "noscript", "svg", "iframe", "object", "embed",
];

const MAX_DEPTH: usize = 128;
const MAX_NODES: usize = 20_000;
// Estimates include whitespace, escape sequences and Markdown that parents can
// later trim. The response still has the tighter MAX_TEXT_BYTES output bound.
const MAX_RENDER_WORK_BYTES: usize = 4 * MAX_TEXT_BYTES;

#[derive(Default)]
struct Cost {
    bytes: usize,
    breaks: usize,
    // Populated only for table rows and their immediate containers.
    columns: Vec<usize>,
    rows: usize,
}

pub(super) fn check_complexity(tree: &Node) -> Result<(), FetchError> {
    measure(tree, 0, &mut 0).map(|_| ())
}

fn measure(node: &Node, depth: usize, nodes: &mut usize) -> Result<Cost, FetchError> {
    *nodes += 1;
    if *nodes > MAX_NODES || depth > MAX_DEPTH {
        return Err(FetchError::HtmlComplexity);
    }

    let mut attr_bytes = 0;
    let mut attr_breaks = 0;
    let mut cost = Cost::default();
    let tag = match &node.data {
        NodeData::Text { contents } => {
            let contents = contents.borrow();
            cost.bytes = 2 * contents.len();
            cost.breaks = contents
                .bytes()
                .filter(|b| matches!(b, b'\n' | b'\r'))
                .count();
            ""
        }
        NodeData::Element { name, attrs, .. } => {
            for attr in attrs.borrow().iter() {
                attr_bytes += attr.value.len();
                attr_breaks += breaks(&attr.value);
            }
            cost.bytes = 32 + 4 * attr_bytes;
            cost.breaks = 4 + attr_breaks;
            name.local.as_ref()
        }
        _ => "",
    };
    let mut headers = 0;
    let mut cells = 0;
    for child in node.children.borrow().iter() {
        let child_cost = measure(child, depth + 1, nodes)?;
        cost.bytes += child_cost.bytes;
        cost.breaks += child_cost.breaks;
        match tag {
            "pre" if name(child) == "code" => {
                cost.bytes += attr_bytes;
                cost.breaks += attr_breaks;
            }
            "tr" | "thead" if matches!(name(child), "th" | "td") => {
                let column = if name(child) == "th" {
                    &mut headers
                } else {
                    &mut cells
                };
                // htmd expands each pipe into a six-byte entity inside cells.
                cost.column(*column, 6 * child_cost.bytes + 3);
                *column += 1;
            }
            "table" | "thead" | "tbody" | "tfoot" => {
                cost.rows += child_cost.rows;
                for (index, width) in child_cost.columns.into_iter().enumerate() {
                    cost.column(index, width);
                }
            }
            _ => (),
        }
        if cost.bytes > MAX_RENDER_WORK_BYTES {
            return Err(FetchError::HtmlComplexity);
        }
    }

    match tag {
        "tr" => cost.rows = 1,
        "table" => {
            // Each row (and the optional header separator) repeats the widest
            // cells' padding. Bound the multiplication before htmd allocates.
            let row_bytes = 2 + cost.columns.iter().sum::<usize>();
            cost.bytes = cost
                .bytes
                .saturating_add(row_bytes.saturating_mul(cost.rows + 2));
            cost.breaks += cost.rows + 1;
            cost.rows = 0;
            cost.columns.clear();
        }
        "blockquote" => cost.bytes += 2 * (cost.breaks + 1),
        "ol" | "li" => cost.bytes += 13 * (cost.breaks + 1),
        _ => (),
    }
    if cost.bytes > MAX_RENDER_WORK_BYTES {
        return Err(FetchError::HtmlComplexity);
    }
    if SKIPPED_TAGS.contains(&tag) {
        return Ok(Cost::default());
    }
    Ok(cost)
}

fn breaks(text: &str) -> usize {
    text.bytes()
        .filter(|byte| matches!(byte, b'\n' | b'\r'))
        .count()
}

fn name(node: &Node) -> &str {
    match &node.data {
        NodeData::Element { name, .. } => name.local.as_ref(),
        _ => "",
    }
}

impl Cost {
    fn column(&mut self, index: usize, width: usize) {
        if index >= self.columns.len() {
            self.columns.resize(index + 1, 0);
        }
        if let Some(column) = self.columns.get_mut(index) {
            *column = (*column).max(width);
        }
    }
}
