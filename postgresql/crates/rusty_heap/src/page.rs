//! Page-level helpers for heap pages.
//!
//! A heap page is a [`rusty_storage::Page`] whose line pointers are interpreted
//! as tuple slots:
//!
//! * [`rusty_storage::LP_NORMAL`] - a live tuple,
//! * [`rusty_storage::LP_DEAD`] - a tuple vacuum has proven dead,
//! * [`rusty_storage::LP_REDIRECT`] - a stub that forwards to another line
//!   pointer (the basis of HOT updates),
//! * [`rusty_storage::LP_UNUSED`] - a free line pointer.
//!
//! Redirect stubs store the *byte offset* of the target line pointer in their
//! offset field, exactly like PostgreSQL's `lp_off`, and a zero length.

use rusty_storage::{ItemId, LP_DEAD, LP_NORMAL, LP_REDIRECT, LP_UNUSED, PAGE_HEADER_SIZE, Page};

use crate::error::HeapError;

/// Creates an initialised, empty heap page.
#[must_use]
pub fn init_page() -> Page {
    let mut page = Page::new();
    page.init();
    page
}

/// Reads the line pointer at `index`.
///
/// # Errors
///
/// Returns [`HeapError::Storage`] when the page header is invalid or `index` is
/// out of range.
pub fn item_id(page: &Page, index: usize) -> Result<ItemId, HeapError> {
    Ok(page.item_id(index)?)
}

/// Overwrites the line pointer at `index`.
///
/// # Errors
///
/// Returns [`HeapError::Storage`] for an invalid page or an out-of-range index.
pub fn set_item_id(page: &mut Page, index: usize, id: ItemId) -> Result<(), HeapError> {
    page.validate()?;
    let count = page.item_count();
    if index >= count {
        return Err(HeapError::Corrupt(format!(
            "line pointer {index} is out of range ({count} items)"
        )));
    }
    let offset = PAGE_HEADER_SIZE + index * ItemId::SIZE;
    page.as_bytes_mut()[offset..offset + ItemId::SIZE].copy_from_slice(&id.raw().to_le_bytes());
    Ok(())
}

/// Reads the payload of the item at `index`.
///
/// # Errors
///
/// Returns [`HeapError::Storage`] when the line pointer has no payload or its
/// range is outside the page.
pub fn item_bytes(page: &Page, index: usize) -> Result<&[u8], HeapError> {
    Ok(page.get_item(index)?)
}

/// Mutates the payload of the item at `index` in place.
///
/// The callback must keep the payload self-consistent; the page header is not
/// changed by this helper.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when the line pointer has no payload and
/// whatever `f` returns.
pub fn with_item_mut<R>(
    page: &mut Page,
    index: usize,
    f: impl FnOnce(&mut [u8]) -> Result<R, HeapError>,
) -> Result<R, HeapError> {
    let id = page.item_id(index)?;
    if !matches!(id.flags(), LP_NORMAL | LP_DEAD) {
        return Err(HeapError::Corrupt(format!(
            "item {index} has flags {} and no mutable payload",
            id.flags()
        )));
    }
    let offset = usize::from(id.offset());
    let length = usize::from(id.length());
    let end = offset
        .checked_add(length)
        .ok_or_else(|| HeapError::Corrupt(format!("item {index} range overflows")))?;
    let bytes = page
        .as_bytes_mut()
        .get_mut(offset..end)
        .ok_or_else(|| HeapError::Corrupt(format!("item {index} is outside the page")))?;
    f(bytes)
}

/// Turns the line pointer at `from` into a redirect stub pointing at `to`.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when either index is out of range or the
/// encoded target offset does not fit the line pointer field.
pub fn redirect_item(page: &mut Page, from: usize, to: usize) -> Result<(), HeapError> {
    set_redirect(page, from, to, None)
}

