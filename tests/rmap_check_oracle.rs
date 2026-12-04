//! `fsck.xfs` checks the reverse-mapping btree against the owners it
//! walks, and agrees with `xfs_repair -n` about what is wrong (#380).
//!
//! The volume is made in the harness guest by `mkfs.xfs -m rmapbt=1`,
//! and the kernel writes three files of several blocks next to the root,
//! so group 0's reverse-mapping btree holds records of file data. That
//! every clean fixture with a reverse-mapping btree is clean to `fsck.xfs`
//! is `tests/cli_fsck_oracle.rs`. Here one reverse-mapping record of a
//! file's data is damaged at a time with `xfs_db -x`, which recomputes the
//! block's checksum, so each case is the damage it names and not a
//! checksum failure:
//!
//! - **wrong owner**: the record names an inode that does not own the
//!   blocks;
//! - **missing**: the record is shortened by a block, which the file still
//!   owns;
//! - **stale**: the record is moved onto free space;
//! - **duplicate**: the leaf's last record is written again after it, so
//!   the same owner of its blocks is recorded twice and no block goes
//!   unrecorded (#433).
//!
//! `xfs_repair -n` must find each one, or the case is not damage and the
//! test says so; then `fsck.xfs` must exit 4 and report the code.

use crate::cli_support;
use crate::common;

use cli_support::*;
use common::{kernel_run, oracle, scratch};

const SUITE: &str = "rmap_check_oracle";

/// One leaf record of AG 0's reverse-mapping btree, as `xfs_db` prints it.
#[derive(Debug, Clone, Copy)]
struct Record {
    index: usize,
    startblock: u64,
    blockcount: u64,
    owner: i64,
}

/// Every record of AG 0's reverse-mapping btree root, which on this
/// fixture is a leaf.
fn records(image: &str) -> Vec<Record> {
    let level = oracle("xfs_db")
        .args(["-r", "-c", "agf 0", "-c", "addr rmaproot", "-c", "p level"])
        .arg(image)
        .output();
    assert!(
        level.stdout.trim().ends_with("= 0"),
        "AG 0's reverse-mapping root is not a leaf, so these cases need another \
         fixture:\n{}",
        level.stdout
    );
    let shown = oracle("xfs_db")
        .args(["-r", "-c", "agf 0", "-c", "addr rmaproot", "-c", "p recs"])
        .arg(image)
        .output();
    // `recs[1-N] = [startblock,blockcount,owner,offset,...] 1:[0,4,-3,0,0,0,0] 2:[...]`
    let mut out = Vec::new();
    for item in shown.stdout.split_whitespace() {
        let Some((n, fields)) = item.split_once(":[") else {
            continue;
        };
        let fields: Vec<&str> = fields.trim_end_matches(']').split(',').collect();
        if let (Ok(index), [start, count, owner, ..]) = (n.parse::<usize>(), fields.as_slice()) {
            out.push(Record {
                index,
                startblock: start.parse().expect("startblock"),
                blockcount: count.parse().expect("blockcount"),
                owner: owner.parse().expect("owner"),
            });
        }
    }
    assert!(
        !out.is_empty(),
        "xfs_db printed no records:\n{}",
        shown.stdout
    );
    out
}

/// A volume with a reverse-mapping btree and three files of several
/// blocks each, written by the kernel next to the root, in group 0.
fn rmap_volume(tag: &str) -> scratch::Volume {
    let volume = scratch::Volume::empty(
        SUITE,
        &format!("{}-{tag}-base.img", std::process::id()),
        300 * 1024 * 1024,
    );
    let image = volume.guest();
    let built = kernel_run(&format!(
        r#"
        mkfs.xfs -q -f -m rmapbt=1 {image} 2>&1 && echo MKFS_OK
        m=$(mktemp -d)
        mount -o loop {image} "$m" && echo MOUNT_OK
        for f in a b c; do
            xfs_io -f -c 'pwrite -q -S 0x5a 0 256k' -c fsync "$m/$f"
        done
        sync
        umount "$m" || echo UMOUNT_FAILED
        rmdir "$m"
        echo DONE
        "#
    ));
    assert!(
        built.contains("MKFS_OK") && built.contains("MOUNT_OK"),
        "building the volume failed:\n{built}"
    );
    // Clean before any damage, by the reference: a case that finds a
    // fault has to be finding the one it made.
    let baseline = oracle("xfs_repair")
        .args(["-n", volume.path().to_str().unwrap()])
        .output()
        .repair_report();
    common::repair::assert_agreed(&baseline, &format!("{tag}: the volume before any damage"));
    volume
}

/// A copy of `source` with `commands` applied to AG 0's rmap root.
fn damaged(source: &scratch::Volume, name: &str, commands: &[String]) -> scratch::Volume {
    let copy = scratch::Volume::copy_of(
        SUITE,
        source.path(),
        &format!("{}-{name}.img", std::process::id()),
    );
    let mut db = oracle("xfs_db").args(["-x", "-c", "agf 0", "-c", "addr rmaproot"]);
    for c in commands {
        db = db.args(["-c", c]);
    }
    let edit = db.arg(copy.path()).output();
    assert!(
        edit.ok(),
        "{name}: xfs_db could not make the damage:\n{}{}",
        edit.stdout,
        edit.stderr
    );
    copy
}

