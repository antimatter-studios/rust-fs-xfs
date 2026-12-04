//! Cross-validation against fixtures built by real XFS tooling in the VM.
//!
//! `mkfs.xfs` and `xfs_db` are Linux-only, so on macOS the fixtures are
//! produced inside the oracle VM (`scripts/vm.sh`) and left in
//! `.vm-share`: each `xfs-<name>.img` paired with an `xfs-<name>.sbdump`
//! holding `xfs_db -c 'sb 0' -c print` output for that image.
//!
//! This test then parses the image **on the host** and requires every
//! field it reports to match the value the reference debugger reports for
//! the same field. That is the difference between proving the parser is
//! self-consistent and proving it reads XFS the way the rest of the world
//! does — a byte-order slip or a misread offset survives the former and
//! dies here.
//!
//! Running the comparison on the host keeps the iterate-and-check loop
//! fast. The quota comparison additionally builds mounted quota fixtures
//! and queries `xfs_db` in the guest, so this suite belongs to the kernel tier.
//!
//! The attribute writer comparison additionally reaches `xfs_db` in the
//! guest, checking the shortform, leaf and node layouts this driver writes.
//!
//! The fixtures are gitignored and generated: `chore fixtures` builds
//! every image and its dumps in the harness guest. An empty `.vm-share`
//! is that build not having happened, so this fails and names the task
//! — a parser compared against no image at all passes just as quietly as
//! one compared against every image.

use crate::common;
use crate::quota_support;

use fs_xfs::superblock::Superblock;
use std::collections::HashMap;
use std::path::PathBuf;

#[test]
fn quota_record_fields_agree_with_xfs_db_and_kernel_accounting() {
    use fs_core::{BlockRead, FileDevice};
    use fs_xfs::quota::{Kind, Record, RECORD_SIZE};
    use fs_xfs::Filesystem;
    use std::sync::Arc;
    for &(label, geometry, options) in quota_support::CASES {
        let image = quota_support::build("quota_field_oracle", label, geometry, options, |s| {
            common::kernel_run(s)
        });
        let device = Arc::new(FileDevice::open(image.path()).unwrap());
        let fs = Filesystem::mount(device.clone()).unwrap();
        let sb = fs.superblock();
        for (kind, flag, id, ino) in [
            (Kind::User, "u", 17, sb.uquotino),
            (Kind::Group, "g", 18, sb.gquotino),
            (
                Kind::Project,
                "p",
                65553,
                if sb.is_v5() { sb.pquotino } else { sb.gquotino },
            ),
        ] {
            let enabled = match kind {
                Kind::User => "usrquota",
                Kind::Group => "grpquota",
                Kind::Project => "prjquota",
            };
            if !options.split(',').any(|o| o == enabled) {
                continue;
            }
            let (inode, raw) = fs.read_inode_raw(ino).unwrap();
            assert_eq!(
                inode.size, 0,
                "the real kernel never updates quota inode size"
            );
            let per_block = sb.blocksize as usize / RECORD_SIZE;
            let logical = id as u64 / per_block as u64;
            let extent = fs
                .data_extents(&inode, &raw)
                .unwrap()
                .into_iter()
                .find(|e| logical >= e.startoff && logical < e.startoff + e.blockcount)
                .unwrap();
            let address = sb.fsblock_offset(extent.startblock + logical - extent.startoff);
            let mut bytes = vec![0; sb.blocksize as usize];
            device.read_at(address, &mut bytes).unwrap();
            let start = id as usize % per_block * RECORD_SIZE;
            let record = Record::parse(
                &bytes[start..start + RECORD_SIZE],
                kind,
                id,
                sb.is_v5().then_some(&sb.meta_uuid),
                sb.features_incompat & fs_xfs::superblock::incompat::BIGTIME != 0,
            )
            .unwrap();
            let dump = common::oracle("xfs_db")
                .args(["-r", "-c", &format!("dquot -{flag} {id}"), "-c", "print"])
                .arg(image.path())
                .output();
            assert!(dump.ok(), "{}{}", dump.stdout, dump.stderr);
            let fields = parse_sbdump(&dump.stdout);
            for (name, ours) in [
                ("diskdq.id", u64::from(record.id)),
                ("diskdq.blk_hardlimit", record.blocks.hard_limit),
                ("diskdq.blk_softlimit", record.blocks.soft_limit),
                ("diskdq.ino_hardlimit", record.inodes.hard_limit),
                ("diskdq.ino_softlimit", record.inodes.soft_limit),
                ("diskdq.rtb_hardlimit", record.realtime.hard_limit),
                ("diskdq.rtb_softlimit", record.realtime.soft_limit),
                ("diskdq.bcount", record.blocks.count),
                ("diskdq.icount", record.inodes.count),
                ("diskdq.rtbcount", record.realtime.count),
                ("diskdq.btimer", u64::from(record.blocks.timer)),
                ("diskdq.itimer", u64::from(record.inodes.timer)),
                ("diskdq.rtbtimer", u64::from(record.realtime.timer)),
            ] {
                assert_eq!(fields.get(name), Some(&ours), "{label} {flag}: {name}");
            }
            assert_eq!(record.blocks.count, 16384 / u64::from(sb.blocksize));
            assert_eq!(
                record.inodes.count,
                if kind == Kind::Project { 2 } else { 1 }
            );
            assert_eq!(
                record.blocks.soft_limit,
                (1 << 20) / u64::from(sb.blocksize)
            );
            assert_eq!(
                record.blocks.hard_limit,
                (2 << 20) / u64::from(sb.blocksize)
            );
        }
    }
}

