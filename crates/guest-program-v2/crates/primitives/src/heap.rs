//! The arithmetic of the ZisK guest's heap, which `bin/zisk`'s global allocator runs: a bump
//! allocator whose cursor can be moved back to an earlier mark, to reuse what a ziskos routine
//! allocated and kept nothing of, so memory can come back dirty. Pure functions over addresses,
//! so the host tests them.

/// The block of `size` bytes aligned to `align` (a power of two) that a cursor at `cursor`
/// hands out under `top`: its start and its end. `None` when it does not fit or an address
/// would pass `usize::MAX`, either of which the allocator ends in its out-of-memory panic.
pub fn bump(cursor: usize, size: usize, align: usize, top: usize) -> Option<(usize, usize)> {
    if !align.is_power_of_two() {
        return None;
    }
    let start = cursor.checked_add(align - 1)? & !(align - 1);
    let end = start.checked_add(size)?;
    (end <= top).then_some((start, end))
}

/// How many bytes from `start` of a block of `size` may hold what earlier blocks wrote: those
/// below `high`, the highest address the heap ever handed out. Above it the heap was never
/// written, and the zkVM starts it zeroed.
pub fn dirty(start: usize, size: usize, high: usize) -> usize {
    high.saturating_sub(start).min(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_starts_at_the_aligned_cursor_and_ends_under_the_top() {
        assert_eq!(bump(0x1000, 16, 8, 0x2000), Some((0x1000, 0x1010)));
        assert_eq!(bump(0x1001, 16, 8, 0x2000), Some((0x1008, 0x1018)));
        assert_eq!(bump(0x1001, 0, 1, 0x2000), Some((0x1001, 0x1001)));
        assert_eq!(bump(0x1001, 3, 4096, 0x3000), Some((0x2000, 0x2003)));
        // The last byte of the heap, and one past it.
        assert_eq!(bump(0x1ff8, 8, 8, 0x2000), Some((0x1ff8, 0x2000)));
        assert_eq!(bump(0x1ff8, 9, 8, 0x2000), None);
        assert_eq!(bump(0x1ff9, 1, 8, 0x2000), None);
    }

    #[test]
    fn a_block_past_the_address_space_or_of_no_alignment_does_not_fit() {
        assert_eq!(bump(usize::MAX - 3, 1, 8, usize::MAX), None);
        assert_eq!(bump(16, usize::MAX, 8, usize::MAX), None);
        assert_eq!(
            bump(16, usize::MAX - 16, 1, usize::MAX),
            Some((16, usize::MAX))
        );
        assert_eq!(bump(16, 8, 0, usize::MAX), None);
        assert_eq!(bump(16, 8, 24, usize::MAX), None);
    }

    #[test]
    fn only_the_part_of_a_block_under_the_high_water_mark_is_dirty() {
        // A block wholly below the mark, across it, and above it.
        assert_eq!(dirty(0x1000, 0x100, 0x2000), 0x100);
        assert_eq!(dirty(0x1f80, 0x100, 0x2000), 0x80);
        assert_eq!(dirty(0x2000, 0x100, 0x2000), 0);
        assert_eq!(dirty(0x3000, 0x100, 0x2000), 0);
        assert_eq!(dirty(0x1000, 0, 0x2000), 0);
        // A release back to a mark and a block reused from there.
        let (start, end) = bump(0x1000, 0x800, 8, 0x4000).unwrap();
        let high = end;
        let (again, _) = bump(start, 0x1000, 8, 0x4000).unwrap();
        assert_eq!(dirty(again, 0x1000, high), 0x800);
    }
}
