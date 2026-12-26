## Writing

| Create a file | Supported | 0.5.1 (#36); owned by uid 0, gid 0 and project 0 in a slot a removed file used, Unreleased (#766) | | `create_replay_oracle.rs`, `create_free_slot_oracle.rs`, `reused_inode_owner.rs` |
| User, group and project quota accounting, with hard limits | Experimental | 0.13.0 (#396, #397); non-power-of-two allocation groups fixed in 0.15.0 (#752); a create in a reused inode charged to root, Unreleased (#766) | #751 | `quota_accounting_oracle.rs`, `quota::tests::dquot_log_item_addresses_the_second_allocation_group` |
