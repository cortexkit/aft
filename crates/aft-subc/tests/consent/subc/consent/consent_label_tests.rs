use super::*;

pub(super) fn assert_read_tree_scope_label(reason: &str) {
    assert_eq!(reason, "Covers reading everything in this folder and the folders in it. Places that are always closed, such as saved logins, stay closed.");
}

#[test]
fn folder_access_cards_never_call_the_fonso_an_agent() {
    for kind in [GrantKind::File, GrantKind::Subtree] {
        for operation in [AccessOperation::Read, AccessOperation::Write] {
            let reason = scope_reason(&AccessGrant {
                path: PathBuf::from("/work/site"),
                kind,
                operation,
            });
            assert!(!reason.to_lowercase().contains("agent"), "{reason}");
        }
    }
}
