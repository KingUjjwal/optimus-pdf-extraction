//! Shared filesystem primitives for atomic cache writes.
//!
//! Both the compiler (`optimus-agent`) and the router's compatibility
//! `LayoutDb::store` publish artifacts by staging bytes in a temporary file,
//! flushing them with `sync_all`, and renaming the file into place. This module
//! owns the two subtleties that are easy to get wrong: the staging file's Unix
//! mode, and the `.tmp*` litter a crash leaves behind.

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Age after which an orphaned `.tmp*` staging file cannot belong to a live
/// writer. Used by [`sweep_stale_temp_files`] on the write path.
pub const STALE_TEMP_MAX_AGE: Duration = Duration::from_secs(6 * 60 * 60);

/// Creates a staging file in `dir` for an atomic write.
///
/// On Unix the file is created with mode `0o666`, so the process umask decides
/// the final permissions (typically `0o644`) — the same result as
/// [`std::fs::File::create`]. `tempfile`'s default `0o600` would leave a cache
/// shared between OS users silently unreadable. Non-Unix platforms keep the
/// platform default.
///
/// The returned file is not yet at its final path: the caller writes and
/// `sync_all`s it, then renames it into place, so the only non-atomic interval
/// is the staging itself.
#[tracing::instrument(skip_all)]
pub fn staging_tempfile(dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o666))
            .tempfile_in(dir)
    }
    #[cfg(not(unix))]
    {
        tempfile::NamedTempFile::new_in(dir)
    }
}

/// Deletes orphaned `.tmp*` staging files in `dir` older than `max_age`.
///
/// Best-effort housekeeping for the write path: every error is ignored, only
/// regular files are considered (never directories or symlinks named like a
/// staging file), and files younger than `max_age` are kept because a live
/// writer may still own them. A future mtime (clock skew) counts as fresh.
///
/// Windows caveat: `std::fs` opens files with `FILE_SHARE_DELETE`, so unlinking
/// a file another process still has open can succeed — the directory entry
/// disappears while the handle stays alive. The age gate, not an unlink
/// failure, is therefore the real protection for live writers; keep `max_age`
/// far above any plausible write duration.
#[tracing::instrument(skip_all)]
pub fn sweep_stale_temp_files(dir: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.filter_map(|entry| entry.ok()) {
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(".tmp"))
        {
            continue;
        }
        // `DirEntry::file_type` does not follow symlinks, so this also skips a
        // symlink whose name merely looks like a staging file.
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
            continue;
        };
        // A future timestamp (clock skew) counts as brand new.
        if now.duration_since(modified).unwrap_or_default() < max_age {
            continue;
        }
        let path = entry.path();
        if fs::remove_file(&path).is_ok() {
            tracing::debug!(path = %path.display(), "removed stale temp file");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn staging_tempfile_mode_matches_file_create() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let control = dir.path().join("control");
        std::fs::File::create(&control).unwrap();
        let expected = std::fs::metadata(&control).unwrap().permissions().mode() & 0o777;

        let staged = staging_tempfile(dir.path()).unwrap();
        let actual = std::fs::metadata(staged.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;

        assert_eq!(
            actual, expected,
            "staged file must match File::create under the same umask"
        );
    }

    #[test]
    fn sweep_stale_temp_files_removes_only_old_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let tmp_old = dir.path().join(".tmpold");
        let keep = dir.path().join("keep.wasm");
        let not_a_temp = dir.path().join("notatemp");
        let tmp_dir = dir.path().join(".tmpdir");
        fs::write(&tmp_old, b"stale").unwrap();
        fs::write(&keep, b"\0asm\x01\0\0\0").unwrap();
        fs::write(&not_a_temp, b"x").unwrap();
        fs::create_dir(&tmp_dir).unwrap();

        // A zero max age means "every existing staging file is orphaned".
        sweep_stale_temp_files(dir.path(), Duration::ZERO);

        assert!(!tmp_old.exists(), "stale staging file must be removed");
        assert!(keep.exists(), "published modules must survive the sweep");
        assert!(
            not_a_temp.exists(),
            "files not named .tmp* must survive the sweep"
        );
        assert!(tmp_dir.exists(), "directories must never be swept");

        // A fresh staging file may belong to a live writer and must survive a
        // sweep with a positive age threshold.
        let tmp_fresh = dir.path().join(".tmpfresh");
        fs::write(&tmp_fresh, b"live").unwrap();
        sweep_stale_temp_files(dir.path(), Duration::from_secs(60));
        assert!(
            tmp_fresh.exists(),
            "a live writer's staging file must not be swept"
        );
    }
}
