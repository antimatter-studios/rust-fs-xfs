## Writing

| Create in a directory with a default ACL: the new inode inherits it, narrowed by the mode asked for | Supported; the ACLs are in the create's own record, so one with no block to go in refuses the create and leaves no name | Unreleased (#770) | | `create_default_acl_oracle.rs`, `acl_write.rs` |