/// Turns the line pointer at `from` into a redirect stub pointing at `to`,
/// optionally recording the line pointer of a preserved older tuple version.
///
/// The history index is stored in the redirect's length field (`length - 1`),
/// which PostgreSQL leaves at zero; this heap uses it to keep the previous
/// version reachable for snapshots that cannot see the new one.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when an index is out of range, the source or
/// target is unused, or the source would redirect to itself.
pub fn set_redirect(
    page: &mut Page,
    from: usize,
    to: usize,
    history: Option<usize>,
) -> Result<(), HeapError> {
    page.validate()?;
    let count = page.item_count();
    if from >= count || to >= count {
        return Err(HeapError::Corrupt(format!(
            "redirect {from} -> {to} is out of range ({count} items)"
        )));
    }
    if from == to {
        return Err(HeapError::Corrupt(
            "a line pointer cannot redirect to itself".into(),
        ));
    }
    if page.item_id(from)?.is_unused() {
        return Err(HeapError::Corrupt(
            "cannot redirect an unused line pointer".into(),
        ));
    }
    if page.item_id(to)?.is_unused() {
        return Err(HeapError::Corrupt(
            "cannot redirect to an unused line pointer".into(),
        ));
    }
    if let Some(history) = history {
        if history >= count {
            return Err(HeapError::Corrupt(format!(
                "redirect history {history} is out of range ({count} items)"
            )));
        }
        if history == from || history == to {
            return Err(HeapError::Corrupt(
                "redirect history aliases the source or target".into(),
            ));
        }
    }
    let target = PAGE_HEADER_SIZE + to * ItemId::SIZE;
    let target = u16::try_from(target)
        .map_err(|_| HeapError::Corrupt("redirect target does not fit 15 bits".into()))?;
    let length = history.map_or(0, |history| history as u16 + 1);
    let id = ItemId::encode(target, length, LP_REDIRECT)?;
    set_item_id(page, from, id)
}

/// Returns the preserved older version recorded in a redirect, if any.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when the recorded history index is outside
/// the page.
pub fn redirect_history(page: &Page, index: usize) -> Result<Option<usize>, HeapError> {
    let id = page.item_id(index)?;
    if id.flags() != LP_REDIRECT || id.length() == 0 {
        return Ok(None);
    }
    let history = usize::from(id.length() - 1);
    if history >= page.item_count() {
        return Err(HeapError::Corrupt(format!(
            "redirect history {history} is out of range"
        )));
    }
    Ok(Some(history))
}

/// A resolved redirect chain: its final tuple and the older versions along
/// the way, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedirectChain {
    /// The final non-redirect line pointer.
    pub final_index: usize,
    /// Preserved older versions, oldest first.
    pub history: Vec<usize>,
}

/// Follows the redirect chain starting at `index`.
///
/// Returns `None` when `index` is not a redirect.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when a target or history pointer is out of
/// range or the chain loops.
pub fn redirect_chain(page: &Page, index: usize) -> Result<Option<RedirectChain>, HeapError> {
    page.validate()?;
    let count = page.item_count();
    if index >= count {
        return Err(HeapError::Corrupt(format!(
            "line pointer {index} is out of range ({count} items)"
        )));
    }
    if page.item_id(index)?.flags() != LP_REDIRECT {
        return Ok(None);
    }
    let mut current = index;
    let mut history = Vec::new();
    for _ in 0..count {
        let id = page.item_id(current)?;
        if id.flags() != LP_REDIRECT {
            return Ok(Some(RedirectChain {
                final_index: current,
                history,
            }));
        }
        if id.length() != 0 {
            let saved = usize::from(id.length() - 1);
            if saved >= count {
                return Err(HeapError::Corrupt(format!(
                    "redirect history {saved} is out of range ({count} items)"
                )));
            }
            history.push(saved);
        }
        let raw = usize::from(id.offset());
        if raw < PAGE_HEADER_SIZE {
            return Err(HeapError::Corrupt(
                "redirect target lies inside the page header".into(),
            ));
        }
        let target = (raw - PAGE_HEADER_SIZE) / ItemId::SIZE;
        if target >= count {
            return Err(HeapError::Corrupt(format!(
                "redirect target {target} is out of range ({count} items)"
            )));
        }
        current = target;
    }
    Err(HeapError::Corrupt("redirect chain loops".into()))
}

