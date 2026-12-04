//! What happens to blocks two files share when one of them lets go.
//!
//! # Why this is not left to `xfs_repair`
//!
//! The feature matrix asks the checker whether the filesystem is sound,
//! and for the dangerous direction that works: freeing blocks another
//! file still points at gets caught, loudly.
//!
//! ```text
//! data fork in ino 134 claims free block 24
//! ```
//!
//! The opposite direction does not. A driver that decremented when it
//! should have freed would leak the blocks — nothing owns them, nothing
//! can allocate them, and the filesystem is entirely consistent. The
//! same blind spot cost the reverse-mapping tree a test: removing the
//! removal step changed no verdict anywhere.
//!
//! So this checks both ends against what the kernel does, which was
//! measured before any of it was written:
//!
//! ```text
//! one file          (no record — an unshared extent has none)
//! after the copy    [24,8,2,0]
//! first truncated   (no record)       and the free space is UNCHANGED
//! second truncated  free space gains  [24,25576]
//! ```

use crate::common;
use common::{fixture, kernel_run, scratch};

/// Where this suite's scratch volumes live, under
/// `.vm-share/scratch/`, out of the way of the suites that scan the
/// fixtures beside them (#223).
const SUITE: &str = "refcount_oracle";

use fs_core::FileDevice;
use fs_xfs::Filesystem;
use std::path::Path;
use std::sync::Arc;

fn replay(img: &Path) -> bool {
    let image = scratch::guest_path(img);
    let script = format!(
        r#"
        m=$(mktemp -d)
        if mount -o loop,nouuid {image} "$m"; then
            # RETRIED ONCE. A busy unmount under a loaded runner is
            # ordinary and clears in a moment; one that does not is the
            # failure worth reporting, because the kernel writes the
            # summary counters at unmount and nothing else does.
            #
            # REPORTED APART FROM THE MOUNT: the two were one `||`
            # before, so a failed unmount was announced as a mount the
            # kernel had refused, and an unmount of a mount that never
            # happened was announced as a failed unmount.
            if ! umount "$m"; then sleep 2; umount "$m" || echo UMOUNT_FAILED; fi
        else
            echo MOUNT_FAILED
        fi
        rmdir "$m" 2>/dev/null
        echo DONE
        "#
    );
    let out = kernel_run(&script);
    assert!(
        !out.contains("UMOUNT_FAILED"),
        "the volume could not be unmounted, so the summary counters were never \
         written back to it. `xfs_repair` reports `sb_fdblocks N, counted N-1` for \
         exactly that -- the free-block count it disagrees about is the one the \
         unmount never wrote, not one this driver got wrong:\n{out}"
    );
    // False means one thing now: the kernel refused the mount, so the
    // log was not replayed. The replay itself always happens, in the
    // harness guest.
    !out.contains("MOUNT_FAILED")
}

fn open(img: &Path) -> Filesystem {
    Filesystem::mount(Arc::new(FileDevice::open(img).expect("open"))).expect("mount")
}

/// Whether any free extent covers `block`.
fn is_free(fs: &Filesystem, block: u32) -> bool {
    fs.free_extents(0)
        .expect("free space")
        .iter()
        .any(|e| e.startblock <= block && block < e.startblock + e.blockcount)
}

