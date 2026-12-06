//! Every child process goes through `process::hidden_command` (CREATE_NO_WINDOW).
//! Fails if `Command::new` appears in any source file other than process.rs.

use std::path::Path;

fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            walk(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn command_new_only_in_process_rs() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    walk(&src, &mut files);
    assert!(files.len() > 3, "walked too few files: {files:?}");
    let offenders: Vec<_> = files
        .iter()
        .filter(|p| p.file_name().unwrap() != "process.rs")
        .filter(|p| std::fs::read_to_string(p).unwrap().contains("Command::new"))
        .collect();
    assert!(offenders.is_empty(), "Command::new outside process.rs: {offenders:?}");
}

#[test]
fn the_grep_actually_sees_process_rs() {
    // Positive twin: the helper itself does contain it, so the scan is real.
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("process.rs");
    assert!(std::fs::read_to_string(p).unwrap().contains("Command::new"));
}
