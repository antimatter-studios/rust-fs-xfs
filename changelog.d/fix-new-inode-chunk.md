### Fixed

- **Files are readable on Linux after a clean unmount.** Once a volume needed a new batch of 64 inodes, the driver wrote them in a form Linux refuses, and files in that batch could not be read on Linux. No crash was needed, and nothing reported an error. **Do not run `xfs_repair` on a volume written by an affected release: it deletes the names of those files. Copy the files off with this driver first.** It still reads them. Release 0.14.2 has this fault, and from their code so do 0.8.0 to 0.14.1. The fix does not mend a volume already written.