/// Parse an `xfs_db ... print` dump into a field map, normalising the
/// numeric forms the debugger uses (plain decimal, or `0x`-prefixed hex).
fn parse_sbdump(text: &str) -> HashMap<String, u64> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        let parsed = if let Some(hex) = v.strip_prefix("0x") {
            u64::from_str_radix(hex, 16).ok()
        } else {
            v.parse::<u64>().ok()
        };
        if let Some(n) = parsed {
            map.insert(k.to_string(), n);
        }
    }
    map
}

/// Every image in `.vm-share` that has a matching `.sbdump`.
///
/// The image and its dump are written by the same guest run, so a set
/// with images but no dumps is that run having stopped between the two.
/// Both that and an empty share are failures here: this suite's whole
/// claim is that the parser was compared against the reference
/// debugger, and it cannot be made against nothing.
fn fixtures() -> Vec<(String, PathBuf, PathBuf)> {
    let out: Vec<(String, PathBuf, PathBuf)> = common::fixtures_matching("xfs", ".img")
        .into_iter()
        .filter_map(|p| {
            let dump = p.with_extension("sbdump");
            let name = p.file_stem().unwrap().to_string_lossy().into_owned();
            dump.is_file().then_some((name, p, dump))
        })
        .collect();
    assert!(
        !out.is_empty(),
        "there are images in {} but not one has an .sbdump beside it, so there is \
         nothing to compare this parser against. The dumps are written with the \
         images: rebuild the set with `chore fixtures`.",
        common::share().display()
    );
    out
}

/// Compare one field, naming it and both readings on mismatch.
fn expect(oracle: &HashMap<String, u64>, field: &str, ours: u64, label: &str, checked: &mut usize) {
    let Some(&theirs) = oracle.get(field) else {
        // Field not reported by this xfsprogs version. Say so rather than
        // passing silently — an unnoticed skip is a hole in the gate.
        eprintln!("  {label}: xfs_db did not report `{field}` — not compared");
        return;
    };
    assert_eq!(
        ours, theirs,
        "{label}: field `{field}` — this driver says {ours}, xfs_db says {theirs}"
    );
    *checked += 1;
}

