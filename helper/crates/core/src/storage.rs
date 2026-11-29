//! Local on-disk layout for meetings. This is the resilience backbone: raw
//! audio is appended here incrementally *before* any provider call, so a
//! network failure, a bad key, or an unclean shutdown never loses audio —
//! only ever loses the not-yet-done processing of it, which can always be
//! redone from what's on disk.
//!
//! Layout, rooted at a data directory the caller supplies (in production,
//! the OS-appropriate app-data directory; in tests, a tempdir):
//!
//! ```text
//! <root>/meetings/<meeting-id>/
//!   meta.json        - MeetingMeta (state, timestamps)
//!   mic.pcm           - raw PCM16 mono, appended during capture
//!   speaker.pcm       - raw PCM16 mono, appended during capture
//!   transcript.json   - Vec<TranscriptSegment>, the folded transcript
//!   transcript.log    - JSON lines appended as segments arrive; folded into
//!                       transcript.json (in audio order) once the note is processed
//!   summary.json      - Summary, written once after finalize
//! ```

use crate::native_messaging::MeetingMode;
use crate::providers::{AudioChannel, FlaggedMoment, Summary, SummaryOptions, TranscriptSegment};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingState {
    Recording,
    Stopped,
    Processed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingMeta {
    pub id: Uuid,
    #[serde(default)]
    pub text_only_import: bool,
    /// True when this note was copied from the optional web workspace.
    /// Keeping provenance beside the note avoids an ever-growing sync index.
    #[serde(default)]
    pub workspace_import: bool,
    /// Version of the workspace-owned note represented by this local copy.
    #[serde(default)]
    pub workspace_source_updated_at: Option<DateTime<Utc>>,
    /// Normalized web-app URL and workspace ID that own this copied note.
    #[serde(default)]
    pub workspace_source_id: Option<String>,
    #[serde(default)]
    pub extension_source_status: Option<String>,
    #[serde(default)]
    pub reprocessed_from: Option<Uuid>,
    #[serde(default)]
    pub title: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub state: MeetingState,
    #[serde(default)]
    pub summary_options: SummaryOptions,
    #[serde(default)]
    pub transcribed_mic_bytes: usize,
    #[serde(default)]
    pub transcribed_speaker_bytes: usize,
    #[serde(default = "default_sample_rate")]
    pub mic_sample_rate_hz: u32,
    #[serde(default = "default_sample_rate")]
    pub speaker_sample_rate_hz: u32,
    #[serde(default)]
    pub summary_pending: bool,
    /// Managed-mode capture has stopped and still needs to be uploaded or
    /// watched. These fields are deliberately independent of `state`: the
    /// local meeting remains `Stopped` while hosted processing continues.
    #[serde(default)]
    pub managed_pending: bool,
    #[serde(default)]
    pub managed_job_id: Option<String>,
    #[serde(default)]
    pub managed_upload_id: Option<String>,
    #[serde(default)]
    pub managed_next_chunk: usize,
    /// Tenant identity that authorized the managed upload. Pending recordings
    /// must never be replayed into a different hosted workspace after the
    /// user switches accounts or workspaces.
    #[serde(default)]
    pub managed_account_id: Option<String>,
    #[serde(default)]
    pub managed_workspace_id: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("meeting {0} not found")]
    NotFound(Uuid),
    #[error("{}", .0.message())]
    NotesRetryRefused(NotesRetryRefusal),
}

/// Why a meeting cannot have its notes made again from its saved audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotesRetryRefusal {
    /// Still recording, or interrupted: recovery (not a retry) finishes it.
    NotFinished,
    /// Imported transcript text or a web-workspace copy: there is no audio to process.
    TextOnlyImport,
    /// Imported extension audio keeps its original note; it gets a separate desktop copy instead.
    ImportedExtensionAudio,
    /// Notes already exist.
    HasNotes,
    /// Notes are still being prepared.
    StillProcessing,
    /// Neither the microphone nor the meeting audio track has any saved audio.
    NoSavedAudio,
}

impl NotesRetryRefusal {
    pub fn message(&self) -> &'static str {
        match self {
            Self::NotFinished => "This recording has not finished. Use Finish notes instead.",
            Self::TextOnlyImport => "This imported note has no saved audio to make notes from.",
            Self::ImportedExtensionAudio => {
                "Imported extension audio keeps its original note. Create a separate desktop note instead."
            }
            Self::HasNotes => "This meeting already has notes.",
            Self::StillProcessing => "Notes are already being prepared for this meeting.",
            Self::NoSavedAudio => "No saved audio was found for this meeting.",
        }
    }
}

/// Whether a finished meeting may have its notes made again, in place, from its retained audio.
/// `None` means it may. Pure so the app and the store apply exactly the same rule.
pub fn notes_retry_refusal(
    meta: &MeetingMeta,
    has_summary: bool,
    has_audio: bool,
) -> Option<NotesRetryRefusal> {
    if meta.text_only_import || meta.workspace_import {
        Some(NotesRetryRefusal::TextOnlyImport)
    } else if meta.extension_source_status.is_some() && meta.reprocessed_from.is_none() {
        Some(NotesRetryRefusal::ImportedExtensionAudio)
    } else if meta.state == MeetingState::Recording {
        Some(NotesRetryRefusal::NotFinished)
    } else if has_summary {
        Some(NotesRetryRefusal::HasNotes)
    } else if meta.summary_pending || meta.managed_pending {
        Some(NotesRetryRefusal::StillProcessing)
    } else if !has_audio {
        Some(NotesRetryRefusal::NoSavedAudio)
    } else {
        None
    }
}

/// One directory under `<root>/meetings/` that the recovery scan could not
/// turn into a `MeetingMeta`. Its raw audio (if any) is still on disk, so it
/// is surfaced to the user rather than silently dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableMeeting {
    pub dir: PathBuf,
    /// Parsed from the directory name when it is a UUID.
    pub meeting_id: Option<Uuid>,
    pub reason: String,
}

/// Result of scanning every meeting directory. A single corrupt `meta.json`
/// must never hide the other recoverable recordings, so bad entries are
/// reported separately instead of aborting the scan.
#[derive(Debug, Clone, Default)]
pub struct MeetingScan {
    pub readable: Vec<MeetingMeta>,
    pub unreadable: Vec<UnreadableMeeting>,
}

/// Fully validated text-only meeting supplied by an explicit data import.
#[derive(Debug, Clone)]
pub struct ImportedMeetingNote {
    pub id: Uuid,
    pub workspace_import: bool,
    pub workspace_source_updated_at: Option<DateTime<Utc>>,
    pub workspace_source_id: Option<String>,
    pub title: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub extension_source_status: String,
    pub mode: MeetingMode,
    pub transcript: Vec<TranscriptSegment>,
    pub summary: Option<Summary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceImportOutcome {
    Created,
    Updated,
    Unchanged,
    PreservedLocalNote,
}

/// `meta.json` is a read-modify-write document updated from several tasks
/// (audio ingest, the transcription pipeline, the retry worker, the managed
/// uploader), and `MeetingStore` is cheaply cloned and constructed in several
/// places, so the serialization point has to be process-wide and keyed by
/// meeting rather than living inside one store instance.
fn lock_map() -> std::sync::MutexGuard<'static, HashMap<Uuid, Arc<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<Uuid, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn meeting_lock(id: Uuid) -> Arc<Mutex<()>> {
    lock_map().entry(id).or_default().clone()
}

/// Dropped when a meeting is deleted so the map does not grow forever. A
/// concurrent holder keeps its own `Arc`, so this can never break a critical
/// section that is already running.
fn forget_meeting_lock(id: Uuid) {
    lock_map().remove(&id);
}

impl StorageError {
    /// The wire-level category for this failure: a full disk is called out
    /// separately (the user can fix it and the helper auto-stops on it);
    /// everything else local is a generic storage error.
    pub fn error_code(&self) -> crate::native_messaging::ErrorCode {
        use crate::native_messaging::ErrorCode;
        match self {
            StorageError::Io(error) => io_error_code(error),
            _ => ErrorCode::StorageError,
        }
    }
}

/// Maps an I/O failure to `DiskFull` (ENOSPC / ERROR_DISK_FULL / quota) or the
/// generic `StorageError`.
pub fn io_error_code(error: &std::io::Error) -> crate::native_messaging::ErrorCode {
    use crate::native_messaging::ErrorCode;
    if matches!(
        error.kind(),
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
    ) {
        ErrorCode::DiskFull
    } else {
        ErrorCode::StorageError
    }
}

#[derive(Debug, Clone)]
pub struct MeetingStore {
    root: PathBuf,
    /// Parsed `meta.json` per meeting directory, keyed by the file's identity
    /// at read time. The status snapshot scans the archive every few seconds;
    /// a `stat` per meeting is far cheaper than reading and parsing each file.
    /// Shared between clones so every task benefits from the same cache.
    meta_cache: Arc<Mutex<HashMap<PathBuf, CachedMeta>>>,
}

/// File identity used to decide whether a cached `meta.json` is still current.
/// Meta is always replaced with an atomic rename, so any write changes the
/// modification time and (on Unix) the inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MetaStamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
    #[cfg(unix)]
    inode: u64,
}

impl MetaStamp {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
            #[cfg(unix)]
            inode: std::os::unix::fs::MetadataExt::ino(metadata),
        }
    }
}

#[derive(Debug, Clone)]
struct CachedMeta {
    stamp: MetaStamp,
    meta: MeetingMeta,
}

