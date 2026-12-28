//! When a name is a slip for another rather than a different choice.

/// Shorter names differ by one letter too easily to tell a slip from a choice.
const MIN_SLIP_CHARS: usize = 4;

/// The one target `wanted` can only have meant, from `(spelling, target)`
/// pairs: a spelling that differs in case or separators alone, else one a
/// single slip away. `None` when nothing is that close, or more than one is.
pub fn intended<'a, T: PartialEq>(
    wanted: &str,
    candidates: impl IntoIterator<Item = (&'a str, T)>,
) -> Option<T> {
    let folded = fold(wanted);
    let mut same = Only::Nothing;
    let mut slips = Only::Nothing;
    for (spelling, target) in candidates {
        if !folded.is_empty() && fold(spelling) == folded {
            same.offer(target);
        } else if is_slip(wanted, spelling) {
            slips.offer(target);
        }
    }
    match same {
        Only::Nothing => slips.target(),
        same => same.target(),
    }
}

/// `name` without its case and word separators.
pub(super) fn fold(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '_' | '-' | ' '))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether one added, dropped, changed or swapped letter separates two names.
/// A digit is never a slip: `v1` and `v2` are both what somebody meant.
fn is_slip(left: &str, right: &str) -> bool {
    let left: Vec<char> = left.chars().flat_map(char::to_lowercase).collect();
    let right: Vec<char> = right.chars().flat_map(char::to_lowercase).collect();
    if left.len().max(right.len()) < MIN_SLIP_CHARS {
        return false;
    }
    let start = left.iter().zip(&right).take_while(|(l, r)| l == r).count();
    let (left, right) = (&left[start..], &right[start..]);
    let end = left
        .iter()
        .rev()
        .zip(right.iter().rev())
        .take_while(|(l, r)| l == r)
        .count();
    let (left, right) = (&left[..left.len() - end], &right[..right.len() - end]);
    let one_letter = match (left, right) {
        ([_], [_] | []) | ([], [_]) => true,
        ([a, b], [c, d]) => a == d && b == c,
        _ => false,
    };
    one_letter && !left.iter().chain(right).any(char::is_ascii_digit)
}

enum Only<T> {
    Nothing,
    One(T),
    Several,
}

impl<T: PartialEq> Only<T> {
    fn offer(&mut self, target: T) {
        *self = match std::mem::replace(self, Self::Several) {
            Self::Nothing => Self::One(target),
            Self::One(held) if held == target => Self::One(held),
            Self::One(_) | Self::Several => Self::Several,
        };
    }

    fn target(self) -> Option<T> {
        match self {
            Self::One(target) => Some(target),
            Self::Nothing | Self::Several => None,
        }
    }
}