#[test]
fn agrees_with_xfs_db_on_every_field() {
    let fixtures = fixtures();

    let mut total_fields = 0usize;
    for (label, img, dump) in &fixtures {
        let bytes = common::image::head(img);
        let sb = Superblock::parse(&bytes)
            .unwrap_or_else(|e| panic!("{label}: this driver failed to parse a real image: {e}"));
        let oracle = parse_sbdump(&std::fs::read_to_string(dump).expect("read sbdump"));
        assert!(
            !oracle.is_empty(),
            "{label}: sbdump held no parseable fields"
        );

        let mut checked = 0usize;
        expect(
            &oracle,
            "blocksize",
            sb.blocksize.into(),
            label,
            &mut checked,
        );
        expect(&oracle, "dblocks", sb.dblocks, label, &mut checked);
        expect(&oracle, "rblocks", sb.rblocks, label, &mut checked);
        expect(&oracle, "rootino", sb.rootino, label, &mut checked);
        expect(&oracle, "agblocks", sb.agblocks.into(), label, &mut checked);
        expect(&oracle, "agcount", sb.agcount.into(), label, &mut checked);
        expect(&oracle, "logstart", sb.logstart, label, &mut checked);
        expect(
            &oracle,
            "logblocks",
            sb.logblocks.into(),
            label,
            &mut checked,
        );
        expect(&oracle, "sectsize", sb.sectsize.into(), label, &mut checked);
        expect(
            &oracle,
            "inodesize",
            sb.inodesize.into(),
            label,
            &mut checked,
        );
        expect(
            &oracle,
            "inopblock",
            sb.inopblock.into(),
            label,
            &mut checked,
        );
        expect(&oracle, "blocklog", sb.blocklog.into(), label, &mut checked);
        expect(&oracle, "sectlog", sb.sectlog.into(), label, &mut checked);
        expect(&oracle, "inodelog", sb.inodelog.into(), label, &mut checked);
        expect(&oracle, "inopblog", sb.inopblog.into(), label, &mut checked);
        expect(&oracle, "agblklog", sb.agblklog.into(), label, &mut checked);
        expect(&oracle, "icount", sb.icount, label, &mut checked);
        expect(&oracle, "ifree", sb.ifree, label, &mut checked);
        expect(&oracle, "fdblocks", sb.fdblocks, label, &mut checked);
        expect(
            &oracle,
            "inoalignmt",
            sb.inoalignmt.into(),
            label,
            &mut checked,
        );
        expect(
            &oracle,
            "dirblklog",
            sb.dirblklog.into(),
            label,
            &mut checked,
        );
        expect(&oracle, "logsunit", sb.logsunit.into(), label, &mut checked);
        expect(
            &oracle,
            "spino_align",
            sb.spino_align.into(),
            label,
            &mut checked,
        );
        expect(
            &oracle,
            "features_incompat",
            sb.features_incompat.into(),
            label,
            &mut checked,
        );
        expect(
            &oracle,
            "features_ro_compat",
            sb.features_ro_compat.into(),
            label,
            &mut checked,
        );
        expect(
            &oracle,
            "features_compat",
            sb.features_compat.into(),
            label,
            &mut checked,
        );
        // The feature inventory includes legacy words and geometry too.
        // Missing independent fields cannot silently reduce that coverage.
        for (field, ours) in [
            ("versionnum", u64::from(sb.versionnum)),
            ("features2", u64::from(sb.features2)),
            ("bad_features2", u64::from(sb.bad_features2)),
            ("features_log_incompat", u64::from(sb.features_log_incompat)),
            ("qflags", u64::from(sb.qflags)),
            ("unit", u64::from(sb.unit)),
            ("width", u64::from(sb.width)),
        ] {
            assert!(
                oracle.contains_key(field),
                "{label}: xfs_db omitted {field}"
            );
            expect(&oracle, field, ours, label, &mut checked);
        }

        assert!(
            checked >= 15,
            "{label}: only {checked} fields could be compared — the oracle dump \
             is not providing enough coverage to call this validated"
        );
        eprintln!("  {label}: {checked} fields agree with xfs_db");
        total_fields += checked;
    }
    eprintln!(
        "{} fixtures, {total_fields} field comparisons against xfs_db",
        fixtures.len()
    );
}

