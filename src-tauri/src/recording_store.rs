use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tauri::{path::BaseDirectory, AppHandle, Manager};

/// Persist captured live PCM as a retryable WAV file under app data.
pub fn save_live_recording(
    app: &AppHandle,
    entry_id: &str,
    pcm_data: &[i16],
) -> Result<String, String> {
    let dir = recordings_dir(app)?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("failed to create recordings dir: {e}"))?;
    let path = dir.join(format!("{entry_id}.wav"));
    let wav_data = voxpen_core::audio::encoder::pcm_to_wav(pcm_data);
    std::fs::write(&path, wav_data).map_err(|e| format!("failed to save recording: {e}"))?;
    Ok(path.to_string_lossy().to_string())
}

pub fn read_recording(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("failed to read saved recording: {e}"))
}

/// Delete a saved recording. A missing file is not an error. Only `.wav`
/// files are ever removed, so a corrupt history row cannot delete anything else.
pub fn remove_recording(path: &str) {
    if Path::new(path).extension().and_then(|e| e.to_str()) != Some("wav") {
        eprintln!("refusing to remove non-wav recording path: {path}");
        return;
    }
    if let Err(e) = std::fs::remove_file(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            eprintln!("failed to remove recording {path}: {e}");
        }
    }
}

/// Delete every `.wav` in `dir` that is not in `keep`. Returns how many were removed.
pub fn sweep_orphans(dir: &Path, keep: &HashSet<PathBuf>) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_wav = path.extension().and_then(|e| e.to_str()) == Some("wav");
        if is_wav && !keep.contains(&path) && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

pub fn recordings_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .resolve("recordings", BaseDirectory::AppData)
        .map_err(|e| format!("failed to resolve recordings dir: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_sweep_only_unreferenced_wavs() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("failed.wav");
        let orphan = dir.path().join("done.wav");
        let other = dir.path().join("notes.txt");
        for p in [&kept, &orphan, &other] {
            std::fs::write(p, b"x").unwrap();
        }
        let keep = HashSet::from([kept.clone()]);

        let removed = sweep_orphans(dir.path(), &keep);

        assert_eq!(removed, 1);
        assert!(kept.exists(), "retryable recording must survive");
        assert!(!orphan.exists());
        assert!(other.exists(), "non-wav files are never touched");
    }

    #[test]
    fn should_refuse_to_remove_non_wav_paths() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("settings.json");
        std::fs::write(&other, b"{}").unwrap();

        remove_recording(other.to_str().unwrap());

        assert!(other.exists());
    }

    #[test]
    fn should_ignore_missing_file_when_removing_recording() {
        let dir = tempfile::tempdir().unwrap();
        remove_recording(dir.path().join("gone.wav").to_str().unwrap());
    }
}
