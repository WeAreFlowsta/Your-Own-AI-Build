//! The search program packed into the helper unpacks, runs and finds a line.
//!
//! Needs a build that packs it: `GROK_TOOLS_BUNDLE_RG_PATH` set, as CI does on Linux and on Windows.
//! Of its own, not a unit test: this crate's unit tests do not compile on Windows.
#![cfg(bundle_rg)]

#[test]
fn the_packed_program_runs_and_finds_a_line() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("orders.py"), "first = 1\nLIMIT = 274\n").unwrap();
    let packed = xai_grok_tools::util::rg_path().unwrap();
    assert!(packed.is_absolute(), "not the packed one: {packed:?}");
    #[allow(clippy::disallowed_methods)]
    let out = std::process::Command::new(packed)
        .args(["--line-number", "LIMIT"])
        .arg(dir.path())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("2:LIMIT = 274"), "{said} {out:?}");
}