impl MeetingStore {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let root = root.into();
        fs::create_dir_all(root.join("meetings"))?;
        Ok(Self {
            root,
            meta_cache: Arc::default(),
        })
    }

    /// Reads one meeting's `meta.json`, reusing the cached parse when the file
    /// has not changed since it was last read. Without a modification time the
    /// cache cannot prove freshness, so it always rereads.
    fn read_meta_cached(
        &self,
        dir: &Path,
        meta_path: &Path,
        seen: &mut HashMap<PathBuf, CachedMeta>,
        cache: &HashMap<PathBuf, CachedMeta>,
    ) -> std::io::Result<Result<MeetingMeta, serde_json::Error>> {
        let stamp = MetaStamp::of(&fs::metadata(meta_path)?);
        if stamp.modified.is_some() {
            if let Some(hit) = cache.get(dir).filter(|hit| hit.stamp == stamp) {
                seen.insert(dir.to_path_buf(), hit.clone());
                return Ok(Ok(hit.meta.clone()));
            }
        }
        let bytes = fs::read(meta_path)?;
        let parsed = serde_json::from_slice::<MeetingMeta>(&bytes);
        // The stamp taken before the read may predate a concurrent rename; it
        // then mismatches on the next scan and the file is simply reread.
        if let (Ok(meta), Some(_)) = (&parsed, stamp.modified) {
            seen.insert(
                dir.to_path_buf(),
                CachedMeta {
                    stamp,
                    meta: meta.clone(),
                },
            );
        }
        Ok(parsed)
    }

    fn meeting_dir(&self, id: Uuid) -> PathBuf {
        self.root.join("meetings").join(id.to_string())
    }

    pub fn create_meeting(&self, id: Uuid, started_at: DateTime<Utc>) -> Result<(), StorageError> {
        let dir = self.meeting_dir(id);
        fs::create_dir_all(&dir)?;
        let meta = MeetingMeta {
            id,
            text_only_import: false,
            workspace_import: false,
            workspace_source_updated_at: None,
            workspace_source_id: None,
            extension_source_status: None,
            reprocessed_from: None,
            title: None,
            started_at,
            ended_at: None,
            state: MeetingState::Recording,
            summary_options: SummaryOptions::default(),
            transcribed_mic_bytes: 0,
            transcribed_speaker_bytes: 0,
            mic_sample_rate_hz: default_sample_rate(),
            speaker_sample_rate_hz: default_sample_rate(),
            summary_pending: false,
            managed_pending: false,
            managed_job_id: None,
            managed_upload_id: None,
            managed_next_chunk: 0,
            managed_account_id: None,
            managed_workspace_id: None,
        };
        self.write_meta(&meta)
    }

    /// Atomically adds a text-only note imported from another client.
    /// Existing ids are never overwritten; the extension keeps its source copy.
    pub fn import_text_only_note(&self, note: ImportedMeetingNote) -> Result<bool, StorageError> {
        let target = self.meeting_dir(note.id);
        if target.exists() {
            return Ok(false);
        }

        let staging = self
            .root
            .join(format!(".desktop-import-{}-{}", note.id, Uuid::new_v4()));
        fs::create_dir(&staging)?;
        let meta = MeetingMeta {
            id: note.id,
            text_only_import: true,
            workspace_import: note.workspace_import,
            workspace_source_updated_at: note.workspace_source_updated_at,
            workspace_source_id: note.workspace_source_id,
            extension_source_status: Some(note.extension_source_status),
            reprocessed_from: None,
            title: Some(note.title.trim().chars().take(200).collect()),
            started_at: note.started_at,
            ended_at: note.ended_at,
            state: MeetingState::Processed,
            summary_options: SummaryOptions {
                mode: note.mode,
                ..SummaryOptions::default()
            },
            transcribed_mic_bytes: 0,
            transcribed_speaker_bytes: 0,
            mic_sample_rate_hz: default_sample_rate(),
            speaker_sample_rate_hz: default_sample_rate(),
            summary_pending: false,
            managed_pending: false,
            managed_job_id: None,
            managed_upload_id: None,
            managed_next_chunk: 0,
            managed_account_id: None,
            managed_workspace_id: None,
        };

        let write_result = (|| -> Result<(), StorageError> {
            atomic_write(
                &staging.join("meta.json"),
                &serde_json::to_vec_pretty(&meta)?,
            )?;
            atomic_write(
                &staging.join("transcript.json"),
                &serde_json::to_vec_pretty(&note.transcript)?,
            )?;
            if let Some(summary) = &note.summary {
                atomic_write(
                    &staging.join("summary.json"),
                    &serde_json::to_vec_pretty(summary)?,
                )?;
            }
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }

        match fs::rename(&staging, &target) {
            Ok(()) => Ok(true),
            Err(_error) if target.exists() => {
                let _ = fs::remove_dir_all(&staging);
                Ok(false)
            }
            Err(error) => {
                let _ = fs::remove_dir_all(&staging);
                Err(StorageError::Io(error))
            }
        }
    }

    /// Applies a newer web revision only to the text-only copy imported from
    /// that workspace. Desktop-owned notes with the same ID remain untouched.
    pub fn refresh_workspace_import(
        &self,
        note: ImportedMeetingNote,
    ) -> Result<WorkspaceImportOutcome, StorageError> {
        let Some(source_updated_at) = note.workspace_source_updated_at else {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "workspace refresh requires a source version",
            )));
        };
        if !note.workspace_import
            || note
                .workspace_source_id
                .as_deref()
                .is_none_or(str::is_empty)
        {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "workspace refresh requires a source version",
            )));
        };
        let target = self.meeting_dir(note.id);
        if !target.exists() {
            return Ok(if self.import_text_only_note(note)? {
                WorkspaceImportOutcome::Created
            } else {
                WorkspaceImportOutcome::PreservedLocalNote
            });
        }

        let lock = meeting_lock(note.id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut meta = self.load_meta(note.id)?;
        // A note this device had processed by the hosted service lives in the workspace too, and
        // the workspace copy is the authoritative one: web edits and edits from the user's other
        // devices must reach this device, and it must never be reported as a conflict. The local
        // copy keeps its audio; only the text follows the workspace.
        let hosted_owner = !meta.workspace_import
            && meta
                .managed_workspace_id
                .as_deref()
                .is_some_and(|workspace_id| {
                    note.workspace_source_id.as_deref().is_some_and(|source| {
                        source.ends_with(&format!("/workspace/{workspace_id}"))
                    })
                });
        if hosted_owner {
            // Still uploading or processing: the job result will arrive on its own.
            // An empty workspace copy (job not finished) must never blank finished local text.
            if meta.managed_pending
                || meta.state != MeetingState::Processed
                || (note.transcript.is_empty() && note.summary.is_none())
            {
                return Ok(WorkspaceImportOutcome::Unchanged);
            }
        } else {
            if !meta.workspace_import || !meta.text_only_import {
                return Ok(WorkspaceImportOutcome::PreservedLocalNote);
            }
            if meta.workspace_source_id != note.workspace_source_id {
                return Ok(WorkspaceImportOutcome::PreservedLocalNote);
            }
        }
        if meta
            .workspace_source_updated_at
            .is_some_and(|current| current >= source_updated_at)
        {
            return Ok(WorkspaceImportOutcome::Unchanged);
        }

        meta.title = Some(note.title.trim().chars().take(200).collect());
        meta.started_at = note.started_at;
        meta.ended_at = note.ended_at;
        meta.summary_options.mode = note.mode;
        meta.workspace_source_updated_at = Some(source_updated_at);
        meta.workspace_source_id = note.workspace_source_id;
        // The workspace text replaces the whole transcript; a leftover log must not re-add lines.
        remove_if_exists(&target.join(TRANSCRIPT_LOG_FILE))?;
        atomic_write(
            &target.join("transcript.json"),
            &serde_json::to_vec_pretty(&note.transcript)?,
        )?;
        let summary_path = target.join("summary.json");
        match note.summary {
            Some(summary) => atomic_write(&summary_path, &serde_json::to_vec_pretty(&summary)?)?,
            None => match fs::remove_file(summary_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StorageError::Io(error)),
            },
        }
        self.write_meta_unlocked(&meta)?;
        Ok(WorkspaceImportOutcome::Updated)
    }

    /// Imports a portable note with its original browser-captured PCM tracks.
    /// Source files are copied into a private staging directory and committed
    /// with one rename; the transfer source is never modified.
    pub fn import_note_with_audio(
        &self,
        note: ImportedMeetingNote,
        mic_audio: Option<&Path>,
        speaker_audio: Option<&Path>,
        sample_rate_hz: u32,
    ) -> Result<bool, StorageError> {
        let target = self.meeting_dir(note.id);
        if target.exists() {
            return Ok(false);
        }
        if mic_audio.is_none() && speaker_audio.is_none() {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "audio archive meeting has no audio tracks",
            )));
        }
        if !(8_000..=192_000).contains(&sample_rate_hz) {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "audio archive contains an unsupported sample rate",
            )));
        }

        let staging = self
            .root
            .join(format!(".desktop-import-{}-{}", note.id, Uuid::new_v4()));
        fs::create_dir(&staging)?;
        let meta = MeetingMeta {
            id: note.id,
            text_only_import: false,
            workspace_import: note.workspace_import,
            workspace_source_updated_at: note.workspace_source_updated_at,
            workspace_source_id: note.workspace_source_id,
            extension_source_status: Some(note.extension_source_status),
            reprocessed_from: None,
            title: Some(note.title.trim().chars().take(200).collect()),
            started_at: note.started_at,
            ended_at: note.ended_at,
            state: MeetingState::Processed,
            summary_options: SummaryOptions {
                mode: note.mode,
                ..SummaryOptions::default()
            },
            transcribed_mic_bytes: 0,
            transcribed_speaker_bytes: 0,
            mic_sample_rate_hz: sample_rate_hz,
            speaker_sample_rate_hz: sample_rate_hz,
            summary_pending: false,
            managed_pending: false,
            managed_job_id: None,
            managed_upload_id: None,
            managed_next_chunk: 0,
            managed_account_id: None,
            managed_workspace_id: None,
        };

        let write_result = (|| -> Result<(), StorageError> {
            atomic_write(
                &staging.join("meta.json"),
                &serde_json::to_vec_pretty(&meta)?,
            )?;
            atomic_write(
                &staging.join("transcript.json"),
                &serde_json::to_vec_pretty(&note.transcript)?,
            )?;
            if let Some(summary) = &note.summary {
                atomic_write(
                    &staging.join("summary.json"),
                    &serde_json::to_vec_pretty(summary)?,
                )?;
            }
            for (source, name) in [(mic_audio, MIC_FILE), (speaker_audio, SPEAKER_FILE)] {
                if let Some(source) = source {
                    let metadata = fs::symlink_metadata(source)?;
                    if !metadata.file_type().is_file()
                        || metadata.len() == 0
                        || metadata.len() % 2 != 0
                    {
                        return Err(StorageError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "audio archive contains an invalid PCM track",
                        )));
                    }
                    fs::copy(source, staging.join(name))?;
                }
            }
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }

        match fs::rename(&staging, &target) {
            Ok(()) => Ok(true),
            Err(_error) if target.exists() => {
                let _ = fs::remove_dir_all(&staging);
                Ok(false)
            }
            Err(error) => {
                let _ = fs::remove_dir_all(&staging);
                Err(StorageError::Io(error))
            }
        }
    }

    /// Creates one independent desktop recording from an imported extension
    /// capture. The original note, transcript, summary, and audio stay intact.
    /// Repeated requests return the existing copy instead of duplicating it.
    pub fn create_extension_audio_reprocess_copy(
        &self,
        source_id: Uuid,
    ) -> Result<Uuid, StorageError> {
        let source = self.load_meta(source_id)?;
        if source.text_only_import
            || source.extension_source_status.is_none()
            || source.reprocessed_from.is_some()
        {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "meeting is not an imported extension audio source",
            )));
        }
        if let Some(existing) = self
            .scan_meetings()?
            .readable
            .into_iter()
            .find(|meta| meta.reprocessed_from == Some(source_id))
        {
            return Ok(existing.id);
        }

        let source_dir = self.meeting_dir(source_id);
        let tracks = [(MIC_FILE, "mic.pcm"), (SPEAKER_FILE, "speaker.pcm")];
        let mut available = Vec::new();
        for (file, name) in tracks {
            let path = source_dir.join(file);
            match fs::symlink_metadata(&path) {
                Ok(metadata)
                    if metadata.file_type().is_file()
                        && metadata.len() > 0
                        && metadata.len() % 2 == 0 =>
                {
                    available.push((path, name));
                }
                Ok(_) => {
                    return Err(StorageError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "imported audio track is invalid",
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StorageError::Io(error)),
            }
        }
        if available.is_empty() {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "imported audio was not found",
            )));
        }

        let id = Uuid::new_v4();
        let staging = self.root.join(format!(".desktop-reprocess-{id}"));
        fs::create_dir(&staging)?;
        let mut title = source
            .title
            .clone()
            .unwrap_or_else(|| "Imported meeting".into());
        title.push_str(" (desktop notes)");
        title = title.chars().take(200).collect();
        let meta = MeetingMeta {
            id,
            text_only_import: false,
            workspace_import: false,
            workspace_source_updated_at: None,
            workspace_source_id: None,
            extension_source_status: source.extension_source_status.clone(),
            reprocessed_from: Some(source_id),
            title: Some(title),
            started_at: source.started_at,
            ended_at: None,
            state: MeetingState::Recording,
            summary_options: source.summary_options,
            transcribed_mic_bytes: 0,
            transcribed_speaker_bytes: 0,
            mic_sample_rate_hz: source.mic_sample_rate_hz,
            speaker_sample_rate_hz: source.speaker_sample_rate_hz,
            summary_pending: false,
            managed_pending: false,
            managed_job_id: None,
            managed_upload_id: None,
            managed_next_chunk: 0,
            managed_account_id: None,
            managed_workspace_id: None,
        };
        let write_result = (|| -> Result<(), StorageError> {
            atomic_write(
                &staging.join("meta.json"),
                &serde_json::to_vec_pretty(&meta)?,
            )?;
            atomic_write(&staging.join("transcript.json"), b"[]")?;
            for (source, name) in available {
                fs::copy(source, staging.join(name))?;
            }
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
        match fs::rename(&staging, self.meeting_dir(id)) {
            Ok(()) => Ok(id),
            Err(error) => {
                let _ = fs::remove_dir_all(&staging);
                Err(StorageError::Io(error))
            }
        }
    }

    pub fn create_meeting_with_options(
        &self,
        id: Uuid,
        started_at: DateTime<Utc>,
        mode: MeetingMode,
        mut summary_options: SummaryOptions,
    ) -> Result<(), StorageError> {
        summary_options.mode = mode;
        let dir = self.meeting_dir(id);
        fs::create_dir_all(&dir)?;
        let meta = MeetingMeta {
            id,
            text_only_import: false,
            workspace_import: false,
            workspace_source_updated_at: None,
            workspace_source_id: None,
            extension_source_status: None,
            reprocessed_from: None,
            title: None,
            started_at,
            ended_at: None,
            state: MeetingState::Recording,
            summary_options,
            transcribed_mic_bytes: 0,
            transcribed_speaker_bytes: 0,
            mic_sample_rate_hz: default_sample_rate(),
            speaker_sample_rate_hz: default_sample_rate(),
            summary_pending: false,
            managed_pending: false,
            managed_job_id: None,
            managed_upload_id: None,
            managed_next_chunk: 0,
            managed_account_id: None,
            managed_workspace_id: None,
        };
        self.write_meta(&meta)
    }

    /// Starts a recording without discarding recoverable state. The extension
    /// re-uses meeting ids when retrying a start, and blindly recreating meta
    /// reset the transcription cursors and summary options while the raw PCM
    /// files stayed — re-transcribing audio that was already transcribed and
    /// silently dropping flagged moments. When a meeting already exists its
    /// meta is preserved (recording state resumed) and only the summary
    /// options are refreshed, since the user just chose them for this run.
    pub fn create_or_resume_meeting_with_options(
        &self,
        id: Uuid,
        started_at: DateTime<Utc>,
        mode: MeetingMode,
        summary_options: SummaryOptions,
    ) -> Result<(), StorageError> {
        match self.load_meta(id) {
            Ok(_) => self.update_summary_options(id, mode, summary_options),
            Err(StorageError::NotFound(_)) => {
                self.create_meeting_with_options(id, started_at, mode, summary_options)
            }
            Err(error) => Err(error),
        }
    }

    /// Refreshes summary options (and mode) on an existing meeting under the
    /// meeting lock, leaving every other meta field — cursors, rates, pending
    /// flags, managed state — exactly as persisted.
    fn update_summary_options(
        &self,
        id: Uuid,
        mode: MeetingMode,
        mut summary_options: SummaryOptions,
    ) -> Result<(), StorageError> {
        summary_options.mode = mode;
        self.update_meta(id, move |meta| {
            meta.summary_options = summary_options;
            // Capture is starting again on this meeting. Leaving it Stopped/Processed would hide
            // it from the startup recovery scan if the helper then dies mid-recording.
            if meta.state != MeetingState::Recording {
                meta.state = MeetingState::Recording;
                meta.ended_at = None;
            }
            Ok(())
        })
    }

    /// Writes a brand-new meta document under the meeting's lock.
    fn write_meta(&self, meta: &MeetingMeta) -> Result<(), StorageError> {
        let lock = meeting_lock(meta.id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.write_meta_unlocked(meta)
    }

    fn write_meta_unlocked(&self, meta: &MeetingMeta) -> Result<(), StorageError> {
        let path = self.meeting_dir(meta.id).join("meta.json");
        atomic_write(&path, &serde_json::to_vec_pretty(meta)?)?;
        Ok(())
    }

    /// The only way meta is modified after creation: load, mutate and write
    /// back while holding the meeting's process-wide lock, so two concurrent
    /// updaters (ingest recording a sample rate while the pipeline advances
    /// its transcription cursor) can never overwrite each other's change.
    fn update_meta<F>(&self, id: Uuid, mutate: F) -> Result<(), StorageError>
    where
        F: FnOnce(&mut MeetingMeta) -> Result<(), StorageError>,
    {
        let lock = meeting_lock(id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut meta = self.load_meta(id)?;
        mutate(&mut meta)?;
        self.write_meta_unlocked(&meta)
    }

    pub fn load_meta(&self, id: Uuid) -> Result<MeetingMeta, StorageError> {
        let path = self.meeting_dir(id).join("meta.json");
        if !path.exists() {
            return Err(StorageError::NotFound(id));
        }
        let bytes = fs::read(path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn set_title(&self, id: Uuid, title: &str) -> Result<(), StorageError> {
        let title = title.trim();
        if title.is_empty() {
            self.load_meta(id)?;
            return Ok(());
        }
        self.update_meta(id, |meta| {
            meta.title = Some(title.chars().take(200).collect());
            Ok(())
        })
    }

    /// Appends raw PCM16 bytes to the given channel's file for this
    /// meeting and makes them durable before returning. Used by the
    /// synchronous pipeline path and tests; the helper's live capture path
    /// uses [`AudioAppender`], which batches the flush.
    pub fn append_audio(
        &self,
        id: Uuid,
        channel_file: &str,
        pcm16: &[u8],
    ) -> Result<(), StorageError> {
        let mut appender = self.open_audio_appender(id);
        appender.append(channel_file, pcm16)?;
        appender.sync()
    }

    /// Opens a per-meeting appender that keeps both channel files open and
    /// batches `fsync`, for the single writer task that owns a live capture.
    pub fn open_audio_appender(&self, id: Uuid) -> AudioAppender {
        AudioAppender::new(self.meeting_dir(id))
    }

    /// Keeps an end time that is already recorded: a meeting whose notes are made again
    /// ([`Self::prepare_notes_retry`]) is re-stopped by recovery, and the call did not end then.
    pub fn mark_stopped(&self, id: Uuid, ended_at: DateTime<Utc>) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            meta.ended_at = Some(meta.ended_at.unwrap_or(ended_at));
            meta.state = MeetingState::Stopped;
            Ok(())
        })
    }

    /// Puts a stopped meeting back into the `Recording` state so the startup
    /// recovery scan offers it again. Used when a graceful shutdown ran out
    /// of time before the transcription tail was processed: the raw audio is
    /// safe, and recovery is what re-transcribes whatever is past the cursor.
    pub fn mark_interrupted(&self, id: Uuid) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            meta.ended_at = None;
            meta.state = MeetingState::Recording;
            Ok(())
        })
    }

    /// Whether [`Self::prepare_notes_retry`] would accept this meeting right now.
    pub fn notes_retry_refusal(&self, id: Uuid) -> Result<Option<NotesRetryRefusal>, StorageError> {
        let meta = self.load_meta(id)?;
        Ok(notes_retry_refusal(
            &meta,
            self.meeting_dir(id).join("summary.json").exists(),
            self.has_saved_audio(id)?,
        ))
    }

    fn has_saved_audio(&self, id: Uuid) -> Result<bool, StorageError> {
        Ok(self.audio_len(id, MIC_FILE)? > 0 || self.audio_len(id, SPEAKER_FILE)? > 0)
    }

    /// Sets a finished meeting whose processing gave up (no notes, nothing pending) up for a full
    /// re-run over its retained audio, in place under the same id. Recovery then transcribes
    /// both channels from the start and summarizes, exactly as it does for an interrupted call.
    ///
    /// Any partial transcript is cleared first: the re-run transcribes every saved byte again,
    /// so keeping old text would duplicate it. Raw audio, the title, the start/end times, the
    /// sample rates and the summary options are left untouched. Eligibility is checked under the
    /// meeting lock, and the meeting leaves the eligible state here, so two concurrent requests
    /// cannot both prepare it. A crash after this leaves an interrupted recording, which
    /// startup recovery offers to finish.
    pub fn prepare_notes_retry(&self, id: Uuid) -> Result<(), StorageError> {
        let lock = meeting_lock(id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut meta = self.load_meta(id)?;
        let dir = self.meeting_dir(id);
        if let Some(refusal) = notes_retry_refusal(
            &meta,
            dir.join("summary.json").exists(),
            self.has_saved_audio(id)?,
        ) {
            return Err(StorageError::NotesRetryRefused(refusal));
        }
        // Transcript first: a crash before the meta write leaves a finished meeting with an empty
        // transcript, which can simply be retried again, never old text plus a reset cursor.
        atomic_write(&dir.join("transcript.json"), b"[]")?;
        remove_if_exists(&dir.join(TRANSCRIPT_LOG_FILE))?;
        meta.transcribed_mic_bytes = 0;
        meta.transcribed_speaker_bytes = 0;
        meta.summary_pending = false;
        meta.state = MeetingState::Recording;
        self.write_meta_unlocked(&meta)
    }

    /// Records what the user flagged so a summary retried after a restart
    /// still knows. Bounded, because the input is user-controlled and ends up
    /// in a prompt.
    ///
    /// A position the caller measured (the extension knows when the user
    /// really pressed stop) wins; otherwise it is derived from `now`.
    pub fn mark_flagged_moments(
        &self,
        id: Uuid,
        moments: &[FlaggedMoment],
        now: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        const MAX_MOMENTS: usize = 200;
        const MAX_NOTE_CHARS: usize = 280;
        self.update_meta(id, |meta| {
            let call_length_ms = (now - meta.started_at).num_milliseconds().max(0) as u64;
            meta.summary_options.flagged_moments = moments
                .iter()
                .take(MAX_MOMENTS)
                .map(|moment| FlaggedMoment {
                    offset_ms: moment.offset_ms,
                    note: moment.note.trim().chars().take(MAX_NOTE_CHARS).collect(),
                    position_percent: moment.position_percent.map(|p| p.min(100)).or_else(|| {
                        (call_length_ms > 0).then(|| {
                            ((moment.offset_ms.saturating_mul(100)) / call_length_ms).min(100) as u8
                        })
                    }),
                })
                .collect();
            Ok(())
        })
    }

    /// Also folds the transcript log into `transcript.json`, so a finished note is self-contained.
    /// A fold failure only leaves the log in place (readers merge it), so it is logged, not fatal.
    pub fn mark_processed(&self, id: Uuid) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            meta.state = MeetingState::Processed;
            meta.summary_pending = false;
            Ok(())
        })?;
        if let Err(error) = self.compact_transcript(id) {
            tracing::warn!(%id, %error, "could not fold the transcript log into transcript.json");
        }
        Ok(())
    }

    pub fn mark_summary_pending(&self, id: Uuid) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            meta.summary_pending = true;
            Ok(())
        })
    }

    /// Gives up on the pending summary after the retry budget is exhausted.
    /// The meeting is marked stopped (a terminal, user-visible state) so it no
    /// longer looks like work in flight; the raw audio and transcript stay
    /// intact for a manual re-summarize.
    pub fn clear_summary_pending(&self, id: Uuid) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            meta.summary_pending = false;
            if meta.state == MeetingState::Recording {
                meta.state = MeetingState::Stopped;
            }
            Ok(())
        })
    }

    /// Marks a managed capture as requiring hosted upload/processing. This is
    /// written before capture begins so an unexpected shutdown cannot make a
    /// managed meeting indistinguishable from a completed local one.
    pub fn mark_managed_pending(&self, id: Uuid) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            meta.managed_pending = true;
            Ok(())
        })
    }

    pub fn mark_managed_pending_for_identity(
        &self,
        id: Uuid,
        account_id: &str,
        workspace_id: &str,
    ) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            meta.managed_pending = true;
            meta.managed_account_id = Some(account_id.to_owned());
            meta.managed_workspace_id = Some(workspace_id.to_owned());
            Ok(())
        })
    }

    pub fn set_managed_job_id(&self, id: Uuid, job_id: &str) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            meta.managed_pending = true;
            meta.managed_job_id = Some(job_id.to_string());
            Ok(())
        })
    }

    /// Retain the durable managed upload after a terminal hosted-job failure,
    /// but forget the failed job cursor so the next authenticated settings
    /// refresh can enqueue the same idempotent work again.
    pub fn clear_managed_job_id(&self, id: Uuid) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            meta.managed_pending = true;
            meta.managed_job_id = None;
            Ok(())
        })
    }

    pub fn set_managed_upload_progress(
        &self,
        id: Uuid,
        upload_id: &str,
        next_chunk: usize,
    ) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            meta.managed_pending = true;
            meta.managed_upload_id = Some(upload_id.to_string());
            meta.managed_next_chunk = next_chunk;
            Ok(())
        })
    }

    /// Hands a recording that was waiting on hosted processing back to the local pipeline. Hosted
    /// processing is no longer offered, so the saved audio is kept and can be turned into notes
    /// with the user's own provider keys instead of waiting for a service that will not run it.
    pub fn release_managed_to_local(&self, id: Uuid) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            meta.managed_pending = false;
            meta.managed_job_id = None;
            meta.managed_upload_id = None;
            meta.managed_next_chunk = 0;
            Ok(())
        })
    }

    pub fn mark_managed_complete(&self, id: Uuid) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            meta.managed_pending = false;
            Ok(())
        })
    }

    pub fn mark_audio_transcribed(
        &self,
        id: Uuid,
        channel_file: &str,
        end: usize,
    ) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            match channel_file {
                MIC_FILE => meta.transcribed_mic_bytes = meta.transcribed_mic_bytes.max(end),
                SPEAKER_FILE => {
                    meta.transcribed_speaker_bytes = meta.transcribed_speaker_bytes.max(end)
                }
                _ => return Err(invalid_channel()),
            }
            Ok(())
        })
    }

    /// Records a channel's sample rate. Callers should only call this when
    /// the rate changes; an unchanged value is a no-op here too, so it can
    /// never turn every audio frame into a `meta.json` rewrite.
    pub fn mark_audio_sample_rate(
        &self,
        id: Uuid,
        channel_file: &str,
        sample_rate_hz: u32,
    ) -> Result<(), StorageError> {
        let lock = meeting_lock(id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut meta = self.load_meta(id)?;
        let slot = match channel_file {
            MIC_FILE => &mut meta.mic_sample_rate_hz,
            SPEAKER_FILE => &mut meta.speaker_sample_rate_hz,
            _ => return Err(invalid_channel()),
        };
        if *slot == sample_rate_hz {
            return Ok(());
        }
        *slot = sample_rate_hz;
        self.write_meta_unlocked(&meta)
    }

    pub fn append_transcript_segment(
        &self,
        id: Uuid,
        segment: &TranscriptSegment,
    ) -> Result<(), StorageError> {
        self.append_transcript_segments(id, std::slice::from_ref(segment))
    }

    /// Appends segments that carry no audio position (imports, tests, callers outside the
    /// transcription pipeline). They keep their place right after whatever was saved before them.
    pub fn append_transcript_segments(
        &self,
        id: Uuid,
        new_segments: &[TranscriptSegment],
    ) -> Result<(), StorageError> {
        self.append_transcript_log(id, new_segments, None)
    }

    /// Appends a provider response together with where its audio starts, so the transcript can be
    /// read back in audio order even when a range that failed earlier succeeds on retry after
    /// newer text was already saved.
    pub fn append_transcript_segments_at(
        &self,
        id: Uuid,
        new_segments: &[TranscriptSegment],
        position: TranscriptPosition,
    ) -> Result<(), StorageError> {
        self.append_transcript_log(id, new_segments, Some(position))
    }

    /// New segments go to an append-only `transcript.log` (one compact JSON record per line)
    /// instead of rewriting the whole `transcript.json`: rewriting it for every streamed segment
    /// made a long call's transcript I/O grow with the square of its length. Each append is still
    /// synced before returning, so the transcription cursor saved after it never points past text
    /// that could be lost. [`Self::mark_processed`] folds the log back into `transcript.json`.
    ///
    /// An unreadable transcript.json is an error, never an empty transcript: silently defaulting
    /// would wipe the accumulated meeting transcript and summarize a partial meeting with no
    /// warning. The provider result that could not be saved stays in the retry queue instead.
    fn append_transcript_log(
        &self,
        id: Uuid,
        new_segments: &[TranscriptSegment],
        position: Option<TranscriptPosition>,
    ) -> Result<(), StorageError> {
        if new_segments.is_empty() {
            return Ok(());
        }
        let lock = meeting_lock(id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = self.meeting_dir(id);
        let log_path = dir.join(TRANSCRIPT_LOG_FILE);
        let mut lines = Vec::new();
        let existing_log_len = match fs::metadata(&log_path) {
            Ok(meta) => meta.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        if existing_log_len == 0 {
            // The header records how many segments transcript.json held when the log began, so a
            // crash between folding the log in and deleting it never duplicates the text.
            let base = self.load_transcript_json(id)?.len();
            serde_json::to_writer(
                &mut lines,
                &TranscriptLogLine {
                    base: Some(base),
                    ..TranscriptLogLine::default()
                },
            )?;
            lines.push(b'\n');
        } else if !log_ends_with_newline(&log_path)? {
            // A crash mid-append left a torn last line; start ours on a fresh line so it is not
            // glued onto the fragment and lost with it.
            lines.push(b'\n');
        }
        for segment in new_segments {
            serde_json::to_writer(
                &mut lines,
                &TranscriptLogLine {
                    segment: Some(segment.clone()),
                    channel: position.map(|position| position.channel),
                    audio_ms: position.map(|position| position.audio_ms),
                    ..TranscriptLogLine::default()
                },
            )?;
            lines.push(b'\n');
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        if let Err(error) = write_transcript_log(&mut file, &lines) {
            // The caller treats a failed append as not saved and retries the same segments, so
            // no line of this batch may stay visible: a partial write or a failed fsync would
            // otherwise leave complete lines behind and the retry would duplicate that text.
            drop(file);
            if let Err(truncate_error) = truncate_file(&log_path, existing_log_len) {
                tracing::warn!(%id, %truncate_error, "could not trim a failed transcript append");
            }
            return Err(error.into());
        }
        Ok(())
    }

    /// The meeting transcript in audio order: what `transcript.json` holds, followed by the
    /// not-yet-folded `transcript.log`, whose segments are ordered by where their audio starts
    /// (mic before speaker on a tie, then save order).
    pub fn load_transcript(&self, id: Uuid) -> Result<Vec<TranscriptSegment>, StorageError> {
        let lock = meeting_lock(id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.load_transcript_unlocked(id)
            .map(|(segments, _)| segments)
    }

    /// Returns the merged transcript and whether a log contributed to it.
    fn load_transcript_unlocked(
        &self,
        id: Uuid,
    ) -> Result<(Vec<TranscriptSegment>, bool), StorageError> {
        let mut segments = self.load_transcript_json(id)?;
        let log_path = self.meeting_dir(id).join(TRANSCRIPT_LOG_FILE);
        let bytes = match fs::read(&log_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((segments, false))
            }
            Err(error) => return Err(error.into()),
        };
        let mut base = None;
        let mut logged = Vec::new();
        for line in bytes.split(|byte| *byte == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice::<TranscriptLogLine>(line) {
                Ok(TranscriptLogLine {
                    base: Some(value), ..
                }) if base.is_none() => base = Some(value),
                Ok(TranscriptLogLine {
                    segment: Some(segment),
                    channel,
                    audio_ms,
                    ..
                }) => logged.push((segment, channel, audio_ms)),
                Ok(_) => {}
                Err(error) => {
                    // Only a crash mid-append produces this (a torn line); its neighbours are fine.
                    tracing::warn!(%id, %error, "skipping an unreadable transcript log line");
                }
            }
        }
        // transcript.json already holds the log when a fold finished but the log was not deleted.
        let already_folded = segments
            .len()
            .saturating_sub(base.unwrap_or(segments.len()));
        let pending = logged.len().saturating_sub(already_folded);
        let logged = logged.split_off(logged.len() - pending);
        segments.extend(order_by_audio_position(logged));
        Ok((segments, true))
    }

    fn load_transcript_json(&self, id: Uuid) -> Result<Vec<TranscriptSegment>, StorageError> {
        let path = self.meeting_dir(id).join("transcript.json");
        match fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(error) => Err(error.into()),
        }
    }

    /// Folds `transcript.log` into `transcript.json` (in audio order) and removes the log, so a
    /// finished note is one ordinary file again. Safe to interrupt at any point: the log's header
    /// lets a reader recognize text that was already folded in.
    pub fn compact_transcript(&self, id: Uuid) -> Result<(), StorageError> {
        let lock = meeting_lock(id);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (segments, had_log) = self.load_transcript_unlocked(id)?;
        if !had_log {
            return Ok(());
        }
        let dir = self.meeting_dir(id);
        atomic_write(
            &dir.join("transcript.json"),
            &serde_json::to_vec_pretty(&segments)?,
        )?;
        remove_if_exists(&dir.join(TRANSCRIPT_LOG_FILE))?;
        Ok(())
    }

    pub fn write_summary(&self, id: Uuid, summary: &Summary) -> Result<(), StorageError> {
        let path = self.meeting_dir(id).join("summary.json");
        atomic_write(&path, &serde_json::to_vec_pretty(summary)?)?;
        Ok(())
    }

    pub fn load_summary(&self, id: Uuid) -> Result<Option<Summary>, StorageError> {
        let path = self.meeting_dir(id).join("summary.json");
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(path)?;
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    /// Every meeting directory whose meta is still `Recording` — i.e. one
    /// that never saw a clean `stop_recording` before the process exited.
    /// This is the crash-recovery scan run on helper startup. Unreadable
    /// entries are skipped (and logged) rather than failing the whole scan.
    pub fn find_interrupted_meetings(&self) -> Result<Vec<MeetingMeta>, StorageError> {
        self.find_interrupted_meetings_excluding(&std::collections::HashSet::new())
    }

    pub fn find_interrupted_meetings_excluding(
        &self,
        excluded: &std::collections::HashSet<Uuid>,
    ) -> Result<Vec<MeetingMeta>, StorageError> {
        let mut interrupted: Vec<MeetingMeta> = self
            .scan_meetings()?
            .readable
            .into_iter()
            .filter(|meta| meta.state == MeetingState::Recording && !excluded.contains(&meta.id))
            .collect();
        interrupted.sort_by_key(|m| m.started_at);
        Ok(interrupted)
    }

    /// Reads every meeting directory, separating the ones whose `meta.json`
    /// parsed from the ones that did not. One corrupt file must never hide
    /// the other recoverable recordings, so a failure here is data, not an
    /// error: it is logged and returned in `unreadable` so the UI can point
    /// the user at the folder that still holds their audio.
    pub fn scan_meetings(&self) -> Result<MeetingScan, StorageError> {
        let meetings_dir = self.root.join("meetings");
        let mut scan = MeetingScan::default();
        if !meetings_dir.exists() {
            return Ok(scan);
        }
        let cache = std::mem::take(
            &mut *self
                .meta_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        let mut seen = HashMap::with_capacity(cache.len());
        for entry in fs::read_dir(&meetings_dir)? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(%error, "could not list an entry in the meetings folder");
                    continue;
                }
            };
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let meeting_id = dir
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| Uuid::parse_str(name).ok());
            let meta_path = dir.join("meta.json");
            let failure = match self.read_meta_cached(&dir, &meta_path, &mut seen, &cache) {
                Ok(parsed) => match parsed {
                    Ok(meta) => {
                        scan.readable.push(meta);
                        continue;
                    }
                    Err(error) => format!("meta.json is not valid: {error}"),
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // A directory with no meta and no audio is just an empty
                    // shell; one that still holds audio is a real recording
                    // whose bookkeeping was lost.
                    if !directory_holds_audio(&dir) {
                        continue;
                    }
                    "meta.json is missing but raw audio is present".to_string()
                }
                Err(error) => format!("meta.json could not be read: {error}"),
            };
            tracing::warn!(dir = %dir.display(), reason = %failure, "skipping unreadable recording");
            scan.unreadable.push(UnreadableMeeting {
                dir,
                meeting_id,
                reason: failure,
            });
        }
        // Only directories seen in this scan stay cached, so deleted meetings
        // do not accumulate.
        *self
            .meta_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = seen;
        scan.readable.sort_by_key(|meta| meta.started_at);
        scan.unreadable.sort_by(|a, b| a.dir.cmp(&b.dir));
        Ok(scan)
    }

    /// The most recently started readable meeting, for "Open Latest Note".
    pub fn latest_meeting(&self) -> Result<Option<MeetingMeta>, StorageError> {
        Ok(self
            .scan_meetings()?
            .readable
            .into_iter()
            .max_by_key(|meta| meta.started_at))
    }

    /// Renders a meeting as a human-readable Markdown note: summary, action
    /// items, flagged moments and transcript, each only when available, with
    /// an honest status line for a meeting that is still being processed.
    pub fn render_note_markdown(&self, id: Uuid) -> Result<String, StorageError> {
        let meta = self.load_meta(id)?;
        let transcript = self.load_transcript(id)?;
        let summary = self.load_summary(id)?;
        let mut note = String::new();
        let title = meta.title.clone().unwrap_or_else(|| {
            format!(
                "Meeting on {}",
                meta.started_at.format("%Y-%m-%d %H:%M UTC")
            )
        });
        note.push_str(&format!("# {title}\n\n"));
        note.push_str(&format!(
            "- Started: {}\n",
            meta.started_at.format("%Y-%m-%d %H:%M UTC")
        ));
        if let Some(ended) = meta.ended_at {
            note.push_str(&format!(
                "- Ended: {}\n",
                ended.format("%Y-%m-%d %H:%M UTC")
            ));
        }
        let status = match (meta.state, summary.is_some(), meta.summary_pending) {
            (MeetingState::Recording, _, _) => {
                "Recording was interrupted; recover it from the tray menu to finish processing"
            }
            (_, true, _) => "Complete",
            (_, false, true) => "Summary pending",
            (_, false, false) if meta.managed_pending => "Hosted processing in progress",
            (_, false, false) => "No summary available",
        };
        note.push_str(&format!("- Status: {status}\n\n"));

        note.push_str("## Summary\n\n");
        match &summary {
            Some(summary) if !summary.summary.trim().is_empty() => {
                note.push_str(summary.summary.trim());
                note.push_str("\n\n");
            }
            _ => note.push_str("_No summary yet._\n\n"),
        }
        if let Some(summary) = &summary {
            if !summary.action_items.is_empty() {
                note.push_str("## Action items\n\n");
                for item in &summary.action_items {
                    match item
                        .owner
                        .as_deref()
                        .filter(|owner| !owner.trim().is_empty())
                    {
                        Some(owner) => note.push_str(&format!("- [ ] {} ({owner})\n", item.text)),
                        None => note.push_str(&format!("- [ ] {}\n", item.text)),
                    }
                }
                note.push('\n');
            }
        }
        let moments = &meta.summary_options.flagged_moments;
        if !moments.is_empty() {
            note.push_str("## Flagged moments\n\n");
            for moment in moments {
                let seconds = moment.offset_ms / 1_000;
                let note_text = if moment.note.is_empty() {
                    "(no note)"
                } else {
                    moment.note.as_str()
                };
                note.push_str(&format!(
                    "- {:02}:{:02} {note_text}\n",
                    seconds / 60,
                    seconds % 60
                ));
            }
            note.push('\n');
        }
        if !transcript.is_empty() {
            note.push_str("## Transcript\n\n");
            for segment in transcript.iter().filter(|segment| segment.is_final) {
                note.push_str(&format!(
                    "**{}:** {}\n\n",
                    segment.speaker,
                    segment.text.trim()
                ));
            }
        }
        Ok(note)
    }

    /// Writes `note.md` beside the meeting's data and returns its path, so
    /// "Open Latest Note" opens something a person can read rather than raw
    /// JSON. Regenerated on every call so it never goes stale.
    pub fn write_note_markdown(&self, id: Uuid) -> Result<PathBuf, StorageError> {
        let markdown = self.render_note_markdown(id)?;
        let path = self.meeting_dir(id).join("note.md");
        atomic_write(&path, markdown.as_bytes())?;
        Ok(path)
    }

    pub fn delete_meeting(&self, id: Uuid) -> Result<(), StorageError> {
        let dir = self.meeting_dir(id);
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
        forget_meeting_lock(id);
        Ok(())
    }

    pub fn audio_path(&self, id: Uuid, channel_file: &str) -> PathBuf {
        self.meeting_dir(id).join(channel_file)
    }

    /// Returns the durable byte length for one of the two audio channels
    /// without loading its contents. A channel that was never captured is
    /// treated as empty, matching `read_audio_all`'s legacy behavior.
    pub fn audio_len(&self, id: Uuid, channel_file: &str) -> Result<usize, StorageError> {
        if !matches!(channel_file, MIC_FILE | SPEAKER_FILE) {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid audio channel",
            )));
        }
        let path = self.audio_path(id, channel_file);
        let length = match fs::metadata(path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(StorageError::Io(error)),
        };
        usize::try_from(length).map_err(|_| {
            StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "saved audio is too large for this platform",
            ))
        })
    }

    /// Read the exact byte range captured for a retry job. Only the two
    /// channel files can be addressed; retry metadata is persisted on disk,
    /// so accepting an arbitrary filename here would turn it into a path
    /// traversal primitive.
    pub fn read_audio_range(
        &self,
        id: Uuid,
        channel_file: &str,
        start: usize,
        end: usize,
    ) -> Result<Vec<u8>, StorageError> {
        if !matches!(channel_file, MIC_FILE | SPEAKER_FILE) || end < start {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid audio retry range",
            )));
        }
        let length = end - start;
        let mut file = fs::File::open(self.audio_path(id, channel_file))?;
        if end as u64 > file.metadata()?.len() {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "saved audio is shorter than the retry range",
            )));
        }
        file.seek(SeekFrom::Start(start as u64))?;
        let mut bytes = vec![0u8; length];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    /// Reads one complete durable channel for managed upload or export. The
    /// caller still controls chunking and checksums; this method only exposes
    /// bytes that were already persisted locally.
    pub fn read_audio_all(&self, id: Uuid, channel_file: &str) -> Result<Vec<u8>, StorageError> {
        let path = self.audio_path(id, channel_file);
        if !matches!(channel_file, MIC_FILE | SPEAKER_FILE) {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid audio channel",
            )));
        }
        match fs::read(path) {
            Ok(bytes) => Ok(bytes),
            // A channel that was never captured is empty; any other failure
            // (permissions, a locked file) must not pass for silence.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(StorageError::Io(error)),
        }
    }
}

