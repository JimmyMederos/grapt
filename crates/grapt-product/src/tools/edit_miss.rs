//! The part of a file nearest to an edit's `old_text` that it does not hold.

use std::collections::HashMap;

/// Starts the lines this adds to an edit's failure.
pub(super) const NEAREST: &str = "; nearest text";

const MAX_LINES: usize = 12;
const MAX_LINE_CHARS: usize = 200;
// Bound the linear scans as well as the shared vote / edit-distance work.
// Skip a hint when the search cannot finish within the budget.
const MAX_SEARCHED_LINES: usize = 5_000;
const MAX_WORK: usize = 512 * 1024;

/// Search only the snapshot that failed the authorized edit.
pub(super) fn nearest(file: &str, wanted: &str) -> Option<String> {
    let mut remaining = MAX_WORK.checked_sub(file.len() + wanted.len())?;
    let file: Vec<&str> = file.lines().take(MAX_SEARCHED_LINES).collect();
    let wanted: Vec<&str> = wanted.lines().take(MAX_SEARCHED_LINES + 1).collect();
    if wanted.len() > MAX_SEARCHED_LINES {
        return None;
    }
    let start = aligned(&file, &wanted, &mut remaining)
        .or_else(|| alike(&file, &wanted, &mut remaining))?;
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
fn aligned(file: &[&str], wanted: &[&str], remaining: &mut usize) -> Option<usize> {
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
            // Repeated lines can generate a vote at every pair of positions.
            *remaining = remaining.checked_sub(8)?;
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
fn alike(file: &[&str], wanted: &[&str], remaining: &mut usize) -> Option<usize> {
    let (place, line) = wanted
        .iter()
        .enumerate()
        .find(|(_, line)| line.trim().len() > 3)?;
    let line: Vec<char> = line.trim().chars().take(MAX_LINE_CHARS).collect();
    let mut best = (usize::MAX, 0);
    for (at, candidate) in file.iter().enumerate() {
        let width = candidate.len().min(2 * MAX_LINE_CHARS);
        *remaining = remaining.checked_sub(width * line.len())?;
        best = best.min((changes(&line, candidate), at));
    }
    let (changes, at) = best;
    (changes <= line.len() / 3).then(|| at.saturating_sub(place))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_votes_and_distance_cells_share_a_hard_ceiling() {
        let repeated = "anchor\n".repeat(MAX_SEARCHED_LINES - 1);
        assert_eq!(nearest(&repeated, &format!("{repeated}different")), None);
        let long = "x".repeat(MAX_LINE_CHARS);
        assert_eq!(
            nearest(&format!("{long}\n").repeat(100), &format!("{long}y")),
            None
        );
        assert_eq!(
            nearest("one\nprinted\n", "printer").as_deref(),
            Some("; nearest text:\n2: printed")
        );
    }
}
