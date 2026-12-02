//! Documentation must not point at files that do not exist. Runs tools/check_links.py, which
//! checks Markdown links, anchors, mentions of documents and mentions of repository paths.
use std::process::Command;

#[test]
fn documentation_links_resolve() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tools/check_links.py");
    let out = match Command::new("python3").arg(script).arg(env!("CARGO_MANIFEST_DIR")).output() {
        Ok(o) => o,
        Err(e) => {
            assert!(std::env::var("QE_SKIP_PYTHON").is_ok(), "python3 is required for the link check ({e}); set QE_SKIP_PYTHON=1 to skip it explicitly");
            return;
        }
    };
    assert!(out.status.success(), "broken documentation references:\n{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn the_checker_detects_a_broken_link() {
    let dir = std::env::temp_dir().join(format!("qe-links-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::write(dir.join("README.md"), "See [guide](docs/GUIDE.md), `docs/MISSING.md` and `src/nope.rs`.\n").unwrap();
    std::fs::write(dir.join("docs/GUIDE.md"), "# Guide\n[back](../README.md#nothing-here)\n").unwrap();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tools/check_links.py");
    let Ok(out) = Command::new("python3").arg(script).arg(&dir).output() else {
        assert!(std::env::var("QE_SKIP_PYTHON").is_ok(), "python3 is required");
        return;
    };
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("docs/MISSING.md") && text.contains("src/nope.rs") && text.contains("anchor #nothing-here"), "{text}");
    assert!(!text.contains("GUIDE.md: link target"), "an existing link must not be reported: {text}");
}