/// Append-only companion to `transcript.json`; see `MeetingStore::append_transcript_segments_at`.
pub const TRANSCRIPT_LOG_FILE: &str = "transcript.log";

/// Where a saved transcript segment's audio starts: the channel it was heard on and the offset
/// into that channel's recording. Both channel files follow the wall clock (capture fills
/// silence), so offsets from the two channels are comparable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptPosition {
    pub channel: AudioChannel,
    pub audio_ms: u64,
}

impl TranscriptPosition {
    /// Position of `byte_offset` into a PCM16 mono channel recorded at `sample_rate_hz`.
    pub fn from_pcm_offset(channel: AudioChannel, byte_offset: usize, sample_rate_hz: u32) -> Self {
        let samples = (byte_offset / 2) as u64;
        let rate = u64::from(sample_rate_hz.max(1));
        Self {
            channel,
            audio_ms: samples.saturating_mul(1_000) / rate,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TranscriptLogLine {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    segment: Option<TranscriptSegment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel: Option<AudioChannel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audio_ms: Option<u64>,
}

/// Sorts logged segments by audio start, then channel (mic first), then save order. A segment
/// saved without a position keeps its place right after the segment saved before it.
fn order_by_audio_position(
    logged: Vec<(TranscriptSegment, Option<AudioChannel>, Option<u64>)>,
) -> Vec<TranscriptSegment> {
    let mut previous = (0u64, 0u8);
    let mut keyed: Vec<_> = logged
        .into_iter()
        .enumerate()
        .map(|(sequence, (segment, channel, audio_ms))| {
            if let (Some(channel), Some(audio_ms)) = (channel, audio_ms) {
                let rank = match channel {
                    AudioChannel::Mic => 0,
                    AudioChannel::Speaker => 1,
                };
                previous = (audio_ms, rank);
            }
            ((previous.0, previous.1, sequence), segment)
        })
        .collect();
    keyed.sort_by_key(|(key, _)| *key);
    keyed.into_iter().map(|(_, segment)| segment).collect()
}

fn log_ends_with_newline(path: &Path) -> Result<bool, std::io::Error> {
    let mut file = fs::File::open(path)?;
    if file.seek(SeekFrom::End(-1)).is_err() {
        return Ok(true);
    }
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    Ok(last[0] == b'\n')
}

fn remove_if_exists(path: &Path) -> Result<(), std::io::Error> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

pub const MIC_FILE: &str = "mic.pcm";
pub const SPEAKER_FILE: &str = "speaker.pcm";

fn default_sample_rate() -> u32 {
    16_000
}

fn invalid_channel() -> StorageError {
    StorageError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "invalid audio channel",
    ))
}

fn directory_holds_audio(dir: &Path) -> bool {
    [MIC_FILE, SPEAKER_FILE].iter().any(|name| {
        fs::metadata(dir.join(name))
            .map(|metadata| metadata.len() > 0)
            .unwrap_or(false)
    })
}

/// Write-to-temp-then-rename, so a reader never observes a half-written
/// file and a crash mid-write leaves the previous contents intact.
///
/// The rename really is atomic on every platform we ship: `std::fs::rename`
/// is `rename(2)` on Unix and `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`
/// on Windows, both of which replace an existing destination in one step.
/// An earlier version deleted the destination first on Windows, which did
/// the opposite of what it intended — it opened a window where a crash left
/// no `meta.json` at all, losing a meeting's state rather than keeping the
/// older copy.
///
/// The temp name is unique per call (process id + a counter): a fixed
/// `meta.tmp` let two concurrent writers truncate and rename each other's
/// half-written file.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let temp = path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        rename_with_retry(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Renames over `to`, retrying briefly on a sharing violation. On Windows an antivirus scan or the
/// search indexer can hold a freshly written file open for a few milliseconds, and the rename then
/// fails with PermissionDenied although nothing is wrong. Other errors fail immediately.
fn rename_with_retry(from: &Path, to: &Path) -> Result<(), std::io::Error> {
    const ATTEMPTS: u32 = 6;
    let mut attempt = 0;
    loop {
        match fs::rename(from, to) {
            Err(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    && attempt + 1 < ATTEMPTS =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(25 * u64::from(attempt)));
            }
            other => return other,
        }
    }
}

