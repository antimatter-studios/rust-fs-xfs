//! `fs.xfs mkdir` and `ln` on a volume an older release damaged say what is wrong,
//! and what not to do.

use crate::cli_support;
use crate::common::damaged;

use damaged::{mount, Image, CLUSTER};

#[test]
fn a_refused_create_names_the_damage() {
    let image = Image::new("cli");
    let root = mount(image.device()).superblock().rootino;
    image.damage(root / CLUSTER * CLUSTER + 9);
    for verb in ["mkdir", "ln"] {
        let mut command = cli_support::tool("fs.xfs");
        command.arg(&image.0).arg(verb);
        if verb == "ln" {
            command.args(["-s", "f0"]);
        }
        let out = command.arg("/new").output().expect("run");
        assert!(!out.status.success(), "{verb} succeeded");
        let why = String::from_utf8_lossy(&out.stderr);
        for part in [
            "this XFS volume is damaged",
            "di_next_unlinked",
            "xfs_repair",
        ] {
            assert!(why.contains(part), "{verb}: no {part:?} in: {why}");
        }
        for wrong in ["unsupported", "I/O failed"] {
            assert!(!why.contains(wrong), "{verb}: {why}");
        }
        eprintln!("{why}");
    }
}