/// Every allocation group's AGF and AGI must parse and self-identify, on
/// images a real mkfs produced. This exercises the v5 identity checks
/// against genuine metadata rather than fixtures we built ourselves.
#[test]
fn ag_headers_parse_on_real_images() {
    let fixtures = fixtures();

    for (label, img, _) in &fixtures {
        let image = common::image::Image::open(img);
        let sb = Superblock::parse(&image.head()).expect("parse superblock");
        let sector = usize::from(sb.sectsize);

        for ag in 0..sb.agcount {
            let base = (u64::from(ag) * u64::from(sb.agblocks) * u64::from(sb.blocksize)) as usize;
            // Sector 0 is the superblock, sector 1 the AGF, sector 2 the AGI.
            let agf_sector = image.at((base + sector) as u64, sector);
            let agi_sector = image.at((base + 2 * sector) as u64, sector);
            let agf = fs_xfs::ag::Agf::parse(&agf_sector, &sb, ag)
                .unwrap_or_else(|e| panic!("{label} ag {ag}: AGF: {e}"));
            let agi = fs_xfs::ag::Agi::parse(&agi_sector, &sb, ag)
                .unwrap_or_else(|e| panic!("{label} ag {ag}: AGI: {e}"));

            assert_eq!(agf.seqno, ag, "{label}: AGF {ag} self-identifies wrongly");
            assert_eq!(agi.seqno, ag, "{label}: AGI {ag} self-identifies wrongly");
            assert!(
                agf.length <= sb.agblocks,
                "{label} ag {ag}: AGF length {} exceeds sb_agblocks {}",
                agf.length,
                sb.agblocks
            );
            assert!(
                agf.freeblks <= agf.length,
                "{label} ag {ag}: more free blocks than blocks"
            );
            assert!(
                !agi.has_unlinked_inodes(),
                "{label} ag {ag}: freshly made filesystem has unlinked inodes"
            );
        }
        eprintln!("  {label}: {} AGs verified", sb.agcount);
    }
}

/// Reading an AG header at the wrong AG index must be rejected. Run
/// against real metadata, this proves the identity check does real work
/// rather than passing because our own fixtures happened to agree.
#[test]
fn real_ag_headers_reject_wrong_index() {
    let fixtures = fixtures();
    let Some((label, img, _)) = fixtures.iter().find(|(_, p, _)| {
        Superblock::parse(&common::image::head(p))
            .ok()
            .map(|sb| sb.agcount > 1)
            .unwrap_or(false)
    }) else {
        panic!(
            "no fixture has more than one allocation group, so the identity check has \
             nothing to be wrong about. The geometry set includes a four-group image; \
             rebuild it with `chore fixtures`."
        );
    };

    let image = common::image::Image::open(img);
    let sb = Superblock::parse(&image.head()).unwrap();
    let sector = usize::from(sb.sectsize);
    // AG 0's AGF, deliberately parsed as though it came from AG 1.
    let res = fs_xfs::ag::Agf::parse(&image.at(sector as u64, sector), &sb, 1);
    assert!(
        matches!(res, Err(fs_xfs::Error::BlockIdentityMismatch { .. })),
        "{label}: AG 0's AGF was accepted as AG 1's — the identity check is not working"
    );
}

// ---------------------------------------------------------------------
// Inode cross-validation
//
// `xfs_db -c 'inode <n>' -c print` output uses its own conventions: hex
// with an `0x` prefix, octal with a leading zero for `core.mode`, and a
// trailing parenthesised label on enum fields (`1 (local)`). Timestamps
// are rendered as human-readable dates and so are not compared here.
// ---------------------------------------------------------------------

