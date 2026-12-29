//! The workspace identity Orca exports to its terminals (`orca-workspace.ts`).

fn is_uuid_shaped(text: &str) -> bool {
    text.len() == 36
        && text
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

/// The value of `ORCA_WORKTREE_ID` when it names a workspace. Terminals of one workspace share it.
pub fn orca_workspace_id(value: Option<&str>) -> Option<&str> {
    let value = value?;
    if value.encode_utf16().count() > 4000 {
        return None;
    }
    let folder = value
        .get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("folder:"))
        .is_some_and(|_| value.get(7..).is_some_and(is_uuid_shaped));
    let worktree = value.split_once("::").is_some_and(|(repository, path)| {
        is_uuid_shaped(repository) && !path.is_empty() && !path.contains(['\r', '\n'])
    });
    (folder || worktree).then_some(value)
}
