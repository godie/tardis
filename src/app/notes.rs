//! Incremental Markdown notes, one line per utterance.
//!
//! Each line is `[HH:MM:SS] [You|Remote]: text`. The writer appends that
//! line and syncs it before returning, so the bytes are on disk while the
//! handle is still open. A crash loses at most the utterance in flight.
//!
//! The timestamp is an elapsed duration from the caller. This module does
//! not read the clock and does not apply a timezone. Hours are zero-padded
//! to two digits and are not wrapped at 24.
//!
//! [`format_note_line`] is pure. The speaker is [`TranscriptSpeaker`]:
//! microphone audio is `You`, system audio is `Remote`.
//!
//! [`NotesWriter::create_session`] starts a new file named
//! `notes-YYYYMMDD-HHMMSS.md` (UTC) in the directory the caller passes.
//! A name that already exists gets `-2`, `-3`, and so on. It never
//! truncates or appends to an existing session file. [`NotesWriter::open`]
//! still continues one chosen path and drops a torn trailing line, which
//! is how a crash in that same file is repaired.
//!
//! A directory that already exists is left alone, so opening a file in
//! `/tmp` does not try to restyle `/tmp`. The notes file itself is
//! owner-only.
//!
//! This is not [`crate::app::session_export`]. That module renders a
//! finished session in one shot. A live notes file is one line at a time.

use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::app::events::TranscriptSpeaker;
use crate::private_fs::{create_private_dir, open_private_append, open_private_create_new};

/// Render one notes line, including the trailing newline.
///
/// Sub-second time is truncated. A run of CR and LF inside `text` becomes
/// one space, and surrounding whitespace is removed, so the result is
/// always a single physical line. Blank text renders a line with an empty
/// body; [`NotesWriter::append_utterance`] skips that case.
pub fn format_note_line(elapsed: Duration, speaker: TranscriptSpeaker, text: &str) -> String {
    let total = elapsed.as_secs();
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    let body = note_body(text);
    format!(
        "[{hours:02}:{minutes:02}:{seconds:02}] [{}]: {body}\n",
        speaker.as_label()
    )
}

/// Append-only notes file.
///
/// `open` creates the file, and any missing parent directory, owner-only
/// on Unix. A parent that already exists keeps its mode. One writer owns
/// the path. Each [`Self::append_utterance`] writes one line, then flushes
/// and `sync_data`s it before returning.
#[derive(Debug)]
pub struct NotesWriter {
    file: File,
    path: PathBuf,
}

impl NotesWriter {
    /// Create `path`, or open it for append, and drop a torn trailing line.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            && !parent.is_dir()
        {
            // Only a directory this writer creates is tightened. Chmod on a
            // directory the caller already has (for example `/tmp`) is
            // either refused or restyles a folder this file does not own.
            create_private_dir(parent).map_err(|err| annotate("create directory", parent, err))?;
        }
        let mut file = open_private_append(path).map_err(|err| annotate("open", path, err))?;
        drop_torn_tail(&mut file).map_err(|err| annotate("repair", path, err))?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    /// Create a new session file under `dir`. Never opens an existing one.
    ///
    /// The name is `notes-YYYYMMDD-HHMMSS.md` from `started`, in UTC.
    /// When that name is taken, the next free `notes-YYYYMMDD-HHMMSS-N.md`
    /// (`N` from 2) is created. After 99 collisions the call fails.
    pub fn create_session(dir: impl AsRef<Path>, started: SystemTime) -> io::Result<Self> {
        let dir = dir.as_ref();
        if !dir.is_dir() {
            create_private_dir(dir).map_err(|err| annotate("create directory", dir, err))?;
        }
        let stamp = format_session_stamp(started);
        for name in session_file_names(&stamp) {
            let path = dir.join(name);
            match open_private_create_new(&path) {
                Ok(file) => {
                    return Ok(Self { file, path });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(annotate("create", &path, err)),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "notes: no free session file for {stamp} in {}",
                dir.display()
            ),
        ))
    }