/// Parse an `xfs_db ... inode print` dump into a field map.
fn parse_inodedump(text: &str) -> HashMap<String, u64> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim().to_string();
        let mut v = v.trim();
        // Strip a trailing enum label: "1 (local)" -> "1".
        if let Some(paren) = v.find(" (") {
            v = &v[..paren];
        }
        let parsed = if let Some(hex) = v.strip_prefix("0x") {
            u64::from_str_radix(hex, 16).ok()
        } else if k == "core.mode" {
            // Rendered octal with a leading zero, e.g. "040755". A mode
            // of plain "0" trims to the empty string, which is zero.
            let digits = v.trim_start_matches('0');
            if digits.is_empty() {
                Some(0)
            } else {
                u64::from_str_radix(digits, 8).ok()
            }
        } else {
            v.parse::<u64>().ok()
        };
        if let Some(n) = parsed {
            map.insert(k, n);
        }
    }
    map
}

/// Byte offset of an inode within the image, derived from its number.
fn inode_offset(sb: &Superblock, ino: u64) -> usize {
    let (ag, ag_block, offset) = sb.split_ino(ino);
    let bytes = u64::from(ag) * u64::from(sb.agblocks) * u64::from(sb.blocksize)
        + u64::from(ag_block) * u64::from(sb.blocksize)
        + u64::from(offset) * u64::from(sb.inodesize);
    bytes as usize
}

/// The root inode of every real filesystem must parse, and every field
/// must match what xfs_db reports for the same inode.
#[test]
fn root_inode_agrees_with_xfs_db() {
    let mut examined = 0usize;
    let mut total_fields = 0usize;
    // Only the images whose dump was taken; the floor below is what says
    // some of them were.
    for img in common::fixtures_matching("xfs", ".img") {
        let dump_path = img.with_extension("inodedump");
        if !dump_path.exists() {
            continue;
        }
        let label = img.file_stem().unwrap().to_string_lossy().into_owned();

        let image = common::image::Image::open(&img);
        let sb = Superblock::parse(&image.head()).expect("parse superblock");
        let off = inode_offset(&sb, sb.rootino);
        let raw = image.at(off as u64, usize::from(sb.inodesize));
        let inode = fs_xfs::inode::Inode::parse(&raw, &sb, sb.rootino)
            .unwrap_or_else(|e| panic!("{label}: failed to parse the root inode: {e}"));

        let oracle = parse_inodedump(&std::fs::read_to_string(&dump_path).unwrap());
        let mut checked = 0usize;

        expect(&oracle, "core.magic", 0x494e, &label, &mut checked);
        expect(
            &oracle,
            "core.mode",
            inode.mode.into(),
            &label,
            &mut checked,
        );
        expect(
            &oracle,
            "core.version",
            inode.version.into(),
            &label,
            &mut checked,
        );
        expect(&oracle, "core.uid", inode.uid.into(), &label, &mut checked);
        expect(&oracle, "core.gid", inode.gid.into(), &label, &mut checked);
        expect(
            &oracle,
            "core.nlinkv2",
            inode.nlink.into(),
            &label,
            &mut checked,
        );
        expect(&oracle, "core.size", inode.size, &label, &mut checked);
        expect(&oracle, "core.nblocks", inode.nblocks, &label, &mut checked);
        expect(
            &oracle,
            "core.nextents",
            inode.nextents,
            &label,
            &mut checked,
        );
        expect(
            &oracle,
            "core.naextents",
            inode.anextents.into(),
            &label,
            &mut checked,
        );
        expect(
            &oracle,
            "core.forkoff",
            inode.forkoff.into(),
            &label,
            &mut checked,
        );
        expect(&oracle, "core.gen", inode.gen.into(), &label, &mut checked);

        // The root inode is always a directory, on every filesystem.
        assert!(
            inode.is_dir(),
            "{label}: root inode is not a directory (mode {:#o})",
            inode.mode
        );

        assert!(
            checked >= 8,
            "{label}: only {checked} inode fields compared — not enough to call this validated"
        );
        eprintln!("  {label}: root inode, {checked} fields agree with xfs_db");
        examined += 1;
        total_fields += checked;
    }

    assert!(
        examined > 0,
        "no .inodedump fixtures found — the inode parser is unvalidated"
    );
    eprintln!("{examined} root inodes, {total_fields} field comparisons against xfs_db");
}