/// Follows redirect stubs starting at `index` and returns the final line
/// pointer index.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when a redirect points outside the page or
/// the chain loops.
pub fn resolve_item(page: &Page, index: usize) -> Result<usize, HeapError> {
    Ok(resolve_item_id(page, index)?.0)
}

/// Follows redirect stubs starting at `index` and returns the final line
/// pointer index and its item id.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when a redirect points outside the page or
/// the chain loops.
pub fn resolve_item_id(page: &Page, index: usize) -> Result<(usize, ItemId), HeapError> {
    page.validate()?;
    let count = page.item_count();
    if index >= count {
        return Err(HeapError::Corrupt(format!(
            "line pointer {index} is out of range ({count} items)"
        )));
    }
    let mut current = index;
    for _ in 0..count {
        let id = page.item_id(current)?;
        if id.flags() != LP_REDIRECT {
            return Ok((current, id));
        }
        let raw = usize::from(id.offset());
        if raw < PAGE_HEADER_SIZE {
            return Err(HeapError::Corrupt(
                "redirect target lies inside the page header".into(),
            ));
        }
        let target = (raw - PAGE_HEADER_SIZE) / ItemId::SIZE;
        if target >= count {
            return Err(HeapError::Corrupt(format!(
                "redirect target {target} is out of range ({count} items)"
            )));
        }
        current = target;
    }
    Err(HeapError::Corrupt("redirect chain loops".into()))
}

/// Counters produced by [`prune_page`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneResult {
    /// Live tuples the callback classified as dead and that were removed.
    pub tuples_pruned: u64,
    /// Dead line pointers (already `LP_DEAD`) that were reclaimed.
    pub dead_items_removed: u64,
    /// Redirect stubs that were removed because their target was gone.
    pub redirects_removed: u64,
    /// Items kept after compaction.
    pub items_kept: usize,
}

/// Marks tuples the callback reports as dead, removes dead line pointers and
/// compacts the page.
///
/// The callback only runs for `LP_NORMAL` items. Compaction is skipped while a
/// redirect stub survives, because [`Page::defragment`] would drop and
/// renumber the stubs; the space of a page with live redirects is therefore not
/// reclaimed until the redirects are pruned.
///
/// # Errors
///
/// Returns [`HeapError`] when the page is malformed or the callback fails.
pub fn prune_page(
    page: &mut Page,
    is_dead: impl FnMut(&[u8]) -> Result<bool, HeapError>,
) -> Result<PruneResult, HeapError> {
    prune(page, is_dead, false)
}

/// Like [`prune_page`], but reclaims space while preserving every line
/// pointer index.
///
/// Trailing unused line pointers are trimmed; holes before a used line pointer
/// stay as unused slots so TIDs and redirect targets remain valid.
///
/// # Errors
///
/// Returns [`HeapError`] when the page is malformed or the callback fails.
pub fn prune_page_preserving_indexes(
    page: &mut Page,
    is_dead: impl FnMut(&[u8]) -> Result<bool, HeapError>,
) -> Result<PruneResult, HeapError> {
    prune(page, is_dead, true)
}