/// What `fsck.xfs --text` said, once it has reported `code`.
fn assert_found(name: &str, volume: &scratch::Volume, code: &str) -> String {
    let image = volume.path().to_str().unwrap();
    let repair = oracle("xfs_repair").args(["-n", image]).output();
    let report = repair.repair_report();
    assert!(
        !common::repair::was_blind(&report),
        "{name}: xfs_repair -n declined to look:\n{report}"
    );
    assert!(
        !repair.ok(),
        "{name}: xfs_repair -n calls this clean, so it is not damage:\n{report}"
    );
    let out = tool("fsck.xfs")
        .args(["--text", image])
        .output()
        .expect("spawn fsck.xfs");
    let text = format!("{}{}", stdout(&out), stderr(&out));
    assert_eq!(out.status.code(), Some(4), "{name}: fsck.xfs exit\n{text}");
    assert!(
        text.contains(&format!(": {code}: ")),
        "{name}: fsck.xfs did not report {code}; xfs_repair -n said:\n{report}\nfsck.xfs said:\n{text}"
    );
    text
}

/// The file record to damage: a data extent of more than one block.
fn file_record(image: &str) -> Record {
    records(image)
        .into_iter()
        .find(|r| r.owner > 0 && r.blockcount > 1)
        .expect("a multi-block file record in AG 0")
}

#[test]
fn a_record_naming_the_wrong_owner_is_found() {
    let source = rmap_volume("owner");
    let r = file_record(source.path().to_str().unwrap());
    let volume = damaged(
        &source,
        "owner",
        &[format!("write -d recs[{}].owner {}", r.index, r.owner + 7)],
    );
    assert_found("wrong owner", &volume, "rmap.owner");
}

#[test]
fn a_record_that_stops_short_of_its_extent_is_found() {
    let source = rmap_volume("short");
    let r = file_record(source.path().to_str().unwrap());
    let volume = damaged(
        &source,
        "short",
        &[format!(
            "write -d recs[{}].blockcount {}",
            r.index,
            r.blockcount - 1
        )],
    );
    assert_found("record a block short", &volume, "rmap.missing");
}

#[test]
fn a_record_moved_onto_free_space_is_found() {
    let source = rmap_volume("stale");
    let image = source.path().to_str().unwrap();
    // The last file record, moved onto the last free extent, which lies
    // past every allocation, so the records stay in order and only the
    // owner of the blocks is wrong.
    let r = records(image)
        .into_iter()
        .rfind(|r| r.owner > 0)
        .expect("a file record in AG 0");
    let numrecs = db_number(image, &["agf 0", "addr bnoroot", "p numrecs"]);
    let start = db_number(
        image,
        &[
            "agf 0",
            "addr bnoroot",
            &format!("p recs[{numrecs}].startblock"),
        ],
    );
    assert!(
        start > r.startblock,
        "the last free extent is not past the last file record"
    );
    let volume = damaged(
        &source,
        "stale",
        &[
            format!("write -d recs[{}].startblock {start}", r.index),
            format!("write -d recs[{}].blockcount 1", r.index),
        ],
    );
    assert_found("record moved onto free space", &volume, "rmap.stale");
}

#[test]
fn a_record_written_twice_is_found() {
    let source = rmap_volume("duplicate");
    let image = source.path().to_str().unwrap();
    // `recs[1-N] = [startblock,blockcount,owner,...] 1:[...] ... N:[...]`:
    // every field of the last record, by the names `xfs_db` gives them.
    let shown = oracle("xfs_db")
        .args(["-r", "-c", "agf 0", "-c", "addr rmaproot", "-c", "p recs"])
        .arg(image)
        .output();
    let mut items = shown.stdout.split_whitespace();
    let names: Vec<&str> = items
        .find(|i| i.starts_with('['))
        .expect("xfs_db printed no record fields")
        .trim_matches(['[', ']'])
        .split(',')
        .collect();
    let (n, values) = items
        .filter_map(|i| i.split_once(":["))
        .next_back()
        .expect("xfs_db printed no records");
    let n: usize = n.parse().expect("record number");
    let values: Vec<&str> = values.trim_end_matches(']').split(',').collect();
    assert_eq!(names.len(), values.len(), "{}", shown.stdout);
    assert_eq!(n, records(image).len(), "{}", shown.stdout);
    // One record more, the same as the last: the keys stay in order and
    // every block the volume owns is still recorded exactly as it was.
    let mut commands = vec![format!("write -d numrecs {}", n + 1)];
    for (name, value) in names.iter().zip(&values) {
        commands.push(format!("write -d recs[{}].{name} {value}", n + 1));
    }
    let volume = damaged(&source, "duplicate", &commands);
    let text = assert_found("record written twice", &volume, "rmap.duplicate");
    for other in ["rmap.missing", "rmap.stale", "rmap.owner"] {
        assert!(
            !text.contains(&format!(": {other}: ")),
            "a duplicated record also reports {other}, so it is not only a duplicate:\n{text}"
        );
    }
}

/// The number `xfs_db -r` prints for the last of `commands`.
fn db_number(image: &str, commands: &[&str]) -> u64 {
    let mut db = oracle("xfs_db").arg("-r");
    for c in commands {
        db = db.args(["-c", c]);
    }
    let shown = db.arg(image).output();
    shown
        .stdout
        .split('=')
        .nth(1)
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| {
            panic!(
                "xfs_db printed no number for {commands:?}:\n{}",
                shown.stdout
            )
        })
}
