use std::path::PathBuf;
use std::sync::OnceLock;
use xai_tool_runtime::{ToolError, ToolErrorKind};

#[cfg(bundle_rg)]
const RG_BYTES: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/bundle-rg/rg-",
    env!("GROK_TOOLS_RG_VER"),
    "-",
    env!("GROK_TOOLS_RG_TARGET"),
    ".bin.zst"
));

#[cfg(bundle_rg)]
fn resolve_bundled_rg() -> Result<Option<PathBuf>, crate::util::vendor::InstallError> {
    crate::util::vendor::resolve(
        &format!(
            "rg-{}-{}{}",
            env!("GROK_TOOLS_RG_VER"),
            env!("GROK_TOOLS_RG_TARGET"),
            std::env::consts::EXE_SUFFIX
        ),
        RG_BYTES,
        env!("GROK_TOOLS_RG_SHA256"),
    )
}

pub fn rg_path() -> Result<PathBuf, ToolError> {
    static RG_EXEC: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    RG_EXEC
        .get_or_init(|| {
            #[cfg(bundle_rg)]
            {
                resolve_bundled_rg()
                    .map(|found| found.unwrap_or_else(|| PathBuf::from("rg")))
                    .map_err(|e| e.to_string())
            }
            #[cfg(not(bundle_rg))]
            {
                Ok(rg_from_path_or_runfiles())
            }
        })
        .clone()
        .map_err(|msg| ToolError::new(ToolErrorKind::Execution, msg))
}

#[cfg(not(bundle_rg))]
fn rg_from_path_or_runfiles() -> PathBuf {
    if let Ok(p) = std::env::var("RG_BIN_PATH") {
        return PathBuf::from(p);
    }
    if let Ok(rf) = std::env::var("RUNFILES_DIR")
        && let Ok(entries) = std::fs::read_dir(PathBuf::from(rf))
    {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .contains("ripgrep_hermetic")
            {
                for sub in ["amd64/rg", "arm64/rg", "rg"] {
                    let candidate = entry.path().join(sub);
                    if candidate.exists() {
                        return candidate;
                    }
                }
            }
        }
    }
    PathBuf::from("rg")
}

/// Run in CI with `GROK_TOOLS_BUNDLE_RG_PATH` set, on Linux and on Windows.
#[cfg(all(test, bundle_rg))]
mod tests {
    #[test]
    fn the_packed_program_runs_and_finds_a_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("orders.py"), "first = 1\nLIMIT = 274\n").unwrap();
        let packed = super::rg_path().unwrap();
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
}