fn prune(
    page: &mut Page,
    mut is_dead: impl FnMut(&[u8]) -> Result<bool, HeapError>,
    preserve_indexes: bool,
) -> Result<PruneResult, HeapError> {
    page.validate()?;
    let mut result = PruneResult::default();
    let count = page.item_count();
    for index in 0..count {
        let id = page.item_id(index)?;
        match id.flags() {
            LP_UNUSED => {}
            LP_REDIRECT => {
                let target = resolve_item(page, index)?;
                let target_id = page.item_id(target)?;
                if target_id.is_unused() || target_id.flags() == LP_DEAD {
                    page.delete_item(index)?;
                    result.redirects_removed += 1;
                }
            }
            LP_DEAD => {
                page.delete_item(index)?;
                result.dead_items_removed += 1;
            }
            _ => {
                let dead = {
                    let bytes = page.get_item(index)?;
                    is_dead(bytes)?
                };
                if dead {
                    let marker = ItemId::encode(id.offset(), id.length(), LP_DEAD)?;
                    set_item_id(page, index, marker)?;
                    page.delete_item(index)?;
                    result.tuples_pruned += 1;
                }
            }
        }
    }
    // A first pass can leave a redirect pointing at a line pointer that just
    // became unused or dead; collect those now so compaction can run.
    let count = page.item_count();
    for index in 0..count {
        let id = page.item_id(index)?;
        if id.flags() != LP_REDIRECT {
            continue;
        }
        let target = resolve_item(page, index)?;
        let target_id = page.item_id(target)?;
        if target_id.is_unused() || target_id.flags() == LP_DEAD {
            page.delete_item(index)?;
            result.redirects_removed += 1;
        }
    }
    let has_redirect = (0..page.item_count()).any(|index| {
        page.item_id(index)
            .map(|id| id.flags() == LP_REDIRECT)
            .unwrap_or(false)
    });
    if preserve_indexes {
        compact_page_preserving_indexes(page)?;
        result.items_kept = (0..page.item_count())
            .filter(|&index| {
                page.item_id(index)
                    .map(|id| !id.is_unused())
                    .unwrap_or(false)
            })
            .count();
    } else if has_redirect {
        result.items_kept = page.item_count();
    } else {
        result.items_kept = page.defragment()?;
    }
    Ok(result)
}

/// Defragments a page and returns the number of items kept.
///
/// # Errors
///
/// Returns [`HeapError::Storage`] when the page is malformed.
pub fn defragment_page(page: &mut Page) -> Result<usize, HeapError> {
    Ok(page.defragment()?)
}

/// Reclaims holes while preserving every line pointer index.
///
/// [`Page::defragment`] drops unused line pointers and renumbers the rest,
/// which would invalidate TIDs and redirect targets. This helper rebuilds the
/// page in index order instead: unused slots stay unused, redirect stubs keep
/// their target offsets, and live payloads are packed together.
///
/// # Errors
///
/// Returns [`HeapError`] when the page is malformed.
pub fn compact_page_preserving_indexes(page: &mut Page) -> Result<(), HeapError> {
    page.validate()?;
    enum Entry {
        Unused,
        Redirect(u16, u16),
        Item(u8, Vec<u8>),
    }
    let count = page.item_count();
    let mut entries = Vec::with_capacity(count);
    for index in 0..count {
        let id = page.item_id(index)?;
        match id.flags() {
            LP_UNUSED => entries.push(Entry::Unused),
            LP_REDIRECT => entries.push(Entry::Redirect(id.offset(), id.length())),
            flags => entries.push(Entry::Item(flags, page.get_item(index)?.to_vec())),
        }
    }
    let lsn = page.lsn();
    let flags = page.flags();
    let prune_xid = page.prune_xid();
    page.init();
    page.set_lsn(lsn);
    page.set_flags(flags);
    page.set_prune_xid(prune_xid);
    for entry in entries {
        match entry {
            Entry::Unused => {
                page.insert_item(&[])?;
                let index = page.item_count() - 1;
                set_item_id(page, index, ItemId::unused())?;
            }
            Entry::Redirect(offset, length) => {
                page.insert_item(&[])?;
                let index = page.item_count() - 1;
                set_item_id(page, index, ItemId::encode(offset, length, LP_REDIRECT)?)?;
            }
            Entry::Item(flags, payload) => {
                let index = page.insert_item(&payload)?;
                if flags != LP_NORMAL {
                    let id = page.item_id(index)?;
                    set_item_id(
                        page,
                        index,
                        ItemId::encode(id.offset(), id.length(), flags)?,
                    )?;
                }
            }
        }
    }
    let mut last_used = 0;
    for index in 0..page.item_count() {
        if !page.item_id(index)?.is_unused() {
            last_used = index + 1;
        }
    }
    if last_used < page.item_count() {
        let lower = PAGE_HEADER_SIZE + last_used * ItemId::SIZE;
        page.set_lower(u16::try_from(lower).map_err(|_| HeapError::TooLarge)?);
    }
    Ok(())
}

