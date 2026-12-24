## Writing

| Create in a directory that passes on a project, flags or extent-size hints: the new inode takes what the kernel's own create gives it, and is charged to that project | Supported; under RTINHERIT on a volume with a realtime section a new file stays on the data device, where the kernel's is realtime | Unreleased (#774) | #767, #777 | `create_inherits_project_kernel.rs` |
