//! Page archive (feature: `archive`): save the current page as a single-file
//! MHTML (HTML + images + CSS) for offline inspection or bug reports.
//!
//! The file is written on the *server's* disk, below `--save-dir`, and only the
//! path and size are returned (an MHTML is routinely megabytes: never put it
//! into a model's context). File names are restricted to safe characters and
//! existing files are not overwritten unless asked, so the tool cannot be used
//! to write elsewhere or to clobber arbitrary files.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use chromiumoxide::cdp::browser_protocol::page::{CaptureSnapshotFormat, CaptureSnapshotParams};

use crate::browser::BrowserManager;
use crate::uimap::sanitize_name;

/// Largest archive written, unless the caller asks for a different limit.
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024 * 1024;

/// Decide where an archive goes. Pure: `exists` is injected for testing.
pub fn plan_path(
    dir: &Path,
    name: &str,
    overwrite: bool,
    exists: impl Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    let name = sanitize_name(name)?;
    let path = dir.join(format!("{name}.mhtml"));
    if !overwrite && exists(&path) {
        return Err(format!(
            "{} already exists; pick another `name` or pass `overwrite: true`",
            path.display()
        ));
    }
    Ok(path)
}

impl BrowserManager {
    /// Capture the current page as MHTML text.
    pub async fn capture_mhtml(&self) -> Result<String> {
        self.with_page(|page| async move {
            let r = page
                .execute(CaptureSnapshotParams {
                    format: Some(CaptureSnapshotFormat::Mhtml),
                })
                .await
                .context("Page.captureSnapshot failed")?;
            Ok(r.result.data)
        })
        .await
    }
}

/// Write `data` to `path` (creating `dir`), refusing oversized archives.
pub fn write_archive(dir: &Path, path: &Path, data: &str, max_bytes: usize) -> Result<usize> {
    if data.len() > max_bytes {
        return Err(anyhow!(
            "the page archive is {} bytes, over the limit of {} (raise `max_bytes` if you really want it)",
            data.len(),
            max_bytes
        ));
    }
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    std::fs::write(path, data).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(data.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_a_safe_path_inside_the_directory() {
        let d = Path::new("/srv/saves");
        assert_eq!(plan_path(d, "checkout-1", false, |_| false).unwrap(), Path::new("/srv/saves/checkout-1.mhtml"));
        for bad in ["../etc/passwd", "a/b", "a.b", "", "x y", "..", "a\\b"] {
            assert!(plan_path(d, bad, false, |_| false).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn does_not_overwrite_unless_asked() {
        let d = Path::new("/srv/saves");
        let e = plan_path(d, "page", false, |_| true).unwrap_err();
        assert!(e.contains("already exists") && e.contains("overwrite"));
        assert!(plan_path(d, "page", true, |_| true).is_ok());
    }

    #[test]
    fn writes_within_the_limit_and_refuses_beyond() {
        let dir = std::env::temp_dir().join(format!("chromium-mcp-archive-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = plan_path(&dir, "ok", false, |_| false).unwrap();
        assert_eq!(write_archive(&dir, &p, "hello", 10).unwrap(), 5);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "hello");
        let big = dir.join("big.mhtml");
        let e = write_archive(&dir, &big, "0123456789ab", 10).unwrap_err().to_string();
        assert!(e.contains("over the limit"));
        assert!(!big.exists(), "an oversized archive must not leave a partial file");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
