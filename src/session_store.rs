//! File-bound writers for [`crate::app::session::TranscriptSession`].
//!
//! These helpers are the **production write path** for the
//! session export: they take the pure render helpers
//! ([`crate::app::session_export::session_to_json`] and
//! [`crate::app::session_export::session_to_plain_text`]) and
//! write them to a file on disk, creating parent directories
//! as needed.
//!
//! [`export_session`] is the one entry point a frontend calls: it
//! names both files from [`crate::app::session_export::default_session_filename`],
//! writes the JSON and the text rendering, and returns the two paths.
//! [`session_export_dir`] composes the per-user directory under an
//! OS data dir, so the CLI smoke command
//! (`cargo run -- session-export-demo`) never writes into the repo
//! working directory.
//!
//! A session export contains private speech, so the leaf directory is
//! `0700` and the files are `0600` on Unix, independent of the process
//! umask. Missing parents keep their ordinary mode. This follows the
//! owner-only posture tracked in issue #77.
//!
//! File I/O is tested against a temp directory, like
//! [`crate::app::settings_store`]; the render helpers themselves are
//! covered in [`crate::app::session_export`].

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result as AnyhowResult};

use crate::app::session::TranscriptSession;
use crate::app::session_export::{
    default_session_filename, session_to_json, session_to_plain_text,
};

/// Name of the app's directory inside the OS per-user data directory.
const APP_DATA_DIR_NAME: &str = "tardis";

/// Name of the session-export directory inside the app data directory.
const SESSIONS_DIR_NAME: &str = "sessions";

/// Compose the per-user directory that holds session exports.
///
/// `base_data_dir` is the OS data directory
/// (`$XDG_DATA_HOME`, `~/Library/Application Support`, `%APPDATA%`);
/// the CLI resolves it, the same way the Tauri shell lets
/// `tauri::Manager::path()` resolve its config directory. Pure path
/// composition: no I/O.
pub fn session_export_dir(base_data_dir: &Path) -> PathBuf {
    base_data_dir
        .join(APP_DATA_DIR_NAME)
        .join(SESSIONS_DIR_NAME)
}

/// The two files [`export_session`] wrote.
#[derive(Debug)]
pub struct SessionExportPaths {
    pub json: PathBuf,
    pub text: PathBuf,
}

/// Write `session` under `dir` in both formats and return the paths.
///
/// A repeat export replaces the files for the same ID. Both files are
/// staged before publication and each replacement is atomic. The pair
/// is not a transaction: a failure during the second rename can leave
/// the first format updated.
pub fn export_session(session: &TranscriptSession, dir: &Path) -> AnyhowResult<SessionExportPaths> {
    let paths = SessionExportPaths {
        json: dir.join(default_session_filename(&session.session_id, "json")),
        text: dir.join(default_session_filename(&session.session_id, "txt")),
    };
    let json = session_to_json(session).context("rendering JSON export")?;
    let text = session_to_plain_text(session);
    create_private_dir(dir).with_context(|| format!("preparing {}", dir.display()))?;
    for path in [&paths.json, &paths.text] {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => anyhow::bail!(
                "export destination {} is not a regular file",
                path.display()
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("checking {}", path.display())),
        }
    }
    let json = StagedExport::write(dir, json.as_bytes()).context("staging JSON export")?;
    let text = StagedExport::write(dir, text.as_bytes()).context("staging text export")?;
    json.publish(&paths.json)?;
    text.publish(&paths.text)?;
    Ok(paths)
}

struct StagedExport(Option<PathBuf>);

impl StagedExport {
    fn write(dir: &Path, bytes: &[u8]) -> std::io::Result<Self> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = dir.join(format!(
                ".export-{}-{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let mut file = match crate::private_fs::create_new_private_file(&path) {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            };
            let staged = Self(Some(path));
            let result = crate::private_fs::restrict_handle(&file)
                .and_then(|()| file.write_all(bytes))
                .and_then(|()| file.sync_all());
            drop(file);
            result?;
            return Ok(staged);
        }
    }

    fn publish(mut self, destination: &Path) -> AnyhowResult<()> {
        fs::rename(self.0.as_ref().expect("staged export"), destination)
            .with_context(|| format!("publishing {}", destination.display()))?;
        self.0 = None;
        Ok(())
    }
}

