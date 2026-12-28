## Reading

| Whole-file reads and log replay bounded by the backing device and a fixed allocation ceiling; CLI `read -o` and `xattr -o` use a non-followed new partial and refuse an output that aliases the image | Supported | Unreleased (#N) | | `security_bounds.rs`, `cli_security_outputs.rs`, `log_recover::tests` |
