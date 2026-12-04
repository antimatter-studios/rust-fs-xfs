### Changed

- `fs.xfs write` and `write --at` avoid forcing their temporary stdin copies to disk, reducing disk writes while keeping the image's durability guarantees.
