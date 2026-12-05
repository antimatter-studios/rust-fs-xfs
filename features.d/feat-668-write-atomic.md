## Interfaces

| `fs.xfs write --atomic`: stdin written to a temporary file beside PATH and renamed over it in one logged record, so a crash leaves the old file or the new one; refused with exit 3 on v4, for a file with several names, an immutable, append-only, real-time or B+tree file, an owned file under quota accounting, and contents needing more than one extent (`--features cli`) | Supported | Unreleased (#668) | #668 | `cli_write_atomic.rs`, `cli_write_kernel.rs` |