/// Append-only writer for one meeting's two PCM channel files, owned by the
/// single ingest task for that meeting.
///
/// It keeps the files open (no `open()` per audio frame), tracks each file's
/// length itself (no `stat()` per frame) and batches durability: bytes reach
/// the OS on every `append`, so a helper crash loses nothing, while `fsync`
/// runs at most once per interval instead of once per ~10 ms frame. The only
/// window `fsync` batching leaves open is an OS crash or power loss losing up
/// to one interval of the newest audio; the retry path already reports (and
/// recovery tolerates) a cursor that points past the end of a shortened file.
pub struct AudioAppender {
    dir: PathBuf,
    mic: AppendChannel,
    speaker: AppendChannel,
    last_sync: Instant,
}

#[derive(Default)]
struct AppendChannel {
    file: Option<fs::File>,
    len: u64,
    dirty: bool,
}

impl AudioAppender {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            mic: AppendChannel::default(),
            speaker: AppendChannel::default(),
            last_sync: Instant::now(),
        }
    }

    fn channel(&mut self, channel_file: &str) -> Result<&mut AppendChannel, StorageError> {
        match channel_file {
            MIC_FILE => Ok(&mut self.mic),
            SPEAKER_FILE => Ok(&mut self.speaker),
            _ => Err(invalid_channel()),
        }
    }

    /// Appends `pcm16` and returns the file length *before* the append — the
    /// offset at which these bytes start, which the transcription cursor uses.
    pub fn append(&mut self, channel_file: &str, pcm16: &[u8]) -> Result<usize, StorageError> {
        let path = self.dir.join(channel_file);
        let channel = self.channel(channel_file)?;
        if channel.file.is_none() {
            let file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)?;
            let mut len = file.metadata()?.len();
            if len % 2 != 0 {
                // A crash or a failed write left half a PCM16 sample at the
                // end. Appending after it would shift every later sample by
                // one byte and turn the rest of the channel into noise, so
                // drop the dangling byte first.
                len -= 1;
                truncate_file(&path, len)?;
            }
            channel.len = len;
            channel.file = Some(file);
        }
        let start = channel.len;
        let file = channel.file.as_mut().expect("opened above");
        match file.write_all(pcm16) {
            Ok(()) => {
                channel.len = start + pcm16.len() as u64;
                channel.dirty = true;
                Ok(start as usize)
            }
            Err(error) => {
                // A failed write (a full disk) may have landed partially. Cut
                // the file back to the last complete frame so a later append
                // stays sample-aligned, then forget the handle and length so
                // the next append re-reads the true file size.
                channel.file = None;
                if let Err(truncate_error) = truncate_file(&path, start) {
                    tracing::warn!(%truncate_error, "could not trim a partial audio write");
                }
                Err(error.into())
            }
        }
    }

    /// `fsync`s dirty channels if at least `interval` has passed since the
    /// previous flush. Cheap to call after every frame.
    pub fn sync_if_due(&mut self, interval: Duration) -> Result<(), StorageError> {
        if self.last_sync.elapsed() < interval {
            return Ok(());
        }
        self.sync()
    }

    /// Unconditionally makes everything appended so far durable.
    pub fn sync(&mut self) -> Result<(), StorageError> {
        self.last_sync = Instant::now();
        for channel in [&mut self.mic, &mut self.speaker] {
            if !channel.dirty {
                continue;
            }
            if let Some(file) = channel.file.as_ref() {
                file.sync_data()?;
            }
            channel.dirty = false;
        }
        Ok(())
    }
}

