### Fixed

- Removing or replacing a file no longer lists a new free-inode tree block as free when the same change grows that tree.
- A damaged volume's free space, file maps and names no longer let a change write over, hand out or free the volume's own structures, or write over a file the reverse map shows as the owner.
- A directory is not removed or moved through an entry that is not its own, and a name for the root, a quota file or a realtime file is refused.
- A change whose log record cannot be written is refused before any file data is written.
- `fs.xfs write` of a new file that does not fit, and `fs.xfs mkdir --parents` that stops partway, leave the image byte for byte as it was.