/// Free bytes left on the page.
#[must_use]
pub fn free_space(page: &Page) -> usize {
    page.free_space()
}

#[cfg(test)]
mod tests {
    use super::{
        defragment_page, free_space, init_page, item_bytes, prune_page,
        prune_page_preserving_indexes, redirect_chain, redirect_history, redirect_item,
        resolve_item, set_item_id, set_redirect, with_item_mut,
    };
    use crate::error::HeapError;
    use crate::tuple::{decode_header, encode_tuple, overwrite_header};
    use rusty_mvcc::{CommandId, HeapTupleHeader, TransactionId};
    use rusty_storage::{LP_NORMAL, LP_REDIRECT, LP_UNUSED};

    fn page_with_tuples(count: usize) -> rusty_storage::Page {
        let mut page = init_page();
        for index in 0..count {
            let header =
                HeapTupleHeader::new(TransactionId::from_u32(10 + index as u32), CommandId::FIRST);
            page.insert_item(
                &encode_tuple(&header, &[rusty_types::Datum::Int4(index as i32)]).unwrap(),
            )
            .unwrap();
        }
        page
    }

    #[test]
    fn redirect_stub_resolves_to_the_target() {
        let mut page = page_with_tuples(2);
        redirect_item(&mut page, 0, 1).unwrap();
        assert_eq!(page.item_id(0).unwrap().flags(), LP_REDIRECT);
        assert_eq!(resolve_item(&page, 0).unwrap(), 1);
        assert_eq!(resolve_item(&page, 1).unwrap(), 1);
    }

    #[test]
    fn redirect_to_missing_target_is_corrupt() {
        let mut page = page_with_tuples(2);
        redirect_item(&mut page, 0, 1).unwrap();
        page.delete_item(1).unwrap();
        // The redirect still points at index 1, which is now unused.
        assert_eq!(resolve_item(&page, 0).unwrap(), 1);
        let err = redirect_item(&mut page, 1, 0).unwrap_err();
        assert!(matches!(err, HeapError::Corrupt(_)));
    }