impl Drop for StagedExport {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// Create the leaf directory owner-only on Unix; ordinary mode elsewhere.
///
/// Missing parents keep their default mode, because the per-user data
/// directory above them is not this function's artefact. An existing
/// directory is tightened to the owner, not treated as an error.
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        const PRIVATE_DIR_MODE: u32 = 0o700;
        match fs::DirBuilder::new().mode(PRIVATE_DIR_MODE).create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // An existing link or file is refused: chmod would follow a
                // link and the export would land somewhere the caller did
                // not choose.
                let metadata = fs::symlink_metadata(path)?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("{} is not a plain directory", path.display()),
                    ));
                }
            }
            Err(e) => return Err(e),
        }
        restrict_mode(path, PRIVATE_DIR_MODE)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)?;
        if !fs::symlink_metadata(path)?.is_dir() {
            return Err(std::io::Error::other(
                "export path is not a plain directory",
            ));
        }
        Ok(())
    }
}

/// Tighten `path` to `mode` on Unix; a no-op elsewhere.
#[cfg(unix)]
fn restrict_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

// ===== Unit tests ========================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::session::{TranscriptSessionEntry, create_session};

    fn fresh_temp_dir(test_name: &str) -> PathBuf {
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("tardis-session-store-{test_name}-{pid}-{nanos}"));
        fs::create_dir_all(&dir).expect("tempdir create");
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    fn sample_session() -> TranscriptSession {
        let mut session = create_session(
            "demo".to_string(),
            "mock-local".to_string(),
            "en".to_string(),
            "es".to_string(),
            "unix:1700000000".to_string(),
        );
        session.ended_at = Some("unix:1700000060".to_string());
        session.entries.push(TranscriptSessionEntry {
            chunk_index: 1,
            transcript_text: Some("hello".to_string()),
            translated_text: Some("hola".to_string()),
            source_language: Some("en".to_string()),
            target_language: Some("es".to_string()),
            provider: Some("mock-local".to_string()),
            is_final: true,
        });
        session
    }

    #[test]
    fn session_export_dir_lives_under_the_app_data_dir() {
        let base = PathBuf::from("/tmp/fake-data");
        assert_eq!(
            session_export_dir(&base),
            PathBuf::from("/tmp/fake-data/tardis/sessions")
        );
    }

    #[test]
    fn export_session_writes_both_formats_and_returns_their_paths() {
        let dir = fresh_temp_dir("both_formats");
        let session = sample_session();

        let paths = export_session(&session, &dir).expect("export must succeed");

        assert_eq!(paths.json, dir.join("session_demo.json"));
        assert_eq!(paths.text, dir.join("session_demo.txt"));
        assert!(paths.json.is_file(), "JSON export must exist");
        assert!(paths.text.is_file(), "text export must exist");
        cleanup(&dir);
    }

    #[test]
    fn exported_json_parses_back_into_the_same_session() {
        // Acceptance: the JSON a caller exports is valid on
        // `serde_json::from_str`, not just valid on the way out.
        let dir = fresh_temp_dir("json_round_trip");
        let session = sample_session();

        let paths = export_session(&session, &dir).expect("export must succeed");
        let body = fs::read_to_string(&paths.json).expect("read JSON export");
        let parsed: TranscriptSession =
            serde_json::from_str(&body).expect("exported JSON must deserialize");

        assert_eq!(parsed, session);
        cleanup(&dir);
    }

    #[test]
    fn exported_text_is_readable_and_carries_the_entries() {
        let dir = fresh_temp_dir("text_readable");
        let paths = export_session(&sample_session(), &dir).expect("export must succeed");

        let body = fs::read_to_string(&paths.text).expect("read text export");
        assert!(body.contains("session_id:           demo"), "got:\n{body}");
        assert!(body.contains("transcript:       hello"), "got:\n{body}");
        assert!(
            body.contains("translation (en -> es): hola"),
            "got:\n{body}"
        );
        cleanup(&dir);
    }

    #[test]
    fn export_session_creates_the_missing_sessions_directory() {
        let dir = fresh_temp_dir("creates_dir");
        let sessions = session_export_dir(&dir);

        let paths = export_session(&sample_session(), &sessions).expect("export must succeed");

        assert_eq!(paths.json, sessions.join("session_demo.json"));
        assert!(sessions.is_dir());
        cleanup(&dir);
    }

    #[test]
    fn a_second_export_replaces_the_first_instead_of_piling_up_files() {
        let dir = fresh_temp_dir("replace");
        let mut first = sample_session();
        first.entries[0].transcript_text = Some("first".to_string());
        let mut second = sample_session();
        second.entries[0].transcript_text = Some("second".to_string());

        export_session(&first, &dir).expect("first export");
        let paths = export_session(&second, &dir).expect("second export");

        let body = fs::read_to_string(&paths.text).expect("read text export");
        assert!(body.contains("second"), "newest export wins:\n{body}");
        assert!(!body.contains("first"), "old content must be gone:\n{body}");
        let count = fs::read_dir(&dir)
            .expect("list exports")
            .filter_map(Result::ok)
            .count();
        assert_eq!(count, 2, "one JSON + one text file, got {count}");
        cleanup(&dir);
    }

    #[test]
    fn distinct_ids_keep_separate_exports() {
        let dir = fresh_temp_dir("distinct_ids");
        let mut session = sample_session();
        session.session_id = "a/b".into();
        let first = export_session(&session, &dir).unwrap();
        session.session_id = "a_b".into();
        let second = export_session(&session, &dir).unwrap();
        assert_ne!(first.json, second.json);
        assert_ne!(first.text, second.text);
        let parsed: TranscriptSession =
            serde_json::from_slice(&fs::read(first.json).unwrap()).unwrap();
        assert_eq!(parsed.session_id, "a/b");
        cleanup(&dir);
    }

    #[test]
    fn unavailable_text_destination_leaves_previous_json_untouched() {
        let dir = fresh_temp_dir("failed_text");
        let mut session = sample_session();
        let paths = export_session(&session, &dir).unwrap();
        let previous = fs::read(&paths.json).unwrap();
        fs::remove_file(&paths.text).unwrap();
        fs::create_dir(&paths.text).unwrap();
        session.entries.clear();

        assert!(export_session(&session, &dir).is_err());
        assert_eq!(fs::read(&paths.json).unwrap(), previous);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        cleanup(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_destination_is_refused_without_touching_target() {
        let dir = fresh_temp_dir("symlink_destination");
        let target = dir.join("unrelated");
        fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, dir.join("session_demo.txt")).unwrap();

        assert!(export_session(&sample_session(), &dir).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
        assert!(!dir.join("session_demo.json").exists());
        cleanup(&dir);
    }

    #[test]
    fn hardlink_destination_is_replaced_without_touching_target() {
        let dir = fresh_temp_dir("hardlink_destination");
        let target = dir.join("unrelated");
        fs::write(&target, "keep").unwrap();
        fs::hard_link(&target, dir.join("session_demo.json")).unwrap();

        let paths = export_session(&sample_session(), &dir).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
        assert_ne!(fs::read_to_string(paths.json).unwrap(), "keep");
        cleanup(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn exports_are_owner_only_regardless_of_the_umask() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = fresh_temp_dir("owner_only");
        let sessions = session_export_dir(&dir);
        let paths = export_session(&sample_session(), &sessions).expect("export must succeed");

        let dir_mode = fs::metadata(&sessions)
            .expect("sessions dir")
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700, "sessions dir must be 0700");
        for path in [&paths.json, &paths.text] {
            let mode = fs::metadata(path)
                .expect("export file")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{} must be 0600", path.display());
        }
        cleanup(&dir);
    }

    #[test]
    fn a_traversal_session_id_stays_inside_the_export_directory() {
        let dir = fresh_temp_dir("traversal");
        let sessions = session_export_dir(&dir);
        let mut session = sample_session();
        session.session_id = "../escape".to_string();

        let paths = export_session(&session, &sessions).expect("export must succeed");

        assert_eq!(paths.json.parent(), Some(sessions.as_path()));
        assert_eq!(paths.text.parent(), Some(sessions.as_path()));
        assert!(
            !dir.join("escape.json").exists(),
            "export must not escape its directory"
        );
        cleanup(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn export_refuses_a_plain_file_where_the_sessions_dir_should_be() {
        let dir = fresh_temp_dir("not_a_dir");
        let sessions = session_export_dir(&dir);
        fs::create_dir_all(sessions.parent().expect("sessions parent")).expect("create app dir");
        fs::write(&sessions, "not a directory").expect("seed file");

        let err = export_session(&sample_session(), &sessions).expect_err("must refuse");
        let message = format!("{err:#}");
        assert!(
            message.contains("not a plain directory"),
            "error must name the problem, got: {message}"
        );
        cleanup(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn export_refuses_a_symlinked_sessions_dir_and_leaves_the_target_alone() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = fresh_temp_dir("symlink");
        let target = dir.join("target");
        fs::create_dir_all(&target).expect("create target");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).expect("set target mode");
        let sessions = session_export_dir(&dir);
        fs::create_dir_all(sessions.parent().expect("sessions parent")).expect("create app dir");
        symlink(&target, &sessions).expect("create symlink");

        let err = export_session(&sample_session(), &sessions).expect_err("must refuse");
        let message = format!("{err:#}");
        assert!(
            message.contains("not a plain directory"),
            "error must name the problem, got: {message}"
        );
        let mode = fs::metadata(&target)
            .expect("target metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755, "target mode must not change");
        assert!(
            fs::read_dir(&target).expect("list target").next().is_none(),
            "no export may land in the symlink target"
        );
        cleanup(&dir);
    }
}
