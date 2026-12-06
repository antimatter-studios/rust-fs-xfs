### Fixed

- **`fsck.xfs -y` repairs images on Windows.** The repair's exclusive claim locked the whole file, and Windows file locks are enforced for every handle, including the repair's own device handle, so every repair read failed with "another process has locked a portion of the file". On Windows the claim now locks only the last representable byte, outside any image data, as rust-fs-core's transfer lock does. A repair still refuses an image another program has locked.
- **On Windows, a path argument that is not valid Unicode is refused.** `fs.xfs` read such an argument (an unpaired UTF-16 surrogate) as the empty path, so the verb went ahead on that instead of refusing. It is now a usage error (exit 2) that names the argument.
