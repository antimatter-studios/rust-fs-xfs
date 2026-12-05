## Writing

| Inode log items name the inode's cluster as `xfs_imap` finds it, counted from its allocation group, including on volumes whose groups are not a whole number of inode clusters long | Supported | Unreleased (#674) | #670 | `inode_log_cluster.rs`, `inode_log_cluster_kernel.rs`, `inode_buffer_oracle.rs` |