/// Cuts a channel file back to `len` bytes. Uses its own write handle: an
/// append-only handle may not truncate on Windows (it lacks `FILE_WRITE_DATA`).
fn truncate_file(path: &Path, len: u64) -> Result<(), std::io::Error> {
    fs::OpenOptions::new().write(true).open(path)?.set_len(len)
}

fn write_transcript_log(file: &mut fs::File, bytes: &[u8]) -> Result<(), std::io::Error> {
    file.write_all(bytes)?;
    #[cfg(test)]
    if tests::FAIL_TRANSCRIPT_LOG_SYNC.with(|fail| fail.replace(false)) {
        return Err(std::io::Error::other(
            "injected transcript log fsync failure",
        ));
    }
    file.sync_data()
}

impl Drop for AudioAppender {
    /// Whoever owns a live capture drops the appender when the capture ends; flush what the
    /// batching has not yet made durable. Best effort: there is nobody left to report to.
    fn drop(&mut self) {
        let _ = self.sync();
    }
}

pub fn is_valid_root(path: &Path) -> bool {
    path.is_dir() || !path.exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    thread_local! {
        /// Makes the next transcript log append fail after its bytes were written.
        pub(super) static FAIL_TRANSCRIPT_LOG_SYNC: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    fn temp_store() -> (tempfile::TempDir, MeetingStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingStore::new(dir.path()).unwrap();
        (dir, store)
    }

    #[test]
    fn older_meeting_metadata_defaults_workspace_import_to_false() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        let path = store.meeting_dir(id).join("meta.json");
        let mut meta: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        meta.as_object_mut().unwrap().remove("workspace_import");
        fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();

        assert!(!store.load_meta(id).unwrap().workspace_import);
        assert!(store
            .load_meta(id)
            .unwrap()
            .workspace_source_updated_at
            .is_none());
    }

    #[test]
    fn workspace_import_refresh_updates_newer_web_versions_only() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        let source_version = Utc::now();
        let imported = |updated_at, title: &str, text: &str, summary| ImportedMeetingNote {
            id,
            workspace_import: true,
            workspace_source_updated_at: Some(updated_at),
            workspace_source_id: Some("https://notes.example.test/workspace-1".into()),
            title: title.into(),
            started_at: source_version,
            ended_at: Some(source_version + Duration::minutes(30)),
            extension_source_status: "complete".into(),
            mode: MeetingMode::General,
            transcript: vec![TranscriptSegment {
                speaker: "you".into(),
                text: text.into(),
                is_final: true,
                timestamp: None,
            }],
            summary,
        };

        assert_eq!(
            store
                .refresh_workspace_import(imported(
                    source_version,
                    "Initial title",
                    "Original text",
                    Some(Summary {
                        summary: "Original summary".into(),
                        action_items: vec![],
                    }),
                ))
                .unwrap(),
            WorkspaceImportOutcome::Created
        );
        assert_eq!(
            store
                .refresh_workspace_import(imported(
                    source_version - Duration::seconds(1),
                    "Stale title",
                    "Stale text",
                    None,
                ))
                .unwrap(),
            WorkspaceImportOutcome::Unchanged
        );

        let next_version = source_version + Duration::seconds(1);
        assert_eq!(
            store
                .refresh_workspace_import(imported(
                    next_version,
                    "Updated title",
                    "Updated text",
                    None,
                ))
                .unwrap(),
            WorkspaceImportOutcome::Updated
        );
        let meta = store.load_meta(id).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Updated title"));
        assert_eq!(meta.workspace_source_updated_at, Some(next_version));
        assert_eq!(store.load_transcript(id).unwrap()[0].text, "Updated text");
        assert!(store.load_summary(id).unwrap().is_none());

        let mut other_workspace = imported(
            next_version + Duration::seconds(1),
            "Other workspace title",
            "Other workspace text",
            None,
        );
        other_workspace.workspace_source_id =
            Some("https://other.example.test/workspace-workspace-1".into());
        assert_eq!(
            store.refresh_workspace_import(other_workspace).unwrap(),
            WorkspaceImportOutcome::PreservedLocalNote
        );
        assert_eq!(store.load_transcript(id).unwrap()[0].text, "Updated text");
    }

    #[test]
    fn hosted_notes_follow_the_workspace_without_being_reported_as_conflicts() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        let started_at = Utc::now();
        store.create_meeting(id, started_at).unwrap();
        store
            .update_meta(id, |meta| {
                meta.state = MeetingState::Processed;
                meta.managed_workspace_id = Some("ws-1".into());
                meta.managed_account_id = Some("acct-1".into());
                Ok(())
            })
            .unwrap();
        let note = |updated_at, title: &str, text: &str, source: &str| ImportedMeetingNote {
            id,
            workspace_import: true,
            workspace_source_updated_at: Some(updated_at),
            workspace_source_id: Some(source.into()),
            title: title.into(),
            started_at,
            ended_at: Some(started_at + Duration::minutes(5)),
            extension_source_status: "complete".into(),
            mode: MeetingMode::General,
            transcript: vec![TranscriptSegment {
                speaker: "you".into(),
                text: text.into(),
                is_final: true,
                timestamp: None,
            }],
            summary: Some(Summary {
                summary: text.into(),
                action_items: vec![],
            }),
        };
        let source = "https://notes.example.test/workspace/ws-1";
        let v1 = started_at + Duration::seconds(10);

        // First sight of the workspace copy applies it without calling it a conflict.
        assert_eq!(
            store
                .refresh_workspace_import(note(v1, "Edited on the web", "Web text", source))
                .unwrap(),
            WorkspaceImportOutcome::Updated
        );
        assert_eq!(store.load_transcript(id).unwrap()[0].text, "Web text");
        let meta = store.load_meta(id).unwrap();
        assert!(
            !meta.workspace_import,
            "audio-owning notes stay desktop-owned"
        );
        assert_eq!(meta.workspace_source_updated_at, Some(v1));

        // Same or older versions change nothing; newer ones apply.
        assert_eq!(
            store
                .refresh_workspace_import(note(v1, "Edited on the web", "Web text", source))
                .unwrap(),
            WorkspaceImportOutcome::Unchanged
        );
        assert_eq!(
            store
                .refresh_workspace_import(note(
                    v1 + Duration::seconds(5),
                    "Again",
                    "Newer text",
                    source
                ))
                .unwrap(),
            WorkspaceImportOutcome::Updated
        );

        // A different workspace can never overwrite it.
        assert_eq!(
            store
                .refresh_workspace_import(note(
                    v1 + Duration::seconds(30),
                    "Other",
                    "Other text",
                    "https://notes.example.test/workspace/ws-2"
                ))
                .unwrap(),
            WorkspaceImportOutcome::PreservedLocalNote
        );
        assert_eq!(store.load_transcript(id).unwrap()[0].text, "Newer text");

        // Still processing: leave the local note alone and do not flag a conflict.
        store
            .update_meta(id, |meta| {
                meta.managed_pending = true;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            store
                .refresh_workspace_import(note(
                    v1 + Duration::seconds(60),
                    "Mid-job",
                    "Mid text",
                    source
                ))
                .unwrap(),
            WorkspaceImportOutcome::Unchanged
        );
        assert_eq!(store.load_transcript(id).unwrap()[0].text, "Newer text");
    }

    #[test]
    fn workspace_refresh_never_replaces_a_desktop_owned_note() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        let started_at = Utc::now();
        store.create_meeting(id, started_at).unwrap();
        store
            .append_transcript_segment(
                id,
                &TranscriptSegment {
                    speaker: "you".into(),
                    text: "Desktop original".into(),
                    is_final: true,
                    timestamp: None,
                },
            )
            .unwrap();

        let outcome = store
            .refresh_workspace_import(ImportedMeetingNote {
                id,
                workspace_import: true,
                workspace_source_updated_at: Some(started_at + Duration::seconds(1)),
                workspace_source_id: Some("https://notes.example.test/workspace-1".into()),
                title: "Remote replacement".into(),
                started_at,
                ended_at: Some(started_at + Duration::minutes(10)),
                extension_source_status: "complete".into(),
                mode: MeetingMode::General,
                transcript: vec![],
                summary: None,
            })
            .unwrap();

        assert_eq!(outcome, WorkspaceImportOutcome::PreservedLocalNote);
        assert_eq!(
            store.load_transcript(id).unwrap()[0].text,
            "Desktop original"
        );
        assert_eq!(store.load_meta(id).unwrap().title, None);
    }

    fn flag(offset_ms: u64, note: &str, position_percent: Option<u8>) -> FlaggedMoment {
        FlaggedMoment {
            offset_ms,
            note: note.into(),
            position_percent,
        }
    }

    #[test]
    fn flagged_moments_are_stored_with_their_position_and_bounded() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        let started = Utc::now();
        store.create_meeting(id, started).unwrap();
        let now = started + Duration::milliseconds(10_000);
        let long_note = "x".repeat(1_000);

        store
            .mark_flagged_moments(
                id,
                &[
                    flag(2_500, "  pricing  ", None),
                    flag(25_000, &long_note, None),
                    flag(5_000, "", None),
                    flag(1_000, "measured by the extension", Some(80)),
                ],
                now,
            )
            .unwrap();

        let moments = store.load_meta(id).unwrap().summary_options.flagged_moments;
        assert_eq!(moments.len(), 4);
        assert_eq!(moments[3].position_percent, Some(80));
        assert_eq!(moments[0].note, "pricing");
        assert_eq!(moments[0].position_percent, Some(25));
        // A flag past the recorded length clamps rather than overflowing 100%.
        assert_eq!(moments[1].position_percent, Some(100));
        assert_eq!(moments[1].note.chars().count(), 280);
        assert_eq!(moments[2].position_percent, Some(50));
    }

    #[test]
    fn at_most_two_hundred_flagged_moments_are_kept() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        let many: Vec<FlaggedMoment> = (0..500).map(|i| flag(i, "n", None)).collect();

        store.mark_flagged_moments(id, &many, Utc::now()).unwrap();

        assert_eq!(
            store
                .load_meta(id)
                .unwrap()
                .summary_options
                .flagged_moments
                .len(),
            200
        );
    }

    #[test]
    fn creates_and_loads_meeting_meta() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        let now = Utc::now();
        store.create_meeting(id, now).unwrap();

        let meta = store.load_meta(id).unwrap();
        assert_eq!(meta.id, id);
        assert_eq!(meta.state, MeetingState::Recording);
        assert!(meta.ended_at.is_none());
    }

    #[test]
    fn appends_audio_across_multiple_calls_without_truncating() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();

        store.append_audio(id, MIC_FILE, &[1, 2, 3, 4]).unwrap();
        store.append_audio(id, MIC_FILE, &[5, 6]).unwrap();

        let bytes = fs::read(store.audio_path(id, MIC_FILE)).unwrap();
        assert_eq!(bytes, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn mic_and_speaker_channels_stay_in_separate_files() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();

        store.append_audio(id, MIC_FILE, &[1]).unwrap();
        store.append_audio(id, SPEAKER_FILE, &[2]).unwrap();

        assert_eq!(fs::read(store.audio_path(id, MIC_FILE)).unwrap(), vec![1]);
        assert_eq!(
            fs::read(store.audio_path(id, SPEAKER_FILE)).unwrap(),
            vec![2]
        );
    }

    #[test]
    fn imported_extension_audio_keeps_channels_and_never_overwrites_existing_notes() {
        let (dir, store) = temp_store();
        let mic_path = dir.path().join("source-mic.pcm");
        let speaker_path = dir.path().join("source-speaker.pcm");
        fs::write(&mic_path, [1, 2, 3, 4]).unwrap();
        fs::write(&speaker_path, [5, 6]).unwrap();
        let id = Uuid::new_v4();
        let note = ImportedMeetingNote {
            id,
            workspace_import: false,
            workspace_source_updated_at: None,
            workspace_source_id: None,
            title: "Imported meeting".into(),
            started_at: Utc::now(),
            ended_at: None,
            extension_source_status: "error".into(),
            mode: MeetingMode::General,
            transcript: vec![],
            summary: None,
        };

        assert!(store
            .import_note_with_audio(note.clone(), Some(&mic_path), Some(&speaker_path), 48_000)
            .unwrap());
        assert!(!store
            .import_note_with_audio(note, Some(&speaker_path), Some(&mic_path), 48_000)
            .unwrap());
        let meta = store.load_meta(id).unwrap();
        assert_eq!(meta.state, MeetingState::Processed);
        assert!(!meta.text_only_import);
        assert_eq!(meta.extension_source_status.as_deref(), Some("error"));
        assert_eq!(meta.mic_sample_rate_hz, 48_000);
        assert_eq!(meta.speaker_sample_rate_hz, 48_000);
        assert_eq!(
            fs::read(store.audio_path(id, MIC_FILE)).unwrap(),
            [1, 2, 3, 4]
        );
        assert_eq!(
            fs::read(store.audio_path(id, SPEAKER_FILE)).unwrap(),
            [5, 6]
        );
    }

    #[test]
    fn reprocessing_imported_audio_creates_an_idempotent_copy_and_preserves_source_notes() {
        let (dir, store) = temp_store();
        let mic_path = dir.path().join("source-mic.pcm");
        let speaker_path = dir.path().join("source-speaker.pcm");
        fs::write(&mic_path, [1, 2, 3, 4]).unwrap();
        fs::write(&speaker_path, [5, 6]).unwrap();
        let source_id = Uuid::new_v4();
        let source_transcript = vec![TranscriptSegment {
            speaker: "you".into(),
            text: "Original extension transcript".into(),
            is_final: true,
            timestamp: Some(Utc::now().to_rfc3339()),
        }];
        let source_summary = Summary {
            summary: "Original extension summary".into(),
            action_items: vec![],
        };
        store
            .import_note_with_audio(
                ImportedMeetingNote {
                    id: source_id,
                    workspace_import: false,
                    workspace_source_updated_at: None,
                    workspace_source_id: None,
                    title: "Imported meeting".into(),
                    started_at: Utc::now(),
                    ended_at: None,
                    extension_source_status: "processing".into(),
                    mode: MeetingMode::General,
                    transcript: source_transcript.clone(),
                    summary: Some(source_summary.clone()),
                },
                Some(&mic_path),
                Some(&speaker_path),
                48_000,
            )
            .unwrap();

        let copy_id = store
            .create_extension_audio_reprocess_copy(source_id)
            .unwrap();
        assert_ne!(copy_id, source_id);
        assert_eq!(
            store
                .create_extension_audio_reprocess_copy(source_id)
                .unwrap(),
            copy_id
        );
        assert_eq!(store.load_transcript(source_id).unwrap(), source_transcript);
        assert_eq!(store.load_summary(source_id).unwrap(), Some(source_summary));
        assert!(store.load_transcript(copy_id).unwrap().is_empty());
        assert!(store.load_summary(copy_id).unwrap().is_none());
        let copy = store.load_meta(copy_id).unwrap();
        assert_eq!(copy.state, MeetingState::Recording);
        assert_eq!(copy.reprocessed_from, Some(source_id));
        assert_eq!(copy.transcribed_mic_bytes, 0);
        assert_eq!(copy.transcribed_speaker_bytes, 0);
        assert_eq!(
            fs::read(store.audio_path(copy_id, MIC_FILE)).unwrap(),
            [1, 2, 3, 4]
        );
        assert_eq!(
            fs::read(store.audio_path(copy_id, SPEAKER_FILE)).unwrap(),
            [5, 6]
        );
        assert_eq!(
            fs::read(store.audio_path(source_id, MIC_FILE)).unwrap(),
            [1, 2, 3, 4]
        );
        assert_eq!(
            fs::read(store.audio_path(source_id, SPEAKER_FILE)).unwrap(),
            [5, 6]
        );
    }

    #[test]
    fn audio_len_reads_metadata_without_loading_the_channel() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();

        store.append_audio(id, MIC_FILE, &[1, 2, 3, 4]).unwrap();

        assert_eq!(store.audio_len(id, MIC_FILE).unwrap(), 4);
        assert_eq!(store.audio_len(id, SPEAKER_FILE).unwrap(), 0);
        assert!(store.audio_len(id, "meta.json").is_err());
    }

    #[test]
    fn a_hosted_pending_recording_can_be_released_to_the_local_pipeline() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingStore::new(dir.path()).unwrap();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        store.set_managed_job_id(id, "job-1").unwrap();
        store
            .set_managed_upload_progress(id, "upload-1", 3)
            .unwrap();

        store.release_managed_to_local(id).unwrap();

        let meta = store.load_meta(id).unwrap();
        assert!(!meta.managed_pending);
        assert_eq!(meta.managed_job_id, None);
        assert_eq!(meta.managed_upload_id, None);
        assert_eq!(meta.managed_next_chunk, 0);
    }

    #[test]
    fn managed_pending_identity_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingStore::new(dir.path()).unwrap();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();

        store
            .mark_managed_pending_for_identity(id, "account-1", "workspace-1")
            .unwrap();

        let reopened = MeetingStore::new(dir.path()).unwrap();
        let meta = reopened.load_meta(id).unwrap();
        assert_eq!(meta.managed_account_id.as_deref(), Some("account-1"));
        assert_eq!(meta.managed_workspace_id.as_deref(), Some("workspace-1"));
    }

    #[test]
    fn restarting_a_stopped_meeting_makes_it_recoverable_again() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        let start = Utc::now();
        store.create_meeting(id, start).unwrap();
        store
            .mark_stopped(id, start + Duration::minutes(5))
            .unwrap();

        store
            .create_or_resume_meeting_with_options(
                id,
                start,
                MeetingMode::General,
                SummaryOptions::default(),
            )
            .unwrap();

        let meta = store.load_meta(id).unwrap();
        assert_eq!(meta.state, MeetingState::Recording);
        assert!(meta.ended_at.is_none());
    }

    #[test]
    fn rename_with_retry_replaces_an_existing_file_and_reports_real_failures() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from.tmp");
        let to = dir.path().join("to.json");
        fs::write(&from, b"new").unwrap();
        fs::write(&to, b"old").unwrap();
        rename_with_retry(&from, &to).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"new");

        let missing = dir.path().join("missing.tmp");
        let error = rename_with_retry(&missing, &to).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn mark_stopped_transitions_state_and_sets_ended_at() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        let start = Utc::now();
        store.create_meeting(id, start).unwrap();

        let end = start + Duration::minutes(45);
        store.mark_stopped(id, end).unwrap();

        let meta = store.load_meta(id).unwrap();
        assert_eq!(meta.state, MeetingState::Stopped);
        assert_eq!(meta.ended_at, Some(end));
    }

    /// A finished meeting whose processing gave up: saved audio, a partial transcript, no notes.
    fn gave_up_meeting(store: &MeetingStore) -> (Uuid, DateTime<Utc>) {
        let id = Uuid::new_v4();
        let start = Utc::now() - Duration::hours(1);
        store.create_meeting(id, start).unwrap();
        store.append_audio(id, MIC_FILE, &[1, 0, 2, 0]).unwrap();
        store.append_audio(id, SPEAKER_FILE, &[3, 0]).unwrap();
        store
            .append_transcript_segment(
                id,
                &TranscriptSegment {
                    speaker: "you".into(),
                    text: "partial".into(),
                    is_final: true,
                    timestamp: None,
                },
            )
            .unwrap();
        store.mark_audio_transcribed(id, MIC_FILE, 4).unwrap();
        let end = start + Duration::minutes(30);
        store.mark_stopped(id, end).unwrap();
        (id, end)
    }

    #[test]
    fn notes_retry_is_offered_only_for_finished_desktop_audio_without_notes() {
        let (_dir, store) = temp_store();
        let (id, _) = gave_up_meeting(&store);
        let meta = store.load_meta(id).unwrap();
        assert_eq!(notes_retry_refusal(&meta, false, true), None);
        assert_eq!(store.notes_retry_refusal(id).unwrap(), None);

        let refused = |change: fn(&mut MeetingMeta), summary: bool, audio: bool| {
            let mut meta = meta.clone();
            change(&mut meta);
            notes_retry_refusal(&meta, summary, audio)
        };
        assert_eq!(
            refused(|_| {}, true, true),
            Some(NotesRetryRefusal::HasNotes)
        );
        assert_eq!(
            refused(|_| {}, false, false),
            Some(NotesRetryRefusal::NoSavedAudio)
        );
        assert_eq!(
            refused(|meta| meta.state = MeetingState::Recording, false, true),
            Some(NotesRetryRefusal::NotFinished)
        );
        assert_eq!(
            refused(|meta| meta.summary_pending = true, false, true),
            Some(NotesRetryRefusal::StillProcessing)
        );
        assert_eq!(
            refused(|meta| meta.managed_pending = true, false, true),
            Some(NotesRetryRefusal::StillProcessing)
        );
        assert_eq!(
            refused(|meta| meta.text_only_import = true, false, true),
            Some(NotesRetryRefusal::TextOnlyImport)
        );
        assert_eq!(
            refused(|meta| meta.workspace_import = true, false, true),
            Some(NotesRetryRefusal::TextOnlyImport)
        );
        assert_eq!(
            refused(
                |meta| meta.extension_source_status = Some("saved".into()),
                false,
                true
            ),
            Some(NotesRetryRefusal::ImportedExtensionAudio)
        );
        // A desktop copy made from imported extension audio is an ordinary desktop meeting.
        assert_eq!(
            refused(
                |meta| {
                    meta.extension_source_status = Some("saved".into());
                    meta.reprocessed_from = Some(Uuid::new_v4());
                },
                false,
                true
            ),
            None
        );
    }

    #[test]
    fn preparing_a_notes_retry_resets_the_transcript_in_place_and_keeps_the_audio() {
        let (_dir, store) = temp_store();
        let (id, end) = gave_up_meeting(&store);
        let mic_before = fs::read(store.audio_path(id, MIC_FILE)).unwrap();
        let speaker_before = fs::read(store.audio_path(id, SPEAKER_FILE)).unwrap();

        store.prepare_notes_retry(id).unwrap();

        let meta = store.load_meta(id).unwrap();
        assert_eq!(meta.id, id);
        assert_eq!(meta.state, MeetingState::Recording);
        assert_eq!(meta.transcribed_mic_bytes, 0);
        assert_eq!(meta.transcribed_speaker_bytes, 0);
        assert_eq!(meta.ended_at, Some(end));
        assert!(store.load_transcript(id).unwrap().is_empty());
        assert!(!store.meeting_dir(id).join(TRANSCRIPT_LOG_FILE).exists());
        assert_eq!(
            fs::read(store.audio_path(id, MIC_FILE)).unwrap(),
            mic_before
        );
        assert_eq!(
            fs::read(store.audio_path(id, SPEAKER_FILE)).unwrap(),
            speaker_before
        );
        // Prepared once, it is no longer eligible: a second concurrent request is refused.
        assert!(matches!(
            store.prepare_notes_retry(id),
            Err(StorageError::NotesRetryRefused(
                NotesRetryRefusal::NotFinished
            ))
        ));
    }

    #[test]
    fn a_refused_notes_retry_changes_nothing() {
        let (_dir, store) = temp_store();
        let (id, _) = gave_up_meeting(&store);
        store
            .write_summary(
                id,
                &Summary {
                    summary: "done".into(),
                    action_items: vec![],
                },
            )
            .unwrap();

        assert!(matches!(
            store.prepare_notes_retry(id),
            Err(StorageError::NotesRetryRefused(NotesRetryRefusal::HasNotes))
        ));
        assert_eq!(store.load_transcript(id).unwrap().len(), 1);
        assert_eq!(store.load_meta(id).unwrap().transcribed_mic_bytes, 4);
    }

    #[test]
    fn managed_processing_state_survives_upload_and_completion_transitions() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();

        store.mark_managed_pending(id).unwrap();
        store.set_managed_job_id(id, "job-123").unwrap();
        let pending = store.load_meta(id).unwrap();
        assert!(pending.managed_pending);
        assert_eq!(pending.managed_job_id.as_deref(), Some("job-123"));

        store.mark_managed_complete(id).unwrap();
        let complete = store.load_meta(id).unwrap();
        assert!(!complete.managed_pending);
        assert_eq!(complete.managed_job_id.as_deref(), Some("job-123"));
    }

    #[test]
    fn failed_managed_job_cursor_can_be_cleared_without_losing_pending_upload() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        store.mark_managed_pending(id).unwrap();
        store.set_managed_job_id(id, "failed-job").unwrap();

        store.clear_managed_job_id(id).unwrap();
        let meta = store.load_meta(id).unwrap();
        assert!(meta.managed_pending);
        assert!(meta.managed_job_id.is_none());
    }

    #[test]
    fn managed_upload_progress_survives_restart_and_keeps_the_next_chunk_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingStore::new(dir.path()).unwrap();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        store.mark_managed_pending(id).unwrap();
        store
            .set_managed_upload_progress(id, "upload-123", 7)
            .unwrap();

        let reopened = MeetingStore::new(dir.path()).unwrap();
        let meta = reopened.load_meta(id).unwrap();
        assert!(meta.managed_pending);
        assert_eq!(meta.managed_upload_id.as_deref(), Some("upload-123"));
        assert_eq!(meta.managed_next_chunk, 7);
    }

    #[test]
    fn old_metadata_without_managed_upload_fields_still_loads_as_local_state() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();

        let path = store.meeting_dir(id).join("meta.json");
        let mut old_meta: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let object = old_meta.as_object_mut().unwrap();
        object.remove("managed_pending");
        object.remove("managed_job_id");
        object.remove("managed_upload_id");
        object.remove("managed_next_chunk");
        fs::write(&path, serde_json::to_vec(&old_meta).unwrap()).unwrap();

        let loaded = store.load_meta(id).unwrap();
        assert!(!loaded.managed_pending);
        assert!(loaded.managed_job_id.is_none());
        assert!(loaded.managed_upload_id.is_none());
        assert_eq!(loaded.managed_next_chunk, 0);
    }

    #[test]
    fn find_interrupted_meetings_only_returns_recording_state() {
        let (_dir, store) = temp_store();
        let interrupted_id = Uuid::new_v4();
        let stopped_id = Uuid::new_v4();
        store.create_meeting(interrupted_id, Utc::now()).unwrap();
        store.create_meeting(stopped_id, Utc::now()).unwrap();
        store.mark_stopped(stopped_id, Utc::now()).unwrap();

        let interrupted = store.find_interrupted_meetings().unwrap();
        assert_eq!(interrupted.len(), 1);
        assert_eq!(interrupted[0].id, interrupted_id);
    }

    #[test]
    fn find_interrupted_meetings_is_empty_when_no_meetings_exist() {
        let (_dir, store) = temp_store();
        assert!(store.find_interrupted_meetings().unwrap().is_empty());
    }

    #[test]
    fn transcript_segments_accumulate_in_order() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();

        store
            .append_transcript_segment(
                id,
                &TranscriptSegment {
                    speaker: "you".into(),
                    text: "first".into(),
                    is_final: true,
                    timestamp: None,
                },
            )
            .unwrap();
        store
            .append_transcript_segment(
                id,
                &TranscriptSegment {
                    speaker: "them".into(),
                    text: "second".into(),
                    is_final: true,
                    timestamp: None,
                },
            )
            .unwrap();

        let transcript = store.load_transcript(id).unwrap();
        assert_eq!(transcript.len(), 2);
        assert_eq!(transcript[0].text, "first");
        assert_eq!(transcript[1].text, "second");
    }

    #[test]
    fn loading_meta_for_unknown_meeting_is_not_found() {
        let (_dir, store) = temp_store();
        let err = store.load_meta(Uuid::new_v4()).unwrap_err();
        assert!(matches!(err, StorageError::NotFound(_)));
    }

    #[test]
    fn reads_only_the_requested_audio_range() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        store.append_audio(id, MIC_FILE, &[1, 2, 3, 4, 5]).unwrap();

        assert_eq!(
            store.read_audio_range(id, MIC_FILE, 1, 4).unwrap(),
            vec![2, 3, 4]
        );
    }

    #[test]
    fn rejects_an_arbitrary_retry_filename() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();

        assert!(store.read_audio_range(id, "../meta.json", 0, 1).is_err());
    }

    #[test]
    fn excludes_active_recordings_from_recovery_scan() {
        let (_dir, store) = temp_store();
        let active_id = Uuid::new_v4();
        let interrupted_id = Uuid::new_v4();
        store.create_meeting(active_id, Utc::now()).unwrap();
        store.create_meeting(interrupted_id, Utc::now()).unwrap();

        let excluded = std::collections::HashSet::from([active_id]);
        let recoverable = store
            .find_interrupted_meetings_excluding(&excluded)
            .unwrap();

        assert_eq!(
            recoverable.iter().map(|meta| meta.id).collect::<Vec<_>>(),
            vec![interrupted_id]
        );
    }

    #[test]
    fn deleting_a_meeting_removes_raw_audio_and_metadata() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        store.append_audio(id, MIC_FILE, &[1, 2, 3]).unwrap();

        store.delete_meeting(id).unwrap();

        assert!(store.load_meta(id).is_err());
        assert!(!store.audio_path(id, MIC_FILE).exists());
    }

    #[test]
    fn summaries_are_persisted_for_tray_and_restart_access() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        let summary = Summary {
            summary: "A concise note".into(),
            action_items: vec![],
        };

        store.write_summary(id, &summary).unwrap();

        assert_eq!(store.load_summary(id).unwrap(), Some(summary));
    }

    #[test]
    fn storage_failures_map_to_specific_error_codes() {
        use crate::native_messaging::ErrorCode;
        let full = StorageError::Io(std::io::Error::from(std::io::ErrorKind::StorageFull));
        assert_eq!(full.error_code(), ErrorCode::DiskFull);
        let denied = StorageError::Io(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert_eq!(denied.error_code(), ErrorCode::StorageError);
        assert_eq!(
            StorageError::NotFound(Uuid::new_v4()).error_code(),
            ErrorCode::StorageError
        );
    }

    #[test]
    fn repeated_scans_reflect_meta_changes_corruption_and_deletion() {
        let (dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        let scan = store.scan_meetings().unwrap();
        assert_eq!(scan.readable[0].title, None);

        // A write through a clone (as the pipeline task does) is seen by the
        // next scan, not served from the cache.
        store.clone().set_title(id, "Planning").unwrap();
        let scan = store.scan_meetings().unwrap();
        assert_eq!(scan.readable[0].title.as_deref(), Some("Planning"));

        // An external edit that corrupts the file is reported, not hidden.
        let meta_path = dir
            .path()
            .join("meetings")
            .join(id.to_string())
            .join("meta.json");
        fs::write(&meta_path, b"{ not json").unwrap();
        let scan = store.scan_meetings().unwrap();
        assert!(scan.readable.is_empty());
        assert_eq!(scan.unreadable.len(), 1);

        // A deleted meeting leaves both the scan and the cache.
        fs::remove_dir_all(meta_path.parent().unwrap()).unwrap();
        let scan = store.scan_meetings().unwrap();
        assert!(scan.readable.is_empty() && scan.unreadable.is_empty());
        assert!(store.meta_cache.lock().unwrap().is_empty());
    }

    #[test]
    fn one_unreadable_meta_does_not_hide_the_other_recoverable_recordings() {
        let (dir, store) = temp_store();
        let good_a = Uuid::new_v4();
        let good_b = Uuid::new_v4();
        store.create_meeting(good_a, Utc::now()).unwrap();
        store.create_meeting(good_b, Utc::now()).unwrap();

        let corrupt = Uuid::new_v4();
        let corrupt_dir = dir.path().join("meetings").join(corrupt.to_string());
        fs::create_dir_all(&corrupt_dir).unwrap();
        fs::write(corrupt_dir.join("meta.json"), b"{ not json").unwrap();
        fs::write(corrupt_dir.join(MIC_FILE), [1, 2, 3, 4]).unwrap();

        let orphan = Uuid::new_v4();
        let orphan_dir = dir.path().join("meetings").join(orphan.to_string());
        fs::create_dir_all(&orphan_dir).unwrap();
        fs::write(orphan_dir.join(SPEAKER_FILE), [9, 9]).unwrap();

        // An empty shell directory is not a recording.
        fs::create_dir_all(dir.path().join("meetings").join(Uuid::new_v4().to_string())).unwrap();

        let interrupted = store.find_interrupted_meetings().unwrap();
        let ids: Vec<Uuid> = interrupted.iter().map(|meta| meta.id).collect();
        assert!(ids.contains(&good_a) && ids.contains(&good_b));
        assert_eq!(ids.len(), 2);

        let scan = store.scan_meetings().unwrap();
        assert_eq!(scan.readable.len(), 2);
        let bad: Vec<Option<Uuid>> = scan.unreadable.iter().map(|item| item.meeting_id).collect();
        assert_eq!(scan.unreadable.len(), 2);
        assert!(bad.contains(&Some(corrupt)) && bad.contains(&Some(orphan)));
    }

    #[test]
    fn concurrent_meta_updates_never_lose_each_others_changes() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();

        let rates = store.clone();
        let cursor = store.clone();
        let sample_rate = std::thread::spawn(move || {
            for i in 0..200u32 {
                rates
                    .mark_audio_sample_rate(id, MIC_FILE, 8_000 + (i % 2) * 8_000)
                    .unwrap();
            }
            rates.mark_audio_sample_rate(id, MIC_FILE, 48_000).unwrap();
        });
        let transcribed = std::thread::spawn(move || {
            for end in 1..=200usize {
                cursor
                    .mark_audio_transcribed(id, MIC_FILE, end * 100)
                    .unwrap();
            }
        });
        sample_rate.join().unwrap();
        transcribed.join().unwrap();

        let meta = store.load_meta(id).unwrap();
        assert_eq!(meta.mic_sample_rate_hz, 48_000);
        assert_eq!(meta.transcribed_mic_bytes, 20_000);
    }

    #[test]
    fn unchanged_sample_rate_does_not_rewrite_meta() {
        let (dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        store.mark_audio_sample_rate(id, MIC_FILE, 48_000).unwrap();
        let meta_path = dir
            .path()
            .join("meetings")
            .join(id.to_string())
            .join("meta.json");
        let before = fs::metadata(&meta_path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        store.mark_audio_sample_rate(id, MIC_FILE, 48_000).unwrap();
        assert_eq!(
            fs::metadata(&meta_path).unwrap().modified().unwrap(),
            before
        );
    }

    #[test]
    fn atomic_writes_use_unique_temp_files_and_leave_none_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.json");
        let threads: Vec<_> = (0..8)
            .map(|worker| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for round in 0..50 {
                        let body = format!("{{\"worker\":{worker},\"round\":{round}}}");
                        atomic_write(&path, body.as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        // Whatever won the last rename, it is one writer's complete document.
        let value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(value.get("worker").is_some());
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files leaked: {leftovers:?}");
    }

    #[test]
    fn audio_appender_tracks_offsets_and_batches_durability() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        let mut appender = store.open_audio_appender(id);

        assert_eq!(appender.append(MIC_FILE, &[1, 2, 3, 4]).unwrap(), 0);
        assert_eq!(appender.append(MIC_FILE, &[5, 6]).unwrap(), 4);
        assert_eq!(appender.append(SPEAKER_FILE, &[7, 8]).unwrap(), 0);
        // Not yet due: the flush is skipped, but the bytes are already with
        // the OS and visible to readers.
        appender
            .sync_if_due(std::time::Duration::from_secs(3_600))
            .unwrap();
        assert_eq!(store.audio_len(id, MIC_FILE).unwrap(), 6);
        appender.sync().unwrap();
        assert_eq!(
            store.read_audio_range(id, MIC_FILE, 0, 6).unwrap(),
            vec![1, 2, 3, 4, 5, 6]
        );
        assert!(appender.append("meta.json", &[1]).is_err());

        // A second appender (a resumed capture) continues at the file's end.
        let mut resumed = store.open_audio_appender(id);
        assert_eq!(resumed.append(MIC_FILE, &[9]).unwrap(), 6);
    }

    #[test]
    fn audio_appender_drops_a_dangling_half_sample_before_resuming() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        // A crash mid-write left 2 complete samples plus one stray byte.
        fs::write(store.audio_path(id, MIC_FILE), [1, 2, 3, 4, 5]).unwrap();

        let mut resumed = store.open_audio_appender(id);
        assert_eq!(resumed.append(MIC_FILE, &[6, 7]).unwrap(), 4);
        resumed.sync().unwrap();
        assert_eq!(
            store.read_audio_range(id, MIC_FILE, 0, 6).unwrap(),
            vec![1, 2, 3, 4, 6, 7],
            "new samples must start on a sample boundary"
        );
    }

    #[test]
    fn read_audio_all_treats_only_a_missing_channel_as_empty() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        assert!(store.read_audio_all(id, MIC_FILE).unwrap().is_empty());
        // A directory where the file should be is unreadable, not silence.
        fs::create_dir(store.audio_path(id, SPEAKER_FILE)).unwrap();
        assert!(store.read_audio_all(id, SPEAKER_FILE).is_err());
    }

    #[test]
    fn interrupted_meetings_can_be_reopened_after_a_shutdown_ran_out_of_time() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        store.mark_stopped(id, Utc::now()).unwrap();
        assert!(store.find_interrupted_meetings().unwrap().is_empty());
        store.mark_interrupted(id).unwrap();
        let meta = store.load_meta(id).unwrap();
        assert_eq!(meta.state, MeetingState::Recording);
        assert!(meta.ended_at.is_none());
        assert_eq!(store.find_interrupted_meetings().unwrap().len(), 1);
    }

    #[test]
    fn note_markdown_is_readable_and_honest_about_missing_pieces() {
        let (dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        store.set_title(id, "Roadmap sync").unwrap();
        store.mark_stopped(id, Utc::now()).unwrap();
        store.mark_summary_pending(id).unwrap();

        let pending = store.render_note_markdown(id).unwrap();
        assert!(pending.starts_with("# Roadmap sync\n"));
        assert!(pending.contains("Status: Summary pending"));
        assert!(pending.contains("_No summary yet._"));
        assert!(!pending.contains("## Transcript"));

        store
            .append_transcript_segments(
                id,
                &[
                    TranscriptSegment {
                        speaker: "You".into(),
                        text: " Ship it. ".into(),
                        is_final: true,
                        timestamp: None,
                    },
                    TranscriptSegment {
                        speaker: "Them".into(),
                        text: "partial".into(),
                        is_final: false,
                        timestamp: None,
                    },
                ],
            )
            .unwrap();
        store
            .write_summary(
                id,
                &Summary {
                    summary: "We agreed to ship.".into(),
                    action_items: vec![
                        crate::native_messaging::ActionItem {
                            text: "Send notes".into(),
                            owner: Some("Sam".into()),
                            ..crate::native_messaging::ActionItem::default()
                        },
                        crate::native_messaging::ActionItem {
                            text: "Book venue".into(),
                            owner: None,
                            ..crate::native_messaging::ActionItem::default()
                        },
                    ],
                },
            )
            .unwrap();
        store.mark_processed(id).unwrap();
        store
            .mark_flagged_moments(id, &[flag(65_000, "pricing", Some(50))], Utc::now())
            .unwrap();

        let note = store.render_note_markdown(id).unwrap();
        assert!(note.contains("Status: Complete"));
        assert!(note.contains("We agreed to ship."));
        assert!(note.contains("- [ ] Send notes (Sam)"));
        assert!(note.contains("- [ ] Book venue\n"));
        assert!(note.contains("- 01:05 pricing"));
        assert!(note.contains("**You:** Ship it."));
        assert!(!note.contains("partial"));

        let path = store.write_note_markdown(id).unwrap();
        assert_eq!(
            path,
            dir.path()
                .join("meetings")
                .join(id.to_string())
                .join("note.md")
        );
        assert_eq!(fs::read_to_string(path).unwrap(), note);
        assert_eq!(store.latest_meeting().unwrap().unwrap().id, id);
    }

    fn line(text: &str) -> TranscriptSegment {
        TranscriptSegment {
            speaker: "you".into(),
            text: text.into(),
            is_final: true,
            timestamp: None,
        }
    }

    fn texts(store: &MeetingStore, id: Uuid) -> Vec<String> {
        store
            .load_transcript(id)
            .unwrap()
            .into_iter()
            .map(|segment| segment.text)
            .collect()
    }

    fn at(channel: AudioChannel, audio_ms: u64) -> TranscriptPosition {
        TranscriptPosition { channel, audio_ms }
    }

    #[test]
    fn streamed_segments_append_to_a_log_instead_of_rewriting_transcript_json() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        let dir = store.meeting_dir(id);
        for index in 0..50 {
            store
                .append_transcript_segment(id, &line(&format!("line {index}")))
                .unwrap();
        }
        assert!(!dir.join("transcript.json").exists());
        let log = fs::read_to_string(dir.join(TRANSCRIPT_LOG_FILE)).unwrap();
        assert_eq!(
            log.lines().count(),
            51,
            "one header plus one line per segment"
        );
        assert_eq!(texts(&store, id).len(), 50);
        assert_eq!(texts(&store, id)[49], "line 49");
    }

    #[test]
    fn processing_folds_the_log_into_an_ordinary_transcript_json() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        store
            .append_transcript_segments_at(id, &[line("later")], at(AudioChannel::Mic, 9_000))
            .unwrap();
        store
            .append_transcript_segments_at(id, &[line("earlier")], at(AudioChannel::Mic, 1_000))
            .unwrap();
        store.mark_processed(id).unwrap();

        let dir = store.meeting_dir(id);
        assert!(!dir.join(TRANSCRIPT_LOG_FILE).exists());
        let folded: Vec<TranscriptSegment> =
            serde_json::from_slice(&fs::read(dir.join("transcript.json")).unwrap()).unwrap();
        assert_eq!(folded[0].text, "earlier");
        assert_eq!(folded[1].text, "later");
        // A later append (a range retried after the note finished) starts a new log on top.
        store.append_transcript_segment(id, &line("after")).unwrap();
        assert_eq!(texts(&store, id), vec!["earlier", "later", "after"]);
    }

    #[test]
    fn an_existing_transcript_json_is_kept_and_extended() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        let dir = store.meeting_dir(id);
        atomic_write(
            &dir.join("transcript.json"),
            &serde_json::to_vec_pretty(&vec![line("old one"), line("old two")]).unwrap(),
        )
        .unwrap();
        store
            .append_transcript_segments_at(id, &[line("new")], at(AudioChannel::Speaker, 0))
            .unwrap();
        assert_eq!(texts(&store, id), vec!["old one", "old two", "new"]);
        store.compact_transcript(id).unwrap();
        assert_eq!(texts(&store, id), vec!["old one", "old two", "new"]);
    }

    #[test]
    fn a_failed_transcript_append_leaves_no_lines_so_the_retry_does_not_duplicate_text() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        store.append_transcript_segment(id, &line("first")).unwrap();
        let path = store.meeting_dir(id).join(TRANSCRIPT_LOG_FILE);
        let before = fs::read(&path).unwrap();

        FAIL_TRANSCRIPT_LOG_SYNC.with(|fail| fail.set(true));
        let batch = [line("second"), line("third")];
        assert!(store.append_transcript_segments(id, &batch).is_err());
        assert_eq!(fs::read(&path).unwrap(), before, "the failed batch is gone");
        assert_eq!(texts(&store, id), vec!["first"]);

        // The pipeline retries the same batch; it must appear exactly once.
        store.append_transcript_segments(id, &batch).unwrap();
        assert_eq!(texts(&store, id), vec!["first", "second", "third"]);

        // A failure on the very first append (header included) leaves an empty log behind.
        let other = Uuid::new_v4();
        store.create_meeting(other, Utc::now()).unwrap();
        FAIL_TRANSCRIPT_LOG_SYNC.with(|fail| fail.set(true));
        assert!(store.append_transcript_segment(other, &line("x")).is_err());
        assert!(texts(&store, other).is_empty());
        store.append_transcript_segment(other, &line("x")).unwrap();
        assert_eq!(texts(&store, other), vec!["x"]);
    }

    #[test]
    fn a_crash_between_folding_and_deleting_the_log_never_duplicates_text() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        store
            .append_transcript_segments(id, &[line("a"), line("b")])
            .unwrap();
        let dir = store.meeting_dir(id);
        let log = fs::read(dir.join(TRANSCRIPT_LOG_FILE)).unwrap();
        store.compact_transcript(id).unwrap();
        // Simulate the crash: the fold landed but the log is still there.
        fs::write(dir.join(TRANSCRIPT_LOG_FILE), log).unwrap();
        assert_eq!(texts(&store, id), vec!["a", "b"]);
        store.compact_transcript(id).unwrap();
        assert_eq!(texts(&store, id), vec!["a", "b"]);
    }

    #[test]
    fn a_torn_last_log_line_is_skipped_and_the_next_append_still_lands() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        store.append_transcript_segment(id, &line("kept")).unwrap();
        let path = store.meeting_dir(id).join(TRANSCRIPT_LOG_FILE);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(br#"{"segment":{"speaker":"you","te"#)
            .unwrap();
        drop(file);
        assert_eq!(texts(&store, id), vec!["kept"]);
        store.append_transcript_segment(id, &line("next")).unwrap();
        assert_eq!(texts(&store, id), vec!["kept", "next"]);
    }

    #[test]
    fn logged_segments_read_back_in_audio_order_with_a_stable_channel_tie_break() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        store.create_meeting(id, Utc::now()).unwrap();
        // Saved in arrival order: live speaker text, then a retried earlier mic range.
        store
            .append_transcript_segments_at(
                id,
                &[line("speaker 10s")],
                at(AudioChannel::Speaker, 10_000),
            )
            .unwrap();
        store
            .append_transcript_segment(id, &line("unpositioned after speaker"))
            .unwrap();
        store
            .append_transcript_segments_at(id, &[line("speaker 0s")], at(AudioChannel::Speaker, 0))
            .unwrap();
        store
            .append_transcript_segments_at(
                id,
                &[line("mic 0s a"), line("mic 0s b")],
                at(AudioChannel::Mic, 0),
            )
            .unwrap();
        assert_eq!(
            texts(&store, id),
            vec![
                "mic 0s a",
                "mic 0s b",
                "speaker 0s",
                "speaker 10s",
                "unpositioned after speaker"
            ]
        );
    }

    #[test]
    fn pcm_offsets_convert_to_milliseconds() {
        assert_eq!(
            TranscriptPosition::from_pcm_offset(AudioChannel::Mic, 32_000, 16_000).audio_ms,
            1_000
        );
        assert_eq!(
            TranscriptPosition::from_pcm_offset(AudioChannel::Mic, 10, 0).audio_ms,
            5_000,
            "a zero rate must not divide by zero"
        );
    }

    #[test]
    fn a_workspace_refresh_replaces_the_transcript_including_any_log() {
        let (_dir, store) = temp_store();
        let id = Uuid::new_v4();
        let note = |text: &str, version: i64| ImportedMeetingNote {
            id,
            workspace_import: true,
            workspace_source_updated_at: Some(
                DateTime::<Utc>::from_timestamp(1_700_000_000 + version, 0).unwrap(),
            ),
            workspace_source_id: Some("https://example.test/workspace/w1".into()),
            title: "Synced".into(),
            started_at: Utc::now(),
            ended_at: None,
            extension_source_status: "workspace".into(),
            mode: MeetingMode::General,
            transcript: vec![line(text)],
            summary: None,
        };
        store.import_text_only_note(note("v1", 0)).unwrap();
        store.append_transcript_segment(id, &line("stray")).unwrap();
        store.refresh_workspace_import(note("v2", 1)).unwrap();
        assert_eq!(texts(&store, id), vec!["v2"]);
    }
}
