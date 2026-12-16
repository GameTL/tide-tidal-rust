//! Selection is by upcoming position, so duplicate tracks remain independent.
use crate::QueueSelection;
use slint::{Model, ModelRc};

pub fn select(
    previous: QueueSelection,
    len: i32,
    row: i32,
    toggle: bool,
    extend: bool,
) -> QueueSelection {
    if !(0..len).contains(&row) {
        return QueueSelection::default();
    }
    let anchor = if extend && previous.rows.row_count() > 0 {
        previous.anchor
    } else {
        row
    };
    let range = anchor.min(row)..=anchor.max(row);
    let mut marked = Vec::with_capacity(len as usize);
    let mut rows = Vec::new();
    let mut remaining = Vec::new();
    for i in 0..len {
        let was_selected = toggle && previous.marked.row_data(i as usize).unwrap_or(false);
        let selected = if extend {
            was_selected || range.contains(&i)
        } else {
            was_selected ^ (i == row)
        };
        marked.push(selected);
        if selected {
            rows.push(i);
        } else {
            remaining.push(i);
        }
    }
    QueueSelection {
        anchor,
        rows: ModelRc::from(rows.as_slice()),
        remaining: ModelRc::from(remaining.as_slice()),
        marked: ModelRc::from(marked.as_slice()),
    }
}

/// The slot is measured after lifting the rows. Moving down therefore needs
/// no correction for the number of selected tracks above the pointer.
pub fn reordered(upcoming: &[usize], rows: &[i32], slot: i32) -> Option<Vec<usize>> {
    let slot = usize::try_from(slot).ok()?;
    if rows.is_empty() || slot > upcoming.len().checked_sub(rows.len())? {
        return None;
    }
    let mut rest = Vec::with_capacity(upcoming.len());
    let mut lifted = Vec::with_capacity(rows.len());
    let mut selected = rows.iter().copied().peekable();
    for (i, &track) in upcoming.iter().enumerate() {
        if selected.next_if_eq(&(i as i32)).is_some() {
            lifted.push(track);
        } else {
            rest.push(track);
        }
    }
    if selected.next().is_some() {
        return None; // Stale, repeated or unsorted positions.
    }
    rest.splice(slot..slot, lifted);
    Some(rest)
}