/// An inode read at the wrong offset must be rejected. A v3 inode
/// records its own number, so this is detectable even though the block
/// is internally perfect and its checksum is valid.
#[test]
fn real_inode_rejects_wrong_number() {
    let img = common::fixture("xfs-default.img");
    let image = common::image::Image::open(&img);
    let sb = Superblock::parse(&image.head()).unwrap();
    let off = inode_offset(&sb, sb.rootino);
    let raw = image.at(off as u64, usize::from(sb.inodesize));
    let res = fs_xfs::inode::Inode::parse(&raw, &sb, sb.rootino + 1);
    assert!(
        matches!(res, Err(fs_xfs::Error::BlockIdentityMismatch { .. })),
        "the root inode was accepted under the wrong inode number"
    );
}

/// The repair planner proposes nothing for the kernel's complete directory
/// layouts (#394): their inode and directory fields are independently
/// dumped by xfs_db when the fixtures are built, rather than produced by
/// this driver.
#[test]
fn kernel_directory_buffers_need_no_repair() {
    use fs_core::FileDevice;
    use std::sync::Arc;
    for name in ["xfsdata-default.img", "xfsdata-1k.img", "xfsdata-ftype.img"] {
        let fs =
            fs_xfs::Filesystem::mount(Arc::new(FileDevice::open(common::fixture(name)).unwrap()))
                .unwrap();
        let access = fs_xfs::repair::Exclusive::asserted_by_caller();
        let plan = fs_xfs::repair::plan(&fs, &access);
        assert_eq!(
            plan.status,
            fs_xfs::repair::Status::Ready,
            "{name}: {:?}",
            plan.refusals
        );
        assert!(
            plan.changes.is_empty(),
            "{name}: clean kernel metadata would be rewritten: {:?}",
            plan.changes
                .iter()
                .map(|c| (c.offset, c.rule))
                .collect::<Vec<_>>()
        );
    }
}

/// The independently implemented debugger must recognise each written shape.
#[test]
fn written_attribute_forks_agree_with_xfs_db() {
    use fs_core::FileDevice;
    use fs_xfs::{attr_write::XattrMode, Filesystem};
    use std::sync::Arc;
    let volume =
        common::scratch::Volume::empty("oracle_vm_fixtures", "written-attributes.img", 300 << 20);
    let made = common::oracle("mkfs.xfs")
        .args(["-q", "-f"])
        .arg(volume.path())
        .output();
    assert!(made.ok(), "{}{}", made.stdout, made.stderr);
    let fs = Filesystem::mount_rw(Arc::new(FileDevice::open_rw(volume.path()).unwrap())).unwrap();
    let ino = fs.superblock().rootino;
    for (stage, shape) in [(0, "1 (local)"), (1, "0x3bee"), (2, "0x3ebe")] {
        match stage {
            0 => {
                fs.set_xattr(ino, b"user.oracle", b"inline", XattrMode::Create)
                    .unwrap();
            }
            1 => {
                fs.set_xattr(ino, b"user.oracle", &[7; 65536], XattrMode::Replace)
                    .unwrap();
            }
            2 => {
                for i in 0..80 {
                    fs.set_xattr(
                        ino,
                        format!("user.node{i:03}").as_bytes(),
                        &[i as u8; 200],
                        XattrMode::Create,
                    )
                    .unwrap();
                }
            }
            _ => unreachable!(),
        }
        fs.sync().unwrap();
        let db = common::oracle("xfs_db").args(["-r", "-c", &format!("inode {ino}")]);
        let db = if stage == 0 {
            db.args(["-c", "p core.aformat"])
        } else {
            db.args(["-c", "ablock 0", "-c", "p hdr.info.hdr.magic"])
        };
        let report = db.arg(volume.path()).output();
        assert!(
            report.ok() && report.stdout.contains(shape),
            "stage {stage}: {}{}",
            report.stdout,
            report.stderr
        );
        assert!(!report.stderr.contains("CRC"), "{}", report.stderr);
    }
}