    /// Path of the open file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one utterance and sync it to disk before returning.
    ///
    /// Whitespace-only `text` writes nothing and returns `Ok`. A failed
    /// write is rolled back to the previous length. A sync error means the
    /// line may already be in the file: retrying that same utterance can
    /// record it twice.
    pub fn append_utterance(
        &mut self,
        elapsed: Duration,
        speaker: TranscriptSpeaker,
        text: &str,
    ) -> io::Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let line = format_note_line(elapsed, speaker, text);
        push_line(&mut self.file, &line).map_err(|err| annotate("append to", &self.path, err))
    }
}

/// Collapse line breaks and trim. The stored utterance is one line of words.
fn note_body(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut break_pending = false;
    for c in text.chars() {
        if c == '\r' || c == '\n' {
            break_pending = true;
            continue;
        }
        if break_pending && !out.is_empty() {
            out.push(' ');
        }
        break_pending = false;
        out.push(c);
    }
    out.trim().to_string()
}

/// Write one full line, or leave the file at the length it had before.
fn push_line(file: &mut File, line: &str) -> io::Result<()> {
    let start = file.metadata()?.len();
    if let Err(err) = file.write_all(line.as_bytes()) {
        let _ = file.set_len(start);
        return Err(err);
    }
    // `File::flush` does not push the page cache. `sync_data` does, so the
    // line is durable before this returns. The handle stays open.
    file.flush()?;
    file.sync_data()?;
    Ok(())
}

/// Drop a trailing fragment that does not end in `\n`.
///
/// Every appended line ends in `\n`, so a missing trailing newline means
/// the last write was torn. Walks backwards in blocks; notes files get long
/// and this runs on every open.
fn drop_torn_tail(file: &mut File) -> io::Result<()> {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let original = file.metadata()?.len();
    if original == 0 {
        return Ok(());
    }
    let mut end = original;
    let mut block = [0u8; 512];
    let mut keep = 0u64;
    let mut found = false;
    while end > 0 {
        let size = end.min(block.len() as u64);
        let start = end - size;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut block[..size as usize])?;
        if let Some(pos) = block[..size as usize].iter().rposition(|b| *b == b'\n') {
            keep = start + pos as u64 + 1;
            found = true;
            break;
        }
        end = start;
    }
    let new_len = if found { keep } else { 0 };
    if new_len != original {
        file.set_len(new_len)?;
        // The next utterance may never arrive. Sync the shorter file so
        // the torn fragment stays gone across a crash.
        file.sync_data()?;
    }
    Ok(())
}

/// `notes-YYYYMMDD-HHMMSS.md`, then `notes-YYYYMMDD-HHMMSS-2.md` upward.
fn session_file_names(stamp: &str) -> impl Iterator<Item = String> {
    let first = format!("notes-{stamp}.md");
    let rest = (2..100_u32).map(move |n| format!("notes-{stamp}-{n}.md"));
    std::iter::once(first).chain(rest)
}

/// UTC `YYYYMMDD-HHMMSS`. A clock before the Unix epoch formats as the epoch.
fn format_session_stamp(started: SystemTime) -> String {
    let secs = started
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hours = tod / 3_600;
    let minutes = (tod % 3_600) / 60;
    let seconds = tod % 60;
    format!("{year:04}{month:02}{day:02}-{hours:02}{minutes:02}{seconds:02}")
}

/// Days since 1970-01-01 to a civil year, month, day. Howard Hinnant's algorithm.
fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    (year as i32, month as u32, day as u32)
}

