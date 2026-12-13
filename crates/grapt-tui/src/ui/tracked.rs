//! State every frame's chrome shows, with a revision that moves on every
//! write. Reads go through `Deref`; there is no `DerefMut`, so the only way
//! to change the value is [`Tracked::edit`] or [`Tracked::update`], and no
//! write can slip past the presenter's idle repaint check. A field added
//! to a tracked part is covered the moment it exists.

use std::ops::Deref;

#[derive(Default)]
pub struct Tracked<T> {
    value: T,
    revision: u64,
}

impl<T> Tracked<T> {
    /// How many times the value may have changed; equal revisions mean the
    /// value is the one a frame already showed.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Change the value; the frame is repainted whether or not anything
    /// differs afterwards.
    pub fn edit(&mut self) -> &mut T {
        self.revision = self.revision.wrapping_add(1);
        &mut self.value
    }

    /// Change the value through `change`, which says whether it did; a
    /// frame loop's per-pass upkeep then repaints only on a real change.
    pub fn update(&mut self, change: impl FnOnce(&mut T) -> bool) -> bool {
        let changed = change(&mut self.value);
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
        changed
    }

    /// Take something out through `take`; the revision moves only when it
    /// yields, so polling an empty slot every pass repaints nothing.
    pub fn take<V>(&mut self, take: impl FnOnce(&mut T) -> Option<V>) -> Option<V> {
        let taken = take(&mut self.value);
        if taken.is_some() {
            self.revision = self.revision.wrapping_add(1);
        }
        taken
    }

    /// Store `value` in the field `place` picks; true, with a new revision,
    /// only when it differs from what is there.
    pub fn set<V: PartialEq>(&mut self, place: impl FnOnce(&mut T) -> &mut V, value: V) -> bool {
        self.update(|inner| {
            let slot = place(inner);
            let changed = *slot != value;
            if changed {
                *slot = value;
            }
            changed
        })
    }
}

impl<T> Deref for Tracked<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}