/// Truncating one of two sharers must leave the other's data alone, and
/// must not put the blocks back in free space.
#[test]
fn letting_go_of_a_shared_extent_leaves_the_blocks_with_the_other_file() {
    // The reflink fixture really does share an extent:
    // `build-feature-matrix-fixtures.sh` makes `sf/shared.bin` a reflink
    // copy of `sf/data.bin`. It is built on every run now, so an image
    // that is not there is a fixture build that did not happen, and this
    // fails rather than passing having looked at nothing.
    let source = fixture("xfsfeat-reflink.img");
    let scratch = scratch::Volume::copy_of(SUITE, &source, "refcount-share-scratch.img");
    let img = scratch.path();

    let (victim, survivor, block, wanted) = {
        let fs = open(img);
        let victim = fs.lookup_path("/sf/data.bin").expect("the file").ino;
        let survivor = fs
            .lookup_path("/sf/shared.bin")
            .expect("its reflink copy")
            .ino;
        let (inode, raw) = fs.read_inode_raw(survivor).expect("read it");
        let extents = fs.data_extents(&inode, &raw).expect("its extents");
        let (_, agblock) = fs.superblock().split_fsblock(extents[0].startblock);
        let wanted = fs.read_file(&inode, &raw).expect("its contents");
        (victim, survivor, agblock, wanted)
    };

    assert!(
        !open(img).refcount_records(0).unwrap().is_empty(),
        "the fixture must actually share an extent, or this proves nothing"
    );
    assert!(
        !is_free(&open(img), block),
        "the shared blocks are in use to begin with"
    );

    {
        let fs = Filesystem::mount_rw(Arc::new(FileDevice::open_rw(img).expect("rw")))
            .expect("mount read-write");
        fs.truncate_to_zero(victim)
            .expect("letting go of a shared extent is allowed; the blocks simply stay");
    }
    assert!(
        replay(img),
        "the kernel refused to mount the volume, so what this driver logged was \
         never replayed"
    );

    let fs = open(img);
    assert!(
        !is_free(&fs, block),
        "group block {block} went back to free space while inode {survivor} still holds it — \
         the allocator would hand it out again"
    );

    // WHAT IS LEFT IS WHAT IS STILL SHARED. The fixture has three files
    // over these blocks -- data.bin, its reflink copy, and a third copy
    // with its middle overwritten -- so letting one go does not end the
    // sharing, it reduces it. Every record that remains says two owners:
    // one fewer than before, and never one, because a run with a single
    // owner needs no record at all.
    let left = fs.refcount_records(0).unwrap();
    assert!(
        !left.is_empty(),
        "two files still share these blocks, so the tree must still say so"
    );
    assert!(
        left.iter().all(|r| r.refcount == 2),
        "every remaining record should have dropped to two owners: {left:?}"
    );
    let (inode, raw) = fs.read_inode_raw(survivor).expect("read the survivor");
    assert_eq!(
        fs.read_file(&inode, &raw).expect("its contents"),
        wanted,
        "the surviving file's bytes must be exactly what they were"
    );
}

/// And the last owner does free them — otherwise the blocks leak, which
/// leaves a perfectly consistent filesystem that has lost space.
///
/// EVERY owner, not two of them. The fixture shares these blocks three
/// ways, and a test that let go of two and expected the blocks back
/// would be asserting that this driver frees blocks a file still holds.
#[test]
fn the_last_owner_gives_the_blocks_back() {
    let source = fixture("xfsfeat-reflink.img");
    let scratch = scratch::Volume::copy_of(SUITE, &source, "refcount-last-scratch.img");
    let img = scratch.path();

    let (owners, block) = {
        let fs = open(img);
        let mut owners = vec![
            fs.lookup_path("/sf/data.bin").expect("the file").ino,
            fs.lookup_path("/sf/shared.bin").expect("the copy").ino,
        ];
        // The partly shared copy, where the fixture has one.
        if let Ok(partial) = fs.lookup_path("/sf/partial.bin") {
            owners.push(partial.ino);
        }
        let (inode, raw) = fs.read_inode_raw(owners[0]).expect("read it");
        let extents = fs.data_extents(&inode, &raw).expect("its extents");
        let (_, agblock) = fs.superblock().split_fsblock(extents[0].startblock);
        (owners, agblock)
    };

    // One owner at a time: this driver logs one checkpoint per mount, so
    // each free is its own mount and its own replay.
    for ino in owners {
        let fs = Filesystem::mount_rw(Arc::new(FileDevice::open_rw(img).expect("rw")))
            .expect("mount read-write");
        fs.truncate_to_zero(ino).expect("truncate");
        drop(fs);
        assert!(
            replay(img),
            "the kernel refused to mount the volume, so what this driver logged was \
             never replayed"
        );
    }

    assert!(
        is_free(&open(img), block),
        "both owners let go and group block {block} is still not free — the blocks leaked, \
         which no checker will complain about and nothing can ever allocate again"
    );
}
