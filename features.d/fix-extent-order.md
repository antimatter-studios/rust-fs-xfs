## Reading

| File reads refuse extents that are out of order or overlap across B+tree leaves | Supported | Unreleased (#655) | | `bmbt.rs` tests `read_rejects_reversed_bmbt_leaves`, `read_rejects_overlapping_bmbt_leaves` |
