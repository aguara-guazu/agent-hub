use std::path::{Path, PathBuf};

use super::resolve_program;

fn found(command: &str, files: &[&str], extensions: Option<&str>) -> Option<PathBuf> {
    let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
    resolve_program(
        command,
        Some("/first;\"/second dir\";;/third"),
        extensions,
        Some("/work"),
        |candidate: &Path| files.iter().any(|file| file == candidate),
    )
}

#[test]
fn programs_resolve_by_directory_and_then_by_extension() {
    let path = |text: &str| Some(PathBuf::from(text));
    assert_eq!(
        found("npx", &["/third/npx.CMD"], None),
        path("/third/npx.CMD")
    );
    assert_eq!(
        found("npx", &["/first/npx.CMD", "/second dir/npx.EXE"], None),
        path("/first/npx.CMD")
    );
    assert_eq!(
        found("npx", &["/first/npx.CMD", "/first/npx.EXE"], None),
        path("/first/npx.EXE")
    );
    assert_eq!(
        found("npx", &["/work/npx.BAT", "/first/npx.EXE"], None),
        path("/work/npx.BAT")
    );
    assert_eq!(
        found("run.sh", &["/first/run.sh"], None),
        path("/first/run.sh")
    );
    assert_eq!(
        found(
            "bin/tool",
            &["/work/bin/tool.EXE", "/first/bin/tool.EXE"],
            None
        ),
        path("/work/bin/tool.EXE")
    );
    assert_eq!(
        found("tool", &["/first/tool.PY"], Some(".PY")),
        path("/first/tool.PY")
    );
    assert_eq!(found("npx", &["/first/npx"], None), None);
}