fn annotate(action: &str, path: &Path, err: io::Error) -> io::Error {
    let path = path.display();
    io::Error::new(err.kind(), format!("notes: {action} {path}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    struct Tmp {
        path: PathBuf,
    }

    impl Tmp {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "tardis-notes-{name}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("tempdir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn read_notes(path: &Path) -> String {
        fs::read_to_string(path).expect("read notes file")
    }

    #[test]
    fn format_note_line_uses_elapsed_time_and_speaker() {
        let cases = [
            (
                0,
                TranscriptSpeaker::You,
                "hello",
                "[00:00:00] [You]: hello\n",
            ),
            (
                3,
                TranscriptSpeaker::Remote,
                "hi",
                "[00:00:03] [Remote]: hi\n",
            ),
            (59, TranscriptSpeaker::You, "a", "[00:00:59] [You]: a\n"),
            (60, TranscriptSpeaker::You, "a", "[00:01:00] [You]: a\n"),
            (
                3_599,
                TranscriptSpeaker::Remote,
                "a",
                "[00:59:59] [Remote]: a\n",
            ),
            (3_600, TranscriptSpeaker::You, "a", "[01:00:00] [You]: a\n"),
            (
                25 * 3_600,
                TranscriptSpeaker::Remote,
                "a",
                "[25:00:00] [Remote]: a\n",
            ),
            (
                100 * 3_600 + 2,
                TranscriptSpeaker::You,
                "a",
                "[100:00:02] [You]: a\n",
            ),
        ];
        for (secs, speaker, text, expected) in cases {
            assert_eq!(
                format_note_line(Duration::from_secs(secs), speaker, text),
                expected,
                "elapsed {secs}s as {speaker:?}"
            );
        }
    }

    #[test]
    fn format_note_line_truncates_subseconds() {
        assert_eq!(
            format_note_line(Duration::from_millis(999), TranscriptSpeaker::You, "a"),
            "[00:00:00] [You]: a\n"
        );
        assert_eq!(
            format_note_line(Duration::from_millis(1_999), TranscriptSpeaker::Remote, "a"),
            "[00:00:01] [Remote]: a\n"
        );
    }

    #[test]
    fn format_note_line_folds_breaks_and_trims() {
        assert_eq!(
            format_note_line(Duration::from_secs(1), TranscriptSpeaker::You, "  hello  "),
            "[00:00:01] [You]: hello\n"
        );
        assert_eq!(
            format_note_line(
                Duration::from_secs(2),
                TranscriptSpeaker::Remote,
                "café\r\nmás"
            ),
            "[00:00:02] [Remote]: café más\n"
        );
        assert_eq!(
            format_note_line(Duration::from_secs(3), TranscriptSpeaker::You, "a\n\nb"),
            "[00:00:03] [You]: a b\n"
        );
        assert_eq!(
            format_note_line(
                Duration::from_secs(4),
                TranscriptSpeaker::You,
                "he said \"hi\"\tand left"
            ),
            "[00:00:04] [You]: he said \"hi\"\tand left\n"
        );
        let line = format_note_line(Duration::from_secs(5), TranscriptSpeaker::Remote, "a\nb\nc");
        assert_eq!(line.matches('\n').count(), 1, "{line:?}");
    }

    #[test]
    fn append_utterance_is_on_disk_before_the_writer_closes() {
        let tmp = Tmp::new("flush");
        let path = tmp.path().join("notes.md");
        let mut writer = NotesWriter::open(&path).expect("open");

        let steps = [
            (
                4_u64,
                TranscriptSpeaker::You,
                "Can we move the demo to Thursday?",
                "[00:00:04] [You]: Can we move the demo to Thursday?\n",
            ),
            (
                11,
                TranscriptSpeaker::Remote,
                "Thursday works.",
                "[00:00:11] [Remote]: Thursday works.\n",
            ),
            (
                3_600 + 2 * 60 + 3,
                TranscriptSpeaker::You,
                "Thanks, I'll update the notes.",
                "[01:02:03] [You]: Thanks, I'll update the notes.\n",
            ),
        ];
        let mut expected = String::new();
        for (secs, speaker, text, line) in steps {
            writer
                .append_utterance(Duration::from_secs(secs), speaker, text)
                .expect("append");
            expected.push_str(line);
            // The writer is still in scope, so this is not Drop flushing.
            assert_eq!(read_notes(&path), expected);
        }
        let finished = expected;
        drop(writer);
        assert_eq!(read_notes(&path), finished);
    }

    #[test]
    fn append_utterance_keeps_a_single_line_and_skips_blank_text() {
        let tmp = Tmp::new("blank");
        let path = tmp.path().join("notes.md");
        let mut writer = NotesWriter::open(&path).expect("open");

        writer
            .append_utterance(
                Duration::from_secs(1),
                TranscriptSpeaker::You,
                "first\nsecond",
            )
            .expect("append");
        writer
            .append_utterance(Duration::from_secs(2), TranscriptSpeaker::Remote, " \n\t")
            .expect("blank");
        writer
            .append_utterance(Duration::from_secs(3), TranscriptSpeaker::Remote, "")
            .expect("empty");

        assert_eq!(read_notes(&path), "[00:00:01] [You]: first second\n");
        drop(writer);
        assert_eq!(read_notes(&path), "[00:00:01] [You]: first second\n");
    }

    #[test]
    fn reopen_appends_and_does_not_truncate() {
        let tmp = Tmp::new("reopen");
        let path = tmp.path().join("notes.md");
        {
            let mut writer = NotesWriter::open(&path).expect("create");
            writer
                .append_utterance(Duration::from_secs(1), TranscriptSpeaker::You, "one")
                .expect("first");
        }
        {
            let mut writer = NotesWriter::open(&path).expect("reopen");
            assert_eq!(read_notes(&path), "[00:00:01] [You]: one\n");
            writer
                .append_utterance(Duration::from_secs(2), TranscriptSpeaker::Remote, "two")
                .expect("second");
        }
        assert_eq!(
            read_notes(&path),
            "[00:00:01] [You]: one\n[00:00:02] [Remote]: two\n"
        );
    }

    #[test]
    fn open_drops_a_torn_tail() {
        let tmp = Tmp::new("torn");
        let path = tmp.path().join("notes.md");
        fs::write(&path, "[00:00:00] [You]: earlier\n[00:00:01] [You]: to").expect("seed");

        let mut writer = NotesWriter::open(&path).expect("open");
        assert_eq!(read_notes(&path), "[00:00:00] [You]: earlier\n");
        writer
            .append_utterance(Duration::from_secs(2), TranscriptSpeaker::Remote, "later")
            .expect("append");
        assert_eq!(
            read_notes(&path),
            "[00:00:00] [You]: earlier\n[00:00:02] [Remote]: later\n"
        );
    }

    #[test]
    fn open_drops_a_torn_tail_past_the_first_block() {
        let tmp = Tmp::new("torn-block");
        let path = tmp.path().join("notes.md");
        let mut seeded = String::from("[00:00:00] [You]: ");
        seeded.push_str(&"a".repeat(600));
        seeded.push('\n');
        seeded.push_str("torn");
        fs::write(&path, &seeded).expect("seed");

        let _writer = NotesWriter::open(&path).expect("open");
        let body = read_notes(&path);
        assert!(body.ends_with('\n'), "{body:?}");
        assert!(!body.contains("torn"), "{body:?}");
        assert!(body.contains(&"a".repeat(600)), "kept the finished line");
    }

    #[test]
    fn open_clears_a_file_with_no_newline() {
        let tmp = Tmp::new("no-nl");
        let path = tmp.path().join("notes.md");
        fs::write(&path, "not a finished line").expect("seed");

        let _writer = NotesWriter::open(&path).expect("open");
        assert_eq!(read_notes(&path), "");
    }

    #[test]
    fn open_creates_missing_parent_directories() {
        let tmp = Tmp::new("parents");
        let path = tmp.path().join("a").join("b").join("notes.md");

        let _writer = NotesWriter::open(&path).expect("open");

        assert!(path.is_file(), "notes file was created");
    }

    #[test]
    fn open_rejects_a_directory() {
        let tmp = Tmp::new("isdir");
        let path = tmp.path().join("notes.md");
        fs::create_dir(&path).expect("dir");

        let err = NotesWriter::open(&path).expect_err("a directory is not a notes file");

        assert_eq!(err.kind(), io::ErrorKind::IsADirectory, "{err}");
        assert!(err.to_string().starts_with("notes:"), "{err}");
        assert!(path.is_dir());
    }

    #[test]
    fn open_rejects_a_parent_that_is_a_file() {
        let tmp = Tmp::new("parent-file");
        let parent = tmp.path().join("not-a-dir");
        fs::write(&parent, b"x").expect("seed");
        let path = parent.join("notes.md");

        let err = NotesWriter::open(&path).expect_err("parent is a file");

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(err.to_string().contains("not a directory"), "{err}");
        assert!(err.to_string().starts_with("notes:"), "{err}");
        assert_eq!(fs::read(&parent).expect("parent intact"), b"x");
    }

    #[test]
    fn open_rejects_an_empty_path() {
        let err = NotesWriter::open("").expect_err("empty path");
        assert!(err.to_string().starts_with("notes:"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn notes_file_and_directory_are_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = Tmp::new("mode");
        let dir = tmp.path().join("session");
        let path = dir.join("notes.md");
        let mut writer = NotesWriter::open(&path).expect("open");
        writer
            .append_utterance(Duration::from_secs(1), TranscriptSpeaker::You, "hi")
            .expect("append");

        let mode = |p: &Path| fs::metadata(p).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn create_session_is_owner_only_and_does_not_rewrite_a_taken_name() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = Tmp::new("create-session-mode");
        let dir = tmp.path().join("notes");
        let started = SystemTime::UNIX_EPOCH;
        let writer = NotesWriter::create_session(&dir, started).expect("session");
        let first = writer.path().to_path_buf();
        drop(writer);
        fs::write(&first, b"keep\n").expect("seed the taken name");

        let second = NotesWriter::create_session(&dir, started).expect("next name");

        let mode = |p: &Path| fs::metadata(p).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&first), 0o600);
        assert_eq!(mode(second.path()), 0o600);
        assert_eq!(fs::read(&first).expect("taken name intact"), b"keep\n");
        assert_ne!(second.path(), &first);
    }

    #[cfg(unix)]
    #[test]
    fn open_leaves_an_existing_directory_mode_alone() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = Tmp::new("existing-dir");
        let dir = tmp.path().join("shared");
        fs::create_dir(&dir).expect("dir");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("mode");
        let path = dir.join("notes.md");

        let mut writer = NotesWriter::open(&path).expect("open");
        writer
            .append_utterance(Duration::from_secs(1), TranscriptSpeaker::You, "hi")
            .expect("append");

        let mode = |p: &Path| fs::metadata(p).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o755);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(read_notes(&path), "[00:00:01] [You]: hi\n");
    }

    #[test]
    fn open_accepts_a_file_directly_in_the_temp_directory() {
        let path = std::env::temp_dir().join(format!(
            "tardis-notes-direct-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let mut writer = NotesWriter::open(&path).expect("open in temp");
        writer
            .append_utterance(Duration::from_secs(4), TranscriptSpeaker::You, "hello")
            .expect("append");
        assert_eq!(read_notes(&path), "[00:00:04] [You]: hello\n");
        drop(writer);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn notes_speaker_type_is_gone() {
        // Split so this file does not contain the banned identifier.
        let banned = ["Notes", "Speaker"].concat();
        let source = include_str!("notes.rs");
        assert!(
            !source.contains(&banned),
            "notes lines use TranscriptSpeaker"
        );
    }

    #[test]
    fn session_stamp_is_utc_and_zero_padded() {
        let cases = [
            (0, "19700101-000000"),
            (946_684_800, "20000101-000000"),
            (1_797_352_923, "20261215-164203"),
        ];
        for (secs, stamp) in cases {
            let started = UNIX_EPOCH + Duration::from_secs(secs);
            assert_eq!(format_session_stamp(started), stamp, "secs {secs}");
        }
    }

    #[test]
    fn two_sessions_in_the_same_second_get_two_files_and_do_not_overwrite() {
        let tmp = Tmp::new("two-sessions");
        let started = UNIX_EPOCH + Duration::from_secs(1_797_352_923);
        let mut first = NotesWriter::create_session(tmp.path(), started).expect("first");
        let mut second = NotesWriter::create_session(tmp.path(), started).expect("second");

        assert_ne!(first.path(), second.path());
        assert_eq!(
            first.path().file_name().and_then(|n| n.to_str()),
            Some("notes-20261215-164203.md")
        );
        assert_eq!(
            second.path().file_name().and_then(|n| n.to_str()),
            Some("notes-20261215-164203-2.md")
        );

        first
            .append_utterance(
                Duration::from_secs(0),
                TranscriptSpeaker::You,
                "session one",
            )
            .expect("first line");
        second
            .append_utterance(
                Duration::from_secs(1),
                TranscriptSpeaker::Remote,
                "session two",
            )
            .expect("second line");

        assert_eq!(read_notes(first.path()), "[00:00:00] [You]: session one\n");
        assert_eq!(
            read_notes(second.path()),
            "[00:00:01] [Remote]: session two\n"
        );
    }
}
