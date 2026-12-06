### Fixed

- **`import --replace` refuses a file with more than one name.** It replaced the file by renaming the new one over PATH, so the file's other names kept the old contents and the names that shared one file silently held two. It now refuses with exit 3, before the image is opened for writing, and the image is unchanged (#672).
