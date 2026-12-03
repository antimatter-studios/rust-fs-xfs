### Fixed

- `fs.xfs write` and `write --at` spool stdin to a host temporary file and write in bounded chunks, keeping memory use independent of the input length.
