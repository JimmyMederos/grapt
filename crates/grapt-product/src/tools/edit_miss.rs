//! The part of a file nearest to an edit's `old_text` that it does not hold.

use std::collections::HashMap;
use std::path::Path;

use grapt_runtime::BoundedToolInput;

use super::{coding, decode_tool_input, EditArguments, FILE_EFFECT_MAX_BYTES};

/// Starts the lines this adds to an edit's failure.
pub(super) const NEAREST: &str = "; nearest text";

const MAX_LINES: usize = 12;
const MAX_LINE_CHARS: usize = 200;
/// Approximate matching costs more per line than comparing whole lines.
const MAX_SEARCHED_LINES: usize = 5000;

/// The lines of the file at `path` nearest the edit's `old_text`, numbered as
/// a read shows them. `None` when the file holds the text, cannot be read as
/// text, or has nothing like it.
pub(super) fn nearest(root: &Path, path: &Path, input: &BoundedToolInput) -> Option<String> {
    let arguments: EditArguments = decode_tool_input(input).ok()?;
    let bytes = grapt_tools::local::read_below(root, path, FILE_EFFECT_MAX_BYTES).ok()?;
    let file = String::from_utf8(bytes).ok()?;
    let wanted = arguments.old_text.as_str();
    let endings = coding::patch::FileEndings::of(&file);
    if file.contains(endings.apply(wanted).as_ref()) {
        return None;
    }
    let file: Vec<&str> = file.lines().collect();
    let wanted: Vec<&str> = wanted.lines().collect();
    let start = aligned(&file, &wanted).or_else(|| alike(&file, &wanted))?;
    let end = file.len().min(start + wanted.len().max(1));
    let shown = end.min(start + MAX_LINES);
    let same = |(left, right): (&&str, &&str)| left.trim() == right.trim();
    let whitespace_only =
        end - start == wanted.len() && file[start..end].iter().zip(&wanted).all(same);
    let mut text = format!(
        "{NEAREST}{}:",
        if whitespace_only {
            " (differs only in whitespace)"
        } else {
            ""
        }
    );
    for (at, line) in file[start..shown].iter().enumerate() {
        let line: String = line.chars().take(MAX_LINE_CHARS).collect();
        text.push_str(&format!("\n{}: {line}", start + at + 1));
    }
    if shown < end {
        text.push_str(&format!("\n({} more lines)", end - shown));
    }
    Some(text)
}

/// The first file line of the placement of `wanted` that agrees on the most
/// lines, ignoring indentation.
fn aligned(file: &[&str], wanted: &[&str]) -> Option<usize> {
    let mut places: HashMap<&str, Vec<usize>> = HashMap::new();
    for (at, line) in wanted.iter().enumerate() {
        // A brace or a blank line agrees with too much of any file.
        if line.chars().filter(|c| c.is_alphanumeric()).count() > 2 {
            places.entry(line.trim()).or_default().push(at);
        }
    }
    let mut votes: HashMap<usize, usize> = HashMap::new();
    for (at, line) in file.iter().enumerate() {
        for place in places.get(line.trim()).into_iter().flatten() {
            if let Some(start) = at.checked_sub(*place) {
                *votes.entry(start).or_default() += 1;
            }
        }
    }
    votes
        .into_iter()
        .max_by_key(|(start, votes)| (*votes, std::cmp::Reverse(*start)))
        .map(|(start, _)| start)
}

/// The file line holding the text nearest the first substantial line of
/// `wanted`, when at most a third of that line would have to change.
fn alike(file: &[&str], wanted: &[&str]) -> Option<usize> {
    let (place, line) = wanted
        .iter()
        .enumerate()
        .find(|(_, line)| line.trim().len() > 3)?;
    let line: Vec<char> = line.trim().chars().take(MAX_LINE_CHARS).collect();
    let (at, changes) = file
        .iter()
        .take(MAX_SEARCHED_LINES)
        .enumerate()
        .map(|(at, candidate)| (at, changes(&line, candidate)))
        .min_by_key(|(at, changes)| (*changes, *at))?;
    (changes * 3 <= line.len()).then(|| at.saturating_sub(place))
}

/// The fewest letters to change in `wanted` for `line` to hold it.
fn changes(wanted: &[char], line: &str) -> usize {
    // Each cell is the cost of the wanted text so far against text ending at
    // this letter; a match may start and end anywhere in the line.
    let mut costs: Vec<usize> = (0..=wanted.len()).collect();
    let mut best = wanted.len();
    for letter in line.chars().take(2 * MAX_LINE_CHARS) {
        let mut diagonal = 0;
        for (at, want) in wanted.iter().enumerate() {
            let substitute = diagonal + usize::from(*want != letter);
            diagonal = costs[at + 1];
            costs[at + 1] = substitute.min(diagonal + 1).min(costs[at] + 1);
        }
        best = best.min(costs[wanted.len()]);
    }
    best
}
