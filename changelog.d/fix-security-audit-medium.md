### Fixed
- Whole-file reads, log replay and CLI output staging are bounded by the backing device and allocation size rather than untrusted on-disk fields.