    #[test]
    fn redirect_out_of_range_is_rejected() {
        let mut page = page_with_tuples(1);
        assert!(matches!(
            redirect_item(&mut page, 0, 3),
            Err(HeapError::Corrupt(_))
        ));
        assert!(matches!(
            redirect_item(&mut page, 0, 0),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn redirect_cycle_is_detected() {
        let mut page = page_with_tuples(2);
        redirect_item(&mut page, 0, 1).unwrap();
        redirect_item(&mut page, 1, 0).unwrap();
        assert!(matches!(resolve_item(&page, 0), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn prune_marks_and_removes_dead_tuples() {
        let mut page = page_with_tuples(3);
        let before = free_space(&page);
        let result = prune_page(&mut page, |bytes| {
            let header = decode_header(bytes)?;
            Ok(header.xmin() == TransactionId::from_u32(11))
        })
        .unwrap();
        assert_eq!(result.tuples_pruned, 1);
        assert_eq!(result.items_kept, 2);
        assert!(free_space(&page) > before);
        // The surviving tuples are the ones with xmin 10 and 12.
        let mut survivors = Vec::new();
        for index in 0..page.item_count() {
            survivors.push(
                decode_header(item_bytes(&page, index).unwrap())
                    .unwrap()
                    .xmin(),
            );
        }
        assert_eq!(
            survivors,
            vec![TransactionId::from_u32(10), TransactionId::from_u32(12)]
        );
    }

    #[test]
    fn prune_removes_redirects_whose_target_is_dead() {
        let mut page = page_with_tuples(2);
        redirect_item(&mut page, 0, 1).unwrap();
        let result = prune_page(&mut page, |_| Ok(true)).unwrap();
        assert_eq!(result.redirects_removed, 1);
        assert_eq!(result.tuples_pruned, 1);
        assert_eq!(result.items_kept, 0);
    }

    #[test]
    fn prune_keeps_live_redirects_and_skips_compaction() {
        let mut page = page_with_tuples(2);
        redirect_item(&mut page, 0, 1).unwrap();
        let result = prune_page(&mut page, |_| Ok(false)).unwrap();
        assert_eq!(result.redirects_removed, 0);
        assert_eq!(page.item_count(), 2);
        assert_eq!(page.item_id(0).unwrap().flags(), LP_REDIRECT);
    }

    #[test]
    fn defragment_reclaims_holes() {
        let mut page = page_with_tuples(3);
        page.delete_item(1).unwrap();
        let before = free_space(&page);
        assert_eq!(defragment_page(&mut page).unwrap(), 2);
        assert!(free_space(&page) > before);
        assert_eq!(page.item_id(0).unwrap().flags(), LP_NORMAL);
    }

    #[test]
    fn with_item_mut_rewrites_a_header() {
        let mut page = page_with_tuples(1);
        let mut header = decode_header(item_bytes(&page, 0).unwrap()).unwrap();
        header.mark_deleted(TransactionId::from_u32(50), CommandId::from_u32(2));
        with_item_mut(&mut page, 0, |bytes| overwrite_header(bytes, &header)).unwrap();
        assert_eq!(
            decode_header(item_bytes(&page, 0).unwrap()).unwrap(),
            header
        );
    }

    #[test]
    fn with_item_mut_rejects_an_unused_slot() {
        let mut page = page_with_tuples(1);
        page.delete_item(0).unwrap();
        assert_eq!(page.item_id(0).unwrap().flags(), LP_UNUSED);
        assert!(matches!(
            with_item_mut(&mut page, 0, |_| Ok(())),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn redirect_history_is_recorded_and_followed() {
        let mut page = page_with_tuples(3);
        set_redirect(&mut page, 0, 2, Some(1)).unwrap();
        assert_eq!(redirect_history(&page, 0).unwrap(), Some(1));
        let chain = redirect_chain(&page, 0).unwrap().unwrap();
        assert_eq!(chain.final_index, 2);
        assert_eq!(chain.history, vec![1]);
        assert!(redirect_chain(&page, 1).unwrap().is_none());
    }

    #[test]
    fn redirect_chain_collects_nested_history() {
        let mut page = page_with_tuples(5);
        set_redirect(&mut page, 0, 2, Some(1)).unwrap();
        set_redirect(&mut page, 2, 4, Some(3)).unwrap();
        let chain = redirect_chain(&page, 0).unwrap().unwrap();
        assert_eq!(chain.final_index, 4);
        assert_eq!(chain.history, vec![1, 3]);
    }

    #[test]
    fn bad_redirect_history_is_rejected() {
        let mut page = page_with_tuples(3);
        set_redirect(&mut page, 0, 2, Some(1)).unwrap();
        let bad = rusty_storage::ItemId::encode(
            page.item_id(2).unwrap().offset(),
            99,
            rusty_storage::LP_REDIRECT,
        )
        .unwrap();
        set_item_id(&mut page, 0, bad).unwrap();
        assert!(matches!(
            redirect_chain(&page, 0),
            Err(HeapError::Corrupt(_))
        ));
        assert!(matches!(
            redirect_history(&page, 0),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn set_redirect_rejects_a_bad_history_pointer() {
        let mut page = page_with_tuples(2);
        assert!(matches!(
            set_redirect(&mut page, 0, 1, Some(9)),
            Err(HeapError::Corrupt(_))
        ));
        assert!(matches!(
            set_redirect(&mut page, 0, 1, Some(0)),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn preserving_prune_keeps_line_pointer_numbers() {
        let mut page = page_with_tuples(3);
        let first = item_bytes(&page, 0).unwrap().to_vec();
        let third = item_bytes(&page, 2).unwrap().to_vec();
        page.delete_item(1).unwrap();
        let result = prune_page_preserving_indexes(&mut page, |_| Ok(false)).unwrap();
        assert_eq!(result.items_kept, 2);
        assert_eq!(page.item_count(), 3);
        assert_eq!(item_bytes(&page, 0).unwrap(), first);
        assert_eq!(item_bytes(&page, 2).unwrap(), third);
        assert!(page.item_id(1).unwrap().is_unused());
    }
}
